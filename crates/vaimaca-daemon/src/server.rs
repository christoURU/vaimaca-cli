use crate::dag::{run_dag, DagRunOptions};
use crate::planner::extract_swarm_goal_from_planner_prompt;
use crate::runner::{RunOptions, TaskRunner};
use crate::store::PersistedRun;
use crate::swarm::{
    latest_plan, load_plan, prepare_swarm, synthesize, SwarmPreview, SwarmSynthesis,
};
use anyhow::Result;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{Query, State};
use axum::response::IntoResponse;
use axum::routing::{get, post};
use axum::{Json, Router};
use chrono::Utc;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::VecDeque;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use tokio::net::TcpListener;
use tokio::sync::{broadcast, mpsc, oneshot};
use tokio_util::sync::CancellationToken;
use vaimaca_core::{discover_project_agents, find_project_agent, ProjectAgentSummary};
use vaimaca_mcp::{BoardEntry, McpServer, RpcContext};
use vaimaca_protocol::{
    AgentEvent, AgentRole, ProviderKind, ProviderState, RpcRequest, RpcResponse, TaskSpec,
};

const MAX_LOG_BUFFER: usize = 200;

/// Live status of a single configured provider account for TUI / Web / RPC clients.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProviderStatusSnapshot {
    pub id: String,
    pub kind: ProviderKind,
    pub priority: u8,
    pub roles: Vec<AgentRole>,
    pub state: ProviderState,
    pub turns_completed: u64,
    pub quota_hits: u32,
    /// Nivel de costo (free, pro, max, pay-per-use, local).
    #[serde(default)]
    pub tier: String,
    /// Turnos de la cuenta en las últimas 24 h (todas las ejecuciones y proyectos).
    #[serde(default)]
    pub window_turns: u64,
    /// Presupuesto propio: (usados, máximo, horas de ventana).
    #[serde(default)]
    pub budget: Option<(u64, u32, u32)>,
}

/// Complete read-only snapshot of the daemon control plane.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DaemonSnapshot {
    pub project_name: String,
    pub repo_root: String,
    pub base_branch: String,
    pub providers: Vec<ProviderStatusSnapshot>,
    pub agents: Vec<ProjectAgentSummary>,
    pub runs: Vec<PersistedRun>,
    pub board: Vec<BoardEntry>,
    pub recent_logs: Vec<String>,
    /// Informe del último swarm y sus siguientes pasos (para el monitor).
    #[serde(default)]
    pub swarm_report: Option<String>,
    #[serde(default)]
    pub swarm_next_steps: Vec<String>,
    /// Swarm en curso (título del plan), si hay uno.
    #[serde(default)]
    pub swarm_running: Option<String>,
}

/// Shared runtime backing the HTTP/JSON-RPC/WebSocket/MCP daemon server.
#[derive(Clone)]
pub struct DaemonRuntime {
    runner: TaskRunner,
    base_branch: String,
    mcp: McpServer,
    events_tx: broadcast::Sender<AgentEvent>,
    recent_logs: Arc<Mutex<VecDeque<String>>>,
    mcp_endpoint: Arc<Mutex<Option<String>>>,
    swarm_preview: Arc<Mutex<Option<SwarmPreview>>>,
    last_synthesis: Arc<Mutex<Option<SwarmSynthesis>>>,
    swarm_running: Arc<Mutex<Option<String>>>,
    /// Raíz de las cancelaciones de lo que lanzó este proceso: al cerrar la TUI se cancela y
    /// cada tarea termina el árbol de su agente (corren en `setsid`, no reciben SIGHUP).
    tasks_cancel: CancellationToken,
}

impl DaemonRuntime {
    /// Cancela todas las tareas y swarms lanzados desde este proceso.
    pub fn cancel_all(&self) {
        self.tasks_cancel.cancel();
    }

    /// ¿Hay tareas de este proceso todavía corriendo?
    pub fn has_local_tasks_running(&self) -> bool {
        let me = format!("{}:", crate::db::claim_holder_id());
        self.runner
            .store()
            .sqlite()
            .list_runs()
            .unwrap_or_default()
            .iter()
            .any(|r| {
                self.runner
                    .store()
                    .sqlite()
                    .claim_holder(&r.task.spec.id)
                    .ok()
                    .flatten()
                    .is_some_and(|h| h.starts_with(&me))
            })
    }

