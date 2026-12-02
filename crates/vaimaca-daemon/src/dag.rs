use crate::runner::{RunOptions, RunOutcome, TaskRunner};
use anyhow::{anyhow, Result};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::sync::Arc;
use tokio::sync::mpsc;
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;
use vaimaca_core::DagScheduler;
use vaimaca_mcp::start_mcp_http;
use vaimaca_protocol::{AgentEvent, TaskSpec, TaskStatus};

/// Declarative multi-task DAG plan file (TOML or JSON).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DagPlanFile {
    pub goal: String,
    #[serde(default)]
    pub base_branch: Option<String>,
    pub tasks: Vec<TaskSpec>,
}

#[derive(Debug, Clone)]
pub struct DagRunOptions {
    pub base_branch: String,
    pub auto_merge: bool,
    pub cross_review: bool,
    pub verify_commands: Vec<String>,
    pub start_mcp_server: bool,
    /// Reanudar: las tareas ya `Merged` se saltean; las `AwaitingApproval` se mergean si hay
    /// `auto_merge` (o quedan esperando); el resto se relanza reusando su worktree.
    pub resume: bool,
    /// Sin auto-merge: seguir esperando a que el usuario apruebe (merge manual desde la TUI u
    /// otra terminal) las tareas de las que dependen otras, en vez de terminar el plan.
    pub wait_for_approvals: bool,
    /// Orquestador/monitor ([`crate::overseer`]): avisa (también por escritorio) de permisos
    /// trabados o vencidos y tareas detenidas, dice qué sigue y, si solo quedan tareas
    /// detenidas, espera hasta `DECISION_WAIT` a que el usuario las relance antes de terminar.
    pub supervise: bool,
}

/// Cuánto espera el swarm supervisado una decisión sobre tareas detenidas antes de terminar.
const DECISION_WAIT: std::time::Duration = std::time::Duration::from_secs(30 * 60);

#[derive(Debug, Clone)]
pub struct DagRunReport {
    pub goal: String,
    pub mcp_endpoint: Option<String>,
    pub outcomes: BTreeMap<String, TaskStatus>,
    pub execution_waves: Vec<Vec<String>>,
}

/// Presencia del swarm en el registro global: late cada 30 s y, al soltarse (fin normal,
/// error o corte), sale del registro.
struct SwarmPresence {
    registry: crate::registry::SwarmRegistry,
    holder: String,
    beat: tokio::task::JoinHandle<()>,
}

impl SwarmPresence {
    fn start(registry: crate::registry::SwarmRegistry, holder: String) -> Self {
        let (reg, h) = (registry.clone(), holder.clone());
        let beat = tokio::spawn(async move {
            loop {
                tokio::time::sleep(std::time::Duration::from_secs(30)).await;
                let _ = reg.heartbeat(&h);
            }
        });
        Self {
            registry,
            holder,
            beat,
        }
    }
}

impl Drop for SwarmPresence {
    fn drop(&mut self) {
        self.beat.abort();
        let _ = self.registry.finish(&self.holder);
    }
}

