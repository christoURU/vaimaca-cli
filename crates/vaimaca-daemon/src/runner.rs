use crate::ledger::AccountLedger;
use crate::review::{build_cross_review_prompt, parse_review_response};
use crate::store::{PersistedRun, RunStore};
use anyhow::{anyhow, bail, Result};
use chrono::Utc;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use tokio::process::Command;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};
use vaimaca_adapters::{build_adapter, AgentAdapter, TurnOutcome, TurnRequest};
use vaimaca_core::{
    check_task_budget, GuardrailVerdict, HandoffBuilder, LoopDetector, QuotaRouter, TurnWatchdog,
    WatchdogVerdict,
};
use vaimaca_git::GitWorktreeManager;
use vaimaca_protocol::{
    AdapterError, AgentEvent, AgentRole, HandoffPacket, QuotaScope, ReviewOutcome, TaskRecord,
    TaskSpec, TaskStatus, VaimacaConfig, VerificationStatus,
};

#[derive(Debug, Clone)]
pub struct RunOptions {
    pub base_branch: String,
    pub use_worktree: bool,
    pub auto_merge: bool,
    pub cross_review: bool,
    pub verify_commands: Vec<String>,
    pub preferred_provider: Option<String>,
    pub mcp_endpoint: Option<String>,
}

#[derive(Debug, Clone)]
pub struct RunOutcome {
    pub persisted: PersistedRun,
    pub worktree_path: PathBuf,
    pub providers_used: Vec<String>,
}

/// Executes a single task end-to-end with git worktree isolation, shared QuotaRouter,
/// live verification commands, optional Cross-Review by a distinct provider,
/// LoopDetector protection, and automatic HandoffPacket failover.
/// Cada cuánto se vuelve a buscar una cuenta libre, y cuánto se espera como máximo.
const WAIT_FOR_PROVIDER_POLL: std::time::Duration = std::time::Duration::from_secs(15);
const WAIT_FOR_PROVIDER_MAX: std::time::Duration = std::time::Duration::from_secs(45 * 60);

/// Prefijo del motivo de un relevo pedido por el humano (`vaimaca relevar`, TUI).
const RELAY_PREFIX: &str = "relevo pedido por el usuario";

#[derive(Clone)]
pub struct TaskRunner {
    config: VaimacaConfig,
    git: GitWorktreeManager,
    store: RunStore,
    router: Arc<Mutex<QuotaRouter>>,
    adapters: Arc<BTreeMap<String, Arc<dyn AgentAdapter>>>,
    ledger: Option<AccountLedger>,
}

impl TaskRunner {
    /// Builds a `TaskRunner` with real CLI/API adapters instantiated from `VaimacaConfig`.
    pub fn from_config(config: VaimacaConfig, repo_root: impl Into<PathBuf>) -> Result<Self> {
        let mut adapters: BTreeMap<String, Arc<dyn AgentAdapter>> = BTreeMap::new();
        for (id, pcfg) in &config.providers {
            if pcfg.enabled {
                adapters.insert(id.clone(), build_adapter(id.clone(), pcfg.clone()));
            }
        }
        let ledger = match AccountLedger::open_global() {
            Ok(l) => Some(l),
            Err(err) => {
                warn!(%err, "no se pudo abrir el registro global de cuentas; las cuotas no se recordarán entre ejecuciones");
                None
            }
        };
        Self::with_adapters_and_ledger(config, repo_root, adapters, ledger)
    }

    /// Builds a `TaskRunner` with explicit adapter instances (used for tests & custom setups).
    /// Usa un registro de cuentas local (`<repo>/.vaimaca/accounts.sqlite`) para no mezclar el
    /// estado de los tests con el de las suscripciones reales.
    pub fn with_adapters(
        config: VaimacaConfig,
        repo_root: impl Into<PathBuf>,
        adapters: BTreeMap<String, Arc<dyn AgentAdapter>>,
    ) -> Result<Self> {
        let root = repo_root.into();
        let ledger = AccountLedger::open_in(root.join(".vaimaca")).ok();
        Self::with_adapters_and_ledger(config, root, adapters, ledger)
    }

    pub fn with_adapters_and_ledger(
        config: VaimacaConfig,
        repo_root: impl Into<PathBuf>,
        adapters: BTreeMap<String, Arc<dyn AgentAdapter>>,
        ledger: Option<AccountLedger>,
    ) -> Result<Self> {
        let root = repo_root.into();
        let mut config = config;
        // Sin `tier` declarado se usa el típico del tipo de proveedor (Claude pro, Gemini free...).
        for pcfg in config.providers.values_mut() {
            if pcfg.tier.is_none() {
                pcfg.tier = Some(vaimaca_adapters::default_tier(pcfg.kind));
            }
        }
        // Mantiene `.vaimaca/` fuera de `git status` en todos los worktrees del repo.
        let _ = vaimaca_git::ensure_local_excludes(&root, &["/.vaimaca/"]);
        let mut router = QuotaRouter::new(config.routing.clone());
        for (id, pcfg) in &config.providers {
            let caps = adapters
                .get(id)
                .map(|a| a.capabilities())
                .unwrap_or_default();
            router.register(id.clone(), pcfg.clone(), caps);
        }
        let runner = Self {
            config,
            git: GitWorktreeManager::new(&root),
            store: RunStore::open(&root)?,
            router: Arc::new(Mutex::new(router)),
            adapters: Arc::new(adapters),
            ledger,
        };
        runner.sync_router_with_ledger(Utc::now());
        Ok(runner)
    }

    pub fn ledger(&self) -> Option<&AccountLedger> {
        self.ledger.as_ref()
    }

    /// Trae al router los cooldowns guardados por otras ejecuciones (o proyectos) y aplica los
    /// presupuestos propios por ventana (`budget`).
    pub fn sync_router_with_ledger(&self, now: chrono::DateTime<Utc>) {
        let Some(ledger) = &self.ledger else {
            return;
        };
        let mut router = self.router.lock().expect("router mutex");
        for (id, pcfg) in &self.config.providers {
            if !pcfg.enabled {
                continue;
            }
            let key = pcfg.account_key();
            // Lo que otros procesos de Vaimaca corren ahora en la misma cuenta.
            router.set_external_load(id, ledger.external_load(&key).unwrap_or(0));
            if let Ok(Some(cd)) = ledger.cooldown_for(&key, now) {
                router.apply_cooldown(id, cd.until, cd.scope, cd.reason, now);
            }
            if let Some(budget) = pcfg.budget {
                if budget.max_turns == 0 || budget.window_hours == 0 {
                    continue;
                }
                let window = chrono::Duration::hours(budget.window_hours as i64);
                if let Ok((used, oldest)) = ledger.turns_since(&key, now - window) {
                    if used >= budget.max_turns as u64 {
                        let until = oldest.map(|o| o + window).unwrap_or(now + window);
                        router.apply_cooldown(
                            id,
                            until,
                            QuotaScope::Window,
                            format!(
                                "presupuesto propio agotado: {used}/{} turnos en {} h",
                                budget.max_turns, budget.window_hours
                            ),
                            now,
                        );
                    }
                }
            }
        }
    }

    pub fn config(&self) -> &VaimacaConfig {
        &self.config
    }

    pub fn router(&self) -> &Arc<Mutex<QuotaRouter>> {
        &self.router
    }

    pub fn store(&self) -> &RunStore {
        &self.store
    }

    pub fn git(&self) -> &GitWorktreeManager {
        &self.git
    }