    pub fn new(runner: TaskRunner, base_branch: impl Into<String>) -> Self {
        let board_store = Arc::new(runner.store().sqlite().clone());
        let mcp = McpServer::new(board_store);
        let (events_tx, _) = broadcast::channel(512);
        Self {
            runner,
            base_branch: base_branch.into(),
            mcp,
            events_tx,
            recent_logs: Arc::new(Mutex::new(VecDeque::with_capacity(MAX_LOG_BUFFER))),
            mcp_endpoint: Arc::new(Mutex::new(None)),
            swarm_preview: Arc::new(Mutex::new(None)),
            last_synthesis: Arc::new(Mutex::new(None)),
            tasks_cancel: CancellationToken::new(),
            swarm_running: Arc::new(Mutex::new(None)),
        }
    }

    pub fn runner(&self) -> &TaskRunner {
        &self.runner
    }

    pub fn subscribe(&self) -> broadcast::Receiver<AgentEvent> {
        self.events_tx.subscribe()
    }

    pub fn push_log(&self, line: impl Into<String>) {
        let mut buf = self.recent_logs.lock().expect("log lock");
        if buf.len() >= MAX_LOG_BUFFER {
            buf.pop_front();
        }
        buf.push_back(line.into());
    }

    pub fn provider_snapshots(&self) -> Vec<ProviderStatusSnapshot> {
        let now = Utc::now();
        // Cooldowns y presupuestos registrados por otras ejecuciones o proyectos.
        self.runner.sync_router_with_ledger(now);
        let ledger = self.runner.ledger().cloned();
        let mut router = self.runner.router().lock().expect("router mutex");
        router.refresh_cooldowns(now);
        router
            .slots()
            .map(|s| {
                let key = s.config.account_key();
                let window_turns = ledger
                    .as_ref()
                    .and_then(|l| l.turns_since(&key, now - chrono::Duration::hours(24)).ok())
                    .map(|(n, _)| n)
                    .unwrap_or(0);
                let budget = s.config.budget.map(|b| {
                    let used = ledger
                        .as_ref()
                        .and_then(|l| {
                            l.turns_since(
                                &key,
                                now - chrono::Duration::hours(b.window_hours as i64),
                            )
                            .ok()
                        })
                        .map(|(n, _)| n)
                        .unwrap_or(0);
                    (used, b.max_turns, b.window_hours)
                });
                ProviderStatusSnapshot {
                    id: s.id.clone(),
                    kind: s.config.kind,
                    priority: s.config.priority,
                    roles: s.config.roles.clone(),
                    state: s.state.clone(),
                    turns_completed: s.turns_completed,
                    quota_hits: s.quota_hits,
                    tier: s.config.tier().as_str().to_string(),
                    window_turns,
                    budget,
                }
            })
            .collect()
    }

    pub fn project_agents(&self) -> Vec<ProjectAgentSummary> {
        discover_project_agents(self.runner.git().repo_root())
            .iter()
            .map(ProjectAgentSummary::from)
            .collect()
    }

    pub async fn snapshot(&self) -> Result<DaemonSnapshot> {
        let runs = self.runner.store().list_runs().await?;
        let sqlite = self.runner.store().sqlite().clone();
        let board = tokio::task::spawn_blocking(move || sqlite.board_list_sync()).await??;
        let recent_logs = self
            .recent_logs
            .lock()
            .expect("log lock")
            .iter()
            .cloned()
            .collect();

        // Cada candado se toma y se suelta por separado (std::Mutex no es reentrante).
        let synthesis = self.last_synthesis.lock().expect("swarm lock").clone();
        let swarm_running = self.swarm_running.lock().expect("swarm lock").clone();
        Ok(DaemonSnapshot {
            project_name: self.runner.config().project.name.clone(),
            repo_root: self.runner.git().repo_root().display().to_string(),
            base_branch: self.base_branch.clone(),
            providers: self.provider_snapshots(),
            agents: self.project_agents(),
            runs,
            board,
            recent_logs,
            swarm_report: synthesis
                .as_ref()
                .map(|s| s.report_path.display().to_string()),
            swarm_next_steps: synthesis.map(|s| s.next_steps).unwrap_or_default(),
            swarm_running,
        })
    }

