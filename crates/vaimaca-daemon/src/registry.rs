//! Registro global de swarms y tareas en curso, compartido por todos los procesos de Vaimaca de la
//! máquina sin importar el repo, el worktree ni la rama. Vive junto al registro de cuentas
//! (`~/.local/state/vaimaca/processes.sqlite`). Cada swarm supervisado se anota al arrancar,
//! late cada 30 s y se marca terminado al salir; uno que dejó de latir sin terminar se cortó
//! (proceso muerto). La TUI lo usa para mostrar en la estación del orquestador los swarms de
//! otras terminales y seguir sus avisos (`event_log`).

use crate::ledger::AccountLedger;
use anyhow::{Context, Result};
use chrono::{DateTime, Duration, Utc};
use rusqlite::{params, Connection};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

/// Sin latido por más que esto, un swarm sin terminar se da por cortado.
const STALE_AFTER: i64 = 120;
/// Los cortados se muestran por un día; después se olvidan.
const FORGET_AFTER_HOURS: i64 = 24;

/// Una tarea que corre en algún proceso de Vaimaca (`run`, `retry`, swarm o TUI).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskEntry {
    /// Ejecución dueña (el holder de su reserva).
    pub holder: String,
    pub task_id: String,
    pub title: String,
    /// Checkout donde vive su `state.sqlite` (estado, permisos, pedidos).
    pub repo_root: PathBuf,
    pub base_branch: String,
    pub event_log: PathBuf,
    pub started_at: DateTime<Utc>,
    pub heartbeat_at: DateTime<Utc>,
    /// Dejó de latir sin terminar: su proceso murió.
    pub lost: bool,
}

#[derive(Clone)]
pub struct SwarmRegistry {
    conn: Arc<Mutex<Connection>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SwarmEntry {
    /// Proceso dueño (`claim_holder_id`).
    pub holder: String,
    pub title: String,
    pub repo_root: PathBuf,
    pub base_branch: String,
    /// `events.jsonl` con los avisos del orquestador de ese swarm.
    pub event_log: PathBuf,
    pub started_at: DateTime<Utc>,
    pub heartbeat_at: DateTime<Utc>,
    /// Dejó de latir sin terminar: el proceso murió.
    pub lost: bool,
}

impl SwarmRegistry {
    pub fn open_global() -> Result<Self> {
        Self::open_in(AccountLedger::default_dir())
    }

    pub fn open_in(dir: impl AsRef<Path>) -> Result<Self> {
        let dir = dir.as_ref();
        std::fs::create_dir_all(dir)
            .with_context(|| format!("no se pudo crear {}", dir.display()))?;
        let path = dir.join("processes.sqlite");
        let conn = Connection::open(&path)
            .with_context(|| format!("no se pudo abrir {}", path.display()))?;
        conn.execute_batch(
            "PRAGMA journal_mode = WAL;
             PRAGMA busy_timeout = 5000;
             CREATE TABLE IF NOT EXISTS swarms (
                 holder TEXT PRIMARY KEY,
                 title TEXT NOT NULL,
                 repo_root TEXT NOT NULL,
                 base_branch TEXT NOT NULL,
                 event_log TEXT NOT NULL,
                 started_at TEXT NOT NULL,
                 heartbeat_at TEXT NOT NULL,
                 finished_at TEXT
             );
             CREATE TABLE IF NOT EXISTS tasks (
                 holder TEXT PRIMARY KEY,
                 task_id TEXT NOT NULL,
                 title TEXT NOT NULL,
                 repo_root TEXT NOT NULL,
                 base_branch TEXT NOT NULL,
                 event_log TEXT NOT NULL,
                 started_at TEXT NOT NULL,
                 heartbeat_at TEXT NOT NULL
             );",
        )?;
        Ok(Self {
            conn: Arc::new(Mutex::new(conn)),
        })
    }

    /// Anota un swarm que arranca. Borra los cortados del mismo plan en el mismo repo: este
    /// los reemplaza (p. ej. un `swarm --resume`).
    pub fn register(
        &self,
        holder: &str,
        title: &str,
        repo_root: &Path,
        base_branch: &str,
        event_log: &Path,
    ) -> Result<()> {
        let conn = self.conn.lock().expect("registry mutex");
        let now = Utc::now().to_rfc3339();
        let repo = repo_root.display().to_string();
        conn.execute(
            "DELETE FROM swarms WHERE repo_root = ?1 AND title = ?2 AND holder != ?3",
            params![repo, title, holder],
        )?;
        conn.execute(
            "INSERT INTO swarms (holder, title, repo_root, base_branch, event_log, started_at, heartbeat_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?6)
             ON CONFLICT(holder) DO UPDATE SET title = excluded.title, repo_root = excluded.repo_root,
                 base_branch = excluded.base_branch, event_log = excluded.event_log,
                 started_at = excluded.started_at, heartbeat_at = excluded.heartbeat_at,
                 finished_at = NULL",
            params![
                holder,
                title,
                repo,
                base_branch,
                event_log.display().to_string(),
                now
            ],
        )?;
        Ok(())
    }