    /// Ejecuta una tarea con exclusión entre procesos: reserva la tarea y sus `owned_paths`
    /// en `.vaimaca/state.sqlite` (con renovación periódica) y la libera al terminar. Si otra
    /// ejecución viva la tiene, devuelve un error `ClaimConflict` sin tocar su registro.
    pub async fn run_task(
        &self,
        spec: TaskSpec,
        opts: RunOptions,
        events: mpsc::Sender<AgentEvent>,
        cancel: CancellationToken,
    ) -> Result<RunOutcome> {
        static RUN_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let holder = format!(
            "{}:{}",
            crate::db::claim_holder_id(),
            RUN_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        );
        let ttl = chrono::Duration::seconds(90);
        let sqlite = self.store.sqlite().clone();
        if let Err(conflict) = sqlite.try_claim(&spec.id, &spec.owned_paths, &holder, ttl)? {
            return Err(anyhow::Error::new(conflict));
        }
        // Registro global: una TUI de cualquier worktree o rama ve esta tarea y sigue su log.
        let registry = crate::registry::SwarmRegistry::open_global()
            .ok()
            .filter(|reg| {
                reg.register_task(
                    &holder,
                    &spec.id,
                    &spec.title,
                    self.git.repo_root(),
                    &opts.base_branch,
                    &self
                        .git
                        .repo_root()
                        .join(".vaimaca/runs")
                        .join(&spec.id)
                        .join(EVENT_LOG_FILE),
                )
                .is_ok()
            });
        let heartbeat = {
            let sqlite = sqlite.clone();
            let (tid, h) = (spec.id.clone(), holder.clone());
            let registry = registry.clone();
            tokio::spawn(async move {
                loop {
                    tokio::time::sleep(std::time::Duration::from_secs(30)).await;
                    let _ = sqlite.renew_claim(&tid, &h, ttl);
                    if let Some(reg) = &registry {
                        let _ = reg.heartbeat_task(&h);
                    }
                }
            })
        };
        // Pedidos del humano desde otro proceso (TUI, `vaimaca cancelar|relevar`): se revisan
        // seguido. Cancelar solo afecta a esta tarea, no al resto del swarm.
        let task_cancel = cancel.child_token();
        let relay = Arc::new(tokio::sync::Notify::new());
        let requests = {
            let sqlite = sqlite.clone();
            let tid = spec.id.clone();
            let (task_cancel, relay) = (task_cancel.clone(), relay.clone());
            // Un pedido viejo (de antes de arrancar) no debe cortar esta ejecución.
            let _ = sqlite.take_task_request(&tid);
            tokio::spawn(async move {
                loop {
                    tokio::time::sleep(std::time::Duration::from_secs(2)).await;
                    match sqlite.take_task_request(&tid) {
                        Some(crate::db::TaskRequestKind::Cancel) => task_cancel.cancel(),
                        Some(crate::db::TaskRequestKind::Relay) => relay.notify_one(),
                        // Relanzar es para una tarea detenida: con la tarea corriendo no aplica.
                        Some(crate::db::TaskRequestKind::Relaunch) | None => {}
                    }
                }
            })
        };
        let task_id = spec.id.clone();
        // Copia de los eventos en `.vaimaca/runs/<id>/events.jsonl`: así una TUI abierta en otra
        // ventana ve en vivo lo que hace una tarea lanzada con `vaimaca run/retry/swarm`.
        let (tee_tx, tee) = spawn_event_log(
            self.git
                .repo_root()
                .join(".vaimaca")
                .join("runs")
                .join(&task_id),
            holder.clone(),
            events,
        );
        let result = self
            .run_task_unclaimed(spec, opts, tee_tx, task_cancel, relay)
            .await;
        let _ = tee.await;
        heartbeat.abort();
        requests.abort();
        let _ = sqlite.release_claim(&task_id, &holder);
        if let Some(reg) = &registry {
            let _ = reg.finish_task(&holder);
        }
        result
    }