    /// Spawns a task execution in the background and forwards all `AgentEvent`s to the broadcast bus.
    #[allow(clippy::too_many_arguments)]
    pub fn spawn_task(
        &self,
        goal: String,
        id: Option<String>,
        role: AgentRole,
        cross_review: bool,
        auto_merge: bool,
        preferred_provider: Option<String>,
        agent_name: Option<String>,
    ) -> String {
        let task_id = id.unwrap_or_else(|| format!("task-{}", Utc::now().format("%Y%m%d-%H%M%S")));
        let title: String = goal.chars().take(72).collect();
        let verify_commands = self.runner.config().project.verify_commands.clone();
        let mcp_endpoint = self.mcp_endpoint.lock().expect("mcp lock").clone();

        let (resolved_agent, agent_instructions) = match agent_name {
            Some(ref name) => {
                if let Some(a) = find_project_agent(self.runner.git().repo_root(), name) {
                    (Some(a.name), Some(a.system_prompt))
                } else {
                    (Some(name.clone()), None)
                }
            }
            None => (None, None),
        };

        let spec = TaskSpec {
            id: task_id.clone(),
            title,
            goal,
            role,
            depends_on: vec![],
            owned_paths: vec![],
            acceptance_criteria: verify_commands.clone(),
            estimated_context_tokens: 32_000,
            agent_name: resolved_agent,
            agent_instructions,
            ..Default::default()
        };

        let opts = RunOptions {
            base_branch: self.base_branch.clone(),
            use_worktree: true,
            auto_merge,
            cross_review,
            verify_commands,
            preferred_provider,
            mcp_endpoint,
        };

        self.launch(spec, opts);
        task_id
    }

    /// Ejecuta una tarea en segundo plano reenviando sus eventos al log y a la TUI.
    fn launch(&self, spec: TaskSpec, opts: RunOptions) {
        let runtime = self.clone();
        let tid_for_task = spec.id.clone();
        tokio::spawn(async move {
            let (tx, mut rx) = mpsc::channel::<AgentEvent>(128);
            let fwd_runtime = runtime.clone();
            let forwarder = tokio::spawn(async move {
                while let Some(ev) = rx.recv().await {
                    fwd_runtime.push_log(format_event_line(&ev));
                    let _ = fwd_runtime.events_tx.send(ev);
                }
            });

            let res = runtime
                .runner
                .run_task(spec, opts, tx, runtime.tasks_cancel.child_token())
                .await;
            let _ = forwarder.await;

            match res {
                Ok(out) => {
                    runtime.push_log(format!(
                        "✓ tarea `{}` finalizada -> {:?}",
                        tid_for_task, out.persisted.task.status
                    ));
                }
                Err(e) => {
                    runtime.push_log(format!("✗ tarea `{}` falló: {e}", tid_for_task));
                }
            }
        });
    }

