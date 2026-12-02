use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};
use tokio::process::Command;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use vaimaca_adapters::{
    classify_provider_output, AgentAdapter, MockAdapter, TurnOutcome, TurnRequest,
};
use vaimaca_daemon::{plan_multi_agent_dag, run_dag, DagRunOptions, TaskRunner};
use vaimaca_protocol::{
    AdapterError, AgentEvent, AgentRole, GuardrailsConfig, ProjectConfig, ProviderConfig,
    ProviderKind, ProviderState, RoutingConfig, RoutingStrategy, TaskStatus, VaimacaConfig,
};

fn unique_repo_dir(prefix: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    std::env::temp_dir().join(format!("{prefix}-{nanos}"))
}

async fn init_repo_with_custom_agents(prefix: &str) -> PathBuf {
    let repo = unique_repo_dir(prefix);
    tokio::fs::create_dir_all(repo.join(".claude/agents"))
        .await
        .unwrap();

    tokio::fs::write(
        repo.join(".claude/agents/my-backend.md"),
        "---\nname: my-backend\ndescription: Especialista backend API\n---\n\nSOLO_BACKEND_PERSONA\n",
    )
    .await
    .unwrap();
    tokio::fs::write(
        repo.join(".claude/agents/my-frontend.md"),
        "---\nname: my-frontend\ndescription: Especialista frontend UI\n---\n\nSOLO_FRONTEND_PERSONA\n",
    )
    .await
    .unwrap();
    tokio::fs::write(
        repo.join(".claude/agents/my-qa.md"),
        "---\nname: my-qa\ndescription: Especialista QA final\n---\n\nSOLO_QA_PERSONA\n",
    )
    .await
    .unwrap();
    tokio::fs::write(repo.join("README.md"), "# swarm repo\n")
        .await
        .unwrap();

    for args in [
        vec!["init", "-b", "main"],
        vec!["config", "user.email", "test@vaimaca.dev"],
        vec!["config", "user.name", "Vaimaca Test"],
        vec!["add", "."],
        vec!["commit", "-m", "initial with custom agents"],
    ] {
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
        default_cooldown_minutes: 15,
        profile_dir: None,
        extra_args: vec![],
        env: BTreeMap::new(),
        ..Default::default()
    }
}