    pub fn heartbeat(&self, holder: &str) -> Result<()> {
        let conn = self.conn.lock().expect("registry mutex");
        conn.execute(
            "UPDATE swarms SET heartbeat_at = ?2 WHERE holder = ?1 AND finished_at IS NULL",
            params![holder, Utc::now().to_rfc3339()],
        )?;
        Ok(())
    }

    /// El swarm terminó (bien o cortado por el usuario): sale del registro.
    pub fn finish(&self, holder: &str) -> Result<()> {
        let conn = self.conn.lock().expect("registry mutex");
        conn.execute("DELETE FROM swarms WHERE holder = ?1", params![holder])?;
        Ok(())
    }

    /// Swarms en curso y los que se cortaron en el último día, del más nuevo al más viejo.
    pub fn list(&self) -> Result<Vec<SwarmEntry>> {
        let conn = self.conn.lock().expect("registry mutex");
        let forget = (Utc::now() - Duration::hours(FORGET_AFTER_HOURS)).to_rfc3339();
        conn.execute(
            "DELETE FROM swarms WHERE heartbeat_at < ?1",
            params![forget],
        )?;
        let mut stmt = conn.prepare(
            "SELECT holder, title, repo_root, base_branch, event_log, started_at, heartbeat_at
             FROM swarms WHERE finished_at IS NULL ORDER BY started_at DESC",
        )?;
        let parse = |s: String| {
            DateTime::parse_from_rfc3339(&s)
                .map(|d| d.with_timezone(&Utc))
                .unwrap_or_else(|_| Utc::now())
        };
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, String>(4)?,
                r.get::<_, String>(5)?,
                r.get::<_, String>(6)?,
            ))
        })?;
        let now = Utc::now();
        let mut out = Vec::new();
        for row in rows {
            let (holder, title, repo, base, log, started, beat) = row?;
            let heartbeat_at = parse(beat);
            let lost = (now - heartbeat_at).num_seconds() > STALE_AFTER
                || !crate::db::holder_alive(holder.split(':').next().unwrap_or(&holder));
            out.push(SwarmEntry {
                holder,
                title,
                repo_root: PathBuf::from(repo),
                base_branch: base,
                event_log: PathBuf::from(log),
                started_at: parse(started),
                heartbeat_at,
                lost,
            });
        }
        Ok(out)
    }
}

/// Tareas (ver [`TaskEntry`]).
impl SwarmRegistry {
    pub fn register_task(
        &self,
        holder: &str,
        task_id: &str,
        title: &str,
        repo_root: &Path,
        base_branch: &str,
        event_log: &Path,
    ) -> Result<()> {
        let conn = self.conn.lock().expect("registry mutex");
        let now = Utc::now().to_rfc3339();
        let repo = repo_root.display().to_string();
        // Una ejecución anterior de la misma tarea que murió queda reemplazada.
        conn.execute(
            "DELETE FROM tasks WHERE repo_root = ?1 AND task_id = ?2 AND holder != ?3",
            params![repo, task_id, holder],
        )?;
        conn.execute(
            "INSERT OR REPLACE INTO tasks
                 (holder, task_id, title, repo_root, base_branch, event_log, started_at, heartbeat_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?7)",
            params![
                holder,
                task_id,
                title,
                repo,
                base_branch,
                event_log.display().to_string(),
                now
            ],
        )?;
        Ok(())
    }

    pub fn heartbeat_task(&self, holder: &str) -> Result<()> {
        let conn = self.conn.lock().expect("registry mutex");
        conn.execute(
            "UPDATE tasks SET heartbeat_at = ?2 WHERE holder = ?1",
            params![holder, Utc::now().to_rfc3339()],
        )?;
        Ok(())
    }

    pub fn finish_task(&self, holder: &str) -> Result<()> {
        let conn = self.conn.lock().expect("registry mutex");
        conn.execute("DELETE FROM tasks WHERE holder = ?1", params![holder])?;
        Ok(())
    }