    /// Lanza una tarea que ejecuta lo que el usuario aprobó del "Requiere tu OK" de `source`.
    /// Corre con permisos completos (el usuario ya dio el OK) en un worktree propio, con el
    /// mismo agente y plan que la tarea original. Devuelve el id de la tarea nueva.
    pub async fn spawn_approved(&self, source: &PersistedRun, items: Vec<String>) -> String {
        let src = &source.task.spec;
        let existing: std::collections::BTreeSet<String> = self
            .runner
            .store()
            .list_runs()
            .await
            .unwrap_or_default()
            .into_iter()
            .map(|r| r.task.spec.id)
            .collect();
        let mut task_id = format!("{}-ok", src.id);
        let mut n = 2;
        while existing.contains(&task_id) {
            task_id = format!("{}-ok-{n}", src.id);
            n += 1;
        }
        let context = source
            .last_response
            .as_deref()
            .and_then(vaimaca_protocol::parse_closing_report)
            .map(|c| {
                c.results
                    .iter()
                    .map(|r| format!("- {r}"))
                    .collect::<Vec<_>>()
                    .join("\n")
            })
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "- (sin resumen)".into());
        let list = items
            .iter()
            .map(|i| format!("- {i}"))
            .collect::<Vec<_>>()
            .join("\n");
        let goal = format!(
            "El usuario dio su OK a estas acciones que dejó pendientes la tarea `{}` ({}). \
             Hazlas ahora, solo estas, y verifica que quedaron hechas:\n{list}\n\n\
             Lo que había logrado la tarea `{}`:\n{context}\n\n\
             Si una acción no se puede hacer (falta una credencial, el remoto rechaza, hay conflicto), \
             no improvises un desvío: explica el motivo en \"Requiere tu OK\".",
            src.id, src.title, src.id
        );
        let (agent_name, agent_instructions) = match &src.agent_name {
            Some(name) => match find_project_agent(self.runner.git().repo_root(), name) {
                Some(a) => (Some(a.name), Some(a.system_prompt)),
                None => (Some(name.clone()), src.agent_instructions.clone()),
            },
            None => (None, None),
        };
        let spec = TaskSpec {
            id: task_id.clone(),
            title: format!(
                "OK de {}: {}",
                src.id,
                items.first().cloned().unwrap_or_default()
            )
            .chars()
            .take(72)
            .collect(),
            goal,
            role: src.role,
            agent_name,
            agent_instructions,
            complexity: src.complexity,
            plan_goal: src.plan_goal.clone(),
            approved_actions: items,
            approved_from: Some(src.id.clone()),
            ..Default::default()
        };
        let opts = RunOptions {
            base_branch: source.base_branch.clone(),
            use_worktree: true,
            auto_merge: false,
            cross_review: false,
            verify_commands: self.runner.config().project.verify_commands.clone(),
            preferred_provider: None,
            mcp_endpoint: self.mcp_endpoint.lock().expect("mcp lock").clone(),
        };
        self.launch(spec, opts);
        task_id
    }

    /// Continúa el trabajo elegido en el popup de inicio: los planes se reanudan (saltean lo
    /// mergeado, relanzan lo pendiente) y las tareas sueltas se relanzan con su mismo id, así
    /// siguen en su worktree en vez de duplicarse. Devuelve una línea por ítem lanzado.
    pub fn resume_pending(
        &self,
        items: Vec<crate::pending::PendingItem>,
        cross_review: bool,
    ) -> Vec<String> {
        let mut out = Vec::new();
        for item in items {
            match item.kind {
                crate::pending::PendingKind::Plan { path, plan } => {
                    out.push(format!("plan «{}» reanudado", plan.goal));
                    self.spawn_swarm_run(plan, path, false, cross_review, true);
                }
                crate::pending::PendingKind::Task(run) => {
                    let id = run.task.spec.id.clone();
                    let opts = RunOptions {
                        base_branch: run.base_branch.clone(),
                        use_worktree: run.use_worktree,
                        auto_merge: false,
                        cross_review,
                        verify_commands: self.runner.config().project.verify_commands.clone(),
                        preferred_provider: None,
                        mcp_endpoint: self.mcp_endpoint.lock().expect("mcp lock").clone(),
                    };
                    self.push_log(format!("↻ continúa `{id}` en su worktree"));
                    self.launch(run.task.spec.clone(), opts);
                    out.push(format!("`{id}` continúa"));
                }
            }
        }
        out
    }

    /// Plans a high-level goal across the project's configured agents and executes
    /// the resulting multi-agent DAG in parallel across all enabled AI accounts.
    /// Canal de eventos que se reenvía al log y al bus de la TUI / WebSocket.
    fn event_forwarder(&self) -> (mpsc::Sender<AgentEvent>, tokio::task::JoinHandle<()>) {
        let (tx, mut rx) = mpsc::channel::<AgentEvent>(256);
        let fwd = self.clone();
        let handle = tokio::spawn(async move {
            while let Some(ev) = rx.recv().await {
                fwd.push_log(format_event_line(&ev));
                let _ = fwd.events_tx.send(ev);
            }
        });
        (tx, handle)
    }

    /// Swarm (orquestador), paso 1: planifica con el flujo del proyecto y deja una vista previa
    /// para confirmar (`take_swarm_preview`). `target` es un objetivo o la ruta de un plan `.md`.
    pub fn spawn_swarm_plan(&self, target: String) {
        let runtime = self.clone();
        tokio::spawn(async move {
            runtime.push_log(format!("🧭 planificando swarm: {target}"));
            let (tx, fwd) = runtime.event_forwarder();
            let res = prepare_swarm(
                &runtime.runner,
                &target,
                &runtime.base_branch,
                tx,
                runtime.tasks_cancel.child_token(),
            )
            .await;
            let _ = fwd.await;
            match res {
                Ok(preview) => {
                    runtime.push_log(format!(
                        "📋 plan listo ({} tareas, {} compuertas): {} — confirme en la TUI",
                        preview.plan.tasks.len(),
                        preview.gates.len(),
                        preview.plan_path.display()
                    ));
                    *runtime.swarm_preview.lock().expect("swarm lock") = Some(preview);
                }
                Err(e) => runtime.push_log(format!("✗ error planificando swarm: {e}")),
            }
        });
    }

    /// Vista previa pendiente de confirmación (se consume al leerla).
    pub fn take_swarm_preview(&self) -> Option<SwarmPreview> {
        self.swarm_preview.lock().expect("swarm lock").take()
    }

    /// Swarm, paso 2: ejecuta un plan (nuevo o reanudado) y al terminar guarda la síntesis.
    /// Sin auto-merge espera las aprobaciones manuales, así un `[m]` hace avanzar el plan.
    pub fn spawn_swarm_run(
        &self,
        plan: crate::dag::DagPlanFile,
        plan_path: std::path::PathBuf,
        auto_merge: bool,
        cross_review: bool,
        resume: bool,
    ) {
        let runtime = self.clone();
        tokio::spawn(async move {
            *runtime.swarm_running.lock().expect("swarm lock") = Some(plan.goal.clone());
            runtime.push_log(format!(
                "▶ swarm `{}` ({} tareas, auto-merge={}, {})",
                plan.goal,
                plan.tasks.len(),
                if auto_merge { "sí" } else { "no" },
                if resume { "reanudado" } else { "nuevo" }
            ));
            let (tx, fwd) = runtime.event_forwarder();
            let base_branch = plan
                .base_branch
                .clone()
                .unwrap_or_else(|| runtime.base_branch.clone());
            let res = run_dag(
                runtime.runner.clone(),
                plan.tasks.clone(),
                plan.goal.clone(),
                DagRunOptions {
                    base_branch,
                    auto_merge,
                    cross_review,
                    verify_commands: runtime.runner.config().project.verify_commands.clone(),
                    start_mcp_server: true,
                    resume,
                    wait_for_approvals: !auto_merge,
                    supervise: true,
                },
                tx,
                runtime.tasks_cancel.child_token(),
            )
            .await;
            let _ = fwd.await;
            if let Err(e) = res {
                runtime.push_log(format!("✗ error ejecutando swarm: {e}"));
            }
            match synthesize(&runtime.runner, &plan, &plan_path).await {
                Ok(syn) => {
                    runtime.push_log(if syn.complete {
                        format!("✓ swarm completo · informe: {}", syn.report_path.display())
                    } else {
                        format!(
                            "⏸ swarm detenido · {} pasos pendientes · informe: {}",
                            syn.next_steps.len(),
                            syn.report_path.display()
                        )
                    });
                    for n in &syn.next_steps {
                        runtime.push_log(format!("  → {n}"));
                    }
                    *runtime.last_synthesis.lock().expect("swarm lock") = Some(syn);
                }
                Err(e) => runtime.push_log(format!("✗ no se pudo sintetizar el swarm: {e}")),
            }
            *runtime.swarm_running.lock().expect("swarm lock") = None;
        });
    }

    /// Reanuda el plan guardado más reciente. Devuelve su ruta.
    pub async fn resume_latest_swarm(
        &self,
        auto_merge: bool,
        cross_review: bool,
    ) -> anyhow::Result<std::path::PathBuf> {
        if let Some(title) = self.swarm_running.lock().expect("swarm lock").clone() {
            anyhow::bail!("ya hay un swarm en curso: {title}");
        }
        let path = latest_plan(self.runner.git().repo_root())
            .ok_or_else(|| anyhow::anyhow!("no hay planes guardados en .vaimaca/plans/"))?;
        let plan = load_plan(&path).await?;
        self.spawn_swarm_run(plan, path.clone(), auto_merge, cross_review, true);
        Ok(path)
    }

    /// Compatibilidad (RPC `tasks.swarm` y relanzar): planifica y ejecuta sin vista previa.
    pub fn spawn_swarm(&self, goal: String, cross_review: bool, auto_merge: bool) {
        let runtime = self.clone();
        tokio::spawn(async move {
            let (tx, fwd) = runtime.event_forwarder();
            let res = prepare_swarm(
                &runtime.runner,
                &goal,
                &runtime.base_branch,
                tx,
                runtime.tasks_cancel.child_token(),
            )
            .await;
            let _ = fwd.await;
            match res {
                Ok(p) => {
                    runtime.spawn_swarm_run(p.plan, p.plan_path, auto_merge, cross_review, false)
                }
                Err(e) => runtime.push_log(format!("✗ error planificando swarm: {e}")),
            }
        });
    }

    /// Relaunches an existing persisted task (or Swarm plan) with its original goal, role,
    /// and custom project agent. Returns `Ok((new_id_or_label, is_swarm))`.
    pub async fn retry_task(
        &self,
        task_id: &str,
        cross_review: Option<bool>,
        auto_merge: Option<bool>,
        preferred_provider: Option<String>,
    ) -> anyhow::Result<(String, bool)> {
        let Some(run) = self.runner.store().load_run(task_id).await? else {
            anyhow::bail!("no se encontró la tarea `{task_id}`");
        };

        // Relanzar con id nuevo mientras la original sigue corriendo en otra ventana o en
        // `vaimaca retry` duplicaba el trabajo (4 copias de verificar-t5).
        if let Some(holder) = self.runner.store().sqlite().claim_holder(task_id)? {
            anyhow::bail!(
                "`{task_id}` está corriendo ahora (ejecución {holder}); para cortarla use [t] cancelar o [l] relevar a otro proveedor"
            );
        }

        let cr = cross_review.unwrap_or(false);
        let am = auto_merge.unwrap_or(false);

        if run.task.spec.id.starts_with("plan-") {
            if let Some(orig_goal) = extract_swarm_goal_from_planner_prompt(&run.task.spec.goal) {
                self.push_log(format!("↻ relanzando Swarm desde `{task_id}`"));
                self.spawn_swarm(orig_goal, cr, am);
                return Ok((format!("swarm(from:{task_id})"), true));
            }
        }

        let new_id = self.spawn_task(
            run.task.spec.goal,
            None,
            run.task.spec.role,
            cr,
            am,
            preferred_provider,
            run.task.spec.agent_name,
        );
        self.push_log(format!("↻ relanzada tarea `{task_id}` como `{new_id}`"));
        Ok((new_id, false))
    }

    pub async fn handle_rpc(&self, req: RpcRequest) -> RpcResponse {
        match req.method.as_str() {
            "state.snapshot" => match self.snapshot().await {
                Ok(snap) => RpcResponse::ok(req.id, json!(snap)),
                Err(e) => RpcResponse::err(req.id, -32000, e.to_string()),
            },
            "providers.list" => RpcResponse::ok(req.id, json!(self.provider_snapshots())),
            "agents.list" => RpcResponse::ok(req.id, json!(self.project_agents())),
            "tasks.list" => match self.runner.store().list_runs().await {
                Ok(runs) => RpcResponse::ok(req.id, json!(runs)),
                Err(e) => RpcResponse::err(req.id, -32000, e.to_string()),
            },
            "tasks.run" => {
                let Some(goal) = req.params.get("goal").and_then(Value::as_str) else {
                    return RpcResponse::err(req.id, -32602, "missing required param `goal`");
                };
                let id = req
                    .params
                    .get("id")
                    .and_then(Value::as_str)
                    .map(String::from);
                let role: AgentRole = req
                    .params
                    .get("role")
                    .cloned()
                    .and_then(|v| serde_json::from_value(v).ok())
                    .unwrap_or(AgentRole::Implementer);
                let cross_review = req
                    .params
                    .get("cross_review")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let auto_merge = req
                    .params
                    .get("auto_merge")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let preferred = req
                    .params
                    .get("provider")
                    .and_then(Value::as_str)
                    .map(String::from);
                let agent_name = req
                    .params
                    .get("agent")
                    .and_then(Value::as_str)
                    .map(String::from);

                let task_id = self.spawn_task(
                    goal.to_string(),
                    id,
                    role,
                    cross_review,
                    auto_merge,
                    preferred,
                    agent_name,
                );
                RpcResponse::ok(req.id, json!({ "task_id": task_id, "status": "queued" }))
            }
            "tasks.swarm" => {
                let Some(goal) = req.params.get("goal").and_then(Value::as_str) else {
                    return RpcResponse::err(req.id, -32602, "missing required param `goal`");
                };
                let cross_review = req
                    .params
                    .get("cross_review")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let auto_merge = req
                    .params
                    .get("auto_merge")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                self.spawn_swarm(goal.to_string(), cross_review, auto_merge);
                RpcResponse::ok(req.id, json!({ "status": "planning_swarm" }))
            }
            "tasks.retry" => {
                let Some(task_id) = req.params.get("task_id").and_then(Value::as_str) else {
                    return RpcResponse::err(req.id, -32602, "missing required param `task_id`");
                };
                let cross_review = req.params.get("cross_review").and_then(Value::as_bool);
                let auto_merge = req.params.get("auto_merge").and_then(Value::as_bool);
                let provider = req
                    .params
                    .get("provider")
                    .and_then(Value::as_str)
                    .map(String::from);
                match self
                    .retry_task(task_id, cross_review, auto_merge, provider)
                    .await
                {
                    Ok((new_id, is_swarm)) => RpcResponse::ok(
                        req.id,
                        json!({
                            "retried_from": task_id,
                            "task_id": new_id,
                            "is_swarm": is_swarm,
                            "status": "queued"
                        }),
                    ),
                    Err(e) => RpcResponse::err(req.id, -32000, e.to_string()),
                }
            }
            "tasks.diff" => {
                let Some(task_id) = req.params.get("task_id").and_then(Value::as_str) else {
                    return RpcResponse::err(req.id, -32602, "missing required param `task_id`");
                };
                match self.runner.store().load_run(task_id).await {
                    Ok(Some(run)) => {
                        let wt = run
                            .task
                            .worktree_path
                            .as_deref()
                            .map(std::path::PathBuf::from)
                            .unwrap_or_else(|| self.runner.git().repo_root().to_path_buf());
                        match self.runner.git().diff_summary(&wt, &run.base_branch).await {
                            Ok(diff) => RpcResponse::ok(req.id, json!(diff)),
                            Err(e) => RpcResponse::err(req.id, -32000, e.to_string()),
                        }
                    }
                    Ok(None) => {
                        RpcResponse::err(req.id, -32004, format!("task '{task_id}' not found"))
                    }
                    Err(e) => RpcResponse::err(req.id, -32000, e.to_string()),
                }
            }
            "tasks.merge" => {
                let Some(task_id) = req.params.get("task_id").and_then(Value::as_str) else {
                    return RpcResponse::err(req.id, -32602, "missing required param `task_id`");
                };
                match self.runner.merge_persisted_task(task_id).await {
                    Ok(run) => {
                        self.push_log(format!("✓ merge aprobado para `{task_id}`"));
                        RpcResponse::ok(req.id, json!(run))
                    }
                    Err(e) => RpcResponse::err(req.id, -32000, e.to_string()),
                }
            }
            "tasks.discard" => {
                let Some(task_id) = req.params.get("task_id").and_then(Value::as_str) else {
                    return RpcResponse::err(req.id, -32602, "missing required param `task_id`");
                };
                match self.runner.discard_persisted_task(task_id).await {
                    Ok(run) => {
                        self.push_log(format!("○ tarea `{task_id}` descartada"));
                        RpcResponse::ok(req.id, json!(run))
                    }
                    Err(e) => RpcResponse::err(req.id, -32000, e.to_string()),
                }
            }
            "board.list" => {
                let sqlite = self.runner.store().sqlite().clone();
                match tokio::task::spawn_blocking(move || sqlite.board_list_sync()).await {
                    Ok(Ok(entries)) => RpcResponse::ok(req.id, json!(entries)),
                    Ok(Err(e)) => RpcResponse::err(req.id, -32000, e.to_string()),
                    Err(e) => RpcResponse::err(req.id, -32000, e.to_string()),
                }
            }
            "board.post" => {
                let Some(key) = req.params.get("key").and_then(Value::as_str) else {
                    return RpcResponse::err(req.id, -32602, "missing `key`");
                };
                let Some(content) = req.params.get("content").and_then(Value::as_str) else {
                    return RpcResponse::err(req.id, -32602, "missing `content`");
                };
                let task = req
                    .params
                    .get("task_id")
                    .and_then(Value::as_str)
                    .unwrap_or("rpc")
                    .to_string();
                let author = req
                    .params
                    .get("author_provider")
                    .and_then(Value::as_str)
                    .unwrap_or("client")
                    .to_string();
                let key = key.to_string();
                let content = content.to_string();
                let sqlite = self.runner.store().sqlite().clone();
                match tokio::task::spawn_blocking(move || {
                    sqlite.board_post_sync(key, author, task, content)
                })
                .await
                {
                    Ok(Ok(entry)) => RpcResponse::ok(req.id, json!(entry)),
                    Ok(Err(e)) => RpcResponse::err(req.id, -32000, e.to_string()),
                    Err(e) => RpcResponse::err(req.id, -32000, e.to_string()),
                }
            }
            other => RpcResponse::err(req.id, -32601, format!("Method not found: {other}")),
        }
    }
}