#[tokio::test]
async fn swarm_plans_using_project_agents_and_balances_across_accounts() {
    let repo = init_repo_with_custom_agents("vaimaca-hito5-swarm").await;

    let mut providers = BTreeMap::new();
    providers.insert(
        "claude_pro".to_string(),
        provider_cfg(
            ProviderKind::ClaudeCodeCli,
            vec![
                AgentRole::Architect,
                AgentRole::Implementer,
                AgentRole::Tester,
            ],
            10,
        ),
    );
    providers.insert(
        "agy_pro".to_string(),
        provider_cfg(
            ProviderKind::AgyCli,
            vec![
                AgentRole::Explorer,
                AgentRole::Implementer,
                AgentRole::Tester,
            ],
            10,
        ),
    );

    let cfg = VaimacaConfig {
        project: ProjectConfig {
            name: "swarm-e2e".into(),
            base_branch: "main".into(),
            verify_commands: vec![],
            require_human_merge_approval: false,
            env: Default::default(),
        },
        guardrails: GuardrailsConfig {
            max_parallel_agents: 2,
            ..Default::default()
        },
        routing: RoutingConfig {
            strategy: RoutingStrategy::Balanced,
            load_balance_weight: 0.15,
            cross_review_require_different_provider: true,
            handoff_penalty: 0.35,
            ..Default::default()
        },
        providers,
        worktree: Default::default(),
    };

    let planner_json = r#"{
        "goal": "Feature completa con backend, frontend y QA",
        "tasks": [
            {
                "id": "backend",
                "title": "API backend",
                "goal": "Crear backend.txt",
                "role": "implementer",
                "agent_name": "my-backend",
                "depends_on": [],
                "owned_paths": ["backend/**"]
            },
            {
                "id": "frontend",
                "title": "UI frontend",
                "goal": "Crear frontend.txt",
                "role": "implementer",
                "agent_name": "my-frontend",
                "depends_on": [],
                "owned_paths": ["frontend/**"]
            },
            {
                "id": "qa",
                "title": "Pruebas QA",
                "goal": "Crear qa.txt",
                "role": "tester",
                "agent_name": "my-qa",
                "depends_on": ["backend", "frontend"],
                "owned_paths": ["qa/**"]
            }
        ]
    }"#;

    let make_worker_action = |provider_tag: &'static str| {
        Box::new(
            move |req: &TurnRequest| -> Result<TurnOutcome, AdapterError> {
                // Confirm the custom `.claude/agents/*.md` system prompt was injected!
                match req.task_id.as_str() {
                    "backend" => assert!(req.prompt.contains("SOLO_BACKEND_PERSONA")),
                    "frontend" => assert!(req.prompt.contains("SOLO_FRONTEND_PERSONA")),
                    "qa" => assert!(req.prompt.contains("SOLO_QA_PERSONA")),
                    _ => {}
                }
                std::fs::write(
                    req.worktree_path.join(format!("{}.txt", req.task_id)),
                    format!("by {provider_tag}\n"),
                )
                .unwrap();
                Ok(TurnOutcome {
                    summary: format!("{} done by {}", req.task_id, provider_tag),
                    raw_output: "ok".into(),
                    input_tokens: Some(120),
                    output_tokens: Some(40),
                    completed_task: true,
                })
            },
        ) as Box<dyn FnMut(&TurnRequest) -> Result<TurnOutcome, AdapterError> + Send>
    };

    // First turn on claude_pro (Architect role affinity 1.0) is the planner turn.
    let planner_action = Box::new(
        move |req: &TurnRequest| -> Result<TurnOutcome, AdapterError> {
            assert!(req.prompt.contains("my-backend"));
            assert!(req.prompt.contains("my-frontend"));
            assert!(req.prompt.contains("my-qa"));
            Ok(TurnOutcome {
                summary: "plan ready".into(),
                raw_output: planner_json.to_string(),
                input_tokens: Some(300),
                output_tokens: Some(180),
                completed_task: true,
            })
        },
    )
        as Box<dyn FnMut(&TurnRequest) -> Result<TurnOutcome, AdapterError> + Send>;

    let claude = Arc::new(MockAdapter::with_actions(
        "claude_pro",
        ProviderKind::ClaudeCodeCli,
        vec![
            planner_action,
            make_worker_action("claude_pro"),
            make_worker_action("claude_pro"),
            make_worker_action("claude_pro"),
        ],
    ));
    let agy = Arc::new(MockAdapter::with_actions(
        "agy_pro",
        ProviderKind::AgyCli,
        vec![
            make_worker_action("agy_pro"),
            make_worker_action("agy_pro"),
            make_worker_action("agy_pro"),
        ],
    ));

    let mut adapters: BTreeMap<String, Arc<dyn AgentAdapter>> = BTreeMap::new();
    adapters.insert("claude_pro".into(), claude);
    adapters.insert("agy_pro".into(), agy);

    let runner = TaskRunner::with_adapters(cfg, &repo, adapters).unwrap();
    let (tx, _rx) = mpsc::channel::<AgentEvent>(128);

    // Step 1: Plan multi-agent DAG automatically using `.claude/agents/*.md`
    let (plan, saved_path) = plan_multi_agent_dag(
        &runner,
        "Feature completa con backend, frontend y QA",
        "main",
        tx.clone(),
        CancellationToken::new(),
    )
    .await
    .unwrap();
    assert!(saved_path.exists());
    // El orquestador agrega el diseño previo (cruza backend y frontend) y una revisión final
    // (flujo por defecto: el proyecto no tiene agente revisor propio).
    let ids: Vec<&str> = plan.tasks.iter().map(|t| t.id.as_str()).collect();
    assert_eq!(ids.len(), 5, "{ids:?}");
    assert!(
        ids.contains(&"diseno") && ids.contains(&"revision-final"),
        "{ids:?}"
    );

    // Step 2: Execute the planned multi-agent DAG in parallel across both accounts
    let report = run_dag(
        runner.clone(),
        plan.tasks,
        plan.goal,
        DagRunOptions {
            base_branch: "main".into(),
            auto_merge: true,
            cross_review: false,
            verify_commands: vec![],
            start_mcp_server: true,
            resume: false,
            wait_for_approvals: false,
            supervise: false,
        },
        tx,
        CancellationToken::new(),
    )
    .await
    .unwrap();

    assert_eq!(report.execution_waves[0], vec!["diseno"]);
    assert_eq!(report.execution_waves[1], vec!["backend", "frontend"]);
    for tid in ["diseno", "backend", "frontend", "qa", "revision-final"] {
        assert_eq!(report.outcomes.get(tid), Some(&TaskStatus::Merged));
        assert!(repo.join(format!("{tid}.txt")).exists());
    }

    // Verify BOTH accounts did real work (balanced across claude_pro & agy_pro)!
    let (claude_turns, agy_turns) = {
        let router = runner.router().lock().unwrap();
        (
            router.slot("claude_pro").unwrap().turns_completed,
            router.slot("agy_pro").unwrap().turns_completed,
        )
    };
    assert!(claude_turns >= 2, "claude_pro turns={claude_turns}");
    assert!(agy_turns >= 2, "agy_pro turns={agy_turns}");

    let _ = tokio::fs::remove_dir_all(&repo).await;
}

