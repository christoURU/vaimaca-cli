//! Monitor de agentes atascados (watchdog) de punta a punta con adaptadores de prueba.
use async_trait::async_trait;
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};
use tokio::process::Command;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use vaimaca_adapters::{AgentAdapter, MockAdapter, TurnOutcome, TurnRequest};
use vaimaca_daemon::{RunOptions, TaskRunner};
use vaimaca_protocol::{
    AdapterCapabilities, AdapterError, AdapterHealth, AgentEvent, AgentRole, GuardrailsConfig,
    ProjectConfig, ProviderConfig, ProviderKind, RoutingConfig, TaskSpec, TaskStatus,
    VaimacaConfig, WatchdogConfig,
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

/// Agente que se cuelga: arranca el turno y no emite nada más hasta que lo cancelan.
/// Con `loop_tool`, en cambio, repite la misma llamada a herramienta sin parar.
struct StuckAdapter {
    id: String,
    loop_tool: bool,
}

#[async_trait]
impl AgentAdapter for StuckAdapter {
    fn id(&self) -> &str {
        &self.id
    }
    fn kind(&self) -> ProviderKind {
        ProviderKind::ClaudeCodeCli
    }
    fn capabilities(&self) -> AdapterCapabilities {
        AdapterCapabilities::default()
    }
    async fn health_check(&self) -> AdapterHealth {
        AdapterHealth {
            provider_id: self.id.clone(),
            kind: ProviderKind::ClaudeCodeCli,
            available: true,
            binary_path: None,
            version: None,
            auth_hint: "test".into(),
            notes: vec![],
        }
    }
    async fn execute_turn(
        &self,
        req: TurnRequest,
        events: mpsc::Sender<AgentEvent>,
        cancel: CancellationToken,
    ) -> Result<TurnOutcome, AdapterError> {
        loop {
            if self.loop_tool {
                let _ = events
                    .send(AgentEvent::ToolCall {
                        task_id: req.task_id.clone(),
                        provider_id: self.id.clone(),
                        tool_name: "Bash".into(),
                        summary: "cat archivo-que-no-existe".into(),
                        input_hash: None,
                    })
                    .await;
            }
            tokio::select! {
                _ = cancel.cancelled() => return Err(AdapterError::Cancelled),
                _ = tokio::time::sleep(std::time::Duration::from_millis(20)) => {}
            }
        }
    }
}

fn config(providers: BTreeMap<String, ProviderConfig>, max_recoveries: u32) -> VaimacaConfig {
    VaimacaConfig {
        project: ProjectConfig {
            name: "watchdog-demo".into(),
            base_branch: "main".into(),
            verify_commands: vec![],
            require_human_merge_approval: true,
            env: Default::default(),
        },
        guardrails: GuardrailsConfig {
            max_followup_rounds: 0,
            watchdog: WatchdogConfig {
                enabled: true,
                idle_seconds: 1,
                max_turn_seconds: 30,
                startup_seconds: 0,
                max_repeated_tool_calls: 5,
                max_recoveries,
            },
            ..Default::default()
        },
        routing: RoutingConfig::default(),
        providers,
        worktree: Default::default(),
    }
}

fn spec(id: &str) -> TaskSpec {
    TaskSpec {
        id: id.into(),
        title: "Watchdog".into(),
        goal: "Hacer algo".into(),
        role: AgentRole::Implementer,
        ..Default::default()
    }
}

fn opts(preferred: &str) -> RunOptions {
    RunOptions {
        base_branch: "main".into(),
        use_worktree: true,
        auto_merge: false,
        cross_review: false,
        verify_commands: vec![],
        preferred_provider: Some(preferred.into()),
        mcp_endpoint: None,
    }
}

#[tokio::test]
async fn watchdog_relieves_hung_agent_with_another_provider() {
    let repo = init_temp_git_repo("vaimaca-e2e-watchdog-relay").await;
    let mut providers = BTreeMap::new();
    providers.insert(
        "colgado".to_string(),
        provider_cfg(
            ProviderKind::ClaudeCodeCli,
            vec![AgentRole::Implementer],
            10,
        ),
    );
    providers.insert(
        "sano".to_string(),
        provider_cfg(ProviderKind::AgyCli, vec![AgentRole::Implementer], 5),
    );
    let mut adapters: BTreeMap<String, Arc<dyn AgentAdapter>> = BTreeMap::new();
    adapters.insert(
        "colgado".into(),
        Arc::new(StuckAdapter {
            id: "colgado".into(),
            loop_tool: false,
        }),
    );
    adapters.insert(
        "sano".into(),
        Arc::new(MockAdapter::new("sano", ProviderKind::AgyCli, vec![])),
    );
    let runner = TaskRunner::with_adapters(config(providers, 1), &repo, adapters).unwrap();
    let (tx, mut rx) = mpsc::channel::<AgentEvent>(256);

    let outcome = tokio::time::timeout(
        std::time::Duration::from_secs(20),
        runner.run_task(spec("relay"), opts("colgado"), tx, CancellationToken::new()),
    )
    .await
    .expect("el watchdog debe cortar el turno colgado")
    .unwrap();

    assert_eq!(outcome.providers_used, vec!["colgado", "sano"]);
    assert!(!matches!(
        outcome.persisted.task.status,
        TaskStatus::Blocked | TaskStatus::Failed
    ));
    let mut notices = Vec::new();
    while let Ok(ev) = rx.try_recv() {
        if let AgentEvent::OrchestratorNotice { message, .. } = ev {
            notices.push(message);
        }
    }
    assert!(
        notices.iter().any(|m| m.contains("sin actividad hace")),
        "aviso preventivo: {notices:?}"
    );
    assert!(
        notices.iter().any(|m| m.contains("colgado quedó atascado")),
        "{notices:?}"
    );
    let _ = runner.discard_persisted_task("relay").await;
    let _ = tokio::fs::remove_dir_all(&repo).await;
}

#[tokio::test]
async fn watchdog_blocks_task_after_tool_loop_with_no_one_to_relieve() {
    let repo = init_temp_git_repo("vaimaca-e2e-watchdog-loop").await;
    let mut providers = BTreeMap::new();
    providers.insert(
        "bucle".to_string(),
        provider_cfg(
            ProviderKind::ClaudeCodeCli,
            vec![AgentRole::Implementer],
            10,
        ),
    );
    let mut adapters: BTreeMap<String, Arc<dyn AgentAdapter>> = BTreeMap::new();
    adapters.insert(
        "bucle".into(),
        Arc::new(StuckAdapter {
            id: "bucle".into(),
            loop_tool: true,
        }),
    );
    let runner = TaskRunner::with_adapters(config(providers, 1), &repo, adapters).unwrap();
    let (tx, _rx) = mpsc::channel::<AgentEvent>(1024);

    let outcome = tokio::time::timeout(
        std::time::Duration::from_secs(20),
        runner.run_task(spec("loop"), opts("bucle"), tx, CancellationToken::new()),
    )
    .await
    .expect("el watchdog debe cortar el bucle")
    .unwrap();

    assert_eq!(outcome.persisted.task.status, TaskStatus::Blocked);
    let reason = outcome.persisted.stop_reason.unwrap_or_default();
    assert!(reason.starts_with("Monitor:"), "{reason}");
    assert!(reason.contains("bucle de herramienta"), "{reason}");
    let _ = runner.discard_persisted_task("loop").await;
    let _ = tokio::fs::remove_dir_all(&repo).await;
}

#[tokio::test]
async fn user_cancel_is_not_reported_as_stall() {
    let repo = init_temp_git_repo("vaimaca-e2e-watchdog-cancel").await;
    let mut providers = BTreeMap::new();
    providers.insert(
        "colgado".to_string(),
        provider_cfg(
            ProviderKind::ClaudeCodeCli,
            vec![AgentRole::Implementer],
            10,
        ),
    );
    let mut adapters: BTreeMap<String, Arc<dyn AgentAdapter>> = BTreeMap::new();
    adapters.insert(
        "colgado".into(),
        Arc::new(StuckAdapter {
            id: "colgado".into(),
            loop_tool: false,
        }),
    );
    let mut cfg = config(providers, 1);
    cfg.guardrails.watchdog.idle_seconds = 60;
    let runner = TaskRunner::with_adapters(cfg, &repo, adapters).unwrap();
    let (tx, _rx) = mpsc::channel::<AgentEvent>(256);
    let cancel = CancellationToken::new();
    let c2 = cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        c2.cancel();
    });
    let outcome = runner
        .run_task(spec("cancel"), opts("colgado"), tx, cancel)
        .await
        .unwrap();
    assert_ne!(outcome.persisted.task.status, TaskStatus::Blocked);
    let reason = outcome.persisted.stop_reason.unwrap_or_default();
    assert!(reason.to_lowercase().contains("cancel"), "{reason}");
    assert!(!reason.contains("Monitor"), "{reason}");
    let _ = runner.discard_persisted_task("cancel").await;
    let _ = tokio::fs::remove_dir_all(&repo).await;
}

