//! Orquestador y monitor del swarm: un agente de Vaimaca (reglas, sin IA ni cuota) que corre
//! dentro del bucle del DAG. Mira cómo van las tareas y qué sigue, y cuando una se traba
//! (un permiso sin respuesta, uno que venció, una tarea que se detuvo) avisa al usuario en la
//! TUI/terminal y con una notificación de escritorio, y le dice cómo seguir: aprobar el
//! permiso o relanzar la tarea en su worktree (`vaimaca relanzar <id>`).

use crate::runner::TaskRunner;
use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::time::{Duration, Instant};
use tokio::sync::mpsc;
use vaimaca_core::DagScheduler;
use vaimaca_protocol::{AgentEvent, TaskStatus};

/// Un pedido de permiso sin respuesta por más que esto se considera trabado (la aprobación
/// automática, si está activa, actúa a los 20 s).
const PENDING_ALERT_AFTER: Duration = Duration::from_secs(30);
/// Mientras siga sin respuesta, se vuelve a pedir cada tanto.
const PENDING_REMIND_EVERY: Duration = Duration::from_secs(5 * 60);

/// Prefijo que la TUI reconoce para mostrar el aviso como alerta (banner), no solo en el log.
pub const OVERSEER_PREFIX: &str = "orquestador:";

pub struct Overseer {
    desktop: bool,
    /// `events.jsonl` donde quedan sus avisos, para que una TUI de otra terminal los siga, y
    /// el proceso que los escribe.
    log: Option<(PathBuf, String)>,
    started: chrono::DateTime<chrono::Utc>,
    /// Último aviso por pedido de permiso pendiente.
    pending_noted: BTreeMap<i64, Instant>,
    expired_noted: BTreeSet<i64>,
    /// Tareas detenidas ya avisadas, con el estado en que se avisaron.
    stopped_noted: BTreeMap<String, TaskStatus>,
    last_next: String,
}

impl Overseer {
    /// `desktop`: además de los avisos del swarm, mandar notificaciones de escritorio.
    /// `log`: archivo de avisos y proceso que escribe (ver [`crate::registry`]).
    pub fn new(desktop: bool, log: Option<(PathBuf, String)>) -> Self {
        Self {
            desktop,
            log,
            started: chrono::Utc::now(),
            pending_noted: BTreeMap::new(),
            expired_noted: BTreeSet::new(),
            stopped_noted: BTreeMap::new(),
            last_next: String::new(),
        }
    }