/// Orchestrates a full multi-agent DAG in parallel respecting `depends_on`,
/// `owned_paths` anti-collision locks, `max_parallel_agents`, and a shared local MCP Blackboard.
pub async fn run_dag(
    runner: TaskRunner,
    tasks: Vec<TaskSpec>,
    goal: String,
    opts: DagRunOptions,
    events: mpsc::Sender<AgentEvent>,
    cancel: CancellationToken,
) -> Result<DagRunReport> {
    let mcp_handle = if opts.start_mcp_server {
        let board_store = Arc::new(runner.store().sqlite().clone());
        Some(start_mcp_http(0, board_store).await?)
    } else {
        None
    };
    let mcp_endpoint = mcp_handle.as_ref().map(|h| h.endpoint_url.clone());

    let mut tasks = tasks;
    for t in &mut tasks {
        if t.plan_goal.is_none() {
            t.plan_goal = Some(goal.clone());
        }
    }
    let task_ids: Vec<String> = tasks.iter().map(|t| t.id.clone()).collect();
    // Registra todas las tareas como pendientes desde el inicio: así el monitor, `status` y la
    // TUI muestran qué sigue y qué falta, no solo lo que ya arrancó.
    for spec in &tasks {
        if opts.resume {
            if let Ok(Some(_)) = runner.store().load_run(&spec.id).await {
                continue;
            }
        }
        let _ = runner
            .store()
            .save_run(&crate::store::PersistedRun {
                task: vaimaca_protocol::TaskRecord::new(spec.clone()),
                base_branch: opts.base_branch.clone(),
                use_worktree: true,
                last_summary: None,
                last_response: None,
                last_verification: None,
                last_review: None,
                handoff_count: 0,
                stop_reason: None,
                updated_at: chrono::Utc::now(),
            })
            .await;
    }
    let mut scheduler = DagScheduler::new(tasks);
    let max_parallel = runner.config().guardrails.max_parallel_agents.max(1);

    let mut in_flight: JoinSet<(String, Result<RunOutcome>)> = JoinSet::new();
    let mut outcomes: BTreeMap<String, TaskStatus> = BTreeMap::new();

    if opts.resume {
        for tid in &task_ids {
            let Ok(Some(prev)) = runner.store().load_run(tid).await else {
                continue;
            };
            let status = match prev.task.status {
                TaskStatus::Merged => TaskStatus::Merged,
                TaskStatus::AwaitingApproval if opts.auto_merge => {
                    match runner.merge_persisted_task(tid).await {
                        Ok(m) => m.task.status,
                        Err(_) => TaskStatus::AwaitingApproval,
                    }
                }
                TaskStatus::AwaitingApproval => TaskStatus::AwaitingApproval,
                // Failed, Blocked, Cancelled, Running (colgada) o Pending: se relanza.
                _ => continue,
            };
            if let Some(rec) = scheduler.task_mut(tid) {
                rec.status = status;
            }
            outcomes.insert(tid.clone(), status);
        }
    }
    let mut execution_waves: Vec<Vec<String>> = Vec::new();

    // Tareas que otra ejecución (otro proceso) tiene tomadas: se reintentan más tarde.
    let mut deferred: BTreeMap<String, tokio::time::Instant> = BTreeMap::new();
    // Desde cuándo otra ejecución tiene cada tarea: si la termina, se adopta su resultado.
    let mut deferred_since: BTreeMap<String, chrono::DateTime<chrono::Utc>> = BTreeMap::new();
    let retry_every = std::time::Duration::from_secs(10);
    // Supervisado: se anota en el registro global (lo ve una TUI de cualquier worktree o
    // rama), late mientras corre y deja los avisos del orquestador en su `events.jsonl`.
    let swarm_holder = format!("{}:swarm", crate::db::claim_holder_id());
    let notices_log = runner
        .git()
        .repo_root()
        .join(".vaimaca/runs/_orquestador")
        .join(crate::runner::EVENT_LOG_FILE);
    let _presence = opts
        .supervise
        .then(crate::registry::SwarmRegistry::open_global)
        .and_then(Result::ok)
        .filter(|reg| {
            reg.register(
                &swarm_holder,
                &goal,
                runner.git().repo_root(),
                &opts.base_branch,
                &notices_log,
            )
            .is_ok()
        })
        .map(|reg| SwarmPresence::start(reg, swarm_holder.clone()));
    let mut overseer = opts.supervise.then(|| {
        crate::overseer::Overseer::new(true, Some((notices_log.clone(), swarm_holder.clone())))
    });
    // Desde cuándo el swarm solo espera decisiones sobre tareas detenidas.
    let mut deciding_since: Option<tokio::time::Instant> = None;

    loop {
        if cancel.is_cancelled() {
            break;
        }

        // `vaimaca relanzar <id>` (o aprobar un permiso vencido): la tarea detenida vuelve a
        // la cola y corre de nuevo en su worktree; sus dependientes la siguen esperando.
        for id in &task_ids {
            let stopped = matches!(
                scheduler.task(id).map(|t| t.status),
                Some(
                    TaskStatus::Failed
                        | TaskStatus::Blocked
                        | TaskStatus::Cancelled
                        | TaskStatus::AwaitingApproval
                )
            );
            if !stopped || deferred.contains_key(id) {
                continue;
            }
            let db = runner.store().sqlite().clone();
            let tid = id.clone();
            let req = tokio::task::spawn_blocking(move || db.take_task_request(&tid))
                .await
                .ok()
                .flatten();
            if req == Some(crate::db::TaskRequestKind::Relaunch) {
                if let Some(rec) = scheduler.task_mut(id) {
                    rec.status = TaskStatus::Pending;
                }
                outcomes.remove(id);
                deciding_since = None;
                let message = format!("↻ relanzando `{id}` en su worktree (lo pediste)");
                match &overseer {
                    Some(o) => o.notice(&events, id, message).await,
                    None => {
                        let _ = events
                            .send(AgentEvent::OrchestratorNotice {
                                task_id: id.clone(),
                                message,
                            })
                            .await;
                    }
                }
            }
        }
        if let Some(o) = overseer.as_mut() {
            o.tick(&runner, &scheduler, &task_ids, &events).await;
        }

        let now_i = tokio::time::Instant::now();
        let due: Vec<String> = deferred
            .iter()
            .filter(|(_, t)| **t <= now_i)
            .map(|(id, _)| id.clone())
            .collect();
        for id in due {
            deferred.remove(&id);
            // La otra ejecución ya la terminó (o la dejó bloqueada): se adopta ese resultado en
            // vez de volver a correrla desde cero.
            let adopted = match (deferred_since.get(&id), runner.store().load_run(&id).await) {
                (Some(since), Ok(Some(run)))
                    if run.updated_at > *since
                        && !matches!(
                            run.task.status,
                            TaskStatus::Running
                                | TaskStatus::Pending
                                | TaskStatus::Ready
                                | TaskStatus::Verifying
                                | TaskStatus::CrossReview
                        ) =>
                {
                    Some(run.task.status)
                }
                _ => None,
            };
            if let Some(status) = adopted {
                deferred_since.remove(&id);
                let _ = events
                    .send(AgentEvent::OrchestratorNotice {
                        task_id: id.clone(),
                        message: format!(
                            "`{id}` la terminó otra ejecución ({status:?}): se toma ese resultado"
                        ),
                    })
                    .await;
                if let Some(rec) = scheduler.task_mut(&id) {
                    rec.status = status;
                }
                outcomes.insert(id, status);
                continue;
            }
            if let Some(rec) = scheduler.task_mut(&id) {
                rec.status = TaskStatus::Pending;
            }
        }

        // Lo que cambió fuera de este bucle: una tarea que esperaba aprobación, quedó bloqueada
        // o falló y que después se mergeó (merge manual, `vaimaca retry --mismo-id` + merge) o
        // se descartó en otra ventana actualiza su estado y desbloquea (o bloquea) a sus
        // dependientes sin tener que cortar el swarm y reanudarlo (VM-013).
        let settled: Vec<String> = task_ids
            .iter()
            .filter(|id| !deferred.contains_key(*id))
            .filter(|id| {
                matches!(
                    scheduler.task(id).map(|t| t.status),
                    Some(TaskStatus::AwaitingApproval | TaskStatus::Blocked | TaskStatus::Failed)
                )
            })
            .cloned()
            .collect();
        for id in &settled {
            if let Ok(Some(run)) = runner.store().load_run(id).await {
                let now_status = run.task.status;
                let before = scheduler.task(id).map(|t| t.status);
                let adopt = match now_status {
                    TaskStatus::Merged => true,
                    TaskStatus::Cancelled => before == Some(TaskStatus::AwaitingApproval),
                    TaskStatus::AwaitingApproval => before != Some(TaskStatus::AwaitingApproval),
                    _ => false,
                };
                if adopt && Some(now_status) != before {
                    if before != Some(TaskStatus::AwaitingApproval) {
                        let _ = events
                            .send(AgentEvent::OrchestratorNotice {
                                task_id: id.clone(),
                                message: format!(
                                    "`{id}` cambió fuera del swarm ({now_status:?}): se toma ese estado"
                                ),
                            })
                            .await;
                    }
                    if now_status == TaskStatus::AwaitingApproval && opts.auto_merge {
                        let merged = match runner.merge_persisted_task(id).await {
                            Ok(m) => m.task.status,
                            Err(_) => TaskStatus::AwaitingApproval,
                        };
                        if let Some(rec) = scheduler.task_mut(id) {
                            rec.status = merged;
                        }
                        outcomes.insert(id.clone(), merged);
                        continue;
                    }
                    if let Some(rec) = scheduler.task_mut(id) {
                        rec.status = now_status;
                    }
                    outcomes.insert(id.clone(), now_status);
                }
            }
        }
        let awaiting_with_dependents = opts.wait_for_approvals
            && task_ids.iter().any(|id| {
                scheduler.task(id).map(|t| t.status) == Some(TaskStatus::AwaitingApproval)
                    && task_ids.iter().any(|other| {
                        scheduler.task(other).is_some_and(|t| {
                            t.spec.depends_on.contains(id)
                                && matches!(t.status, TaskStatus::Pending | TaskStatus::Ready)
                        })
                    })
            });

        let ready_ids = scheduler.schedulable_tasks(max_parallel);
        if !ready_ids.is_empty() {
            execution_waves.push(ready_ids.clone());
        }

        for tid in ready_ids {
            let spec = scheduler
                .task(&tid)
                .ok_or_else(|| anyhow!("missing task {tid}"))?
                .spec
                .clone();

            if let Some(rec) = scheduler.task_mut(&tid) {
                rec.status = TaskStatus::Running;
            }

            let runner_clone = runner.clone();
            let ev_tx = events.clone();
            let cancel_tok = cancel.clone();
            let task_opts = RunOptions {
                base_branch: opts.base_branch.clone(),
                use_worktree: true,
                // Merge is serialized safely in the coordinator loop after each task completes
                // to avoid concurrent `git checkout` races on the main repository.
                auto_merge: false,
                cross_review: opts.cross_review,
                verify_commands: opts.verify_commands.clone(),
                preferred_provider: None,
                mcp_endpoint: mcp_endpoint.clone(),
            };

            in_flight.spawn(async move {
                let res = runner_clone
                    .run_task(spec, task_opts, ev_tx, cancel_tok)
                    .await;
                (tid, res)
            });
        }

        // Esperando una aprobación manual se revisa seguido; una reserva ajena, cada 10 s.
        let poll = if awaiting_with_dependents {
            std::time::Duration::from_secs(3)
        } else {
            retry_every
        };
        if in_flight.is_empty() {
            if deferred.is_empty() && !awaiting_with_dependents {
                let has_stopped = task_ids.iter().any(|id| {
                    matches!(
                        scheduler.task(id).map(|t| t.status),
                        Some(TaskStatus::Failed | TaskStatus::Blocked)
                    )
                });
                if !(opts.supervise && has_stopped) {
                    break;
                }
                let since = *deciding_since.get_or_insert_with(|| {
                    let until = chrono::Local::now()
                        + chrono::Duration::from_std(DECISION_WAIT).unwrap_or_default();
                    let _ = events.try_send(AgentEvent::OrchestratorNotice {
                        task_id: String::new(),
                        message: format!(
                            "el swarm espera tu decisión hasta las {}: `vaimaca relanzar <id>` para reintentar una tarea detenida, o cortá el swarm para terminar ya",
                            until.format("%H:%M")
                        ),
                    });
                    tokio::time::Instant::now()
                });
                if since.elapsed() >= DECISION_WAIT {
                    break;
                }
            }
            // Nada corriendo aquí: esperar a que la otra ejecución libere lo reservado.
            tokio::select! {
                _ = tokio::time::sleep(poll) => {}
                _ = cancel.cancelled() => break,
            }
            continue;
        }
        // Siempre con un tope de espera: así se ven seguido los cambios hechos fuera del swarm.
        let joined = tokio::select! {
            j = in_flight.join_next() => j,
            _ = tokio::time::sleep(poll) => continue,
        };
        let Some(joined) = joined else {
            break;
        };

        let (tid, result) = joined?;
        match result {
            Ok(outcome) => {
                let mut final_status = outcome.persisted.task.status;
                if final_status == TaskStatus::AwaitingApproval && opts.auto_merge {
                    // Serialize merge in the coordinator to prevent git index races. Si el merge
                    // falla (conflicto, cambios locales que pisaría), la tarea queda esperando un
                    // merge manual y el resto del plan sigue (antes se cortaba el swarm entero).
                    match runner.merge_persisted_task(&tid).await {
                        Ok(merged) => final_status = merged.task.status,
                        Err(err) => {
                            let _ = events
                                .send(AgentEvent::OrchestratorNotice {
                                    task_id: tid.clone(),
                                    message: format!(
                                        "`{tid}` terminó pero el merge automático falló: {err}. Queda esperando merge manual (`vaimaca merge {tid}`)."
                                    ),
                                })
                                .await;
                        }
                    }
                }
                if let Some(rec) = scheduler.task_mut(&tid) {
                    rec.status = final_status;
                }
                outcomes.insert(tid, final_status);
            }
            Err(err) if err.downcast_ref::<crate::db::ClaimConflict>().is_some() => {
                let _ = events
                    .send(AgentEvent::OrchestratorNotice {
                        task_id: tid.clone(),
                        message: format!("`{tid}` en espera — {err}"),
                    })
                    .await;
                if let Some(rec) = scheduler.task_mut(&tid) {
                    rec.status = TaskStatus::Blocked;
                }
                deferred_since
                    .entry(tid.clone())
                    .or_insert_with(chrono::Utc::now);
                deferred.insert(tid, tokio::time::Instant::now() + retry_every);
            }
            Err(_) => {
                if let Some(rec) = scheduler.task_mut(&tid) {
                    rec.status = TaskStatus::Failed;
                }
                outcomes.insert(tid, TaskStatus::Failed);
            }
        }
    }

    if let Some(h) = mcp_handle {
        h.shutdown();
    }

    Ok(DagRunReport {
        goal,
        mcp_endpoint,
        outcomes,
        execution_waves,
    })
}