pub fn format_event_line(ev: &AgentEvent) -> String {
    match ev {
        AgentEvent::TurnStarted {
            task_id,
            provider_id,
            ..
        } => format!("▶ [{provider_id}] turno iniciado ({task_id})"),
        AgentEvent::TextDelta {
            provider_id, text, ..
        } => {
            let short: String = text.chars().take(120).collect();
            format!("  [{provider_id}] {short}")
        }
        AgentEvent::ToolCall {
            provider_id,
            tool_name,
            summary,
            ..
        } => format!("⚙ [{provider_id}] {tool_name}: {summary}"),
        AgentEvent::ToolDenied {
            provider_id,
            reason,
            ..
        } => format!("⛔ [{provider_id}] permiso denegado: {reason}"),
        AgentEvent::ToolProgress {
            provider_id,
            tool_name,
            elapsed_seconds,
            ..
        } => format!("⏳ [{provider_id}] {tool_name} sigue corriendo ({elapsed_seconds} s)"),
        AgentEvent::UsageUpdate {
            provider_id,
            input_tokens,
            output_tokens,
            ..
        } => format!("📊 [{provider_id}] in={input_tokens} out={output_tokens}"),
        AgentEvent::QuotaWarning {
            provider_id,
            message,
        } => format!("⚠ [{provider_id}] CUOTA: {message}"),
        AgentEvent::TurnFinished {
            provider_id,
            summary,
            ..
        } => format!("✓ [{provider_id}] {summary}"),
        AgentEvent::OrchestratorNotice { message, .. } => format!(
            "🧭 [orquestador] {}",
            message
                .strip_prefix(crate::overseer::OVERSEER_PREFIX)
                .map(|m| format!("⚠ {}", m.trim()))
                .unwrap_or_else(|| message.clone())
        ),
    }
}