    /// Una pasada: permisos trabados, permisos vencidos, tareas detenidas y qué sigue.
    pub async fn tick(
        &mut self,
        runner: &TaskRunner,
        scheduler: &DagScheduler,
        task_ids: &[String],
        events: &mpsc::Sender<AgentEvent>,
    ) {
        let in_plan: BTreeSet<&str> = task_ids.iter().map(String::as_str).collect();
        let db = runner.store().sqlite().clone();
        let (pending, expired) = tokio::task::spawn_blocking(move || {
            (
                db.permission_pending().unwrap_or_default(),
                db.permission_expired().unwrap_or_default(),
            )
        })
        .await
        .unwrap_or_default();
        let now = Instant::now();

        // 1. Permisos esperando al usuario: avisar y volver a pedir cada tanto.
        let pending_ids: BTreeSet<i64> = pending.iter().map(|r| r.id).collect();
        self.pending_noted.retain(|id, _| pending_ids.contains(id));
        for r in pending
            .iter()
            .filter(|r| in_plan.contains(r.task_id.as_str()))
        {
            let age = (chrono::Utc::now() - r.created_at)
                .to_std()
                .unwrap_or_default();
            let due = match self.pending_noted.get(&r.id) {
                None => age >= PENDING_ALERT_AFTER,
                Some(last) => now.duration_since(*last) >= PENDING_REMIND_EVERY,
            };
            if !due {
                continue;
            }
            let again = self.pending_noted.contains_key(&r.id);
            self.pending_noted.insert(r.id, now);
            let msg = format!(
                "`{}` atascado esperando tu OK hace {} min{}: {} {}. Aprobá: TUI [y] · `vaimaca permisos si {}`",
                r.task_id,
                age.as_secs() / 60,
                if again { " (te lo vuelvo a pedir)" } else { "" },
                r.tool_name,
                one_line(&r.what(), 120),
                r.id
            );
            self.alert(events, &r.task_id, "🔐 Permiso esperando", &msg)
                .await;
        }

        // 2. Permisos que vencieron sin respuesta en este swarm: el agente siguió sin ellos.
        for r in &expired {
            if !in_plan.contains(r.task_id.as_str())
                || r.created_at < self.started
                || !self.expired_noted.insert(r.id)
            {
                continue;
            }
            let msg = format!(
                "`{}`: venció sin respuesta el permiso #{} ({} {}) y el agente siguió sin él. Si lo aprobás ahora (`vaimaca permisos si {}`) relanzo la tarea con ese permiso.",
                r.task_id,
                r.id,
                r.tool_name,
                one_line(&r.what(), 120),
                r.id
            );
            self.alert(events, &r.task_id, "⏰ Permiso vencido", &msg)
                .await;
        }

        // 3. Tareas que se detuvieron: por qué, y cómo relanzarlas.
        for id in task_ids {
            let Some(status) = scheduler.task(id).map(|t| t.status) else {
                continue;
            };
            if !matches!(status, TaskStatus::Failed | TaskStatus::Blocked) {
                self.stopped_noted.remove(id);
                continue;
            }
            if self.stopped_noted.get(id) == Some(&status) {
                continue;
            }
            // Una reserva de otra ejecución también queda Blocked, pero no está detenida.
            if db_holder_alive(runner, id).await {
                continue;
            }
            self.stopped_noted.insert(id.clone(), status);
            let reason = runner
                .store()
                .load_run(id)
                .await
                .ok()
                .flatten()
                .and_then(|r| r.stop_reason)
                .unwrap_or_else(|| "sin motivo registrado".into());
            let permiso = expired
                .iter()
                .rev()
                .find(|r| &r.task_id == id && r.created_at >= self.started)
                .map(|r| {
                    format!(
                        " Tuvo un permiso sin respuesta (#{}): `vaimaca permisos si {}` lo aprueba y la relanza.",
                        r.id, r.id
                    )
                })
                .unwrap_or_default();
            let msg = format!(
                "`{id}` se detuvo ({}): {}.{permiso} Relanzar en su worktree: `vaimaca relanzar {id}` · detalle: `vaimaca show {id}`",
                if status == TaskStatus::Failed {
                    "falló"
                } else {
                    "bloqueada"
                },
                one_line(&reason, 200)
            );
            self.alert(events, id, "⚠ Tarea detenida", &msg).await;
        }

        // 4. Qué sigue (solo cuando cambia).
        let next = next_summary(scheduler, task_ids);
        if !next.is_empty() && next != self.last_next {
            self.last_next = next.clone();
            self.notice(events, "", next).await;
        }
    }

    /// Manda un aviso del orquestador y lo deja en su `events.jsonl`.
    pub async fn notice(&self, events: &mpsc::Sender<AgentEvent>, task_id: &str, message: String) {
        let ev = AgentEvent::OrchestratorNotice {
            task_id: task_id.to_string(),
            message,
        };
        if let Some((path, holder)) = &self.log {
            append_logged(path, holder, &ev);
        }
        let _ = events.send(ev).await;
    }

    async fn alert(
        &self,
        events: &mpsc::Sender<AgentEvent>,
        task_id: &str,
        title: &str,
        msg: &str,
    ) {
        self.notice(events, task_id, format!("{OVERSEER_PREFIX} {msg}"))
            .await;
        if self.desktop {
            notify_desktop(&format!("Vaimaca · {title}"), &msg.replace('`', ""));
        }
    }
}

async fn db_holder_alive(runner: &TaskRunner, task_id: &str) -> bool {
    let db = runner.store().sqlite().clone();
    let tid = task_id.to_string();
    tokio::task::spawn_blocking(move || db.claim_holder(&tid).ok().flatten().is_some())
        .await
        .unwrap_or(false)
}

