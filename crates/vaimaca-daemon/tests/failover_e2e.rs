use chrono::{Duration, Utc};
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};
use tokio::process::Command;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use vaimaca_adapters::{AgentAdapter, MockAdapter, TurnOutcome};
use vaimaca_daemon::{RunOptions, TaskRunner};
use vaimaca_protocol::{
    AdapterError, AgentEvent, AgentRole, GuardrailsConfig, ProjectConfig, ProviderConfig,
    ProviderKind, ProviderState, QuotaScope, RoutingConfig, TaskSpec, TaskStatus, VaimacaConfig,
};

fn unique_repo_dir(prefix: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    std::env::temp_dir().join(format!("{prefix}-{nanos}"))
}

async fn init_temp_git_repo(prefix: &str) -> PathBuf {
    let repo = unique_repo_dir(prefix);
    tokio::fs::create_dir_all(&repo).await.unwrap();

    for args in [
        vec!["init", "-b", "main"],
        vec!["config", "user.email", "test@vaimaca.dev"],
        vec!["config", "user.name", "Vaimaca Test"],
    ] {
        let out = Command::new("git")
            .args(&args)
            .current_dir(&repo)
            .output()
            .await
            .unwrap();
        assert!(out.status.success());
    }

    tokio::fs::write(repo.join("README.md"), "# temp repo\n")
        .await
        .unwrap();

    for args in [vec!["add", "."], vec!["commit", "-m", "initial commit"]] {
        let out = Command::new("git")
            .args(&args)
            .current_dir(&repo)
            .output()
            .await
            .unwrap();
        assert!(out.status.success());
    }

    repo
}

fn provider_cfg(kind: ProviderKind, roles: Vec<AgentRole>, priority: u8) -> ProviderConfig {
    ProviderConfig {
        kind,
        enabled: true,
        command: None,
        base_url: None,
        api_key_env: None,
        model: None,
        effort: None,
        roles,
        priority,
        default_cooldown_minutes: 30,
        profile_dir: None,
        extra_args: vec![],
        env: BTreeMap::new(),
        ..Default::default()
    }
}