/// Handle to a running Vaimaca Control Plane Daemon HTTP/WS/MCP server.
pub struct RunningDaemon {
    pub addr: SocketAddr,
    pub rpc_url: String,
    pub ws_url: String,
    pub mcp_url: String,
    pub runtime: DaemonRuntime,
    shutdown_tx: Option<oneshot::Sender<()>>,
}

impl RunningDaemon {
    pub fn shutdown(mut self) {
        if let Some(tx) = self.shutdown_tx.take() {
            let _ = tx.send(());
        }
    }
}

/// Starts the decoupled Vaimaca Daemon on `127.0.0.1:<port>` exposing `/health`, `/rpc`, `/ws`, and `/mcp`.
pub async fn start_daemon_server(
    port: u16,
    runner: TaskRunner,
    base_branch: impl Into<String>,
) -> Result<RunningDaemon> {
    let runtime = DaemonRuntime::new(runner, base_branch);

    let listener = TcpListener::bind(("127.0.0.1", port)).await?;
    let addr = listener.local_addr()?;
    let rpc_url = format!("http://{addr}/rpc");
    let ws_url = format!("ws://{addr}/ws");
    let mcp_url = format!("http://{addr}/mcp");

    *runtime.mcp_endpoint.lock().expect("mcp lock") = Some(mcp_url.clone());

    let app = Router::new()
        .route("/health", get(health_handler))
        .route("/rpc", post(rpc_handler))
        .route("/ws", get(ws_handler))
        .route("/mcp", post(mcp_handler))
        .with_state(runtime.clone());

    let (shutdown_tx, shutdown_rx) = oneshot::channel::<()>();

    tokio::spawn(async move {
        let _ = axum::serve(listener, app)
            .with_graceful_shutdown(async {
                let _ = shutdown_rx.await;
            })
            .await;
    });

    Ok(RunningDaemon {
        addr,
        rpc_url,
        ws_url,
        mcp_url,
        runtime,
        shutdown_tx: Some(shutdown_tx),
    })
}