/// «Sigue: corriendo a, b · listas: c · esperan a otras: d (de a)». Vacío si no queda nada.
pub fn next_summary(scheduler: &DagScheduler, task_ids: &[String]) -> String {
    let (mut running, mut waiting, mut stopped) = (Vec::new(), Vec::new(), Vec::new());
    for id in task_ids {
        let Some(t) = scheduler.task(id) else {
            continue;
        };
        match t.status {
            TaskStatus::Running | TaskStatus::Verifying | TaskStatus::CrossReview => {
                running.push(format!("`{id}`"))
            }
            TaskStatus::Pending | TaskStatus::Ready => {
                let blockers: Vec<&str> = t
                    .spec
                    .depends_on
                    .iter()
                    .filter(|d| scheduler.task(d).map(|x| x.status) != Some(TaskStatus::Merged))
                    .map(String::as_str)
                    .collect();
                if blockers.is_empty() {
                    waiting.push(format!("`{id}` (lista)"));
                } else {
                    waiting.push(format!("`{id}` (espera a {})", blockers.join(", ")));
                }
            }
            TaskStatus::Failed | TaskStatus::Blocked => stopped.push(format!("`{id}`")),
            TaskStatus::AwaitingApproval => stopped.push(format!("`{id}` (tu merge)")),
            TaskStatus::Merged | TaskStatus::Cancelled => {}
        }
    }
    let mut parts = Vec::new();
    if !running.is_empty() {
        parts.push(format!("corriendo {}", running.join(", ")));
    }
    if !waiting.is_empty() {
        parts.push(format!("después {}", waiting.join(", ")));
    }
    if !stopped.is_empty() {
        parts.push(format!("esperan tu decisión {}", stopped.join(", ")));
    }
    if parts.is_empty() {
        return String::new();
    }
    format!("Sigue: {}", parts.join(" · "))
}

fn append_logged(path: &std::path::Path, holder: &str, ev: &AgentEvent) {
    use std::io::Write;
    let line = crate::runner::LoggedEvent {
        holder: holder.to_string(),
        ev: ev.clone(),
    };
    let Ok(json) = serde_json::to_string(&line) else {
        return;
    };
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
    {
        let _ = writeln!(f, "{json}");
    }
}

/// Notificación de escritorio (notify-send). Sin entorno gráfico o sin el programa, no hace nada.
fn notify_desktop(title: &str, body: &str) {
    if std::env::var_os("DISPLAY").is_none() && std::env::var_os("WAYLAND_DISPLAY").is_none() {
        return;
    }
    let _ = tokio::process::Command::new("notify-send")
        .args(["-a", "Vaimaca", title, body])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn();
}

fn one_line(s: &str, max: usize) -> String {
    let flat = s.split_whitespace().collect::<Vec<_>>().join(" ");
    if flat.chars().count() <= max {
        return flat;
    }
    let mut out: String = flat.chars().take(max.saturating_sub(1)).collect();
    out.push('…');
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use vaimaca_protocol::TaskSpec;

    fn spec(id: &str, deps: &[&str]) -> TaskSpec {
        TaskSpec {
            id: id.into(),
            depends_on: deps.iter().map(|d| d.to_string()).collect(),
            ..TaskSpec::default()
        }
    }

    #[test]
    fn next_summary_dice_que_corre_que_espera_y_que_se_detuvo() {
        let mut sch = DagScheduler::new(vec![
            spec("a", &[]),
            spec("b", &["a"]),
            spec("c", &[]),
            spec("d", &[]),
        ]);
        sch.task_mut("a").unwrap().status = TaskStatus::Running;
        sch.task_mut("c").unwrap().status = TaskStatus::Failed;
        sch.task_mut("d").unwrap().status = TaskStatus::Merged;
        let ids: Vec<String> = ["a", "b", "c", "d"].iter().map(|s| s.to_string()).collect();
        assert_eq!(
            next_summary(&sch, &ids),
            "Sigue: corriendo `a` · después `b` (espera a a) · esperan tu decisión `c`"
        );
        for id in ["a", "b", "c"] {
            sch.task_mut(id).unwrap().status = TaskStatus::Merged;
        }
        assert_eq!(next_summary(&sch, &ids), "");
    }
}