#[tokio::test]
async fn real_worktree_quota_failover_handoff_verify_and_merge() {
    let repo = init_temp_git_repo("vaimaca-e2e-failover").await;

    let mut providers = BTreeMap::new();
    providers.insert(
        "claude_pro".to_string(),
        provider_cfg(
            ProviderKind::ClaudeCodeCli,
            vec![AgentRole::Implementer, AgentRole::Architect],
            10,
        ),
    );
    providers.insert(
        "agy_pro".to_string(),
        provider_cfg(
            ProviderKind::AgyCli,
            vec![AgentRole::Explorer, AgentRole::Implementer],
            9,
        ),
    );

    let cfg = VaimacaConfig {
        project: ProjectConfig {
            name: "e2e-demo".into(),
            base_branch: "main".into(),
            verify_commands: vec!["grep -q COMPLETE feature.txt".into()],
            require_human_merge_approval: true,
            env: Default::default(),
        },
        guardrails: GuardrailsConfig::default(),
        routing: RoutingConfig::default(),
        providers,
        worktree: Default::default(),
    };

    // Provider A starts editing feature.txt in the worktree, then hits a 5-hour quota limit.
    let claude = Arc::new(MockAdapter::with_actions(
        "claude_pro",
        ProviderKind::ClaudeCodeCli,
        vec![Box::new(|req| {
            std::fs::write(req.worktree_path.join("feature.txt"), "WIP by claude\n").unwrap();
            Err(AdapterError::QuotaExceeded {
                retry_after: Some(Utc::now() + Duration::minutes(30)),
                scope: QuotaScope::Window,
                message: "5-hour usage limit reached".into(),
            })
        })],
    ));

    // Provider B receives the HandoffPacket with `feature.txt` listed in files_touched and finishes it.
    let agy = Arc::new(MockAdapter::with_actions(
        "agy_pro",
        ProviderKind::AgyCli,
        vec![Box::new(|req| {
            let existing = std::fs::read_to_string(req.worktree_path.join("feature.txt")).unwrap();
            assert!(existing.contains("WIP by claude"));
            std::fs::write(
                req.worktree_path.join("feature.txt"),
                format!("{existing}COMPLETE by agy\n"),
            )
            .unwrap();
            Ok(TurnOutcome {
                summary: "completed feature.txt after handoff".into(),
                raw_output: "done".into(),
                input_tokens: Some(900),
                output_tokens: Some(250),
                completed_task: true,
            })
        })],
    ));

    let mut adapters: BTreeMap<String, Arc<dyn AgentAdapter>> = BTreeMap::new();
    adapters.insert("claude_pro".into(), claude.clone());
    adapters.insert("agy_pro".into(), agy.clone());

    let runner = TaskRunner::with_adapters(cfg.clone(), &repo, adapters).unwrap();
    let (tx, _rx) = mpsc::channel::<AgentEvent>(64);

    let spec = TaskSpec {
        id: "feat-failover".into(),
        title: "Implement feature with failover".into(),
        goal: "Write COMPLETE to feature.txt".into(),
        role: AgentRole::Implementer,
        depends_on: vec![],
        owned_paths: vec!["feature.txt".into()],
        acceptance_criteria: vec!["feature.txt contains COMPLETE".into()],
        estimated_context_tokens: 16_000,
        agent_name: None,
        agent_instructions: None,
        ..Default::default()
    };

    let outcome = runner
        .run_task(
            spec,
            RunOptions {
                base_branch: "main".into(),
                use_worktree: true,
                auto_merge: false,
                cross_review: false,
                verify_commands: cfg.project.verify_commands.clone(),
                preferred_provider: None,
                mcp_endpoint: None,
            },
            tx,
            CancellationToken::new(),
        )
        .await
        .unwrap();

    assert_eq!(outcome.persisted.task.status, TaskStatus::AwaitingApproval);
    assert_eq!(outcome.persisted.handoff_count, 1);
    assert_eq!(outcome.providers_used, vec!["claude_pro", "agy_pro"]);
    assert!(matches!(
        runner
            .router()
            .lock()
            .unwrap()
            .slot("claude_pro")
            .unwrap()
            .state,
        ProviderState::Cooldown { .. }
    ));

    // Verify Provider B actually received the deterministic HandoffPacket with feature.txt.
    let agy_handoffs = agy.observed_handoffs();
    assert_eq!(agy_handoffs.len(), 1);
    let packet = agy_handoffs[0].as_ref().expect("agy must receive handoff");
    assert_eq!(packet.from_provider, "claude_pro");
    assert!(packet.files_touched.contains(&"feature.txt".to_string()));

    // Verify main working tree is still untouched before HITL merge.
    assert!(!repo.join("feature.txt").exists());

    // Approve & merge back into main.
    let merged = runner.merge_persisted_task("feat-failover").await.unwrap();
    assert_eq!(merged.task.status, TaskStatus::Merged);
    assert!(repo.join("feature.txt").exists());
    let final_contents = tokio::fs::read_to_string(repo.join("feature.txt"))
        .await
        .unwrap();
    assert!(final_contents.contains("COMPLETE by agy"));
    assert!(!outcome.worktree_path.exists());

    let _ = tokio::fs::remove_dir_all(&repo).await;
}

#[tokio::test]
async fn loop_detector_stops_stalled_verification_loop() {
    let repo = init_temp_git_repo("vaimaca-e2e-stall").await;

    let mut providers = BTreeMap::new();
    providers.insert(
        "agy_pro".to_string(),
        provider_cfg(ProviderKind::AgyCli, vec![AgentRole::Implementer], 10),
    );

    let cfg = VaimacaConfig {
        project: ProjectConfig {
            name: "stall-demo".into(),
            base_branch: "main".into(),
            verify_commands: vec!["echo 'error[E0308]: mismatched types' >&2; exit 1".into()],
            require_human_merge_approval: true,
            env: Default::default(),
        },
        guardrails: GuardrailsConfig {
            max_turns_per_task: 10,
            stall_repeat_limit: 2,
            max_followup_rounds: 0,
            ..Default::default()
        },
        routing: RoutingConfig::default(),
        providers,
        worktree: Default::default(),
    };

    let agy = Arc::new(MockAdapter::new("agy_pro", ProviderKind::AgyCli, vec![]));
    let mut adapters: BTreeMap<String, Arc<dyn AgentAdapter>> = BTreeMap::new();
    adapters.insert("agy_pro".into(), agy);

    let runner = TaskRunner::with_adapters(cfg.clone(), &repo, adapters).unwrap();
    let (tx, _rx) = mpsc::channel::<AgentEvent>(32);

    let spec = TaskSpec {
        id: "stall-task".into(),
        title: "Stall test".into(),
        goal: "Try to pass failing check".into(),
        role: AgentRole::Implementer,
        depends_on: vec![],
        owned_paths: vec![],
        acceptance_criteria: vec![],
        estimated_context_tokens: 8_000,
        agent_name: None,
        agent_instructions: None,
        ..Default::default()
    };

    let outcome = runner
        .run_task(
            spec,
            RunOptions {
                base_branch: "main".into(),
                use_worktree: true,
                auto_merge: false,
                cross_review: false,
                verify_commands: cfg.project.verify_commands.clone(),
                preferred_provider: None,
                mcp_endpoint: None,
            },
            tx,
            CancellationToken::new(),
        )
        .await
        .unwrap();

    assert_eq!(outcome.persisted.task.status, TaskStatus::Blocked);
    assert_eq!(outcome.persisted.task.turns_used, 2);
    assert!(outcome
        .persisted
        .stop_reason
        .as_deref()
        .unwrap_or("")
        .contains("LoopDetector"));

    let _ = runner.discard_persisted_task("stall-task").await;
    let _ = tokio::fs::remove_dir_all(&repo).await;
}