    async fn run_task_unclaimed(
        &self,
        spec: TaskSpec,
        opts: RunOptions,
        events: mpsc::Sender<AgentEvent>,
        cancel: CancellationToken,
        relay: Arc<tokio::sync::Notify>,
    ) -> Result<RunOutcome> {
        let mut task = TaskRecord::new(spec);
        task.status = TaskStatus::Running;

        let worktree_path = if opts.use_worktree {
            let wt = self
                .git
                .create_worktree(&task.spec.id, &opts.base_branch)
                .await
                .map_err(|e| anyhow!("failed to create worktree: {e}"))?;
            task.worktree_path = Some(wt.display().to_string());
            for notice in self.prepare_worktree(&wt, &opts.base_branch).await {
                let _ = events
                    .send(AgentEvent::OrchestratorNotice {
                        task_id: task.spec.id.clone(),
                        message: notice,
                    })
                    .await;
            }
            wt
        } else {
            self.git.repo_root().to_path_buf()
        };

        // Entorno del proyecto (`[project.env]`) y directorio de artefactos de la tarea: lo que
        // el agente escriba ahí sobrevive a la limpieza del worktree.
        let artifacts_dir = self
            .git
            .repo_root()
            .join(".vaimaca")
            .join("artifacts")
            .join(&task.spec.id);
        let mut task_env: Vec<(String, String)> = self
            .config
            .project
            .env
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        if opts.use_worktree {
            let _ = std::fs::create_dir_all(&artifacts_dir);
            task_env.push((
                "VAIMACA_ARTIFACTS".into(),
                artifacts_dir.display().to_string(),
            ));
        }
        let is_reviewer = task.spec.role == AgentRole::Reviewer;

        let mut loop_detector = LoopDetector::new();
        let mut consecutive_review_rejections: u32 = 0;
        let mut current_handoff: Option<HandoffPacket> = None;
        let mut last_summary: Option<String> = None;
        let mut last_response: Option<String> = None;
        let mut last_verification: Option<VerificationStatus> = None;
        let mut last_review: Option<ReviewOutcome> = None;
        let mut stop_reason: Option<String> = None;
        let mut providers_used: Vec<String> = Vec::new();
        let mut decisions_log: Vec<String> = Vec::new();
        let mut exclude_next_provider: Option<String> = None;
        // Revisión de un plan: mejor otro proveedor que el que implementó lo que revisa
        // (VM-020). Es preferencia, no regla: si no hay otro, revisa el mismo.
        let mut reviewer_avoid: Option<String> = None;
        if task.spec.role == AgentRole::Reviewer
            && task.spec.plan_goal.is_some()
            && opts.preferred_provider.is_none()
        {
            for dep in &task.spec.depends_on {
                if let Ok(Some(prev)) = self.store.load_run(dep).await {
                    if let Some(p) = prev.task.last_provider {
                        reviewer_avoid = Some(p);
                        break;
                    }
                }
            }
        }
        // Rondas de seguimiento: el agente resuelve los "Pendientes" de su propio cierre.
        let mut followup_rounds: u32 = 0;
        let mut followup_pending: Option<Vec<String>> = None;
        let mut previous_pending: Vec<String> = Vec::new();
        // Monitor: veces que se relevó un agente atascado y el último motivo.
        let mut stuck_recoveries: u32 = 0;
        let mut last_stall: Option<String> = None;

        self.save_snapshot(
            &task,
            &opts,
            &last_summary,
            &last_response,
            &last_verification,
            &last_review,
            &stop_reason,
        )
        .await?;

        loop {
            if cancel.is_cancelled() {
                task.status = TaskStatus::Cancelled;
                stop_reason = Some("cancelled by user".into());
                break;
            }

            if let GuardrailVerdict::Stop { reason } =
                check_task_budget(&task, &self.config.guardrails)
            {
                warn!(task_id = %task.spec.id, %reason, "guardrail stopped task");
                task.status = TaskStatus::Blocked;
                stop_reason = Some(reason);
                break;
            }

            // Si todas las cuentas aptas están llenas (no en cooldown), se espera a que se libere
            // una en vez de dar la tarea por bloqueada.
            let mut waited = std::time::Duration::ZERO;
            let mut announced_full = false;
            let soft_avoid = if task.turns_used == 0 && exclude_next_provider.is_none() {
                reviewer_avoid.clone()
            } else {
                None
            };
            let chosen = loop {
                let mut chosen = self.pick_and_claim_with_reason(
                    &task,
                    Utc::now(),
                    opts.preferred_provider.as_deref(),
                    exclude_next_provider.as_deref().or(soft_avoid.as_deref()),
                );
                if chosen.is_none() && soft_avoid.is_some() {
                    chosen = self.pick_and_claim_with_reason(
                        &task,
                        Utc::now(),
                        opts.preferred_provider.as_deref(),
                        None,
                    );
                }
                let full = chosen.is_none()
                    && last_stall.is_none()
                    && self
                        .router
                        .lock()
                        .expect("router mutex")
                        .any_full(exclude_next_provider.as_deref());
                if !full || waited >= WAIT_FOR_PROVIDER_MAX || cancel.is_cancelled() {
                    break chosen;
                }
                if !announced_full {
                    announced_full = true;
                    let _ = events
                        .send(AgentEvent::OrchestratorNotice {
                            task_id: task.spec.id.clone(),
                            message: "⏳ todas las cuentas aptas están ocupadas; espero a que se libere una".into(),
                        })
                        .await;
                }
                tokio::select! {
                    _ = cancel.cancelled() => {}
                    _ = tokio::time::sleep(WAIT_FOR_PROVIDER_POLL) => {}
                }
                waited += WAIT_FOR_PROVIDER_POLL;
            };
            exclude_next_provider = None;
            let chosen_id = chosen.map(|(id, why)| {
                task.routing_log
                    .push(format!("turno {}: {id} ({why})", task.turns_used + 1));
                id
            });
            let Some(provider_id) = chosen_id else {
                if cancel.is_cancelled() {
                    task.status = TaskStatus::Cancelled;
                    stop_reason = Some("cancelled by user".into());
                    break;
                }
                task.status = TaskStatus::Blocked;
                stop_reason = Some(match &last_stall {
                    Some(stall) => {
                        format!("Monitor: {stall}; no hay otro proveedor disponible para relevarlo")
                    }
                    None => {
                        "ningún proveedor disponible (todos en cooldown, ocupados o deshabilitados)"
                            .into()
                    }
                });
                break;
            };

            let Some(adapter) = self.adapters.get(&provider_id).cloned() else {
                self.release_provider_success(&provider_id);
                task.status = TaskStatus::Failed;
                stop_reason = Some(format!("adapter '{provider_id}' not registered"));
                break;
            };

            if !providers_used.contains(&provider_id) {
                providers_used.push(provider_id.clone());
            }

            info!(task_id = %task.spec.id, provider = %provider_id, turn = task.turns_used + 1, "starting turn");
            task.assigned_provider = Some(provider_id.clone());
            task.last_provider = Some(provider_id.clone());
            task.turns_used += 1;
            task.updated_at = Utc::now();
            // Persist live provider assignment immediately so TUI & Pixel HQ show who is working.
            let _ = self
                .save_snapshot(
                    &task,
                    &opts,
                    &last_summary,
                    &last_response,
                    &last_verification,
                    &last_review,
                    &stop_reason,
                )
                .await;

            let base_prompt = if let Some(pending) = followup_pending.take() {
                format!(
                    "Continúa la tarea '{}' en este mismo worktree (el HandoffPacket resume lo hecho). \
                     Al cerrar dejaste estos pendientes; resuélvelos ahora, verificando con tests o build:\n{}\n\n\
                     Si alguno necesita una decisión o acción humana, no lo intentes: pásalo a \"Requiere tu OK\".",
                    task.spec.title,
                    pending
                        .iter()
                        .map(|p| format!("- {p}"))
                        .collect::<Vec<_>>()
                        .join("\n")
                )
            } else if current_handoff.is_some() {
                format!(
                    "Continúa la tarea '{}' a partir del HandoffPacket anterior y deja las verificaciones y revisiones en verde.",
                    task.spec.title
                )
            } else {
                task.spec.goal.clone()
            };

            let prompt = match (&task.spec.agent_name, &task.spec.agent_instructions) {
                (Some(name), Some(instr)) if !instr.trim().is_empty() => format!(
                    "## Agente Activo: {name}\n\n{instr}\n\n---\n\n## Solicitud del Usuario\n{base_prompt}"
                ),
                _ => base_prompt,
            };
            // Proveedores con subagentes nativos: se les indica cuándo delegar. No aplica al
            // planificador (sin worktree) ni a las tareas que ejecutan un OK puntual.
            let prompt = match self.config.providers.get(&provider_id) {
                Some(pcfg) if opts.use_worktree && task.spec.approved_actions.is_empty() => {
                    // Solo Claude Code toma los agentes de `.claude/agents/` como subagentes.
                    let agents_dir = (pcfg.kind == vaimaca_protocol::ProviderKind::ClaudeCodeCli
                        && worktree_path.join(".claude/agents").is_dir())
                    .then_some(".claude/agents/");
                    match vaimaca_adapters::subagent_guidance(pcfg, agents_dir) {
                        Some(guide) => format!("{prompt}{guide}"),
                        None => prompt,
                    }
                }
                _ => prompt,
            };
            // Lo que otros agentes o el humano dejaron en el Blackboard para esta tarea llega
            // solo, en cada turno: no depende de que el agente se acuerde de leerlo.
            let prompt = match self.store.sqlite().board_list_sync() {
                Ok(entries) => match vaimaca_mcp::notas_para_la_tarea(
                    &entries,
                    &task.spec.id,
                    &task.spec.owned_paths,
                ) {
                    Some(notas) => format!("{prompt}{notas}"),
                    None => prompt,
                },
                Err(err) => {
                    warn!(%err, task_id = %task.spec.id, "no se pudo leer el Blackboard para el prompt");
                    prompt
                }
            };
            // Tareas del DAG (con worktree): cierre con resultados, pendientes y próximos
            // pasos para el monitor. El planificador y las consultas sin worktree no lo llevan.
            let prompt = if opts.use_worktree {
                let reviewer_rule = if is_reviewer {
                    "\n\nEres revisor: no edites archivos del proyecto. Lo que haya que arreglar va en \
                     tu cierre como hallazgos (o en «Requiere tu OK» si es una decisión de producto); \
                     lo implementa otra tarea y lo revisa otra persona."
                } else {
                    ""
                };
                format!(
                    "{prompt}{reviewer_rule}\n\nReportes, notas o salidas que no van al repositorio: \
                     escríbelos en `$VAIMACA_ARTIFACTS` ({}), no en el worktree (un worktree sin cambios \
                     se borra al terminar).{}",
                    artifacts_dir.display(),
                    vaimaca_protocol::CLOSING_REPORT_INSTRUCTIONS
                )
            } else {
                prompt
            };

            let req = TurnRequest {
                task_id: task.spec.id.clone(),
                worktree_path: worktree_path.clone(),
                prompt,
                handoff: current_handoff.clone(),
                mcp_endpoint: opts.mcp_endpoint.clone(),
                max_steps: Some(self.config.guardrails.max_turns_per_task),
                complexity: task.spec.complexity,
                // Lo aprobado por el usuario (push, deploy...) necesita shell y git sin límites.
                permission: if task.spec.approved_actions.is_empty() {
                    self.config
                        .providers
                        .get(&provider_id)
                        .and_then(|p| p.permission_profile)
                } else {
                    Some(vaimaca_protocol::PermissionProfile::Full)
                },
                verify_commands: opts.verify_commands.clone(),
                env: task_env.clone(),
            };

            match self
                .execute_watched(adapter.as_ref(), req, &events, &cancel, &relay)
                .await
            {
                Ok(outcome) => {
                    last_stall = None;
                    self.release_provider_success(&provider_id);
                    self.record_turn_usage(
                        &provider_id,
                        outcome.input_tokens,
                        outcome.output_tokens,
                    );
                    last_summary = Some(outcome.summary.clone());
                    if !outcome.raw_output.trim().is_empty() {
                        last_response = Some(outcome.raw_output.clone());
                    }
                    decisions_log.push(format!("[{provider_id}] {}", outcome.summary));

                    // 1. Run verification commands inside the isolated worktree.
                    if !opts.verify_commands.is_empty() {
                        task.status = TaskStatus::Verifying;
                        let (ver, skipped) = run_verification_commands_with_env(
                            &worktree_path,
                            &opts.verify_commands,
                            &task_env,
                        )
                        .await;
                        for (cmd, why) in &skipped {
                            let note = format!(
                                "[verificación] `{cmd}` omitido: {why} (es un problema del comando, no del código)"
                            );
                            decisions_log.push(note.clone());
                            let _ = events
                                .send(AgentEvent::OrchestratorNotice {
                                    task_id: task.spec.id.clone(),
                                    message: note,
                                })
                                .await;
                        }
                        last_verification = Some(ver.clone());

                        if !ver.passed {
                            let err_summary = ver
                                .error_summary
                                .clone()
                                .unwrap_or_else(|| "verification command failed".into());
                            if loop_detector.observe_failure(
                                &err_summary,
                                self.config.guardrails.stall_repeat_limit,
                            ) {
                                task.status = TaskStatus::Blocked;
                                stop_reason = Some(format!(
                                    "LoopDetector detuvo la tarea tras {} fallos repetidos: {}",
                                    self.config.guardrails.stall_repeat_limit, err_summary
                                ));
                                break;
                            }

                            let files_touched = self
                                .git
                                .changed_files(&worktree_path, &opts.base_branch)
                                .await
                                .unwrap_or_default();

                            current_handoff = Some(HandoffBuilder::build(
                                &task,
                                "verification-fix",
                                &provider_id,
                                format!("Falló verificación `{}`", ver.last_command),
                                files_touched,
                                decisions_log.clone(),
                                Some(ver),
                                format!(
                                    "Corregir el fallo reportado por verificación: {err_summary}"
                                ),
                            ));
                            task.status = TaskStatus::Running;
                            continue;
                        }
                        loop_detector.reset();
                    }

                    // 2. Optional automatic Cross-Review by a different provider.
                    //    Skipped automatically when there are no file changes (Q&A / analysis tasks).
                    if opts.cross_review {
                        let diff_preview = self
                            .git
                            .full_diff(&worktree_path, &opts.base_branch, 24_000)
                            .await
                            .unwrap_or_default();

                        if diff_preview.trim().is_empty() {
                            decisions_log.push(
                                "[cross-review] omitido: sin cambios de archivos (consulta/análisis)"
                                    .into(),
                            );
                        } else {
                            task.status = TaskStatus::CrossReview;
                            match self
                                .run_cross_review(
                                    &task,
                                    &provider_id,
                                    &worktree_path,
                                    &diff_preview,
                                    last_response.as_deref(),
                                    &opts,
                                    &events,
                                    &cancel,
                                )
                                .await
                            {
                                Ok(Some(review)) => {
                                    if !providers_used.contains(&review.reviewer_provider) {
                                        providers_used.push(review.reviewer_provider.clone());
                                    }
                                    last_review = Some(review.clone());
                                    if !review.approved {
                                        consecutive_review_rejections += 1;
                                        let issues_text = if review.issues.is_empty() {
                                            review.summary.clone()
                                        } else {
                                            review.issues.join("; ")
                                        };
                                        decisions_log.push(format!(
                                            "[cross-review:{}] REJECTED: {}",
                                            review.reviewer_provider, issues_text
                                        ));

                                        let hit_consecutive = consecutive_review_rejections
                                            >= self.config.guardrails.stall_repeat_limit;
                                        let hit_same_error = loop_detector.observe_failure(
                                            &issues_text,
                                            self.config.guardrails.stall_repeat_limit,
                                        );
                                        if hit_consecutive || hit_same_error {
                                            task.status = TaskStatus::Blocked;
                                            stop_reason = Some(format!(
                                                "Cross-Review rechazó la tarea {} veces consecutivas: {}",
                                                consecutive_review_rejections, issues_text
                                            ));
                                            break;
                                        }

                                        let files_touched = self
                                            .git
                                            .changed_files(&worktree_path, &opts.base_branch)
                                            .await
                                            .unwrap_or_default();

                                        current_handoff = Some(HandoffBuilder::build(
                                            &task,
                                            "cross-review-fix",
                                            &review.reviewer_provider,
                                            format!(
                                                "Cross-Review solicitó cambios: {}",
                                                review.summary
                                            ),
                                            files_touched,
                                            decisions_log.clone(),
                                            last_verification.clone(),
                                            format!(
                                                "Resolver hallazgos del revisor: {issues_text}"
                                            ),
                                        ));
                                        task.status = TaskStatus::Running;
                                        continue;
                                    }
                                }
                                Ok(None) => {
                                    decisions_log.push(
                                        "[cross-review] omitido: no hubo un segundo proveedor disponible"
                                            .into(),
                                    );
                                }
                                Err(e) => {
                                    warn!(task_id = %task.spec.id, error = %e, "cross-review failed softly");
                                    decisions_log
                                        .push(format!("[cross-review] error no bloqueante: {e}"));
                                }
                            }
                        }
                    }

                    // 3. Seguimiento desatendido: si el cierre trae pendientes que un agente
                    //    puede resolver, se devuelven a la tarea antes de pedir aprobación.
                    //    Se corta si se agotan las rondas o si los pendientes no cambian.
                    // Un revisor no recibe sus hallazgos de vuelta para arreglarlos él mismo: se
                    // rompería la separación implementador/revisor (VM-016).
                    // Un turno que cierra "esperando el resultado de tsc/vitest…" dejó comandos
                    // en segundo plano que murieron con él (VM-019): se le devuelve como
                    // pendiente, también a un revisor (no es arreglar, es terminar de verificar).
                    let waiting_bg = opts.use_worktree
                        && last_response
                            .as_deref()
                            .is_some_and(ended_waiting_on_background);
                    if opts.use_worktree
                        && (!is_reviewer || waiting_bg)
                        && followup_rounds < self.config.guardrails.max_followup_rounds
                    {
                        let mut pending = if is_reviewer {
                            Vec::new()
                        } else {
                            last_response
                                .as_deref()
                                .and_then(vaimaca_protocol::parse_closing_report)
                                .map(|c| c.pending)
                                .unwrap_or_default()
                        };
                        if waiting_bg {
                            pending.insert(0, BACKGROUND_PENDING.to_string());
                        }
                        if !pending.is_empty() && pending != previous_pending {
                            followup_rounds += 1;
                            let joined = pending.join("; ");
                            decisions_log.push(format!(
                                "[seguimiento {followup_rounds}] pendientes devueltos al agente: {joined}"
                            ));
                            let _ = events
                                .send(AgentEvent::OrchestratorNotice {
                                    task_id: task.spec.id.clone(),
                                    message: format!(
                                        "{} pendientes: ronda de seguimiento {followup_rounds}/{}",
                                        pending.len(),
                                        self.config.guardrails.max_followup_rounds
                                    ),
                                })
                                .await;
                            let files_touched = self
                                .git
                                .changed_files(&worktree_path, &opts.base_branch)
                                .await
                                .unwrap_or_default();
                            current_handoff = Some(HandoffBuilder::build(
                                &task,
                                "followup",
                                &provider_id,
                                "El agente cerró con pendientes".to_string(),
                                files_touched,
                                decisions_log.clone(),
                                last_verification.clone(),
                                format!("Resolver los pendientes: {joined}"),
                            ));
                            followup_pending = Some(pending.clone());
                            previous_pending = pending;
                            task.status = TaskStatus::Running;
                            continue;
                        }
                    }

                    task.status = TaskStatus::AwaitingApproval;
                    break;
                }
                Err(AdapterError::Cancelled) if cancel.is_cancelled() => {
                    self.release_provider_success(&provider_id);
                    task.status = TaskStatus::Cancelled;
                    stop_reason = Some("cancelada por el usuario".into());
                    break;
                }
                Err(AdapterError::Stalled { message }) if message.starts_with(RELAY_PREFIX) => {
                    // Relevo pedido por el humano: no cuenta como atasco ni como fallo del proveedor.
                    self.release_provider_success(&provider_id);
                    decisions_log.push(format!("[relevo] {provider_id}: {message}"));
                    let _ = events
                        .send(AgentEvent::OrchestratorNotice {
                            task_id: task.spec.id.clone(),
                            message: format!("🔁 {message}: se pasa a otro proveedor"),
                        })
                        .await;
                    task.handoffs_used += 1;
                    exclude_next_provider = Some(provider_id.clone());
                    let files_touched = if opts.use_worktree {
                        self.git
                            .changed_files(&worktree_path, &opts.base_branch)
                            .await
                            .unwrap_or_default()
                    } else {
                        Vec::new()
                    };
                    let packet = HandoffBuilder::build(
                        &task,
                        "failover-resume",
                        &provider_id,
                        message.clone(),
                        files_touched,
                        decisions_log.clone(),
                        last_verification.clone(),
                        "Retomar la tarea en este worktree: el humano relevó al agente anterior. Revisar lo hecho y completar los criterios de aceptación.",
                    );
                    let _ = self
                        .store
                        .save_handoff(&task.spec.id, task.handoffs_used, &packet)
                        .await;
                    current_handoff = Some(packet);
                    continue;
                }
                Err(err) => {
                    warn!(task_id = %task.spec.id, provider = %provider_id, %err, "adapter turn failed");
                    self.record_provider_error(&provider_id, &err).await;

                    if let AdapterError::Stalled { message } = &err {
                        stuck_recoveries += 1;
                        let stall = format!("{provider_id} quedó atascado ({message})");
                        decisions_log.push(format!("[monitor] {stall}"));
                        let max = self.config.guardrails.watchdog.max_recoveries;
                        let _ = events
                            .send(AgentEvent::OrchestratorNotice {
                                task_id: task.spec.id.clone(),
                                message: if stuck_recoveries > max {
                                    format!("monitor: {stall}; se bloquea la tarea para revisión")
                                } else {
                                    format!(
                                        "monitor: {stall}; relevo {stuck_recoveries}/{max} a otro proveedor"
                                    )
                                },
                            })
                            .await;
                        if stuck_recoveries > max {
                            task.status = TaskStatus::Blocked;
                            stop_reason = Some(format!(
                                "Monitor: {stall}; ya se relevó {max} vez/veces sin éxito, requiere revisión humana"
                            ));
                            break;
                        }
                        last_stall = Some(stall);
                    }

                    if err.triggers_failover() {
                        task.handoffs_used += 1;
                        exclude_next_provider = Some(provider_id.clone());
                        let _ = events
                            .send(AgentEvent::QuotaWarning {
                                provider_id: provider_id.clone(),
                                message: format!(
                                    "{err} — derivando automáticamente a otro proveedor"
                                ),
                            })
                            .await;

                        let files_touched = if opts.use_worktree {
                            self.git
                                .changed_files(&worktree_path, &opts.base_branch)
                                .await
                                .unwrap_or_default()
                        } else {
                            Vec::new()
                        };

                        let has_prior_progress =
                            !decisions_log.is_empty() || !files_touched.is_empty();
                        let packet = HandoffBuilder::build(
                            &task,
                            if has_prior_progress {
                                "failover-resume"
                            } else {
                                "failover-fresh"
                            },
                            &provider_id,
                            err.to_string(),
                            files_touched,
                            decisions_log.clone(),
                            last_verification.clone(),
                            if has_prior_progress {
                                "Retomar la implementación en este worktree verificando los archivos ya modificados y completando los criterios de aceptación."
                            } else {
                                "Ejecutar la solicitud original desde cero (el proveedor anterior falló antes de producir cambios)."
                            },
                        );
                        let _ = self
                            .store
                            .save_handoff(&task.spec.id, task.handoffs_used, &packet)
                            .await;
                        // Only attach HandoffPacket + resume prompt when prior work exists;
                        // on a clean turn-1 quota failover, send the exact original prompt intact
                        // (crucial for read-only planners and Q&A tasks).
                        current_handoff = if has_prior_progress {
                            Some(
                                self.summarize_handoff(
                                    packet,
                                    &task,
                                    last_response.as_deref(),
                                    &provider_id,
                                    &worktree_path,
                                    &events,
                                    &cancel,
                                )
                                .await,
                            )
                        } else {
                            None
                        };
                        self.save_snapshot(
                            &task,
                            &opts,
                            &last_summary,
                            &last_response,
                            &last_verification,
                            &last_review,
                            &stop_reason,
                        )
                        .await?;
                        continue;
                    }

                    task.status = TaskStatus::Failed;
                    stop_reason = Some(err.to_string());
                    break;
                }
            }
        }

        // Tareas de solo lectura (revisiones, dictámenes, consultas): si el worktree no tiene
        // cambios no hay nada que aprobar ni mergear. Se limpia el worktree y la rama efímera
        // y la tarea se da por completada; la respuesta queda guardada en el snapshot.
        if task.status == TaskStatus::AwaitingApproval && opts.use_worktree {
            let sin_cambios = matches!(
                self.git.changed_files(&worktree_path, &opts.base_branch).await,
                Ok(files) if files.is_empty()
            );
            // Un implementador que termina sin tocar nada no completó su tarea (p. ej. quedó
            // bloqueado por una base equivocada): no se lo da por mergeado. Solo en planes: un
            // `vaimaca run` suelto con rol implementer puede ser una consulta.
            if sin_cambios
                && task.spec.role == AgentRole::Implementer
                && task.spec.plan_goal.is_some()
                && task.spec.approved_actions.is_empty()
            {
                task.status = TaskStatus::Blocked;
                stop_reason = Some(
                    "sin cambios: el implementador no modificó archivos; revise su respuesta antes de seguir".into(),
                );
            } else if sin_cambios {
                let rescued = self
                    .rescue_loose_files(&worktree_path, &artifacts_dir)
                    .await;
                match self.git.remove_worktree(&task.spec.id, true).await {
                    Ok(()) => {
                        task.status = TaskStatus::Merged;
                        task.worktree_path = None;
                        stop_reason = Some(if rescued.is_empty() {
                            "sin cambios: worktree limpiado automáticamente".into()
                        } else {
                            format!(
                                "sin cambios: worktree limpiado; {} archivo(s) sin versionar copiados a {}",
                                rescued.len(),
                                artifacts_dir.display()
                            )
                        });
                    }
                    Err(err) => {
                        warn!(task_id = %task.spec.id, %err, "no se pudo limpiar el worktree sin cambios");
                    }
                }
            }
        }

        // Cerró esperando resultados que nadie vio terminar y ya no quedan rondas: no se
        // mergea a ciegas (VM-019).
        if task.status == TaskStatus::AwaitingApproval
            && opts.use_worktree
            && last_response
                .as_deref()
                .is_some_and(ended_waiting_on_background)
        {
            task.status = TaskStatus::Blocked;
            stop_reason = Some(
                "cerró el turno esperando resultados de comandos o subagentes en segundo plano que no terminaron (la entrega puede estar incompleta); verifíquelos antes de mergear".into(),
            );
        }

        // Archivos fuera de `owned_paths` (VM-020): aviso siempre; si son de otra tarea del
        // mismo plan, se bloquea para no pisar su trabajo con un merge automático.
        if task.status == TaskStatus::AwaitingApproval
            && opts.use_worktree
            && !task.spec.owned_paths.is_empty()
        {
            let changed = self
                .git
                .changed_files(&worktree_path, &opts.base_branch)
                .await
                .unwrap_or_default();
            let outside: Vec<String> = changed
                .into_iter()
                .filter(|f| !task.spec.owned_paths.iter().any(|p| path_owned_by(f, p)))
                .collect();
            if !outside.is_empty() {
                let others = self.paths_of_other_plan_tasks(&task.spec).await;
                let stolen: Vec<String> = outside
                    .iter()
                    .filter(|f| others.iter().any(|(_, p)| path_owned_by(f, p)))
                    .map(|f| {
                        let owner = others
                            .iter()
                            .find(|(_, p)| path_owned_by(f, p))
                            .map(|(id, _)| id.as_str())
                            .unwrap_or("?");
                        format!("{f} (de `{owner}`)")
                    })
                    .collect();
                let list = |v: &[String]| v.iter().take(6).cloned().collect::<Vec<_>>().join(", ");
                let note = if stolen.is_empty() {
                    format!("tocó archivos fuera de sus rutas: {}", list(&outside))
                } else {
                    task.status = TaskStatus::Blocked;
                    format!(
                        "tocó archivos de otras tareas del plan: {}; revise el diff y mergee a mano con `vaimaca merge {}`",
                        list(&stolen),
                        task.spec.id
                    )
                };
                let _ = events
                    .send(AgentEvent::OrchestratorNotice {
                        task_id: task.spec.id.clone(),
                        message: format!("⚠ {note}"),
                    })
                    .await;
                stop_reason = Some(match stop_reason.take() {
                    Some(prev) => format!("{prev} · {note}"),
                    None => note,
                });
            }
        }

        if task.status == TaskStatus::AwaitingApproval
            && opts.auto_merge
            && opts.use_worktree
            && !self.config.project.require_human_merge_approval
        {
            let msg = format!("feat(vaimaca): {}", task.spec.title);
            match self
                .git
                .merge_task(&task.spec.id, &opts.base_branch, &msg)
                .await
            {
                Ok(()) => {
                    task.status = TaskStatus::Merged;
                    task.worktree_path = None;
                }
                // La tarea terminó bien: queda esperando un merge manual en vez de perderse.
                Err(e) => {
                    let note = format!("auto-merge no se pudo hacer: {e}");
                    let _ = events
                        .send(AgentEvent::OrchestratorNotice {
                            task_id: task.spec.id.clone(),
                            message: note.clone(),
                        })
                        .await;
                    stop_reason = Some(note);
                }
            }
        }

        task.updated_at = Utc::now();
        let persisted = self
            .save_snapshot(
                &task,
                &opts,
                &last_summary,
                &last_response,
                &last_verification,
                &last_review,
                &stop_reason,
            )
            .await?;

        Ok(RunOutcome {
            persisted,
            worktree_path,
            providers_used,
        })
    }