#[tokio::test]
async fn planner_fails_over_cleanly_when_first_account_hits_5_hour_limit() {
    let repo = init_repo_with_custom_agents("vaimaca-swarm-failover").await;

    let mut providers = BTreeMap::new();
    providers.insert(
        "claude_pro".to_string(),
        provider_cfg(
            ProviderKind::ClaudeCodeCli,
            vec![AgentRole::Architect, AgentRole::Implementer],
            10,
        ),
    );
    providers.insert(
        "agy_pro".to_string(),
        provider_cfg(
            ProviderKind::AgyCli,
            vec![AgentRole::Explorer, AgentRole::Implementer, AgentRole::Docs],
            10,
        ),
    );

    let cfg = VaimacaConfig {
        project: ProjectConfig {
            name: "swarm-failover".into(),
            base_branch: "main".into(),
            verify_commands: vec![],
            require_human_merge_approval: false,
            env: Default::default(),
        },
        guardrails: GuardrailsConfig {
            max_parallel_agents: 2,
            max_turns_per_task: 8,
            max_handoffs_per_task: 3,
            max_wall_time_minutes: 5,
            stall_repeat_limit: 2,
            max_followup_rounds: 0,
            ..Default::default()
        },
        routing: RoutingConfig {
            strategy: RoutingStrategy::Balanced,
            load_balance_weight: 0.15,
            cross_review_require_different_provider: true,
            handoff_penalty: 0.35,
            ..Default::default()
        },
        providers,
        worktree: Default::default(),
    };

    let claude_err = classify_provider_output(
        Some(1),
        "You've hit your 5-hour limit · resets 6:10pm (America/Montevideo) · out of usage credits",
    );
    let claude = Arc::new(MockAdapter::new(
        "claude_pro",
        ProviderKind::ClaudeCodeCli,
        vec![Err(claude_err)],
    ));

    let agy_action = Box::new(|req: &TurnRequest| -> Result<TurnOutcome, AdapterError> {
        assert!(
            req.handoff.is_none(),
            "turn-1 zero-progress failover should send clean original prompt"
        );
        assert!(req.prompt.contains("Planificador Multi-Agente"));
        assert!(req.prompt.contains("my-backend"));
        let json_plan = r#"```json
{
  "goal": "Objetivo recuperado por agy_pro",
  "tasks": [
    {
      "id": "api-step",
      "title": "Paso API",
      "goal": "Implementar cambio backend",
      "role": "implementer",
      "agent_name": "my-backend",
      "depends_on": [],
      "owned_paths": ["backend/**"],
      "acceptance_criteria": []
    }
  ]
}
```"#;
        Ok(TurnOutcome {
            summary: "Plan recuperado tras failover".into(),
            raw_output: json_plan.into(),
            input_tokens: Some(400),
            output_tokens: Some(120),
            completed_task: true,
        })
    })
        as Box<dyn FnMut(&TurnRequest) -> Result<TurnOutcome, AdapterError> + Send>;
    let agy = Arc::new(MockAdapter::with_actions(
        "agy_pro",
        ProviderKind::AgyCli,
        vec![agy_action],
    ));

    let mut adapters: BTreeMap<String, Arc<dyn AgentAdapter>> = BTreeMap::new();
    adapters.insert("claude_pro".into(), claude);
    adapters.insert("agy_pro".into(), agy);

    let runner = TaskRunner::with_adapters(cfg, &repo, adapters).unwrap();
    let (tx, mut rx) = mpsc::channel::<AgentEvent>(64);
    let collector = tokio::spawn(async move {
        let mut saw_quota_warning = false;
        while let Some(ev) = rx.recv().await {
            if matches!(ev, AgentEvent::QuotaWarning { ref provider_id, .. } if provider_id == "claude_pro")
            {
                saw_quota_warning = true;
            }
        }
        saw_quota_warning
    });

    let (plan, _) = plan_multi_agent_dag(
        &runner,
        "Continuar desarrollo de permisos",
        "main",
        tx,
        CancellationToken::new(),
    )
    .await
    .expect("planner should automatically failover from claude_pro to agy_pro");

    let saw_quota_warning = collector.await.unwrap();
    assert!(saw_quota_warning, "expected QuotaWarning event on failover");
    assert_eq!(plan.tasks.len(), 2);
    assert_eq!(plan.tasks[0].agent_name.as_deref(), Some("my-backend"));
    assert_eq!(plan.tasks[1].id, "revision-final");

    {
        let router = runner.router().lock().unwrap();
        let claude_slot = router.slot("claude_pro").unwrap();
        assert!(matches!(claude_slot.state, ProviderState::Cooldown { .. }));
        assert_eq!(claude_slot.quota_hits, 1);
        assert_eq!(router.slot("agy_pro").unwrap().turns_completed, 1);
    }

    let _ = tokio::fs::remove_dir_all(&repo).await;
}