#[tokio::test]
async fn quota_cooldown_and_budget_survive_a_new_runner_process() {
    let repo = init_temp_git_repo("vaimaca-e2e-ledger").await;

    let mut providers = BTreeMap::new();
    providers.insert(
        "claude_pro".to_string(),
        provider_cfg(
            ProviderKind::ClaudeCodeCli,
            vec![AgentRole::Implementer],
            10,
        ),
    );
    let mut agy = provider_cfg(ProviderKind::AgyCli, vec![AgentRole::Implementer], 9);
    agy.budget = Some(vaimaca_protocol::QuotaBudget {
        window_hours: 5,
        max_turns: 1,
    });
    providers.insert("agy_pro".to_string(), agy);

    let cfg = VaimacaConfig {
        project: ProjectConfig {
            name: "ledger-demo".into(),
            base_branch: "main".into(),
            verify_commands: vec![],
            require_human_merge_approval: true,
            env: Default::default(),
        },
        guardrails: GuardrailsConfig::default(),
        routing: RoutingConfig::default(),
        providers,
        worktree: Default::default(),
    };

    let claude = Arc::new(MockAdapter::with_actions(
        "claude_pro",
        ProviderKind::ClaudeCodeCli,
        vec![Box::new(|_req| {
            Err(AdapterError::QuotaExceeded {
                retry_after: Some(Utc::now() + Duration::hours(3)),
                scope: QuotaScope::Window,
                message: "You've hit your 5-hour limit".into(),
            })
        })],
    ));
    let agy_adapter = Arc::new(MockAdapter::with_actions(
        "agy_pro",
        ProviderKind::AgyCli,
        vec![Box::new(|req| {
            std::fs::write(req.worktree_path.join("x.txt"), "ok\n").unwrap();
            Ok(TurnOutcome {
                summary: "ok".into(),
                raw_output: "ok".into(),
                input_tokens: Some(10),
                output_tokens: Some(5),
                completed_task: true,
            })
        })],
    ));
    let mut adapters: BTreeMap<String, Arc<dyn AgentAdapter>> = BTreeMap::new();
    adapters.insert("claude_pro".into(), claude);
    adapters.insert("agy_pro".into(), agy_adapter);

    let runner = TaskRunner::with_adapters(cfg.clone(), &repo, adapters).unwrap();
    let (tx, _rx) = mpsc::channel::<AgentEvent>(64);
    let out = runner
        .run_task(
            TaskSpec {
                id: "t1".into(),
                title: "t1".into(),
                goal: "escribir x.txt".into(),
                ..Default::default()
            },
            RunOptions {
                base_branch: "main".into(),
                use_worktree: true,
                auto_merge: false,
                cross_review: false,
                verify_commands: vec![],
                preferred_provider: None,
                mcp_endpoint: None,
            },
            tx,
            CancellationToken::new(),
        )
        .await
        .unwrap();
    assert_eq!(out.providers_used, vec!["claude_pro", "agy_pro"]);
    assert_eq!(out.persisted.task.routing_log.len(), 2);

    // Un proceso nuevo (otro `vaimaca run`) arranca sabiendo que Claude sigue en cooldown
    // y que agy ya gastó su presupuesto propio de la ventana.
    let fresh: BTreeMap<String, Arc<dyn AgentAdapter>> = BTreeMap::new();
    let second = TaskRunner::with_adapters(cfg, &repo, fresh).unwrap();
    second.sync_router_with_ledger(Utc::now());
    {
        let router = second.router().lock().unwrap();
        assert!(matches!(
            router.slot("claude_pro").unwrap().state,
            ProviderState::Cooldown { .. }
        ));
        match &router.slot("agy_pro").unwrap().state {
            ProviderState::Cooldown { reason, .. } => assert!(reason.contains("presupuesto")),
            other => panic!("agy debería estar en cooldown por presupuesto, está {other:?}"),
        }
    }
    let _ = tokio::fs::remove_dir_all(&repo).await;
}