/// Config sin watchdog efectivo (umbrales largos): lo que corta el turno es el pedido humano.
fn config_no_watchdog(providers: BTreeMap<String, ProviderConfig>) -> VaimacaConfig {
    let mut cfg = config(providers, 1);
    cfg.guardrails.watchdog.idle_seconds = 600;
    cfg.guardrails.watchdog.max_turn_seconds = 600;
    cfg
}

fn two_providers() -> (
    BTreeMap<String, ProviderConfig>,
    BTreeMap<String, Arc<dyn AgentAdapter>>,
) {
    let mut providers = BTreeMap::new();
    providers.insert(
        "colgado".to_string(),
        provider_cfg(
            ProviderKind::ClaudeCodeCli,
            vec![AgentRole::Implementer],
            10,
        ),
    );
    providers.insert(
        "sano".to_string(),
        provider_cfg(ProviderKind::AgyCli, vec![AgentRole::Implementer], 5),
    );
    let mut adapters: BTreeMap<String, Arc<dyn AgentAdapter>> = BTreeMap::new();
    adapters.insert(
        "colgado".into(),
        Arc::new(StuckAdapter {
            id: "colgado".into(),
            loop_tool: false,
        }),
    );
    adapters.insert(
        "sano".into(),
        Arc::new(MockAdapter::new("sano", ProviderKind::AgyCli, vec![])),
    );
    (providers, adapters)
}