    /// Tareas en curso y las que quedaron huérfanas en el último día, de la más nueva a la más
    /// vieja.
    pub fn list_tasks(&self) -> Result<Vec<TaskEntry>> {
        let conn = self.conn.lock().expect("registry mutex");
        let forget = (Utc::now() - Duration::hours(FORGET_AFTER_HOURS)).to_rfc3339();
        conn.execute("DELETE FROM tasks WHERE heartbeat_at < ?1", params![forget])?;
        let mut stmt = conn.prepare(
            "SELECT holder, task_id, title, repo_root, base_branch, event_log, started_at, heartbeat_at
             FROM tasks ORDER BY started_at DESC",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, String>(4)?,
                r.get::<_, String>(5)?,
                r.get::<_, String>(6)?,
                r.get::<_, String>(7)?,
            ))
        })?;
        let now = Utc::now();
        let mut out = Vec::new();
        for row in rows {
            let (holder, task_id, title, repo, base, log, started, beat) = row?;
            let heartbeat_at = parse_time(beat);
            let lost = (now - heartbeat_at).num_seconds() > STALE_AFTER
                || !crate::db::holder_alive(holder.split(':').next().unwrap_or(&holder));
            out.push(TaskEntry {
                holder,
                task_id,
                title,
                repo_root: PathBuf::from(repo),
                base_branch: base,
                event_log: PathBuf::from(log),
                started_at: parse_time(started),
                heartbeat_at,
                lost,
            });
        }
        Ok(out)
    }
}

fn parse_time(s: String) -> DateTime<Utc> {
    DateTime::parse_from_rfc3339(&s)
        .map(|d| d.with_timezone(&Utc))
        .unwrap_or_else(|_| Utc::now())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn anota_late_detecta_cortados_y_olvida_los_terminados() {
        let dir = std::env::temp_dir().join(format!("vaimaca-registry-{}", std::process::id()));
        let reg = SwarmRegistry::open_in(&dir).unwrap();
        let me = format!("{}:swarm", crate::db::claim_holder_id());
        let repo = Path::new("/tmp/repo-a");
        let log = Path::new("/tmp/repo-a/.vaimaca/runs/_orquestador/events.jsonl");
        reg.register(&me, "Permisos", repo, "main", log).unwrap();
        // Un proceso que ya no existe, en otro worktree.
        reg.register(
            "999999999@nohost#0:swarm",
            "Otro",
            Path::new("/tmp/repo-b"),
            "dev",
            log,
        )
        .unwrap();
        let list = reg.list().unwrap();
        assert_eq!(list.len(), 2);
        let mine = list.iter().find(|e| e.holder == me).unwrap();
        assert!(!mine.lost && mine.title == "Permisos" && mine.base_branch == "main");

        // Otra máquina se juzga solo por el latido: se vence si deja de latir.
        {
            let conn = reg.conn.lock().unwrap();
            let old = (Utc::now() - Duration::seconds(STALE_AFTER + 5)).to_rfc3339();
            conn.execute(
                "UPDATE swarms SET heartbeat_at = ?1 WHERE title = 'Otro'",
                params![old],
            )
            .unwrap();
        }
        let otro = reg
            .list()
            .unwrap()
            .into_iter()
            .find(|e| e.title == "Otro")
            .unwrap();
        assert!(otro.lost);

        // Un swarm nuevo del mismo plan y repo reemplaza al cortado; terminar lo saca.
        reg.register(
            "888@nohost#1:swarm",
            "Otro",
            Path::new("/tmp/repo-b"),
            "dev",
            log,
        )
        .unwrap();
        assert_eq!(
            reg.list()
                .unwrap()
                .iter()
                .filter(|e| e.title == "Otro")
                .count(),
            1
        );
        reg.finish(&me).unwrap();
        assert!(reg.list().unwrap().iter().all(|e| e.holder != me));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn las_tareas_se_anotan_por_ejecucion_y_salen_al_terminar() {
        let dir = std::env::temp_dir().join(format!("vaimaca-registry-t-{}", std::process::id()));
        let reg = SwarmRegistry::open_in(&dir).unwrap();
        let me = format!("{}:0", crate::db::claim_holder_id());
        let log = Path::new("/tmp/wt/.vaimaca/runs/t1/events.jsonl");
        let wt = Path::new("/tmp/wt");
        reg.register_task("1@nohost#x:0", "t1", "viejo", wt, "dev", log)
            .unwrap();
        // La misma tarea relanzada reemplaza a la ejecución anterior.
        reg.register_task(&me, "t1", "Arreglar login", wt, "dev", log)
            .unwrap();
        let list = reg.list_tasks().unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!(
            (
                list[0].title.as_str(),
                list[0].lost,
                list[0].base_branch.as_str()
            ),
            ("Arreglar login", false, "dev")
        );
        reg.heartbeat_task(&me).unwrap();
        reg.finish_task(&me).unwrap();
        assert!(reg.list_tasks().unwrap().is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