#[tokio::test]
async fn cheap_summarizer_compresses_handoff_for_next_provider() {
    let repo = init_temp_git_repo("vaimaca-e2e-summarizer").await;
    let mut providers = BTreeMap::new();
    providers.insert(
        "claude_pro".to_string(),
        provider_cfg(
            ProviderKind::ClaudeCodeCli,
            vec![AgentRole::Implementer],
            10,
        ),
    );
    providers.insert(
        "agy_pro".to_string(),
        provider_cfg(ProviderKind::AgyCli, vec![AgentRole::Implementer], 9),
    );
    let mut local = provider_cfg(
        ProviderKind::OpenaiCompatibleApi,
        vec![AgentRole::HandoffSummarizer],
        5,
    );
    local.tier = Some(vaimaca_protocol::ProviderTier::Local);
    providers.insert("local_ollama".to_string(), local);

    let cfg = VaimacaConfig {
        project: ProjectConfig {
            name: "summarizer-demo".into(),
            base_branch: "main".into(),
            verify_commands: vec![],
            require_human_merge_approval: true,
            env: Default::default(),
        },
        guardrails: GuardrailsConfig::default(),
        routing: RoutingConfig::default(),
        providers,
        worktree: Default::default(),
    };

    let claude = Arc::new(MockAdapter::with_actions(
        "claude_pro",
        ProviderKind::ClaudeCodeCli,
        vec![Box::new(|req| {
            std::fs::write(req.worktree_path.join("a.txt"), "wip\n").unwrap();
            Err(AdapterError::QuotaExceeded {
                retry_after: Some(Utc::now() + Duration::hours(1)),
                scope: QuotaScope::Window,
                message: "limit reached".into(),
            })
        })],
    ));
    let summarizer = Arc::new(MockAdapter::with_actions(
        "local_ollama",
        ProviderKind::OpenaiCompatibleApi,
        vec![Box::new(|req| {
            assert_eq!(
                req.permission,
                Some(vaimaca_protocol::PermissionProfile::ReadOnly)
            );
            Ok(TurnOutcome {
                summary: "resumen".into(),
                raw_output: "RESUMEN-COMPACTO: falta terminar a.txt".into(),
                input_tokens: Some(50),
                output_tokens: Some(10),
                completed_task: true,
            })
        })],
    ));
    let agy = Arc::new(MockAdapter::with_actions(
        "agy_pro",
        ProviderKind::AgyCli,
        vec![Box::new(|req| {
            let packet = req.handoff.as_ref().expect("debe llegar un HandoffPacket");
            assert!(packet
                .summary
                .as_deref()
                .unwrap_or("")
                .contains("RESUMEN-COMPACTO"));
            std::fs::write(req.worktree_path.join("a.txt"), "done\n").unwrap();
            Ok(TurnOutcome {
                summary: "listo".into(),
                raw_output: "listo".into(),
                input_tokens: Some(10),
                output_tokens: Some(5),
                completed_task: true,
            })
        })],
    ));
    let mut adapters: BTreeMap<String, Arc<dyn AgentAdapter>> = BTreeMap::new();
    adapters.insert("claude_pro".into(), claude);
    adapters.insert("agy_pro".into(), agy);
    adapters.insert("local_ollama".into(), summarizer);

    let runner = TaskRunner::with_adapters(cfg, &repo, adapters).unwrap();
    let (tx, _rx) = mpsc::channel::<AgentEvent>(64);
    let out = runner
        .run_task(
            TaskSpec {
                id: "sum".into(),
                title: "sum".into(),
                goal: "terminar a.txt".into(),
                ..Default::default()
            },
            RunOptions {
                base_branch: "main".into(),
                use_worktree: true,
                auto_merge: false,
                cross_review: false,
                verify_commands: vec![],
                preferred_provider: None,
                mcp_endpoint: None,
            },
            tx,
            CancellationToken::new(),
        )
        .await
        .unwrap();
    assert_eq!(out.persisted.task.status, TaskStatus::AwaitingApproval);
    assert_eq!(out.providers_used, vec!["claude_pro", "agy_pro"]);
    let _ = runner.discard_persisted_task("sum").await;
    let _ = tokio::fs::remove_dir_all(&repo).await;
}