    #[allow(clippy::too_many_arguments)]
    async fn run_cross_review(
        &self,
        task: &TaskRecord,
        author_provider: &str,
        worktree_path: &Path,
        diff: &str,
        agent_response: Option<&str>,
        opts: &RunOptions,
        events: &mpsc::Sender<AgentEvent>,
        cancel: &CancellationToken,
    ) -> Result<Option<ReviewOutcome>> {
        let exclude = if self.config.routing.cross_review_require_different_provider {
            Some(author_provider)
        } else {
            None
        };

        let mut review_task = task.clone();
        review_task.spec.role = AgentRole::Reviewer;
        review_task.last_provider = None;

        let Some(reviewer_id) =
            self.pick_and_claim_provider(&review_task, Utc::now(), None, exclude)
        else {
            return Ok(None);
        };

        let Some(adapter) = self.adapters.get(&reviewer_id).cloned() else {
            self.release_provider_success(&reviewer_id);
            return Ok(None);
        };

        let prompt = build_cross_review_prompt(task, author_provider, diff, agent_response);
        let req = TurnRequest {
            task_id: task.spec.id.clone(),
            worktree_path: worktree_path.to_path_buf(),
            prompt,
            handoff: None,
            mcp_endpoint: opts.mcp_endpoint.clone(),
            max_steps: Some(3),
            ..Default::default()
        };

        match adapter
            .execute_turn(req, events.clone(), cancel.clone())
            .await
        {
            Ok(outcome) => {
                self.release_provider_success(&reviewer_id);
                Ok(Some(parse_review_response(
                    &reviewer_id,
                    &outcome.raw_output,
                )))
            }
            Err(err) => {
                self.record_provider_error(&reviewer_id, &err).await;
                Err(anyhow!("reviewer '{reviewer_id}' failed: {err}"))
            }
        }
    }