async fn health_handler(State(rt): State<DaemonRuntime>) -> Json<Value> {
    Json(json!({
        "status": "ok",
        "service": "vaimaca-daemon",
        "version": env!("CARGO_PKG_VERSION"),
        "project": rt.runner.config().project.name,
        "repo_root": rt.runner.git().repo_root().display().to_string(),
    }))
}

async fn rpc_handler(
    State(rt): State<DaemonRuntime>,
    Json(req): Json<RpcRequest>,
) -> Json<RpcResponse> {
    Json(rt.handle_rpc(req).await)
}

async fn mcp_handler(
    State(rt): State<DaemonRuntime>,
    Query(query): Query<std::collections::HashMap<String, String>>,
    headers: axum::http::HeaderMap,
    Json(payload): Json<Value>,
) -> axum::response::Response {
    vaimaca_mcp::mcp_http_response(
        rt.mcp.clone(),
        RpcContext::from_query(&query),
        &headers,
        payload,
    )
    .await
}

async fn ws_handler(ws: WebSocketUpgrade, State(rt): State<DaemonRuntime>) -> impl IntoResponse {
    ws.on_upgrade(move |socket| handle_ws_connection(socket, rt))
}

async fn handle_ws_connection(mut socket: WebSocket, rt: DaemonRuntime) {
    let mut rx = rt.subscribe();
    while let Ok(ev) = rx.recv().await {
        if let Ok(text) = serde_json::to_string(&ev) {
            if socket.send(Message::Text(text.into())).await.is_err() {
                break;
            }
        }
    }
}