/// `vaimaca relevar <id>` (o [l] en la TUI) desde otro proceso: el turno colgado se corta y
/// sigue otro proveedor, sin contarlo como atasco ni bloquear la tarea.
#[tokio::test]
async fn human_relay_request_hands_task_to_another_provider() {
    let repo = init_temp_git_repo("vaimaca-e2e-human-relay").await;
    let (providers, adapters) = two_providers();
    let runner = TaskRunner::with_adapters(config_no_watchdog(providers), &repo, adapters).unwrap();
    let (tx, _rx) = mpsc::channel::<AgentEvent>(1024);

    let sqlite = vaimaca_daemon::SqliteStore::open(&repo).unwrap();
    let requester = tokio::spawn(async move {
        // Esperar a que la tarea esté tomada y pedir el relevo, como haría otra ventana.
        for _ in 0..100 {
            if sqlite.claim_holder("hrelay").unwrap().is_some() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        sqlite
            .request_task_action("hrelay", vaimaca_daemon::TaskRequestKind::Relay)
            .unwrap();
    });

    let outcome = tokio::time::timeout(
        std::time::Duration::from_secs(20),
        runner.run_task(
            spec("hrelay"),
            opts("colgado"),
            tx,
            CancellationToken::new(),
        ),
    )
    .await
    .expect("el relevo debe cortar el turno colgado")
    .unwrap();
    requester.await.unwrap();

    assert_eq!(outcome.providers_used, vec!["colgado", "sano"]);
    assert!(!matches!(
        outcome.persisted.task.status,
        TaskStatus::Blocked | TaskStatus::Failed | TaskStatus::Cancelled
    ));
    let _ = runner.discard_persisted_task("hrelay").await;
    let _ = tokio::fs::remove_dir_all(&repo).await;
}

/// `vaimaca cancelar <id>` (o [t]): la tarea queda Cancelled, sin failover ni fallo del proveedor.
#[tokio::test]
async fn human_cancel_request_cancels_only_that_task() {
    let repo = init_temp_git_repo("vaimaca-e2e-human-cancel").await;
    let (providers, adapters) = two_providers();
    let runner = TaskRunner::with_adapters(config_no_watchdog(providers), &repo, adapters).unwrap();
    let (tx, _rx) = mpsc::channel::<AgentEvent>(1024);

    let sqlite = vaimaca_daemon::SqliteStore::open(&repo).unwrap();
    let requester = tokio::spawn(async move {
        for _ in 0..100 {
            if sqlite.claim_holder("hcancel").unwrap().is_some() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        sqlite
            .request_task_action("hcancel", vaimaca_daemon::TaskRequestKind::Cancel)
            .unwrap();
    });

    let parent = CancellationToken::new();
    let outcome = tokio::time::timeout(
        std::time::Duration::from_secs(20),
        runner.run_task(spec("hcancel"), opts("colgado"), tx, parent.clone()),
    )
    .await
    .expect("la cancelación debe cortar la tarea")
    .unwrap();
    requester.await.unwrap();

    assert_eq!(outcome.persisted.task.status, TaskStatus::Cancelled);
    assert_eq!(outcome.providers_used, vec!["colgado"]);
    assert!(
        !parent.is_cancelled(),
        "no debe cancelar al resto del swarm"
    );
    // El registro de eventos para la TUI de otra ventana quedó escrito.
    assert!(repo.join(".vaimaca/runs/hcancel/events.jsonl").exists());
    let _ = runner.discard_persisted_task("hcancel").await;
    let _ = tokio::fs::remove_dir_all(&repo).await;
}

/// Un comando de verificación que no existe (exit 127) es un problema del verificador: se
/// omite con aviso en vez de mandar al agente a arreglarlo y bloquear la tarea (VM-014).
#[tokio::test]
async fn missing_verification_command_is_skipped_not_looped() {
    let repo = init_temp_git_repo("vaimaca-e2e-verify-127").await;
    let mut providers = BTreeMap::new();
    providers.insert(
        "sano".to_string(),
        provider_cfg(ProviderKind::AgyCli, vec![AgentRole::Implementer], 5),
    );
    let mut adapters: BTreeMap<String, Arc<dyn AgentAdapter>> = BTreeMap::new();
    adapters.insert(
        "sano".into(),
        Arc::new(MockAdapter::new("sano", ProviderKind::AgyCli, vec![])),
    );
    let runner = TaskRunner::with_adapters(config_no_watchdog(providers), &repo, adapters).unwrap();
    let (tx, mut rx) = mpsc::channel::<AgentEvent>(1024);
    let mut o = opts("sano");
    o.verify_commands = vec!["comando-que-no-existe-xyz clean test verde en backend".into()];
    let outcome = runner
        .run_task(spec("v127"), o, tx, CancellationToken::new())
        .await
        .unwrap();
    assert!(!matches!(
        outcome.persisted.task.status,
        TaskStatus::Blocked | TaskStatus::Failed
    ));
    assert_eq!(outcome.persisted.task.turns_used, 1);
    let mut notices = Vec::new();
    while let Ok(ev) = rx.try_recv() {
        if let AgentEvent::OrchestratorNotice { message, .. } = ev {
            notices.push(message);
        }
    }
    assert!(notices.iter().any(|m| m.contains("omitido")), "{notices:?}");
    let _ = runner.discard_persisted_task("v127").await;
    let _ = tokio::fs::remove_dir_all(&repo).await;
}