    /// Approves and merges a completed task's worktree back into its base branch.
    fn ensure_not_running_elsewhere(&self, task_id: &str) -> Result<()> {
        if let Some(h) = self.store.sqlite().claim_holder(task_id)? {
            bail!("la tarea '{task_id}' está en ejecución ahora (ejecución {h}); espere a que termine");
        }
        Ok(())
    }

    pub async fn merge_persisted_task(&self, task_id: &str) -> Result<PersistedRun> {
        self.ensure_not_running_elsewhere(task_id)?;
        let mut run = self
            .store
            .load_run(task_id)
            .await?
            .ok_or_else(|| anyhow!("no se encontró ninguna tarea con id '{task_id}'"))?;

        if !run.use_worktree {
            bail!("la tarea '{task_id}' se ejecutó sin worktree (--no-worktree)");
        }
        if run.task.status == TaskStatus::Merged {
            return Ok(run);
        }

        let commit_msg = format!("feat(vaimaca): {}", run.task.spec.title);
        self.git
            .merge_task(task_id, &run.base_branch, &commit_msg)
            .await
            .map_err(|e| anyhow!("error al hacer merge de '{task_id}': {e}"))?;

        run.task.status = TaskStatus::Merged;
        run.task.worktree_path = None;
        run.updated_at = Utc::now();
        self.store.save_run(&run).await?;
        Ok(run)
    }

