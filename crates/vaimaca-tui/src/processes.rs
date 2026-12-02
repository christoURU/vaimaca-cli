//! Vista «Procesos» ([v]): todos los swarms y tareas de Vaimaca que corren en la máquina,
//! de este worktree y de los demás (registro global), sin importar la rama. Desde acá se
//! cancela, releva o relanza la tarea elegida en el `state.sqlite` que le corresponde.

use crate::app::{worktree_name, TuiApp};
use chrono::{DateTime, Utc};
use ratatui::layout::{Constraint, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::widgets::{Block, Borders, Row, Table};
use ratatui::Frame;
use std::path::PathBuf;
use vaimaca_protocol::TaskStatus;

/// Una fila de la vista.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProcessRow {
    pub swarm: bool,
    pub worktree: String,
    pub branch: String,
    /// Id de la tarea (vacío en un swarm) y título.
    pub task_id: String,
    pub title: String,
    pub provider: String,
    pub status: String,
    pub since: Option<DateTime<Utc>>,
    /// Checkout cuyo `state.sqlite` tiene la tarea (para las acciones).
    pub repo_root: PathBuf,
}

fn status_es(s: TaskStatus) -> &'static str {
    match s {
        TaskStatus::Running => "corriendo",
        TaskStatus::Verifying => "verificando",
        TaskStatus::CrossReview => "en revisión",
        TaskStatus::AwaitingApproval => "espera tu merge",
        TaskStatus::Merged => "mergeada",
        TaskStatus::Failed => "falló",
        TaskStatus::Blocked => "bloqueada",
        TaskStatus::Cancelled => "cancelada",
        TaskStatus::Pending | TaskStatus::Ready => "pendiente",
    }
}

fn running(s: TaskStatus) -> bool {
    matches!(
        s,
        TaskStatus::Running | TaskStatus::Verifying | TaskStatus::CrossReview
    )
}

/// Swarms y tareas en curso: primero los de este worktree, después los de los demás.
pub fn process_rows(app: &TuiApp, own_root: &std::path::Path) -> Vec<ProcessRow> {
    let own = worktree_name(own_root);
    let mut rows = Vec::new();
    if let Some(title) = &app.swarm_running {
        rows.push(ProcessRow {
            swarm: true,
            worktree: own.clone(),
            branch: app.base_branch.clone(),
            task_id: String::new(),
            title: title.clone(),
            provider: "-".into(),
            status: "swarm en curso".into(),
            since: None,
            repo_root: own_root.to_path_buf(),
        });
    }
    for r in app.runs.iter().filter(|r| running(r.task.status)) {
        rows.push(ProcessRow {
            swarm: false,
            worktree: own.clone(),
            branch: app.base_branch.clone(),
            task_id: r.task.spec.id.clone(),
            title: r.task.spec.title.clone(),
            provider: r.task.last_provider.clone().unwrap_or_else(|| "-".into()),
            status: status_es(r.task.status).into(),
            since: Some(r.task.created_at),
            repo_root: own_root.to_path_buf(),
        });
    }
    for e in &app.external_swarms {
        rows.push(ProcessRow {
            swarm: true,
            worktree: worktree_name(&e.repo_root),
            branch: e.base_branch.clone(),
            task_id: String::new(),
            title: e.title.clone(),
            provider: "-".into(),
            status: if e.lost {
                "⚠ cortado".into()
            } else {
                "swarm en curso".into()
            },
            since: Some(e.started_at),
            repo_root: e.repo_root.clone(),
        });
    }
    for t in &app.external_tasks {
        let status = if t.entry.lost {
            "⚠ huérfana".to_string()
        } else {
            t.run
                .as_ref()
                .map(|r| status_es(r.task.status).to_string())
                .unwrap_or_else(|| "corriendo".into())
        };
        rows.push(ProcessRow {
            swarm: false,
            worktree: t.worktree.clone(),
            branch: t.entry.base_branch.clone(),
            task_id: t.entry.task_id.clone(),
            title: t.entry.title.clone(),
            provider: t
                .run
                .as_ref()
                .and_then(|r| r.task.last_provider.clone())
                .unwrap_or_else(|| "-".into()),
            status,
            since: Some(t.entry.started_at),
            repo_root: t.entry.repo_root.clone(),
        });
    }
    rows
}

