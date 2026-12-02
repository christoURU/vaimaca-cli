//! Trabajo sin terminar al abrir Vaimaca: planes con tareas pendientes o interrumpidas y
//! tareas sueltas que quedaron a medias. La TUI lo ofrece en un popup para continuarlo con
//! los mismos ids (mismo worktree y rama) en vez de relanzarlo como tareas nuevas duplicadas.

use crate::dag::DagPlanFile;
use crate::runner::TaskRunner;
use crate::store::{PersistedRun, RunStore};
use chrono::{DateTime, Duration, Utc};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use vaimaca_protocol::TaskStatus;

/// Lo que no se tocó en este plazo se ofrece desmarcado (probablemente abandonado).
const STALE_AFTER_DAYS: i64 = 7;

#[derive(Debug, Clone)]
pub enum PendingKind {
    /// Plan con tareas por hacer: se reanuda con `resume` (saltea lo mergeado).
    Plan { path: PathBuf, plan: DagPlanFile },
    /// Tarea fuera de un plan que quedó interrumpida o sin arrancar: se relanza con su id.
    Task(Box<PersistedRun>),
}

#[derive(Debug, Clone)]
pub struct PendingItem {
    pub kind: PendingKind,
    /// Una línea para el popup (qué es y en qué estado quedó).
    pub label: String,
    pub last_activity: DateTime<Utc>,
    /// Marcado por defecto (reciente).
    pub suggested: bool,
}

#[derive(Debug, Clone, Default)]
pub struct PendingWork {
    pub items: Vec<PendingItem>,
    /// Tareas que otra ejecución viva de Vaimaca tiene reservadas: no se ofrecen.
    pub running_elsewhere: Vec<String>,
    /// Tareas que esperan un merge del usuario (informativo).
    pub awaiting_merge: Vec<String>,
}

impl PendingWork {
    pub fn is_empty(&self) -> bool {
        self.items.is_empty() && self.running_elsewhere.is_empty()
    }
}

/// Planes del repo con tareas por hacer que ningún swarm vivo está corriendo (VM-033): nadie
/// las va a tomar hasta que alguien los reanude. Si no se puede leer el registro de swarms,
/// no se afirma nada (lista vacía).
pub async fn stalled_plans(store: &RunStore, repo_root: &Path) -> Vec<(PathBuf, DagPlanFile)> {
    let same = |p: &Path| {
        p == repo_root
            || matches!((p.canonicalize(), repo_root.canonicalize()), (Ok(a), Ok(b)) if a == b)
    };
    let swarm_alive = crate::registry::SwarmRegistry::open_global()
        .and_then(|r| r.list())
        .map(|l| l.iter().any(|e| !e.lost && same(&e.repo_root)));
    if !matches!(swarm_alive, Ok(false)) {
        return Vec::new();
    }
    find_pending_work_in(store, repo_root)
        .await
        .items
        .into_iter()
        .filter_map(|i| match i.kind {
            PendingKind::Plan { path, plan } => Some((path, plan)),
            PendingKind::Task(_) => None,
        })
        .collect()
}

/// Comando para reanudar un plan parado.
pub fn resume_command(path: &Path, plan: &DagPlanFile) -> String {
    let base = plan
        .base_branch
        .as_deref()
        .map(|b| format!(" --base {b}"))
        .unwrap_or_default();
    format!(
        "vaimaca swarm --resume {} --auto-merge{base}",
        path.display()
    )
}

fn interrupted(s: TaskStatus) -> bool {
    matches!(
        s,
        TaskStatus::Running | TaskStatus::Verifying | TaskStatus::CrossReview
    )
}

fn plural(n: usize, one: &str, many: &str) -> String {
    format!("{n} {}", if n == 1 { one } else { many })
}

/// Busca el trabajo sin terminar del repo. Las tareas con reserva viva de otro proceso
/// quedan afuera, y un plan con alguna tarea así no se ofrece (lo está corriendo otro).
pub async fn find_pending_work(runner: &TaskRunner) -> PendingWork {
    find_pending_work_in(runner.store(), runner.git().repo_root()).await
}