    /// Discards a task's worktree and marks it Cancelled.
    pub async fn discard_persisted_task(&self, task_id: &str) -> Result<PersistedRun> {
        self.ensure_not_running_elsewhere(task_id)?;
        let mut run = self
            .store
            .load_run(task_id)
            .await?
            .ok_or_else(|| anyhow!("no se encontró ninguna tarea con id '{task_id}'"))?;

        if run.use_worktree {
            self.git
                .remove_worktree(task_id, true)
                .await
                .map_err(|e| anyhow!("error al eliminar worktree '{task_id}': {e}"))?;
        }

        run.task.status = TaskStatus::Cancelled;
        run.task.worktree_path = None;
        run.stop_reason = Some("descartada por el usuario".into());
        run.updated_at = Utc::now();
        self.store.save_run(&run).await?;
        Ok(run)
    }

    fn pick_and_claim_provider(
        &self,
        task: &TaskRecord,
        now: chrono::DateTime<Utc>,
        preferred: Option<&str>,
        exclude: Option<&str>,
    ) -> Option<String> {
        self.pick_and_claim_with_reason(task, now, preferred, exclude)
            .map(|(id, _)| id)
    }

    /// Igual que `pick_and_claim_provider`, pero devuelve también la explicación del router.
    fn pick_and_claim_with_reason(
        &self,
        task: &TaskRecord,
        now: chrono::DateTime<Utc>,
        preferred: Option<&str>,
        exclude: Option<&str>,
    ) -> Option<(String, String)> {
        self.sync_router_with_ledger(now);
        let mut router = self.router.lock().expect("router mutex");
        let chosen = if let Some(pref) = preferred {
            router.refresh_cooldowns(now);
            let pref_ready = router
                .slot(pref)
                .map(|s| {
                    Some(pref) != exclude
                        && matches!(s.state, vaimaca_protocol::ProviderState::Ready)
                })
                .unwrap_or(false);
            if pref_ready {
                Some((
                    pref.to_string(),
                    "proveedor forzado por el usuario".to_string(),
                ))
            } else {
                router
                    .select_for_task(task, now, exclude)
                    .map(|d| (d.provider_id, d.rationale))
            }
        } else {
            router
                .select_for_task(task, now, exclude)
                .map(|d| (d.provider_id, d.rationale))
        };

        if let Some((pid, _)) = &chosen {
            router.mark_busy(pid, &task.spec.id, now);
        }
        drop(router);
        if let Some((pid, _)) = &chosen {
            self.publish_load(pid);
        }
        chosen
    }

    fn release_provider_success(&self, provider_id: &str) {
        self.router
            .lock()
            .expect("router mutex")
            .mark_turn_success(provider_id);
        self.publish_load(provider_id);
    }

    /// Publica en el registro global cuántas tareas corre este proceso en la cuenta, para que
    /// los demás procesos de Vaimaca la vean ocupada (ver `max_concurrent`).
    fn publish_load(&self, provider_id: &str) {
        let (Some(ledger), Some(pcfg)) = (&self.ledger, self.config.providers.get(provider_id))
        else {
            return;
        };
        let active = self
            .router
            .lock()
            .expect("router mutex")
            .slot(provider_id)
            .map(|s| s.active)
            .unwrap_or(0);
        if let Err(err) = ledger.set_lease(&pcfg.account_key(), active) {
            warn!(%err, provider = provider_id, "no se pudo publicar la ocupación de la cuenta");
        }
    }

    /// Si hay un proveedor con rol `handoff-summarizer` disponible (típicamente local o gratis),
    /// le pide que comprima el estado antes de entregarlo al siguiente proveedor. Así el
    /// proveedor caro recibe un paquete corto. Si no hay ninguno o falla, el paquete sigue igual.
    #[allow(clippy::too_many_arguments)]
    async fn summarize_handoff(
        &self,
        mut packet: HandoffPacket,
        task: &TaskRecord,
        last_response: Option<&str>,
        failing_provider: &str,
        worktree_path: &Path,
        events: &mpsc::Sender<AgentEvent>,
        cancel: &CancellationToken,
    ) -> HandoffPacket {
        let mut probe = task.clone();
        probe.spec.role = AgentRole::HandoffSummarizer;
        probe.last_provider = None;
        let Some(sid) =
            self.pick_and_claim_provider(&probe, Utc::now(), None, Some(failing_provider))
        else {
            return packet;
        };
        let is_summarizer = self
            .config
            .providers
            .get(&sid)
            .map(|p| p.roles.contains(&AgentRole::HandoffSummarizer))
            .unwrap_or(false);
        let Some(adapter) = self.adapters.get(&sid).cloned().filter(|_| is_summarizer) else {
            self.router
                .lock()
                .expect("router mutex")
                .release_without_turn(&sid);
            self.publish_load(&sid);
            return packet;
        };

        let tail: String = last_response
            .unwrap_or("")
            .chars()
            .rev()
            .take(12_000)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect();
        let prompt = format!(
            "Resume para otro agente de código el estado de esta tarea, en español, en 12 viñetas o menos. \
             Incluye solo: qué se hizo, qué decisiones se tomaron, qué falta y el próximo paso concreto. \
             No inventes nada que no esté abajo y no edites archivos.\n\n{}\n\n### Última respuesta del agente anterior\n{}",
            packet.to_prompt_markdown(),
            tail
        );
        let req = TurnRequest {
            task_id: format!("{}-handoff", task.spec.id),
            worktree_path: worktree_path.to_path_buf(),
            prompt,
            max_steps: Some(1),
            complexity: Some(vaimaca_protocol::Complexity::Low),
            permission: Some(vaimaca_protocol::PermissionProfile::ReadOnly),
            ..Default::default()
        };
        match adapter
            .execute_turn(req, events.clone(), cancel.clone())
            .await
        {
            Ok(out) => {
                self.release_provider_success(&sid);
                self.record_turn_usage(&sid, out.input_tokens, out.output_tokens);
                let text = if out.raw_output.trim().is_empty() {
                    out.summary
                } else {
                    out.raw_output
                };
                let text: String = text.chars().take(4_000).collect();
                if !text.trim().is_empty() {
                    packet.summary = Some(format!("({sid}) {}", text.trim()));
                    // Con resumen, alcanza con las últimas decisiones crudas.
                    let keep = packet.decisions_log.len().saturating_sub(3);
                    packet.decisions_log.drain(..keep);
                }
            }
            Err(err) => {
                warn!(provider = %sid, %err, "el resumidor de handoff falló; se usa el paquete determinista");
                self.record_provider_error(&sid, &err).await;
            }
        }
        packet
    }

    /// Registra un turno exitoso en el registro global (alimenta presupuestos y el panel de ahorro).
    fn record_turn_usage(&self, provider_id: &str, input: Option<u64>, output: Option<u64>) {
        let (Some(ledger), Some(pcfg)) = (&self.ledger, self.config.providers.get(provider_id))
        else {
            return;
        };
        let key = pcfg.account_key();
        let _ = ledger.record_turn(
            &key,
            provider_id,
            pcfg.tier(),
            input.unwrap_or(0),
            output.unwrap_or(0),
        );
        // Si respondió, cualquier cooldown guardado para esa cuenta ya no aplica.
        let _ = ledger.clear_cooldown(&key);
    }

    async fn record_provider_error(&self, provider_id: &str, err: &AdapterError) {
        let cooldown = {
            let mut router = self.router.lock().expect("router mutex");
            router.record_error(provider_id, err, Utc::now());
            drop(router);
            self.publish_load(provider_id);
            let router = self.router.lock().expect("router mutex");
            match router.slot(provider_id).map(|s| s.state.clone()) {
                Some(vaimaca_protocol::ProviderState::Cooldown {
                    until,
                    scope,
                    reason,
                }) => Some((until, scope, reason)),
                _ => None,
            }
        };
        if let (
            AdapterError::QuotaExceeded { .. },
            Some((until, scope, reason)),
            Some(ledger),
            Some(pcfg),
        ) = (
            err,
            cooldown,
            &self.ledger,
            self.config.providers.get(provider_id),
        ) {
            let _ = ledger.record_cooldown(&pcfg.account_key(), until, scope, &reason);
        }
        if let AdapterError::QuotaExceeded { scope, message, .. } = err {
            let _ = self
                .store
                .record_quota_event(provider_id, &format!("{scope:?}"), message)
                .await;
        }
    }

