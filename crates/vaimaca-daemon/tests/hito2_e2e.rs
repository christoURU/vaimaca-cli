use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};
use tokio::process::Command;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use vaimaca_adapters::{AgentAdapter, MockAdapter, TurnOutcome};
use vaimaca_daemon::{run_dag, DagRunOptions, RunOptions, SqliteStore, TaskRunner};
use vaimaca_mcp::start_mcp_http;
use vaimaca_protocol::{
    AgentEvent, AgentRole, GuardrailsConfig, ProjectConfig, ProviderConfig, ProviderKind,
    RoutingConfig, TaskSpec, TaskStatus, VaimacaConfig,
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
    tokio::fs::write(repo.join("README.md"), "# temp\n")
        .await
        .unwrap();
    for args in [vec!["add", "."], vec!["commit", "-m", "initial"]] {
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
async fn cross_review_reject_then_fix_then_approve_persisted_in_sqlite() {
    let repo = init_temp_git_repo("vaimaca-hito2-review").await;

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
            vec![AgentRole::Reviewer, AgentRole::Tester],
            9,
        ),
    );

    let cfg = VaimacaConfig {
        project: ProjectConfig {
            name: "review-demo".into(),
            base_branch: "main".into(),
            verify_commands: vec!["test -f app.rs".into()],
            require_human_merge_approval: true,
            env: Default::default(),
        },
        guardrails: GuardrailsConfig::default(),
        routing: RoutingConfig {
            cross_review_require_different_provider: true,
            handoff_penalty: 0.35,
            ..Default::default()
        },
        providers,
        worktree: Default::default(),
    };

    // Turn 1: claude writes app.rs without doc comment. Turn 2 (after rejection): adds doc comment.
    let claude = Arc::new(MockAdapter::with_actions(
        "claude_pro",
        ProviderKind::ClaudeCodeCli,
        vec![
            Box::new(|req| {
                std::fs::write(req.worktree_path.join("app.rs"), "pub fn run() {}\n").unwrap();
                Ok(TurnOutcome {
                    summary: "created app.rs".into(),
                    raw_output: "created app.rs".into(),
                    input_tokens: Some(400),
                    output_tokens: Some(120),
                    completed_task: true,
                })
            }),
            Box::new(|req| {
                assert!(req.handoff.is_some());
                std::fs::write(
                    req.worktree_path.join("app.rs"),
                    "/// Main entry\npub fn run() {}\n",
                )
                .unwrap();
                Ok(TurnOutcome {
                    summary: "added doc comment requested by reviewer".into(),
                    raw_output: "fixed".into(),
                    input_tokens: Some(300),
                    output_tokens: Some(90),
                    completed_task: true,
                })
            }),
        ],
    ));

    // Reviewer (agy_pro — distinct provider!): rejects first diff, approves second diff.
    let agy = Arc::new(MockAdapter::with_actions(
        "agy_pro",
        ProviderKind::AgyCli,
        vec![
            Box::new(|req| {
                assert!(req.prompt.contains("pub fn run()"));
                Ok(TurnOutcome {
                    summary: "changes requested".into(),
                    raw_output: r#"{"approved": false, "summary": "Falta doc comment", "issues": ["Agregar doc comment a run()"]}"#.into(),
                    input_tokens: Some(200),
                    output_tokens: Some(60),
                    completed_task: true,
                })
            }),
            Box::new(|req| {
                assert!(req.prompt.contains("/// Main entry"));
                Ok(TurnOutcome {
                    summary: "approved".into(),
                    raw_output: r#"{"approved": true, "summary": "LGTM", "issues": []}"#.into(),
                    input_tokens: Some(210),
                    output_tokens: Some(40),
                    completed_task: true,
                })
            }),
        ],
    ));

    let mut adapters: BTreeMap<String, Arc<dyn AgentAdapter>> = BTreeMap::new();
    adapters.insert("claude_pro".into(), claude);
    adapters.insert("agy_pro".into(), agy);

    let runner = TaskRunner::with_adapters(cfg.clone(), &repo, adapters).unwrap();
    let (tx, _rx) = mpsc::channel::<AgentEvent>(64);

    let spec = TaskSpec {
        id: "feat-review".into(),
        title: "Add app.rs".into(),
        goal: "Create app.rs with run()".into(),
        role: AgentRole::Implementer,
        depends_on: vec![],
        owned_paths: vec!["app.rs".into()],
        acceptance_criteria: vec!["Public functions have doc comments".into()],
        estimated_context_tokens: 10_000,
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
                cross_review: true,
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
    assert_eq!(outcome.persisted.task.turns_used, 2);
    let rev = outcome.persisted.last_review.as_ref().unwrap();
    assert!(rev.approved);
    assert_eq!(rev.reviewer_provider, "agy_pro");

    // Re-open SQLite from scratch to confirm durability across restarts.
    let reopened = SqliteStore::open(&repo).unwrap();
    let loaded = reopened.load_run("feat-review").unwrap().unwrap();
    assert_eq!(loaded.task.status, TaskStatus::AwaitingApproval);
    assert_eq!(loaded.last_review.unwrap().reviewer_provider, "agy_pro");

    let _ = runner.discard_persisted_task("feat-review").await;
    let _ = tokio::fs::remove_dir_all(&repo).await;
}

#[tokio::test]
async fn parallel_dag_respects_owned_paths_and_dependencies() {
    let repo = init_temp_git_repo("vaimaca-hito2-dag").await;

    let mut providers = BTreeMap::new();
    providers.insert(
        "p1".to_string(),
        provider_cfg(
            ProviderKind::ClaudeCodeCli,
            vec![AgentRole::Implementer],
            10,
        ),
    );
    providers.insert(
        "p2".to_string(),
        provider_cfg(ProviderKind::AgyCli, vec![AgentRole::Implementer], 9),
    );
    providers.insert(
        "p3".to_string(),
        provider_cfg(ProviderKind::OpencodeCli, vec![AgentRole::Docs], 8),
    );

    let cfg = VaimacaConfig {
        project: ProjectConfig {
            name: "dag-demo".into(),
            base_branch: "main".into(),
            verify_commands: vec![],
            require_human_merge_approval: false,
            env: Default::default(),
        },
        guardrails: GuardrailsConfig {
            max_parallel_agents: 2,
            ..Default::default()
        },
        routing: RoutingConfig::default(),
        providers,
        worktree: Default::default(),
    };

    let make_writer = |name: &str| {
        let name = name.to_string();
        let actions = (0..4)
            .map(|_| {
                Box::new(move |req: &vaimaca_adapters::TurnRequest| {
                    let fname = format!("{}.txt", req.task_id);
                    std::fs::write(
                        req.worktree_path.join(&fname),
                        format!("done {}\n", req.task_id),
                    )
                    .unwrap();
                    Ok(TurnOutcome {
                        summary: format!("created {fname}"),
                        raw_output: "ok".into(),
                        input_tokens: Some(100),
                        output_tokens: Some(50),
                        completed_task: true,
                    })
                })
                    as Box<
                        dyn FnMut(
                                &vaimaca_adapters::TurnRequest,
                            )
                                -> Result<TurnOutcome, vaimaca_protocol::AdapterError>
                            + Send,
                    >
            })
            .collect();
        Arc::new(MockAdapter::with_actions(name, ProviderKind::Mock, actions))
            as Arc<dyn AgentAdapter>
    };

    let mut adapters: BTreeMap<String, Arc<dyn AgentAdapter>> = BTreeMap::new();
    adapters.insert("p1".into(), make_writer("p1"));
    adapters.insert("p2".into(), make_writer("p2"));
    adapters.insert("p3".into(), make_writer("p3"));

    let runner = TaskRunner::with_adapters(cfg, &repo, adapters).unwrap();
    let (tx, _rx) = mpsc::channel::<AgentEvent>(128);

    let tasks = vec![
        TaskSpec {
            id: "api".into(),
            title: "Build API".into(),
            goal: "Create api".into(),
            role: AgentRole::Implementer,
            depends_on: vec![],
            owned_paths: vec!["api/**".into()],
            acceptance_criteria: vec![],
            estimated_context_tokens: 10_000,
            agent_name: None,
            agent_instructions: None,
            ..Default::default()
        },
        TaskSpec {
            id: "api-tests".into(),
            title: "API Tests".into(),
            goal: "Test api".into(),
            role: AgentRole::Implementer,
            depends_on: vec![],
            // Overlaps `api/**` -> must NOT be scheduled in the same wave as `api`!
            owned_paths: vec!["api/tests.rs".into()],
            acceptance_criteria: vec![],
            estimated_context_tokens: 10_000,
            agent_name: None,
            agent_instructions: None,
            ..Default::default()
        },
        TaskSpec {
            id: "ui".into(),
            title: "Build UI".into(),
            goal: "Create ui".into(),
            role: AgentRole::Implementer,
            depends_on: vec![],
            owned_paths: vec!["ui/**".into()],
            acceptance_criteria: vec![],
            estimated_context_tokens: 10_000,
            agent_name: None,
            agent_instructions: None,
            ..Default::default()
        },
        TaskSpec {
            id: "docs".into(),
            title: "Write Docs".into(),
            goal: "Document api and ui".into(),
            role: AgentRole::Docs,
            depends_on: vec!["api".into(), "ui".into()],
            owned_paths: vec!["docs/**".into()],
            acceptance_criteria: vec![],
            estimated_context_tokens: 8_000,
            agent_name: None,
            agent_instructions: None,
            ..Default::default()
        },
    ];

    let report = run_dag(
        runner,
        tasks,
        "Full stack feature".into(),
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

    // Wave 1 must schedule `api` and `ui` in parallel (skipping overlapping `api-tests` and blocked `docs`).
    assert_eq!(report.execution_waves[0], vec!["api", "ui"]);
    for tid in ["api", "api-tests", "ui", "docs"] {
        assert_eq!(report.outcomes.get(tid), Some(&TaskStatus::Merged));
        assert!(repo.join(format!("{tid}.txt")).exists());
    }

    let _ = tokio::fs::remove_dir_all(&repo).await;
}

#[tokio::test]
async fn live_mcp_http_server_persists_blackboard_in_sqlite() {
    let repo = unique_repo_dir("vaimaca-hito2-mcp");
    let store = Arc::new(SqliteStore::open(&repo).unwrap());
    let server = start_mcp_http(0, store.clone()).await.unwrap();

    let client = reqwest::Client::new();
    let post_resp: Value = client
        .post(&server.endpoint_url)
        .json(&json!({
            "jsonrpc": "2.0",
            "id": 10,
            "method": "tools/call",
            "params": {
                "name": "vaimaca_board_post",
                "arguments": {
                    "key": "contract:users",
                    "content": "GET /v1/users returns array of {id, role}",
                    "task_id": "api",
                    "author_provider": "claude_pro"
                }
            }
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(post_resp["result"]["isError"], false);

    let read_resp: Value = client
        .post(&server.endpoint_url)
        .json(&json!({
            "jsonrpc": "2.0",
            "id": 11,
            "method": "tools/call",
            "params": {
                "name": "vaimaca_board_read",
                "arguments": { "key": "contract:users" }
            }
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let txt = read_resp["result"]["content"][0]["text"].as_str().unwrap();
    assert!(txt.contains("GET /v1/users"));

    server.shutdown();

    // Re-open SQLite directly and verify persistence.
    let reopened = SqliteStore::open(&repo).unwrap();
    let entry = reopened.board_read_sync("contract:users").unwrap().unwrap();
    assert_eq!(entry.author_provider, "claude_pro");

    let _ = tokio::fs::remove_dir_all(&repo).await;
}

#[tokio::test]
async fn cross_review_skips_when_diff_is_empty_for_qa_tasks() {
    let repo = init_temp_git_repo("vaimaca-qa-skip-cr").await;
    let mut providers = BTreeMap::new();
    providers.insert(
        "agy_pro".to_string(),
        provider_cfg(ProviderKind::AgyCli, vec![AgentRole::Implementer], 10),
    );
    providers.insert(
        "claude_pro".to_string(),
        provider_cfg(ProviderKind::ClaudeCodeCli, vec![AgentRole::Reviewer], 10),
    );
    let cfg = VaimacaConfig {
        project: ProjectConfig {
            name: "qa-demo".into(),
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

    let agy = Arc::new(MockAdapter::new(
        "agy_pro",
        ProviderKind::AgyCli,
        vec![Ok(TurnOutcome {
            summary: "Sí, se pueden integrar".into(),
            raw_output: "Sí, se pueden integrar los 11 agentes de .claude/agents/.".into(),
            input_tokens: Some(120),
            output_tokens: Some(40),
            completed_task: true,
        })],
    ));
    let claude = Arc::new(MockAdapter::new(
        "claude_pro",
        ProviderKind::ClaudeCodeCli,
        vec![],
    ));

    let mut adapters: BTreeMap<String, Arc<dyn AgentAdapter>> = BTreeMap::new();
    adapters.insert("agy_pro".into(), agy);
    adapters.insert("claude_pro".into(), claude);

    let runner = TaskRunner::with_adapters(cfg, &repo, adapters).unwrap();
    let (tx, _rx) = mpsc::channel(32);

    let spec = TaskSpec {
        id: "qa-task".into(),
        title: "Pregunta de viabilidad".into(),
        goal: "¿Podemos integrar agentes?".into(),
        role: AgentRole::Implementer,
        depends_on: vec![],
        owned_paths: vec![],
        acceptance_criteria: vec![],
        estimated_context_tokens: 8_000,
        agent_name: None,
        agent_instructions: None,
        ..Default::default()
    };

    let out = runner
        .run_task(
            spec,
            RunOptions {
                base_branch: "main".into(),
                use_worktree: true,
                auto_merge: false,
                cross_review: true,
                verify_commands: vec![],
                preferred_provider: None,
                mcp_endpoint: None,
            },
            tx,
            CancellationToken::new(),
        )
        .await
        .unwrap();

    // Sin cambios en el worktree no hay nada que aprobar: se completa y se limpia solo.
    assert_eq!(out.persisted.task.status, TaskStatus::Merged);
    assert!(out.persisted.task.worktree_path.is_none());
    assert!(!out.worktree_path.exists());
    assert_eq!(out.persisted.task.turns_used, 1);
    assert!(out.persisted.last_review.is_none());
    assert!(out
        .persisted
        .last_response
        .as_deref()
        .unwrap()
        .contains("11 agentes"));

    let _ = runner.discard_persisted_task("qa-task").await;
    let _ = tokio::fs::remove_dir_all(&repo).await;
}

#[tokio::test]
async fn cross_review_stops_after_consecutive_paraphrased_rejections() {
    let repo = init_temp_git_repo("vaimaca-cr-cap").await;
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
        provider_cfg(ProviderKind::AgyCli, vec![AgentRole::Reviewer], 10),
    );
    let cfg = VaimacaConfig {
        project: ProjectConfig {
            name: "cap-demo".into(),
            base_branch: "main".into(),
            verify_commands: vec![],
            require_human_merge_approval: true,
            env: Default::default(),
        },
        guardrails: GuardrailsConfig {
            max_turns_per_task: 12,
            stall_repeat_limit: 2,
            max_followup_rounds: 0,
            ..Default::default()
        },
        routing: RoutingConfig::default(),
        providers,
        worktree: Default::default(),
    };

    let claude = Arc::new(MockAdapter::with_actions(
        "claude_pro",
        ProviderKind::ClaudeCodeCli,
        vec![
            Box::new(|req| {
                std::fs::write(req.worktree_path.join("x.rs"), "fn a() {}\n").unwrap();
                Ok(TurnOutcome {
                    summary: "v1".into(),
                    raw_output: "v1".into(),
                    input_tokens: Some(10),
                    output_tokens: Some(10),
                    completed_task: true,
                })
            }),
            Box::new(|req| {
                std::fs::write(req.worktree_path.join("x.rs"), "fn a() { /* v2 */ }\n").unwrap();
                Ok(TurnOutcome {
                    summary: "v2".into(),
                    raw_output: "v2".into(),
                    input_tokens: Some(10),
                    output_tokens: Some(10),
                    completed_task: true,
                })
            }),
        ],
    ));

    // Reviewer rejects twice with COMPLETELY DIFFERENT wording.
    let agy = Arc::new(MockAdapter::new(
        "agy_pro",
        ProviderKind::AgyCli,
        vec![
            Ok(TurnOutcome {
                summary: "rej 1".into(),
                raw_output: r#"{"approved": false, "summary": "Motivo uno", "issues": ["Falta algo A"]}"#.into(),
                input_tokens: Some(10),
                output_tokens: Some(10),
                completed_task: true,
            }),
            Ok(TurnOutcome {
                summary: "rej 2".into(),
                raw_output: r#"{"approved": false, "summary": "Otra redacción distinta", "issues": ["Ahora falta B"]}"#.into(),
                input_tokens: Some(10),
                output_tokens: Some(10),
                completed_task: true,
            }),
        ],
    ));

    let mut adapters: BTreeMap<String, Arc<dyn AgentAdapter>> = BTreeMap::new();
    adapters.insert("claude_pro".into(), claude);
    adapters.insert("agy_pro".into(), agy);

    let runner = TaskRunner::with_adapters(cfg, &repo, adapters).unwrap();
    let (tx, _rx) = mpsc::channel(32);

    let spec = TaskSpec {
        id: "cap-task".into(),
        title: "Test cap".into(),
        goal: "Write x.rs".into(),
        role: AgentRole::Implementer,
        depends_on: vec![],
        owned_paths: vec![],
        acceptance_criteria: vec![],
        estimated_context_tokens: 8_000,
        agent_name: None,
        agent_instructions: None,
        ..Default::default()
    };

    let out = runner
        .run_task(
            spec,
            RunOptions {
                base_branch: "main".into(),
                use_worktree: true,
                auto_merge: false,
                cross_review: true,
                verify_commands: vec![],
                preferred_provider: None,
                mcp_endpoint: None,
            },
            tx,
            CancellationToken::new(),
        )
        .await
        .unwrap();

    assert_eq!(out.persisted.task.status, TaskStatus::Blocked);
    assert_eq!(out.persisted.task.turns_used, 2);
    assert!(out
        .persisted
        .stop_reason
        .as_deref()
        .unwrap()
        .contains("2 veces consecutivas"));

    let _ = runner.discard_persisted_task("cap-task").await;
    let _ = tokio::fs::remove_dir_all(&repo).await;
}

#[tokio::test]
async fn dag_resume_skips_merged_tasks_and_reruns_failed_ones() {
    let repo = init_temp_git_repo("vaimaca-hito2-resume").await;
    let mut providers = BTreeMap::new();
    providers.insert(
        "p1".to_string(),
        provider_cfg(
            ProviderKind::ClaudeCodeCli,
            vec![AgentRole::Implementer],
            10,
        ),
    );
    let cfg = VaimacaConfig {
        project: ProjectConfig {
            name: "resume-demo".into(),
            base_branch: "main".into(),
            verify_commands: vec![],
            require_human_merge_approval: false,
            env: Default::default(),
        },
        guardrails: GuardrailsConfig::default(),
        routing: RoutingConfig::default(),
        providers,
        worktree: Default::default(),
    };
    let tasks = vec![
        TaskSpec {
            id: "a".into(),
            title: "a".into(),
            goal: "a".into(),
            owned_paths: vec!["a.txt".into()],
            ..Default::default()
        },
        TaskSpec {
            id: "b".into(),
            title: "b".into(),
            goal: "b".into(),
            depends_on: vec!["a".into()],
            owned_paths: vec!["b.txt".into()],
            ..Default::default()
        },
    ];
    type Action = Box<
        dyn FnMut(
                &vaimaca_adapters::TurnRequest,
            ) -> Result<TurnOutcome, vaimaca_protocol::AdapterError>
            + Send,
    >;
    let write = |name: &'static str| -> Action {
        Box::new(move |req| {
            std::fs::write(req.worktree_path.join(format!("{name}.txt")), "ok\n").unwrap();
            Ok(TurnOutcome {
                summary: name.into(),
                raw_output: name.into(),
                input_tokens: Some(1),
                output_tokens: Some(1),
                completed_task: true,
            })
        })
    };
    let fail: Action = Box::new(|_req| {
        Err(vaimaca_protocol::AdapterError::ExecutionFailed {
            message: "boom".into(),
        })
    });
    let opts = |resume| DagRunOptions {
        base_branch: "main".into(),
        auto_merge: true,
        cross_review: false,
        verify_commands: vec![],
        start_mcp_server: false,
        resume,
        wait_for_approvals: false,
        supervise: false,
    };

    let mut adapters: BTreeMap<String, Arc<dyn AgentAdapter>> = BTreeMap::new();
    adapters.insert(
        "p1".into(),
        Arc::new(MockAdapter::with_actions(
            "p1",
            ProviderKind::Mock,
            vec![write("a"), fail],
        )),
    );
    let runner = TaskRunner::with_adapters(cfg.clone(), &repo, adapters).unwrap();
    let (tx, _rx) = mpsc::channel::<AgentEvent>(64);
    let first = run_dag(
        runner,
        tasks.clone(),
        "g".into(),
        opts(false),
        tx,
        CancellationToken::new(),
    )
    .await
    .unwrap();
    assert_eq!(first.outcomes.get("a"), Some(&TaskStatus::Merged));
    assert_eq!(first.outcomes.get("b"), Some(&TaskStatus::Failed));

    // Segunda corrida: el adaptador solo tiene una acción (escribir b). Si `a` se relanzara,
    // la consumiría y `b` fallaría.
    let mut adapters: BTreeMap<String, Arc<dyn AgentAdapter>> = BTreeMap::new();
    adapters.insert(
        "p1".into(),
        Arc::new(MockAdapter::with_actions(
            "p1",
            ProviderKind::Mock,
            vec![write("b")],
        )),
    );
    let runner = TaskRunner::with_adapters(cfg, &repo, adapters).unwrap();
    let (tx, _rx) = mpsc::channel::<AgentEvent>(64);
    let second = run_dag(
        runner,
        tasks,
        "g".into(),
        opts(true),
        tx,
        CancellationToken::new(),
    )
    .await
    .unwrap();
    assert_eq!(second.outcomes.get("a"), Some(&TaskStatus::Merged));
    assert_eq!(second.outcomes.get("b"), Some(&TaskStatus::Merged));
    assert!(repo.join("b.txt").exists());
    let _ = tokio::fs::remove_dir_all(&repo).await;
}

#[tokio::test]
async fn claims_prevent_two_executions_of_the_same_task_or_overlapping_paths() {
    let repo = init_temp_git_repo("vaimaca-claims").await;
    let store = SqliteStore::open(&repo).unwrap();
    let ttl = chrono::Duration::seconds(60);
    // Otra ejecución viva (mismo pid, otra instancia) toma `backend` con sus rutas.
    let other = format!("{}-otra:0", vaimaca_daemon::claim_holder_id());
    let me = format!("{}-yo:0", vaimaca_daemon::claim_holder_id());
    let paths = |p: &[&str]| p.iter().map(|s| s.to_string()).collect::<Vec<_>>();
    assert!(store
        .try_claim("backend", &paths(&["api/**"]), &other, ttl)
        .unwrap()
        .is_ok());

    let same = store
        .try_claim("backend", &paths(&[]), &me, ttl)
        .unwrap()
        .unwrap_err();
    assert!(same.reason.contains("ya está en ejecución"));
    let overlap = store
        .try_claim("tests-api", &paths(&["api/tests.rs"]), &me, ttl)
        .unwrap()
        .unwrap_err();
    assert!(overlap.reason.contains("se pisan"), "{overlap}");
    assert!(store
        .try_claim("ui", &paths(&["ui/**"]), &me, ttl)
        .unwrap()
        .is_ok());
    assert!(store.claim_holder("backend").unwrap().is_some());

    // El runner no ejecuta, ni mergea, ni descarta una tarea tomada por otra ejecución.
    let mut providers = BTreeMap::new();
    providers.insert(
        "p1".to_string(),
        provider_cfg(
            ProviderKind::ClaudeCodeCli,
            vec![AgentRole::Implementer],
            10,
        ),
    );
    let cfg = VaimacaConfig {
        project: ProjectConfig {
            name: "claims".into(),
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
    let mut adapters: BTreeMap<String, Arc<dyn AgentAdapter>> = BTreeMap::new();
    adapters.insert(
        "p1".into(),
        Arc::new(MockAdapter::with_actions("p1", ProviderKind::Mock, vec![])),
    );
    let runner = TaskRunner::with_adapters(cfg, &repo, adapters).unwrap();
    let (tx, _rx) = mpsc::channel::<AgentEvent>(16);
    let err = runner
        .run_task(
            TaskSpec {
                id: "backend".into(),
                title: "backend".into(),
                goal: "x".into(),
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
        .unwrap_err();
    assert!(
        err.downcast_ref::<vaimaca_daemon::ClaimConflict>()
            .is_some(),
        "{err}"
    );
    assert!(runner.discard_persisted_task("backend").await.is_err());

    store.release_claim("backend", &other).unwrap();
    assert!(store.claim_holder("backend").unwrap().is_none());
    assert!(store
        .try_claim("backend", &paths(&["api/**"]), &me, ttl)
        .unwrap()
        .is_ok());
    let _ = tokio::fs::remove_dir_all(&repo).await;
}

#[tokio::test]
async fn manual_merge_unblocks_dependents_when_waiting_for_approvals() {
    let repo = init_temp_git_repo("vaimaca-wait-approvals").await;
    let mut providers = BTreeMap::new();
    providers.insert(
        "p1".to_string(),
        provider_cfg(
            ProviderKind::ClaudeCodeCli,
            vec![AgentRole::Implementer],
            10,
        ),
    );
    let cfg = VaimacaConfig {
        project: ProjectConfig {
            name: "wait".into(),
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
    type Action = Box<
        dyn FnMut(
                &vaimaca_adapters::TurnRequest,
            ) -> Result<TurnOutcome, vaimaca_protocol::AdapterError>
            + Send,
    >;
    let write = |name: &'static str| -> Action {
        Box::new(move |req| {
            std::fs::write(req.worktree_path.join(format!("{name}.txt")), "ok\n").unwrap();
            Ok(TurnOutcome {
                summary: name.into(),
                raw_output: name.into(),
                input_tokens: Some(1),
                output_tokens: Some(1),
                completed_task: true,
            })
        })
    };
    let mut adapters: BTreeMap<String, Arc<dyn AgentAdapter>> = BTreeMap::new();
    adapters.insert(
        "p1".into(),
        Arc::new(MockAdapter::with_actions(
            "p1",
            ProviderKind::Mock,
            vec![write("a"), write("b")],
        )),
    );
    let runner = TaskRunner::with_adapters(cfg, &repo, adapters).unwrap();
    let tasks = vec![
        TaskSpec {
            id: "a".into(),
            title: "a".into(),
            goal: "a".into(),
            owned_paths: vec!["a.txt".into()],
            ..Default::default()
        },
        TaskSpec {
            id: "b".into(),
            title: "b".into(),
            goal: "b".into(),
            depends_on: vec!["a".into()],
            owned_paths: vec!["b.txt".into()],
            ..Default::default()
        },
    ];
    let (tx, _rx) = mpsc::channel::<AgentEvent>(64);
    let dag = tokio::spawn(run_dag(
        runner.clone(),
        tasks,
        "g".into(),
        DagRunOptions {
            base_branch: "main".into(),
            auto_merge: false,
            cross_review: false,
            verify_commands: vec![],
            start_mcp_server: false,
            resume: false,
            wait_for_approvals: true,
            supervise: false,
        },
        tx,
        CancellationToken::new(),
    ));

    // Esperar a que `a` quede esperando aprobación; el plan no debe terminar.
    let mut ready = false;
    for _ in 0..100 {
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        if let Ok(Some(r)) = runner.store().load_run("a").await {
            if r.task.status == TaskStatus::AwaitingApproval {
                ready = true;
                break;
            }
        }
    }
    assert!(ready, "`a` nunca llegó a AwaitingApproval");
    assert!(
        !dag.is_finished(),
        "el plan no debe terminar mientras `b` espera a `a`"
    );

    // El usuario aprueba `a` (como con [m] en la TUI) y `b` arranca sola.
    runner.merge_persisted_task("a").await.unwrap();
    let report = tokio::time::timeout(std::time::Duration::from_secs(30), dag)
        .await
        .expect("el plan debió terminar tras el merge")
        .unwrap()
        .unwrap();
    assert_eq!(report.outcomes.get("a"), Some(&TaskStatus::Merged));
    assert_eq!(
        report.outcomes.get("b"),
        Some(&TaskStatus::AwaitingApproval)
    );
    let _ = tokio::fs::remove_dir_all(&repo).await;
}

#[tokio::test]
async fn followup_round_returns_pending_items_to_the_agent_but_not_human_ones() {
    let repo = init_temp_git_repo("vaimaca-followup").await;
    let mut providers = BTreeMap::new();
    providers.insert(
        "claude_pro".to_string(),
        provider_cfg(
            ProviderKind::ClaudeCodeCli,
            vec![AgentRole::Implementer],
            10,
        ),
    );
    let cfg = VaimacaConfig {
        project: ProjectConfig {
            name: "followup".into(),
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

    let outcome = |text: &str| TurnOutcome {
        summary: "turno".into(),
        raw_output: text.into(),
        input_tokens: None,
        output_tokens: None,
        completed_task: true,
    };
    let first = outcome(
        "### Resultados\n- endpoint creado\n\n### Pendientes\n- correr los tests del backend\n\n\
         ### Requiere tu OK\n- push a `release`\n\n### Próximos pasos\n- Ninguno\n",
    );
    let second = outcome(
        "### Resultados\n- tests en verde\n\n### Pendientes\n- Ninguno\n\n\
         ### Requiere tu OK\n- push a `release`\n\n### Próximos pasos\n- mergear\n",
    );
    let claude = Arc::new(MockAdapter::with_actions(
        "claude_pro",
        ProviderKind::ClaudeCodeCli,
        vec![
            Box::new(move |req| {
                assert!(req.prompt.contains("Requiere tu OK"), "pide el cierre");
                let sub = req
                    .prompt
                    .find("## Subagentes")
                    .expect("guía de subagentes");
                assert!(req.prompt.contains("`Agent` (máximo 3 a la vez)"));
                assert!(sub < req.prompt.find("## Cierre obligatorio").unwrap());
                std::fs::write(req.worktree_path.join("api.rs"), "fn api() {}\n").unwrap();
                Ok(first.clone())
            }),
            Box::new(move |req| {
                assert!(req.prompt.contains("- correr los tests del backend"));
                assert!(!req.prompt.contains("push a `release`"));
                assert_eq!(req.handoff.as_ref().unwrap().phase, "followup");
                Ok(second.clone())
            }),
        ],
    ));
    let mut adapters: BTreeMap<String, Arc<dyn AgentAdapter>> = BTreeMap::new();
    adapters.insert("claude_pro".into(), claude);
    let runner = TaskRunner::with_adapters(cfg, &repo, adapters).unwrap();
    let (tx, _rx) = mpsc::channel(32);

    let out = runner
        .run_task(
            TaskSpec {
                id: "api".into(),
                title: "Endpoint".into(),
                goal: "Crear el endpoint".into(),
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
    assert_eq!(
        out.persisted.task.turns_used, 2,
        "una sola ronda de seguimiento"
    );
    assert!(out
        .persisted
        .last_response
        .as_deref()
        .unwrap()
        .contains("tests en verde"));

    let _ = runner.discard_persisted_task("api").await;
    let _ = tokio::fs::remove_dir_all(&repo).await;
}

#[tokio::test]
async fn approved_actions_run_with_full_permissions() {
    let repo = init_temp_git_repo("vaimaca-approved").await;
    let mut providers = BTreeMap::new();
    providers.insert(
        "claude_pro".to_string(),
        provider_cfg(
            ProviderKind::ClaudeCodeCli,
            vec![AgentRole::Implementer],
            10,
        ),
    );
    let cfg = VaimacaConfig {
        project: ProjectConfig {
            name: "approved".into(),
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
            assert_eq!(
                req.permission,
                Some(vaimaca_protocol::PermissionProfile::Full)
            );
            Ok(TurnOutcome {
                summary: "hecho".into(),
                raw_output: "### Resultados\n- push hecho\n".into(),
                input_tokens: None,
                output_tokens: None,
                completed_task: true,
            })
        })],
    ));
    let mut adapters: BTreeMap<String, Arc<dyn AgentAdapter>> = BTreeMap::new();
    adapters.insert("claude_pro".into(), claude);
    let runner = TaskRunner::with_adapters(cfg, &repo, adapters).unwrap();
    let (tx, _rx) = mpsc::channel(32);
    let out = runner
        .run_task(
            TaskSpec {
                id: "api-ok".into(),
                title: "OK de api".into(),
                goal: "push".into(),
                approved_actions: vec!["push a `release`".into()],
                approved_from: Some("api".into()),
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
    assert_eq!(out.persisted.task.turns_used, 1);
    let _ = runner.discard_persisted_task("api-ok").await;
    let _ = tokio::fs::remove_dir_all(&repo).await;
}

#[tokio::test]
async fn startup_offers_unfinished_plans_and_tasks_without_duplicating() {
    use vaimaca_daemon::{find_pending_work, PendingKind};
    let repo = init_temp_git_repo("vaimaca-pending").await;
    let mut providers = BTreeMap::new();
    providers.insert(
        "claude_pro".to_string(),
        provider_cfg(
            ProviderKind::ClaudeCodeCli,
            vec![AgentRole::Implementer],
            10,
        ),
    );
    let cfg = VaimacaConfig {
        project: ProjectConfig {
            name: "pending".into(),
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
    let runner = TaskRunner::with_adapters(cfg, &repo, BTreeMap::new()).unwrap();
    let save = |id: &str, status: TaskStatus, days_ago: i64| {
        let mut task = vaimaca_protocol::TaskRecord::new(TaskSpec {
            id: id.into(),
            title: format!("Tarea {id}"),
            goal: id.into(),
            ..Default::default()
        });
        task.status = status;
        vaimaca_daemon::PersistedRun {
            task,
            base_branch: "main".into(),
            use_worktree: true,
            last_summary: None,
            last_response: None,
            last_verification: None,
            last_review: None,
            handoff_count: 0,
            stop_reason: None,
            updated_at: chrono::Utc::now() - chrono::Duration::days(days_ago),
        }
    };
    for r in [
        save("a", TaskStatus::Merged, 0),
        save("b", TaskStatus::Running, 0),
        save("c", TaskStatus::Pending, 0),
        save("viejo-1", TaskStatus::Failed, 30),
        save("suelta", TaskStatus::Verifying, 0),
        save("en-otra", TaskStatus::Running, 0),
        save("espera", TaskStatus::AwaitingApproval, 0),
        save("hecha", TaskStatus::Merged, 0),
    ] {
        runner.store().save_run(&r).await.unwrap();
    }
    let plans = repo.join(".vaimaca/plans");
    std::fs::create_dir_all(&plans).unwrap();
    let plan = |goal: &str, ids: &[&str]| {
        let mut s = format!("goal = \"{goal}\"\n");
        for id in ids {
            s.push_str(&format!(
                "\n[[tasks]]\nid = \"{id}\"\ntitle = \"{id}\"\ngoal = \"{id}\"\nrole = \"implementer\"\n"
            ));
        }
        s
    };
    std::fs::write(plans.join("plan-viejo.toml"), plan("Viejo", &["viejo-1"])).unwrap();
    std::fs::write(
        plans.join("plan-nuevo.toml"),
        plan("Permisos", &["a", "b", "c", "d"]),
    )
    .unwrap();
    std::fs::write(plans.join("plan-sin-ejecutar.toml"), plan("Nunca", &["x"])).unwrap();
    // Otra ventana de Vaimaca viva tiene reservada `en-otra`.
    runner
        .store()
        .sqlite()
        .try_claim(
            "en-otra",
            &[],
            "otro-proceso:1",
            chrono::Duration::seconds(90),
        )
        .unwrap()
        .unwrap();

    let work = find_pending_work(&runner).await;
    let labels: Vec<&str> = work.items.iter().map(|i| i.label.as_str()).collect();
    assert_eq!(work.items.len(), 3, "{labels:?}");
    let nuevo = work
        .items
        .iter()
        .find(|i| i.label.contains("«Permisos»"))
        .unwrap();
    assert!(nuevo.label.contains("1 interrumpida") && nuevo.label.contains("2 sin arrancar"));
    assert!(nuevo.label.contains("1/4 mergeadas"));
    assert!(nuevo.suggested);
    let viejo = work
        .items
        .iter()
        .find(|i| i.label.contains("«Viejo»"))
        .unwrap();
    assert!(!viejo.suggested, "lo de hace 30 días viene desmarcado");
    let suelta = work
        .items
        .iter()
        .find(|i| i.label.contains("`suelta`"))
        .unwrap();
    assert!(matches!(&suelta.kind, PendingKind::Task(r) if r.task.spec.id == "suelta"));
    assert!(!labels.iter().any(|l| l.contains("Nunca")));
    assert_eq!(work.running_elsewhere, vec!["en-otra"]);
    assert_eq!(work.awaiting_merge, vec!["espera"]);

    // VM-033: sin swarm vivo en este repo, los planes con trabajo quedan "parados" y se
    // sugiere el comando exacto para reanudarlos.
    let stalled = vaimaca_daemon::stalled_plans(runner.store(), &repo).await;
    let goals: Vec<&str> = stalled.iter().map(|(_, p)| p.goal.as_str()).collect();
    assert!(
        goals.contains(&"Permisos") && !goals.contains(&"Nunca"),
        "{goals:?}"
    );
    let (path, plan) = stalled.iter().find(|(_, p)| p.goal == "Permisos").unwrap();
    assert_eq!(
        vaimaca_daemon::resume_command(path, plan),
        format!("vaimaca swarm --resume {} --auto-merge", path.display())
    );

    let _ = tokio::fs::remove_dir_all(&repo).await;
}

/// Incidente 2026-11-24: un swarm de la TUI encontró `verificar-t5` tomada por un
/// `vaimaca retry` de otra terminal y, al liberarse, la iba a correr de nuevo desde cero.
/// Ahora adopta el resultado que dejó la otra ejecución.
#[tokio::test]
async fn swarm_adopts_result_of_task_finished_by_another_execution() {
    let repo = init_temp_git_repo("vaimaca-adopt-other").await;
    let mut providers = BTreeMap::new();
    providers.insert(
        "p1".to_string(),
        provider_cfg(
            ProviderKind::ClaudeCodeCli,
            vec![AgentRole::Implementer],
            10,
        ),
    );
    let cfg = VaimacaConfig {
        project: ProjectConfig {
            name: "adopt".into(),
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
    // Si el swarm la corriera de nuevo, el mock fallaría (no tiene acciones).
    let mut adapters: BTreeMap<String, Arc<dyn AgentAdapter>> = BTreeMap::new();
    adapters.insert(
        "p1".into(),
        Arc::new(MockAdapter::with_actions("p1", ProviderKind::Mock, vec![])),
    );
    let runner = TaskRunner::with_adapters(cfg, &repo, adapters).unwrap();
    let store = runner.store().sqlite().clone();
    let other = "otra-terminal:1";
    store
        .try_claim("verificar", &[], other, chrono::Duration::seconds(120))
        .unwrap()
        .unwrap();

    let spec = TaskSpec {
        id: "verificar".into(),
        title: "verificar".into(),
        goal: "verificar".into(),
        ..Default::default()
    };
    let (tx, _rx) = mpsc::channel::<AgentEvent>(64);
    let dag = tokio::spawn(run_dag(
        runner.clone(),
        vec![spec.clone()],
        "adoptar".into(),
        DagRunOptions {
            base_branch: "main".into(),
            auto_merge: false,
            cross_review: false,
            verify_commands: vec![],
            start_mcp_server: false,
            resume: false,
            wait_for_approvals: false,
            supervise: false,
        },
        tx,
        CancellationToken::new(),
    ));

    // La otra ejecución termina: deja la tarea esperando aprobación y suelta la reserva.
    tokio::time::sleep(std::time::Duration::from_millis(800)).await;
    let mut task = vaimaca_protocol::TaskRecord::new(spec);
    task.status = TaskStatus::AwaitingApproval;
    runner
        .store()
        .save_run(&vaimaca_daemon::PersistedRun {
            task,
            base_branch: "main".into(),
            use_worktree: true,
            last_summary: Some("hecha en otra terminal".into()),
            last_response: None,
            last_verification: None,
            last_review: None,
            handoff_count: 0,
            stop_reason: None,
            updated_at: chrono::Utc::now(),
        })
        .await
        .unwrap();
    store.release_claim("verificar", other).unwrap();

    let report = tokio::time::timeout(std::time::Duration::from_secs(30), dag)
        .await
        .expect("el swarm no terminó")
        .unwrap()
        .unwrap();
    assert_eq!(
        report.outcomes.get("verificar"),
        Some(&TaskStatus::AwaitingApproval)
    );
    let run = runner.store().load_run("verificar").await.unwrap().unwrap();
    assert_eq!(run.last_summary.as_deref(), Some("hecha en otra terminal"));
    let _ = tokio::fs::remove_dir_all(&repo).await;
}

#[tokio::test]
async fn supervised_swarm_alerts_on_a_stopped_task_and_relaunches_it_on_request() {
    // Sin notificaciones de escritorio durante los tests.
    std::env::remove_var("DISPLAY");
    std::env::remove_var("WAYLAND_DISPLAY");
    let repo = init_temp_git_repo("vaimaca-overseer").await;
    // Registro global de swarms aislado del real.
    std::env::set_var("VAIMACA_STATE_DIR", repo.join(".state"));
    let mut providers = BTreeMap::new();
    providers.insert(
        "p1".to_string(),
        provider_cfg(
            ProviderKind::ClaudeCodeCli,
            vec![AgentRole::Implementer],
            10,
        ),
    );
    let cfg = VaimacaConfig {
        project: ProjectConfig {
            name: "overseer".into(),
            base_branch: "main".into(),
            verify_commands: vec![],
            require_human_merge_approval: false,
            env: Default::default(),
        },
        guardrails: GuardrailsConfig::default(),
        routing: RoutingConfig::default(),
        providers,
        worktree: Default::default(),
    };
    type Action = Box<
        dyn FnMut(
                &vaimaca_adapters::TurnRequest,
            ) -> Result<TurnOutcome, vaimaca_protocol::AdapterError>
            + Send,
    >;
    let fail: Action = Box::new(|_req| {
        Err(vaimaca_protocol::AdapterError::ExecutionFailed {
            message: "boom".into(),
        })
    });
    let write: Action = Box::new(|req| {
        std::fs::write(req.worktree_path.join("a.txt"), "ok\n").unwrap();
        Ok(TurnOutcome {
            summary: "a".into(),
            raw_output: "a".into(),
            input_tokens: Some(1),
            output_tokens: Some(1),
            completed_task: true,
        })
    });
    let mut adapters: BTreeMap<String, Arc<dyn AgentAdapter>> = BTreeMap::new();
    adapters.insert(
        "p1".into(),
        Arc::new(MockAdapter::with_actions(
            "p1",
            ProviderKind::Mock,
            vec![fail, write],
        )),
    );
    let runner = TaskRunner::with_adapters(cfg, &repo, adapters).unwrap();
    let tasks = vec![TaskSpec {
        id: "a".into(),
        title: "a".into(),
        goal: "a".into(),
        owned_paths: vec!["a.txt".into()],
        ..Default::default()
    }];
    let (tx, mut rx) = mpsc::channel::<AgentEvent>(256);
    let dag = tokio::spawn(run_dag(
        runner.clone(),
        tasks,
        "g".into(),
        DagRunOptions {
            base_branch: "main".into(),
            auto_merge: true,
            cross_review: false,
            verify_commands: vec![],
            start_mcp_server: false,
            resume: false,
            wait_for_approvals: false,
            supervise: true,
        },
        tx,
        CancellationToken::new(),
    ));

    // El orquestador avisa que `a` se detuvo y cómo relanzarla, y el swarm no termina.
    let alert = tokio::time::timeout(std::time::Duration::from_secs(30), async {
        while let Some(ev) = rx.recv().await {
            if let AgentEvent::OrchestratorNotice { message, .. } = ev {
                if message.starts_with(vaimaca_daemon::overseer::OVERSEER_PREFIX) {
                    return message;
                }
            }
        }
        String::new()
    })
    .await
    .expect("el orquestador no avisó");
    assert!(
        alert.contains("`a` se detuvo") && alert.contains("vaimaca relanzar a"),
        "{alert}"
    );
    assert!(!dag.is_finished(), "el swarm debe esperar la decisión");

    // Se ve desde otros procesos: anotado en el registro global y con sus avisos en disco.
    let reg = vaimaca_daemon::SwarmRegistry::open_global().unwrap();
    let entries = reg.list().unwrap();
    assert!(
        entries
            .iter()
            .any(|e| e.title == "g" && !e.lost && e.base_branch == "main"),
        "{entries:?}"
    );
    let notices = std::fs::read_to_string(
        repo.join(".vaimaca/runs/_orquestador")
            .join(vaimaca_daemon::EVENT_LOG_FILE),
    )
    .unwrap();
    assert!(notices.contains("vaimaca relanzar a"), "{notices}");

    // El usuario pide relanzar (como `vaimaca relanzar a`): corre de nuevo y se mergea.
    runner
        .store()
        .sqlite()
        .request_task_action("a", vaimaca_daemon::TaskRequestKind::Relaunch)
        .unwrap();
    let drain = tokio::spawn(async move { while rx.recv().await.is_some() {} });
    let report = tokio::time::timeout(std::time::Duration::from_secs(60), dag)
        .await
        .expect("el swarm debió terminar tras relanzar")
        .unwrap()
        .unwrap();
    drain.abort();
    assert_eq!(report.outcomes.get("a"), Some(&TaskStatus::Merged));
    assert!(
        reg.list().unwrap().iter().all(|e| e.title != "g"),
        "al terminar sale del registro"
    );
    let _ = tokio::fs::remove_dir_all(&repo).await;
}
