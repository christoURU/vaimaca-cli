use crate::db::SqliteStore;
use anyhow::Result;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use vaimaca_protocol::{HandoffPacket, ReviewOutcome, TaskRecord, VerificationStatus};

/// Persisted state of a single task execution stored in SQLite WAL (`.vaimaca/state.sqlite`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PersistedRun {
    pub task: TaskRecord,
    pub base_branch: String,
    pub use_worktree: bool,
    pub last_summary: Option<String>,
    #[serde(default)]
    pub last_response: Option<String>,
    pub last_verification: Option<VerificationStatus>,
    #[serde(default)]
    pub last_review: Option<ReviewOutcome>,
    pub handoff_count: u32,
    pub stop_reason: Option<String>,
    pub updated_at: DateTime<Utc>,
}

/// Persistent RunStore backed by SQLite WAL + human-inspectable handoff JSON snapshots.
#[derive(Clone)]
pub struct RunStore {
    repo_root: PathBuf,
    sqlite: SqliteStore,
}

impl RunStore {
    pub fn open(repo_root: impl AsRef<Path>) -> Result<Self> {
        let root = repo_root.as_ref().to_path_buf();
        let sqlite = SqliteStore::open(&root)?;
        Ok(Self {
            repo_root: root,
            sqlite,
        })
    }

    pub fn sqlite(&self) -> &SqliteStore {
        &self.sqlite
    }

    pub fn run_dir(&self, task_id: &str) -> PathBuf {
        self.repo_root.join(".vaimaca").join("runs").join(task_id)
    }

    pub async fn save_run(&self, run: &PersistedRun) -> Result<()> {
        let sqlite = self.sqlite.clone();
        let run_clone = run.clone();
        tokio::task::spawn_blocking(move || sqlite.save_run(&run_clone)).await??;
        Ok(())
    }

    pub async fn save_handoff(
        &self,
        task_id: &str,
        index: u32,
        packet: &HandoffPacket,
    ) -> Result<PathBuf> {
        let sqlite = self.sqlite.clone();
        let tid = task_id.to_string();
        let pkt = packet.clone();
        tokio::task::spawn_blocking(move || sqlite.save_handoff(&tid, index, &pkt)).await??;

        let dir = self.run_dir(task_id);
        tokio::fs::create_dir_all(&dir).await?;
        let path = dir.join(format!("handoff-{index}.json"));
        let data = serde_json::to_string_pretty(packet)?;
        tokio::fs::write(&path, data).await?;
        Ok(path)
    }

    pub async fn load_run(&self, task_id: &str) -> Result<Option<PersistedRun>> {
        let sqlite = self.sqlite.clone();
        let tid = task_id.to_string();
        tokio::task::spawn_blocking(move || sqlite.load_run(&tid)).await?
    }

    pub async fn list_runs(&self) -> Result<Vec<PersistedRun>> {
        let sqlite = self.sqlite.clone();
        tokio::task::spawn_blocking(move || sqlite.list_runs()).await?
    }

    pub async fn record_quota_event(
        &self,
        provider_id: &str,
        scope: &str,
        message: &str,
    ) -> Result<()> {
        let sqlite = self.sqlite.clone();
        let pid = provider_id.to_string();
        let sc = scope.to_string();
        let msg = message.to_string();
        tokio::task::spawn_blocking(move || sqlite.record_quota_event(&pid, &sc, &msg)).await?
    }
}

/// Informe Markdown de una tarea (lo usan `vaimaca show` y la TUI para exportar).
pub fn render_task_report(r: &PersistedRun) -> String {
    let mut md = String::new();
    md.push_str(&format!(
        "# Tarea `{}`: {}\n\n",
        r.task.spec.id, r.task.spec.title
    ));
    md.push_str(&format!(
        "- Estado: `{:?}`\n- Rol: `{}`\n- Turnos: {} · Handoffs: {}\n- Último proveedor: {}\n- Rama base: `{}`\n- Actualizada: {}\n",
        r.task.status,
        r.task.spec.role,
        r.task.turns_used,
        r.handoff_count,
        r.task.last_provider.as_deref().unwrap_or("-"),
        r.base_branch,
        r.updated_at.with_timezone(&chrono::Local).format("%Y-%m-%d %H:%M")
    ));
    if let Some(c) = r.task.spec.complexity {
        md.push_str(&format!("- Complejidad: `{c}`\n"));
    }
    if let Some(agent) = &r.task.spec.agent_name {
        md.push_str(&format!("- Agente: `{agent}`\n"));
    }
    if let Some(reason) = &r.stop_reason {
        md.push_str(&format!("- Nota: {reason}\n"));
    }
    md.push_str(&format!("\n## Objetivo\n\n{}\n", r.task.spec.goal));
    if !r.task.routing_log.is_empty() {
        md.push_str("\n## Ruteo\n\n");
        for l in &r.task.routing_log {
            md.push_str(&format!("- {l}\n"));
        }
    }
    if let Some(v) = &r.last_verification {
        md.push_str(&format!(
            "\n## Verificación\n\n- `{}` → {}\n",
            v.last_command,
            if v.passed { "OK" } else { "FALLÓ" }
        ));
        if let Some(e) = &v.error_summary {
            md.push_str(&format!("- {e}\n"));
        }
    }
    if let Some(rev) = &r.last_review {
        md.push_str(&format!(
            "\n## Cross-Review ({})\n\n{}\n\n{}\n",
            rev.reviewer_provider,
            if rev.approved {
                "Aprobada"
            } else {
                "Rechazada"
            },
            rev.summary
        ));
        for i in &rev.issues {
            md.push_str(&format!("- {i}\n"));
        }
    }
    if let Some(c) = r
        .last_response
        .as_deref()
        .and_then(vaimaca_protocol::parse_closing_report)
    {
        for (title, items) in [
            ("Resultados", &c.results),
            ("Pendientes", &c.pending),
            ("Requiere tu OK", &c.needs_human),
            ("Próximos pasos", &c.next_steps),
        ] {
            md.push_str(&format!("\n## {title}\n\n"));
            if items.is_empty() {
                md.push_str("- Ninguno\n");
            }
            for i in items {
                md.push_str(&format!("- {i}\n"));
            }
        }
    }
    let respuesta = r
        .last_response
        .as_deref()
        .or(r.last_summary.as_deref())
        .unwrap_or("(sin respuesta registrada)");
    md.push_str(&format!("\n## Respuesta\n\n{}\n", respuesta.trim()));
    md
}