    /// Ejecuta un turno bajo el monitor de agentes atascados: reenvía los eventos del agente,
    /// avisa a mitad del umbral de inactividad y, si el agente queda colgado, en bucle o
    /// excede la duración máxima del turno, cancela solo ese turno y devuelve
    /// `AdapterError::Stalled` para que el runner lo releve o bloquee la tarea.
    async fn execute_watched(
        &self,
        adapter: &dyn AgentAdapter,
        req: TurnRequest,
        events: &mpsc::Sender<AgentEvent>,
        cancel: &CancellationToken,
        relay: &tokio::sync::Notify,
    ) -> Result<TurnOutcome, AdapterError> {
        let cfg = self.config.guardrails.watchdog.clone();
        let task_id = req.task_id.clone();
        let turn_cancel = cancel.child_token();
        let (tx, mut rx) = mpsc::channel::<AgentEvent>(256);
        let mut ticker = tokio::time::interval(TurnWatchdog::tick_interval(&cfg));
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        ticker.tick().await;
        let mut watchdog = TurnWatchdog::new(cfg, Utc::now());
        let mut stalled: Option<String> = None;
        let mut announced_wait = false;

        let turn = adapter.execute_turn(req, tx, turn_cancel.clone());
        tokio::pin!(turn);
        let result = loop {
            tokio::select! {
                res = &mut turn => break res,
                Some(ev) = rx.recv() => {
                    watchdog.observe(&ev, Utc::now());
                    let _ = events.send(ev).await;
                }
                _ = relay.notified(), if stalled.is_none() => {
                    stalled = Some(format!("{RELAY_PREFIX} (el humano lo pidió)"));
                    turn_cancel.cancel();
                }
                _ = ticker.tick(), if stalled.is_none() => {
                    // Esperando que el humano apruebe un permiso: no está colgado.
                    let store = self.store.sqlite().clone();
                    let tid = task_id.clone();
                    let waiting = tokio::task::spawn_blocking(move || store.permission_pending_for(&tid))
                        .await
                        .unwrap_or(false);
                    if waiting {
                        watchdog.touch(Utc::now());
                        if !announced_wait {
                            announced_wait = true;
                            let _ = events
                                .send(AgentEvent::OrchestratorNotice {
                                    task_id: task_id.clone(),
                                    message: "🔐 esperando su aprobación de un permiso".into(),
                                })
                                .await;
                        }
                    } else {
                        announced_wait = false;
                    }
                    match watchdog.check(Utc::now()) {
                        WatchdogVerdict::Healthy => {}
                        WatchdogVerdict::Warn { message } => {
                            let _ = events
                                .send(AgentEvent::OrchestratorNotice {
                                    task_id: task_id.clone(),
                                    message,
                                })
                                .await;
                        }
                        WatchdogVerdict::Stuck { kind, reason } => {
                            warn!(task_id = %task_id, %reason, "watchdog cancela el turno");
                            stalled = Some(format!("{}: {reason}", kind.label()));
                            turn_cancel.cancel();
                        }
                    }
                }
            }
        };
        while let Ok(ev) = rx.try_recv() {
            let _ = events.send(ev).await;
        }
        match (result, stalled) {
            // El usuario canceló: se respeta como cancelación normal.
            (Err(AdapterError::Cancelled), _) if cancel.is_cancelled() => {
                Err(AdapterError::Cancelled)
            }
            (Err(_), Some(message)) => Err(AdapterError::Stalled { message }),
            (other, _) => other,
        }
    }

    /// `owned_paths` de las demás tareas del mismo plan, con su id.
    async fn paths_of_other_plan_tasks(&self, spec: &TaskSpec) -> Vec<(String, String)> {
        let Some(goal) = &spec.plan_goal else {
            return Vec::new();
        };
        self.store
            .list_runs()
            .await
            .unwrap_or_default()
            .into_iter()
            .filter(|r| r.task.spec.id != spec.id && r.task.spec.plan_goal.as_ref() == Some(goal))
            .flat_map(|r| {
                let id = r.task.spec.id.clone();
                r.task
                    .spec
                    .owned_paths
                    .into_iter()
                    .map(move |p| (id.clone(), p))
            })
            .collect()
    }

    /// Deja listo un worktree recién creado: copia/enlaza lo ignorado que el build necesita
    /// (`[worktree]`) y avisa si la base está detrás de su upstream. Devuelve los avisos.
    async fn prepare_worktree(&self, wt: &Path, base_branch: &str) -> Vec<String> {
        let mut notices = Vec::new();
        let root = self.git.repo_root();
        let wcfg = &self.config.worktree;
        for (rel, link) in wcfg
            .copy
            .iter()
            .map(|r| (r, false))
            .chain(wcfg.symlink.iter().map(|r| (r, true)))
        {
            let rel_path = Path::new(rel.trim_start_matches("./"));
            if rel_path.is_absolute()
                || rel_path
                    .components()
                    .any(|c| c == std::path::Component::ParentDir)
            {
                notices.push(format!(
                    "[worktree] `{rel}` ignorado: debe ser una ruta relativa dentro del repo"
                ));
                continue;
            }
            let (src, dst) = (root.join(rel_path), wt.join(rel_path));
            if !src.exists() || dst.exists() || dst.symlink_metadata().is_ok() {
                continue;
            }
            if let Some(parent) = dst.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            let res = if link {
                #[cfg(unix)]
                {
                    std::os::unix::fs::symlink(&src, &dst)
                }
                #[cfg(not(unix))]
                {
                    copy_recursive(&src, &dst)
                }
            } else {
                copy_recursive(&src, &dst)
            };
            if let Err(err) = res {
                notices.push(format!("[worktree] no se pudo preparar `{rel}`: {err}"));
            }
        }
        if let Some(n) = self
            .git
            .behind_upstream(base_branch)
            .await
            .filter(|n| *n > 0)
        {
            notices.push(format!(
                "⚠ la base `{base_branch}` está {n} commit(s) detrás de su upstream; la tarea parte de código viejo (haga `git pull` en la base)"
            ));
        }
        notices
    }

    /// Copia al directorio de artefactos lo que la tarea dejó sin versionar (reportes, notas)
    /// antes de borrar un worktree sin cambios. Tope: 50 archivos y 5 MB.
    async fn rescue_loose_files(&self, wt: &Path, dest: &Path) -> Vec<String> {
        let mut rescued = Vec::new();
        let mut budget: u64 = 5 * 1024 * 1024;
        for rel in self.git.loose_files(wt).await.into_iter().take(50) {
            let src = wt.join(rel.trim_end_matches('/'));
            let size = dir_size(&src);
            if size > budget {
                continue;
            }
            let dst = dest.join(rel.trim_end_matches('/'));
            if let Some(parent) = dst.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            if copy_recursive(&src, &dst).is_ok() {
                budget -= size;
                rescued.push(rel);
            }
        }
        rescued
    }

    #[allow(clippy::too_many_arguments)]
    async fn save_snapshot(
        &self,
        task: &TaskRecord,
        opts: &RunOptions,
        last_summary: &Option<String>,
        last_response: &Option<String>,
        last_verification: &Option<VerificationStatus>,
        last_review: &Option<ReviewOutcome>,
        stop_reason: &Option<String>,
    ) -> Result<PersistedRun> {
        let persisted = PersistedRun {
            task: task.clone(),
            base_branch: opts.base_branch.clone(),
            use_worktree: opts.use_worktree,
            last_summary: last_summary.clone(),
            last_response: last_response.clone(),
            last_verification: last_verification.clone(),
            last_review: last_review.clone(),
            handoff_count: task.handoffs_used,
            stop_reason: stop_reason.clone(),
            updated_at: Utc::now(),
        };
        self.store.save_run(&persisted).await?;
        Ok(persisted)
    }
}

/// Pendiente que se devuelve al agente que cerró esperando comandos en segundo plano.
const BACKGROUND_PENDING: &str = "Tu turno terminó esperando resultados de comandos o subagentes en segundo plano (tests, build, lint, un subagente) que murieron al cerrarse el turno: rehaz en primer plano lo que no terminó (revisa `git status` para ver qué dejó a medias el subagente), espera a que termine y reporta su resultado";

/// ¿El agente cerró diciendo que esperaba resultados de algo que lanzó en segundo plano?
/// Mira el final de la respuesta, en español e inglés.
pub fn ended_waiting_on_background(response: &str) -> bool {
    let tail: String = response
        .chars()
        .rev()
        .take(700)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect::<String>()
        .to_lowercase();
    [
        "esperando el resultado",
        "esperando los resultados",
        "esperando resultado",
        "esperando a que termine",
        "esperando que termine",
        "quedan corriendo en segundo plano",
        "corriendo en segundo plano",
        "waiting for the result",
        "waiting for results",
        "waiting for the background",
        "running in the background",
        "still running in background",
    ]
    .iter()
    .any(|p| tail.contains(p))
        || waiting_on_subagent(&tail)
}

/// Una frase del cierre dice que un subagente sigue trabajando ("solo falta el subagente de
/// backend", "the only thing left is the backend subagent") (VM-027).
fn waiting_on_subagent(tail: &str) -> bool {
    const PENDING: [&str; 9] = [
        "falta",
        "esperando",
        "esperar",
        "sigue",
        "pendiente",
        "left",
        "waiting",
        "still",
        "pending",
    ];
    tail.split(['.', '\n', ';'])
        .any(|s| s.contains("subagent") && PENDING.iter().any(|w| s.contains(w)))
}

/// ¿El archivo `file` (relativo al repo) cae dentro del patrón de `owned_paths`?
pub fn path_owned_by(file: &str, pattern: &str) -> bool {
    let pat = pattern.trim().trim_start_matches("./");
    let base = pat.trim_end_matches("/**").trim_end_matches("**");
    if base.is_empty() {
        return true;
    }
    if let Some(prefix) = base.strip_suffix('*').filter(|p| !p.contains('*')) {
        return file.starts_with(prefix);
    }
    if pat.contains('*') {
        return glob_match(pat.as_bytes(), file.as_bytes());
    }
    let base = base.trim_end_matches('/');
    file == base || file.starts_with(&format!("{base}/"))
}