/// Cancelar, relevar o relanzar una tarea en el `state.sqlite` de su worktree (lo toma la
/// ejecución que la tiene o, al relanzar, el orquestador de su swarm). Devuelve el mensaje.
pub fn request_action(
    repo: &std::path::Path,
    task_id: &str,
    kind: vaimaca_daemon::TaskRequestKind,
) -> anyhow::Result<String> {
    use vaimaca_daemon::TaskRequestKind as K;
    let store = vaimaca_daemon::SqliteStore::open(repo)?;
    let running = store.claim_holder(task_id)?.is_some();
    let wt = worktree_name(repo);
    Ok(match (kind, running) {
        (K::Relaunch, true) => {
            format!("`{task_id}` ({wt}) sigue corriendo; para cambiar de agente use [l] relevar")
        }
        (K::Relaunch, false) => {
            store.request_task_action(task_id, kind)?;
            format!(
                "↻ Pedido de relanzar `{task_id}` ({wt}): lo toma el orquestador de su swarm. Sin swarm: `vaimaca retry {task_id} --mismo-id` en {}",
                repo.display()
            )
        }
        (_, false) => format!("`{task_id}` ({wt}) no está corriendo ahora"),
        (K::Cancel, true) => {
            store.request_task_action(task_id, kind)?;
            format!("⏹ Cancelando `{task_id}` ({wt})… (en unos segundos)")
        }
        (K::Relay, true) => {
            store.request_task_action(task_id, kind)?;
            format!("🔁 Relevando `{task_id}` ({wt}) a otro proveedor…")
        }
    })
}