/// [`find_pending_work`] sin `TaskRunner` (sin cargar la configuración): para `status`.
pub async fn find_pending_work_in(store: &RunStore, repo_root: &Path) -> PendingWork {
    let runs = store.list_runs().await.unwrap_or_default();
    let sqlite = store.sqlite().clone();
    let live = |id: &str| matches!(sqlite.claim_holder(id), Ok(Some(_)));
    let by_id: BTreeMap<&str, &PersistedRun> =
        runs.iter().map(|r| (r.task.spec.id.as_str(), r)).collect();
    let now = Utc::now();
    let mut work = PendingWork::default();
    let mut in_some_plan: BTreeSet<String> = BTreeSet::new();

    // Planes guardados, del más reciente al más viejo.
    let dir = repo_root.join(".vaimaca").join("plans");
    let mut plan_paths: Vec<PathBuf> = std::fs::read_dir(&dir)
        .map(|d| {
            d.flatten()
                .map(|e| e.path())
                .filter(|p| p.extension().and_then(|e| e.to_str()) == Some("toml"))
                .collect()
        })
        .unwrap_or_default();
    plan_paths.sort_by_key(|p| std::cmp::Reverse(p.metadata().and_then(|m| m.modified()).ok()));
    for path in plan_paths {
        let Ok(plan) = crate::swarm::load_plan(&path).await else {
            continue;
        };
        let ids: Vec<&str> = plan.tasks.iter().map(|t| t.id.as_str()).collect();
        in_some_plan.extend(ids.iter().map(|s| s.to_string()));
        let tracked: Vec<&PersistedRun> =
            ids.iter().filter_map(|id| by_id.get(id).copied()).collect();
        // Un plan que nunca se ejecutó (vista previa guardada con Esc) no es trabajo pendiente.
        if tracked.is_empty() {
            continue;
        }
        let elsewhere: Vec<String> = tracked
            .iter()
            .filter(|r| live(&r.task.spec.id))
            .map(|r| r.task.spec.id.clone())
            .collect();
        if !elsewhere.is_empty() {
            work.running_elsewhere.extend(elsewhere);
            continue;
        }
        let count =
            |f: &dyn Fn(TaskStatus) -> bool| tracked.iter().filter(|r| f(r.task.status)).count();
        let cut = count(&interrupted);
        let failed = count(&|s| matches!(s, TaskStatus::Failed | TaskStatus::Blocked));
        let merged = count(&|s| s == TaskStatus::Merged);
        // Tareas del plan sin registro también están por hacer.
        let todo = count(&|s| matches!(s, TaskStatus::Pending | TaskStatus::Ready))
            + (ids.len() - tracked.len());
        work.awaiting_merge.extend(
            tracked
                .iter()
                .filter(|r| r.task.status == TaskStatus::AwaitingApproval)
                .map(|r| r.task.spec.id.clone()),
        );
        if cut + failed + todo == 0 {
            continue;
        }
        let mut parts = Vec::new();
        if cut > 0 {
            parts.push(plural(cut, "interrumpida", "interrumpidas"));
        }
        if todo > 0 {
            parts.push(plural(todo, "sin arrancar", "sin arrancar"));
        }
        if failed > 0 {
            parts.push(plural(failed, "fallida", "fallidas"));
        }
        let last_activity = tracked.iter().map(|r| r.updated_at).max().unwrap_or(now);
        let label = format!(
            "Plan «{}»: {} · {merged}/{} mergeadas",
            plan.goal.chars().take(70).collect::<String>(),
            parts.join(", "),
            ids.len()
        );
        work.items.push(PendingItem {
            kind: PendingKind::Plan { path, plan },
            label,
            last_activity,
            suggested: now - last_activity < Duration::days(STALE_AFTER_DAYS),
        });
    }

    // Tareas sueltas (fuera de todo plan) interrumpidas o sin arrancar. Las fallidas no se
    // relanzan solas: siguen en "TE TOCA" con [r].
    for r in &runs {
        let id = &r.task.spec.id;
        if in_some_plan.contains(id) || id.starts_with("plan-") {
            continue;
        }
        let status = r.task.status;
        if !(interrupted(status) || matches!(status, TaskStatus::Pending | TaskStatus::Ready)) {
            if status == TaskStatus::AwaitingApproval {
                work.awaiting_merge.push(id.clone());
            }
            continue;
        }
        if live(id) {
            work.running_elsewhere.push(id.clone());
            continue;
        }
        let state = if interrupted(status) {
            "interrumpida"
        } else {
            "sin arrancar"
        };
        let title: String = r.task.spec.title.chars().take(70).collect();
        work.items.push(PendingItem {
            label: format!("Tarea `{id}` ({state}): {title}"),
            last_activity: r.updated_at,
            suggested: now - r.updated_at < Duration::days(STALE_AFTER_DAYS),
            kind: PendingKind::Task(Box::new(r.clone())),
        });
    }
    work
}