/// Glob mínimo: `*` no cruza `/`; `**` sí (y `**/` también vale por cero directorios).
fn glob_match(pat: &[u8], s: &[u8]) -> bool {
    if pat.starts_with(b"**") {
        let rest = &pat[2..];
        if let Some(after) = rest.strip_prefix(b"/") {
            if glob_match(after, s) {
                return true;
            }
        }
        return (0..=s.len()).any(|i| glob_match(rest, &s[i..]));
    }
    match pat.first() {
        None => s.is_empty(),
        Some(b'*') => (0..=s.len())
            .take_while(|&i| i == 0 || s[i - 1] != b'/')
            .any(|i| glob_match(&pat[1..], &s[i..])),
        Some(&c) => s.first() == Some(&c) && glob_match(&pat[1..], &s[1..]),
    }
}

/// Nombre del registro de eventos de una tarea dentro de `.vaimaca/runs/<id>/`.
pub const EVENT_LOG_FILE: &str = "events.jsonl";
/// Tope del registro: si lo supera al arrancar una ejecución, se empieza de nuevo.
const EVENT_LOG_MAX_BYTES: u64 = 16 * 1024 * 1024;

/// Una línea de `events.jsonl`: quién la escribió (para que la TUI no repita sus propios
/// eventos) y el evento.
#[derive(Debug, serde::Serialize, serde::Deserialize)]
pub struct LoggedEvent {
    pub holder: String,
    pub ev: AgentEvent,
}

/// Reenvía los eventos a `downstream` y los agrega a `<dir>/events.jsonl`. Termina cuando se
/// sueltan todos los emisores del canal devuelto.
fn spawn_event_log(
    dir: PathBuf,
    holder: String,
    downstream: mpsc::Sender<AgentEvent>,
) -> (mpsc::Sender<AgentEvent>, tokio::task::JoinHandle<()>) {
    let (tx, mut rx) = mpsc::channel::<AgentEvent>(256);
    let handle = tokio::spawn(async move {
        use std::io::Write;
        let path = dir.join(EVENT_LOG_FILE);
        let mut file = std::fs::create_dir_all(&dir).ok().and_then(|_| {
            if std::fs::metadata(&path)
                .map(|m| m.len() > EVENT_LOG_MAX_BYTES)
                .unwrap_or(false)
            {
                let _ = std::fs::remove_file(&path);
            }
            std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(&path)
                .ok()
        });
        while let Some(ev) = rx.recv().await {
            if let Some(f) = file.as_mut() {
                let line = LoggedEvent {
                    holder: holder.clone(),
                    ev: ev.clone(),
                };
                if let Ok(json) = serde_json::to_string(&line) {
                    if writeln!(f, "{json}").is_err() {
                        file = None;
                    }
                }
            }
            let _ = downstream.send(ev).await;
        }
    });
    (tx, handle)
}

fn copy_recursive(src: &Path, dst: &Path) -> std::io::Result<()> {
    let meta = std::fs::symlink_metadata(src)?;
    if meta.is_dir() {
        std::fs::create_dir_all(dst)?;
        for entry in std::fs::read_dir(src)? {
            let entry = entry?;
            copy_recursive(&entry.path(), &dst.join(entry.file_name()))?;
        }
        Ok(())
    } else {
        std::fs::copy(src, dst).map(|_| ())
    }
}

fn dir_size(p: &Path) -> u64 {
    match std::fs::symlink_metadata(p) {
        Ok(m) if m.is_dir() => std::fs::read_dir(p)
            .map(|rd| rd.flatten().map(|e| dir_size(&e.path())).sum())
            .unwrap_or(0),
        Ok(m) => m.len(),
        Err(_) => 0,
    }
}

/// Runs shell verification commands sequentially inside `worktree_path`, stopping on first failure.
pub async fn run_verification_commands(
    worktree_path: &Path,
    commands: &[String],
) -> VerificationStatus {
    run_verification_commands_with_env(worktree_path, commands, &[])
        .await
        .0
}

/// Como [`run_verification_commands`], con el entorno del proyecto. Un comando que el shell
/// no encuentra (exit 127, "orden no encontrada") no es un fallo del código sino del
/// verificador: se omite y se devuelve aparte, para no mandar al agente a "arreglarlo" ni
/// alimentar al `LoopDetector` (VM-014).
pub async fn run_verification_commands_with_env(
    worktree_path: &Path,
    commands: &[String],
    env: &[(String, String)],
) -> (VerificationStatus, Vec<(String, String)>) {
    let mut skipped = Vec::new();
    for cmd_str in commands {
        let output = Command::new("sh")
            .args(["-c", cmd_str])
            .current_dir(worktree_path)
            .envs(env.iter().map(|(k, v)| (k.as_str(), v.as_str())))
            .output()
            .await;

        match output {
            Ok(out) if out.status.success() => continue,
            Ok(out) if out.status.code() == Some(127) => {
                let stderr = String::from_utf8_lossy(&out.stderr);
                let why: String = stderr
                    .lines()
                    .map(str::trim)
                    .find(|l| !l.is_empty())
                    .unwrap_or("comando no encontrado")
                    .chars()
                    .take(160)
                    .collect();
                skipped.push((cmd_str.clone(), why));
                continue;
            }
            Ok(out) => {
                let stderr = String::from_utf8_lossy(&out.stderr);
                let stdout = String::from_utf8_lossy(&out.stdout);
                let combined = format!("{stderr}\n{stdout}");
                let summary: String = combined
                    .lines()
                    .map(str::trim)
                    .filter(|l| !l.is_empty())
                    .take(3)
                    .collect::<Vec<_>>()
                    .join(" | ")
                    .chars()
                    .take(240)
                    .collect();
                let summary = if summary.is_empty() {
                    format!("exit code {:?}", out.status.code())
                } else {
                    summary
                };
                let hash = format!("{:016x}", LoopDetector::hash_error(&summary));
                return (
                    VerificationStatus {
                        last_command: cmd_str.clone(),
                        passed: false,
                        error_summary: Some(summary),
                        error_hash: Some(hash),
                        ran_at: Utc::now(),
                    },
                    skipped,
                );
            }
            Err(e) => {
                let summary = format!("failed to spawn verification command: {e}");
                let hash = format!("{:016x}", LoopDetector::hash_error(&summary));
                return (
                    VerificationStatus {
                        last_command: cmd_str.clone(),
                        passed: false,
                        error_summary: Some(summary),
                        error_hash: Some(hash),
                        ran_at: Utc::now(),
                    },
                    skipped,
                );
            }
        }
    }

    (
        VerificationStatus {
            last_command: commands.join(" && "),
            passed: true,
            error_summary: None,
            error_hash: None,
            ran_at: Utc::now(),
        },
        skipped,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detecta_cierres_que_esperan_comandos_en_segundo_plano() {
        assert!(ended_waiting_on_background(
            "Listo el cambio.\nEsperando el resultado de `tsc`, `lint`, `vitest` y `build`."
        ));
        assert!(!ended_waiting_on_background(
            "## Resultados\n- tsc, lint y vitest en verde (412 tests)"
        ));
        // VM-027: cierres reales con un subagente todavía trabajando.
        assert!(ended_waiting_on_background(
            "Frontend OK: the 2 failures were load timeouts and pass when rerun (39/39). The only thing left is the backend subagent."
        ));
        assert!(ended_waiting_on_background(
            "Commiteé el frontend. Solo falta el subagente de backend."
        ));
        assert!(ended_waiting_on_background(
            "Sigo esperando al subagente de backend antes de cerrar."
        ));
        assert!(!ended_waiting_on_background(
            "## Resultados\n- El subagente de backend terminó y verifiqué su cambio (2279 tests OK)."
        ));
    }

    #[test]
    fn owned_paths_por_prefijo_y_glob() {
        assert!(path_owned_by(
            "acme/dashboard/backend/src/A.java",
            "acme/dashboard/backend/**"
        ));
        assert!(!path_owned_by(
            "acme/dashboard/frontend/src/x.ts",
            "acme/dashboard/backend/**"
        ));
        assert!(path_owned_by("AGENTS.md", "AGENTS.md"));
        assert!(!path_owned_by("AGENTS.md.bak", "AGENTS.md"));
        assert!(path_owned_by("src/foo_test.rs", "src/foo*"));
        assert!(!path_owned_by("backendx/a", "backend/**"));
        // VM-025: comodín en medio del nombre de archivo.
        let p = "acme/dashboard/frontend/src/components/UserDialog*.tsx";
        assert!(path_owned_by(
            "acme/dashboard/frontend/src/components/UserDialog.test.tsx",
            p
        ));
        assert!(!path_owned_by(
            "acme/dashboard/frontend/src/components/UserDialog.test.ts",
            p
        ));
        assert!(!path_owned_by(
            "acme/dashboard/frontend/src/components/sub/UserDialog.tsx",
            p
        ));
        assert!(path_owned_by("src/a/b/X.java", "src/**/X.java"));
        assert!(path_owned_by("src/X.java", "src/**/X.java"));
    }
}