pub fn render_processes(frame: &mut Frame<'_>, area: Rect, app: &TuiApp) {
    let rows = process_rows(app, &app.repo_root);
    let selected = app.processes_selected.min(rows.len().saturating_sub(1));
    let now = Utc::now();
    let pending = app.permission_queue.len();
    let header = Row::new([
        "",
        "Worktree",
        "Rama",
        "Tarea",
        "Proveedor",
        "Estado",
        "Hace",
    ])
    .style(
        Style::default()
            .fg(Color::Yellow)
            .add_modifier(Modifier::BOLD),
    );
    let body: Vec<Row<'_>> = rows
        .iter()
        .enumerate()
        .map(|(i, r)| {
            let since = r
                .since
                .map(|t| format!("{}m", (now - t).num_minutes().max(0)))
                .unwrap_or_else(|| "-".into());
            let task = if r.swarm {
                r.title.clone()
            } else {
                format!("{} · {}", r.task_id, r.title)
            };
            let color = if r.status.starts_with('⚠') {
                Color::LightRed
            } else if r.swarm {
                Color::Magenta
            } else {
                Color::White
            };
            let mut style = Style::default().fg(color);
            if i == selected {
                style = style.bg(Color::DarkGray).add_modifier(Modifier::BOLD);
            }
            Row::new([
                if r.swarm { "🧭" } else { "▶" }.to_string(),
                r.worktree.clone(),
                r.branch.clone(),
                task,
                r.provider.clone(),
                r.status.clone(),
                since,
            ])
            .style(style)
        })
        .collect();
    let empty = body.is_empty();
    let title = format!(
        " Procesos de Vaimaca · todos los worktrees · {} {}· [↑/↓] elegir · [t] cancelar · [l] relevar · [r] relanzar · [w] permisos · [v/Esc] volver ",
        rows.len(),
        if pending > 0 {
            format!("· 🔐 {pending} permiso(s) ")
        } else {
            String::new()
        }
    );
    let table = Table::new(
        body,
        [
            Constraint::Length(2),
            Constraint::Percentage(20),
            Constraint::Percentage(16),
            Constraint::Percentage(36),
            Constraint::Percentage(12),
            Constraint::Percentage(11),
            Constraint::Length(6),
        ],
    )
    .header(header)
    .block(
        Block::default()
            .title(title)
            .borders(Borders::ALL)
            .border_style(Style::default().fg(Color::Cyan)),
    );
    frame.render_widget(table, area);
    if empty {
        let inner = Rect {
            x: area.x + 2,
            y: area.y + 2,
            width: area.width.saturating_sub(4),
            height: 1,
        };
        frame.render_widget(
            ratatui::widgets::Paragraph::new(
                "No hay swarms ni tareas corriendo en ningún worktree.",
            )
            .style(Style::default().fg(Color::DarkGray)),
            inner,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::ExternalTask;
    use ratatui::backend::TestBackend;
    use ratatui::Terminal;

    #[test]
    fn lista_swarms_y_tareas_de_todos_los_worktrees() {
        let mut app = TuiApp::new("mi_repo", "main");
        let other = PathBuf::from("/home/u/mi_repo-dev-feature");
        app.external_swarms = vec![vaimaca_daemon::SwarmEntry {
            holder: "1@h#a:swarm".into(),
            title: "Feature".into(),
            repo_root: other.clone(),
            base_branch: "dev-feature".into(),
            event_log: "/x".into(),
            started_at: Utc::now(),
            heartbeat_at: Utc::now(),
            lost: false,
        }];
        app.external_tasks = vec![ExternalTask {
            key: "mi_repo-dev-feature/b1".into(),
            worktree: "mi_repo-dev-feature".into(),
            entry: vaimaca_daemon::TaskEntry {
                holder: "1@h#a:0".into(),
                task_id: "b1".into(),
                title: "Alta de rol".into(),
                repo_root: other.clone(),
                base_branch: "dev-feature".into(),
                event_log: "/x".into(),
                started_at: Utc::now(),
                heartbeat_at: Utc::now(),
                lost: true,
            },
            run: None,
        }];
        let own = PathBuf::from("/home/u/mi_repo");
        app.repo_root = own.clone();
        let rows = process_rows(&app, &own);
        assert_eq!(rows.len(), 2);
        assert!(rows[0].swarm && rows[0].branch == "dev-feature");
        assert_eq!(
            (
                rows[1].task_id.as_str(),
                rows[1].status.as_str(),
                &rows[1].repo_root
            ),
            ("b1", "⚠ huérfana", &other)
        );

        let mut terminal = Terminal::new(TestBackend::new(160, 12)).unwrap();
        terminal
            .draw(|f| render_processes(f, f.area(), &app))
            .unwrap();
        let text: String = terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|c| c.symbol())
            .collect();
        assert!(text.contains("mi_repo-dev-feature") && text.contains("b1 · Alta de rol"));
        assert!(text.contains("huérfana"));
    }

    #[test]
    fn las_acciones_van_al_state_sqlite_del_otro_worktree() {
        use vaimaca_daemon::TaskRequestKind as K;
        let repo = std::env::temp_dir().join(format!("vaimaca-proc-{}", std::process::id()));
        std::fs::create_dir_all(&repo).unwrap();
        let store = vaimaca_daemon::SqliteStore::open(&repo).unwrap();
        // Sin ejecución viva: cancelar no aplica y relanzar deja el pedido para su swarm.
        let msg = request_action(&repo, "b1", K::Cancel).unwrap();
        assert!(msg.contains("no está corriendo"), "{msg}");
        let msg = request_action(&repo, "b1", K::Relaunch).unwrap();
        assert!(msg.contains("relanzar `b1`"), "{msg}");
        assert_eq!(store.take_task_request("b1"), Some(K::Relaunch));
        let _ = std::fs::remove_dir_all(&repo);
    }
}
