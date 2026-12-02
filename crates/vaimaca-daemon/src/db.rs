use crate::store::PersistedRun;
use anyhow::{Context, Result};
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use rusqlite::{params, Connection, OptionalExtension};
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use vaimaca_mcp::{BlackboardStore, BoardEntry, PermissionTicket};
use vaimaca_protocol::{
    bash_prefix_vigente, permission_covered_by, permission_rules_for, HandoffPacket,
    PermissionDecision, PermissionRequest,
};

/// Pedido de un humano (TUI o CLI) a la ejecución que tiene una tarea, posiblemente en otro
/// proceso. Matar a mano el proceso del agente se tomaba como fallo; esto es la vía limpia.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TaskRequestKind {
    /// Cancelar la tarea entera (cancela su `CancellationToken`, termina el árbol del agente).
    Cancel,
    /// Cortar el turno actual y pasarle la tarea a otro proveedor con su HandoffPacket.
    Relay,
    /// Volver a lanzar, en su mismo worktree, una tarea del swarm que se detuvo (fallida,
    /// bloqueada, cancelada o esperando OK). La toma el orquestador del swarm, no la ejecución.
    Relaunch,
}

impl TaskRequestKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Cancel => "cancel",
            Self::Relay => "relevar",
            Self::Relaunch => "relanzar",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "cancel" => Some(Self::Cancel),
            "relevar" => Some(Self::Relay),
            "relanzar" => Some(Self::Relaunch),
            _ => None,
        }
    }
}

/// SQLite (WAL mode) persistent state database stored at `<repo_root>/.vaimaca/state.sqlite`.
/// Stores task runs, handoff packets, Blackboard MCP entries, and quota events.
#[derive(Clone)]
pub struct SqliteStore {
    db_path: PathBuf,
    conn: Arc<Mutex<Connection>>,
    /// Esquema de `permission_rules`: `main`, o `reglas` (la base del checkout principal,
    /// adjunta) cuando el repo es un worktree enlazado de git (ver [`checkout_principal`]).
    rules: &'static str,
}

/// Raíz del checkout principal si `repo_root` es un worktree enlazado de git (su `.git` es un
/// archivo `gitdir: …/.git/worktrees/<nombre>`); None si es el principal o no se puede leer.
fn checkout_principal(repo_root: &Path) -> Option<PathBuf> {
    let git = std::fs::read_to_string(repo_root.join(".git")).ok()?;
    let gitdir = PathBuf::from(git.trim().strip_prefix("gitdir:")?.trim());
    let gitdir = if gitdir.is_absolute() {
        gitdir
    } else {
        repo_root.join(gitdir)
    };
    let common = std::fs::read_to_string(gitdir.join("commondir")).ok()?;
    let common = gitdir.join(common.trim()).canonicalize().ok()?;
    if common.file_name()? != ".git" {
        return None;
    }
    let principal = common.parent()?.to_path_buf();
    (principal != repo_root.canonicalize().ok()?).then_some(principal)
}

impl SqliteStore {
    pub fn open(repo_root: impl AsRef<Path>) -> Result<Self> {
        let dir = repo_root.as_ref().join(".vaimaca");
        std::fs::create_dir_all(&dir)
            .with_context(|| format!("failed to create {}", dir.display()))?;
        let db_path = dir.join("state.sqlite");
        let conn = Connection::open(&db_path)
            .with_context(|| format!("failed to open SQLite db {}", db_path.display()))?;

        conn.execute_batch(
            "PRAGMA journal_mode = WAL;
             PRAGMA synchronous = NORMAL;
             PRAGMA busy_timeout = 5000;

             CREATE TABLE IF NOT EXISTS runs (
                 task_id TEXT PRIMARY KEY,
                 payload_json TEXT NOT NULL,
                 status TEXT NOT NULL,
                 updated_at TEXT NOT NULL
             );

             CREATE TABLE IF NOT EXISTS handoffs (
                 id INTEGER PRIMARY KEY AUTOINCREMENT,
                 task_id TEXT NOT NULL,
                 seq INTEGER NOT NULL,
                 from_provider TEXT NOT NULL,
                 reason TEXT NOT NULL,
                 packet_json TEXT NOT NULL,
                 created_at TEXT NOT NULL
             );

             CREATE TABLE IF NOT EXISTS blackboard (
                 key TEXT PRIMARY KEY,
                 author_provider TEXT NOT NULL,
                 task_id TEXT NOT NULL,
                 content TEXT NOT NULL,
                 updated_at TEXT NOT NULL
             );

             CREATE TABLE IF NOT EXISTS claims (
                 task_id TEXT PRIMARY KEY,
                 holder TEXT NOT NULL,
                 owned_paths TEXT NOT NULL,
                 expires_at TEXT NOT NULL,
                 claimed_at TEXT NOT NULL
             );

             CREATE TABLE IF NOT EXISTS quota_events (
                 id INTEGER PRIMARY KEY AUTOINCREMENT,
                 provider_id TEXT NOT NULL,
                 scope TEXT NOT NULL,
                 message TEXT NOT NULL,
                 created_at TEXT NOT NULL
             );

             CREATE TABLE IF NOT EXISTS permission_requests (
                 id INTEGER PRIMARY KEY AUTOINCREMENT,
                 task_id TEXT NOT NULL,
                 provider_id TEXT NOT NULL,
                 tool_name TEXT NOT NULL,
                 input_json TEXT NOT NULL,
                 status TEXT NOT NULL DEFAULT 'pending',
                 created_at TEXT NOT NULL,
                 decided_at TEXT
             );
             CREATE INDEX IF NOT EXISTS permission_requests_pending
                 ON permission_requests(status);

             CREATE TABLE IF NOT EXISTS permission_rules (
                 rule_key TEXT PRIMARY KEY,
                 tool_name TEXT NOT NULL,
                 subject TEXT NOT NULL,
                 created_at TEXT NOT NULL
             );

             -- «Una vez»: vale para los turnos siguientes de la misma tarea (retry --mismo-id incluido).
             CREATE TABLE IF NOT EXISTS permission_task_grants (
                 task_id TEXT NOT NULL,
                 rule_key TEXT NOT NULL,
                 tool_name TEXT NOT NULL,
                 subject TEXT NOT NULL,
                 created_at TEXT NOT NULL,
                 PRIMARY KEY (task_id, rule_key)
             );

             CREATE TABLE IF NOT EXISTS task_requests (
                 task_id TEXT PRIMARY KEY,
                 kind TEXT NOT NULL,
                 created_at TEXT NOT NULL
             );",
        )?;
        // Las reglas «siempre» son del proyecto: los worktrees enlazados usan las del principal.
        let rules = match checkout_principal(repo_root.as_ref()) {
            Some(principal) => {
                let dir = principal.join(".vaimaca");
                std::fs::create_dir_all(&dir)
                    .with_context(|| format!("failed to create {}", dir.display()))?;
                conn.execute(
                    "ATTACH DATABASE ?1 AS reglas",
                    params![dir.join("state.sqlite").to_string_lossy()],
                )?;
                conn.execute_batch(
                    "CREATE TABLE IF NOT EXISTS reglas.permission_rules (
                         rule_key TEXT PRIMARY KEY,
                         tool_name TEXT NOT NULL,
                         subject TEXT NOT NULL,
                         created_at TEXT NOT NULL
                     );",
                )?;
                "reglas"
            }
            None => "main",
        };
        backfill_permission_rules(&conn, rules)?;
        add_answer_column(&conn)?;

        Ok(Self {
            db_path,
            conn: Arc::new(Mutex::new(conn)),
            rules,
        })
    }

    /// Reserva atómica de una tarea y sus `owned_paths` entre procesos (CLI, TUI, daemon).
    /// Falla si otra ejecución viva tiene la misma tarea o rutas que se pisan. Las reservas
    /// vencidas o de procesos muertos en esta máquina se limpian antes de decidir.
    pub fn try_claim(
        &self,
        task_id: &str,
        owned_paths: &[String],
        holder: &str,
        ttl: chrono::Duration,
    ) -> Result<Result<(), ClaimConflict>> {
        let mut conn = self.conn.lock().expect("sqlite mutex");
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let now = Utc::now();
        let existing: Vec<(String, String, String, String)> = {
            let mut stmt =
                tx.prepare("SELECT task_id, holder, owned_paths, expires_at FROM claims")?;
            let rows = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?;
            rows.filter_map(|r| r.ok()).collect()
        };
        for (tid, h, paths_json, exp) in existing {
            let expired = DateTime::parse_from_rfc3339(&exp)
                .map(|e| e.with_timezone(&Utc) <= now)
                .unwrap_or(true);
            if expired || !holder_alive(&h) {
                tx.execute("DELETE FROM claims WHERE task_id = ?1", params![tid])?;
                continue;
            }
            if h == holder {
                continue;
            }
            if tid == task_id {
                return Ok(Err(ClaimConflict {
                    task_id: tid,
                    holder: h,
                    reason: "la tarea ya está en ejecución".into(),
                }));
            }
            let theirs: Vec<String> = serde_json::from_str(&paths_json).unwrap_or_default();
            if let Some((a, b)) = owned_paths.iter().find_map(|a| {
                theirs
                    .iter()
                    .find(|b| vaimaca_core::paths_overlap(a, b))
                    .map(|b| (a.clone(), b.clone()))
            }) {
                return Ok(Err(ClaimConflict {
                    task_id: tid,
                    holder: h,
                    reason: format!("rutas que se pisan: `{a}` con `{b}`"),
                }));
            }
        }
        tx.execute(
            "INSERT INTO claims (task_id, holder, owned_paths, expires_at, claimed_at)
             VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(task_id) DO UPDATE SET holder = excluded.holder,
                owned_paths = excluded.owned_paths, expires_at = excluded.expires_at,
                claimed_at = excluded.claimed_at",
            params![
                task_id,
                holder,
                serde_json::to_string(owned_paths)?,
                (now + ttl).to_rfc3339(),
                now.to_rfc3339()
            ],
        )?;
        tx.commit()?;
        Ok(Ok(()))
    }

    pub fn renew_claim(&self, task_id: &str, holder: &str, ttl: chrono::Duration) -> Result<()> {
        let conn = self.conn.lock().expect("sqlite mutex");
        conn.execute(
            "UPDATE claims SET expires_at = ?3 WHERE task_id = ?1 AND holder = ?2",
            params![task_id, holder, (Utc::now() + ttl).to_rfc3339()],
        )?;
        Ok(())
    }

    pub fn release_claim(&self, task_id: &str, holder: &str) -> Result<()> {
        let conn = self.conn.lock().expect("sqlite mutex");
        conn.execute(
            "DELETE FROM claims WHERE task_id = ?1 AND holder = ?2",
            params![task_id, holder],
        )?;
        Ok(())
    }

    /// Quién tiene reservada la tarea ahora (si es una ejecución viva).
    pub fn claim_holder(&self, task_id: &str) -> Result<Option<String>> {
        let conn = self.conn.lock().expect("sqlite mutex");
        let row: Option<(String, String)> = conn
            .query_row(
                "SELECT holder, expires_at FROM claims WHERE task_id = ?1",
                params![task_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        Ok(row.and_then(|(h, exp)| {
            let live = DateTime::parse_from_rfc3339(&exp)
                .map(|e| e.with_timezone(&Utc) > Utc::now())
                .unwrap_or(false);
            (live && holder_alive(&h)).then_some(h)
        }))
    }

    /// Pide a la ejecución que tenga la tarea (en cualquier proceso) que la cancele
    /// (`cancel`) o que releve al agente actual a otro proveedor (`relevar`).
    pub fn request_task_action(&self, task_id: &str, kind: TaskRequestKind) -> Result<()> {
        let conn = self.conn.lock().expect("sqlite mutex");
        conn.execute(
            "INSERT INTO task_requests (task_id, kind, created_at) VALUES (?1, ?2, ?3)
             ON CONFLICT(task_id) DO UPDATE SET kind = excluded.kind, created_at = excluded.created_at",
            params![task_id, kind.as_str(), Utc::now().to_rfc3339()],
        )?;
        Ok(())
    }

    /// Toma (y borra) el pedido pendiente para la tarea, si hay uno.
    pub fn take_task_request(&self, task_id: &str) -> Option<TaskRequestKind> {
        let conn = self.conn.lock().expect("sqlite mutex");
        let kind: Option<String> = conn
            .query_row(
                "DELETE FROM task_requests WHERE task_id = ?1 RETURNING kind",
                params![task_id],
                |r| r.get(0),
            )
            .optional()
            .ok()
            .flatten();
        kind.and_then(|k| TaskRequestKind::parse(&k))
    }

    /// Borra el registro de una tarea (p. ej. la del planificador de un `--dry-run`, o un id
    /// descartado que se vuelve a usar).
    pub fn delete_run(&self, task_id: &str) -> Result<()> {
        let conn = self.conn.lock().expect("sqlite mutex");
        conn.execute("DELETE FROM runs WHERE task_id = ?1", params![task_id])?;
        conn.execute(
            "DELETE FROM task_requests WHERE task_id = ?1",
            params![task_id],
        )?;
        Ok(())
    }

    pub fn db_path(&self) -> &Path {
        &self.db_path
    }

    pub fn save_run(&self, run: &PersistedRun) -> Result<()> {
        let payload = serde_json::to_string(run)?;
        let status = format!("{:?}", run.task.status);
        let updated = run.updated_at.to_rfc3339();
        let conn = self.conn.lock().expect("sqlite mutex");
        conn.execute(
            "INSERT INTO runs (task_id, payload_json, status, updated_at)
             VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(task_id) DO UPDATE SET
                payload_json = excluded.payload_json,
                status = excluded.status,
                updated_at = excluded.updated_at",
            params![run.task.spec.id, payload, status, updated],
        )?;
        Ok(())
    }

    pub fn load_run(&self, task_id: &str) -> Result<Option<PersistedRun>> {
        let conn = self.conn.lock().expect("sqlite mutex");
        let raw: Option<String> = conn
            .query_row(
                "SELECT payload_json FROM runs WHERE task_id = ?1",
                params![task_id],
                |row| row.get(0),
            )
            .optional()?;
        match raw {
            Some(s) => Ok(Some(serde_json::from_str(&s)?)),
            None => Ok(None),
        }
    }

    pub fn list_runs(&self) -> Result<Vec<PersistedRun>> {
        let conn = self.conn.lock().expect("sqlite mutex");
        let mut stmt = conn.prepare("SELECT payload_json FROM runs ORDER BY updated_at DESC")?;
        let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
        let mut out = Vec::new();
        for raw in rows.flatten() {
            if let Ok(run) = serde_json::from_str::<PersistedRun>(&raw) {
                out.push(run);
            }
        }
        Ok(out)
    }

    pub fn save_handoff(&self, task_id: &str, seq: u32, packet: &HandoffPacket) -> Result<()> {
        let packet_json = serde_json::to_string(packet)?;
        let created = packet.created_at.to_rfc3339();
        let conn = self.conn.lock().expect("sqlite mutex");
        conn.execute(
            "INSERT INTO handoffs (task_id, seq, from_provider, reason, packet_json, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![
                task_id,
                seq,
                packet.from_provider,
                packet.handoff_reason,
                packet_json,
                created
            ],
        )?;
        Ok(())
    }

    pub fn record_quota_event(&self, provider_id: &str, scope: &str, message: &str) -> Result<()> {
        let conn = self.conn.lock().expect("sqlite mutex");
        conn.execute(
            "INSERT INTO quota_events (provider_id, scope, message, created_at)
             VALUES (?1, ?2, ?3, ?4)",
            params![provider_id, scope, message, Utc::now().to_rfc3339()],
        )?;
        Ok(())
    }

    pub fn board_post_sync(
        &self,
        key: String,
        author_provider: String,
        task_id: String,
        content: String,
    ) -> Result<BoardEntry> {
        let now = Utc::now();
        let entry = BoardEntry {
            key,
            author_provider,
            task_id,
            content,
            updated_at: now,
        };
        let conn = self.conn.lock().expect("sqlite mutex");
        conn.execute(
            "INSERT INTO blackboard (key, author_provider, task_id, content, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(key) DO UPDATE SET
                author_provider = excluded.author_provider,
                task_id = excluded.task_id,
                content = excluded.content,
                updated_at = excluded.updated_at",
            params![
                entry.key,
                entry.author_provider,
                entry.task_id,
                entry.content,
                entry.updated_at.to_rfc3339()
            ],
        )?;
        Ok(entry)
    }

    pub fn board_read_sync(&self, key: &str) -> Result<Option<BoardEntry>> {
        let conn = self.conn.lock().expect("sqlite mutex");
        conn.query_row(
            "SELECT key, author_provider, task_id, content, updated_at FROM blackboard WHERE key = ?1",
            params![key],
            |row| {
                let ts_str: String = row.get(4)?;
                let updated_at = DateTime::parse_from_rfc3339(&ts_str)
                    .map(|dt| dt.with_timezone(&Utc))
                    .unwrap_or_else(|_| Utc::now());
                Ok(BoardEntry {
                    key: row.get(0)?,
                    author_provider: row.get(1)?,
                    task_id: row.get(2)?,
                    content: row.get(3)?,
                    updated_at,
                })
            },
        )
        .optional()
        .map_err(Into::into)
    }

    pub fn board_list_sync(&self) -> Result<Vec<BoardEntry>> {
        let conn = self.conn.lock().expect("sqlite mutex");
        let mut stmt = conn.prepare(
            "SELECT key, author_provider, task_id, content, updated_at FROM blackboard ORDER BY key ASC",
        )?;
        let rows = stmt.query_map([], |row| {
            let ts_str: String = row.get(4)?;
            let updated_at = DateTime::parse_from_rfc3339(&ts_str)
                .map(|dt| dt.with_timezone(&Utc))
                .unwrap_or_else(|_| Utc::now());
            Ok(BoardEntry {
                key: row.get(0)?,
                author_provider: row.get(1)?,
                task_id: row.get(2)?,
                content: row.get(3)?,
                updated_at,
            })
        })?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }
}

/// Respuestas de `AskUserQuestion` (bases creadas antes no tienen la columna).
fn add_answer_column(conn: &Connection) -> Result<()> {
    let has: bool = conn
        .prepare(
            "SELECT 1 FROM pragma_table_info('permission_requests') WHERE name = 'answer_json'",
        )?
        .exists([])?;
    if !has {
        conn.execute_batch("ALTER TABLE permission_requests ADD COLUMN answer_json TEXT")?;
    }
    Ok(())
}

/// Pone las reglas al día con la lógica actual: borra las de Bash que ya no valen (el comando
/// entero que guardaban versiones anteriores, o un prefijo que hoy siempre pregunta) y agrega
/// las que deja el historial de aprobaciones de esta base. No borra las demás: las reglas
/// pueden ser compartidas con otros worktrees, que tienen su propio historial.
fn backfill_permission_rules(conn: &Connection, rules: &str) -> Result<()> {
    // Una sola transacción: otro proceso nunca ve las reglas a medio rehacer.
    let tx = conn.unchecked_transaction()?;
    let conn = &*tx;
    let viejas: Vec<String> = conn
        .prepare(&format!(
            "SELECT rule_key FROM {rules}.permission_rules WHERE tool_name = 'Bash'"
        ))?
        .query_map([], |r| r.get(0))?
        .collect::<std::result::Result<_, _>>()?;
    for key in viejas {
        if !key
            .strip_prefix("bash-prefix:")
            .is_some_and(bash_prefix_vigente)
        {
            conn.execute(
                &format!("DELETE FROM {rules}.permission_rules WHERE rule_key = ?1"),
                params![key],
            )?;
        }
    }
    conn.execute(
        "DELETE FROM permission_task_grants WHERE tool_name = 'Bash'",
        [],
    )?;
    let mut stmt = conn.prepare(
        "SELECT task_id, tool_name, input_json, status, COALESCE(decided_at, created_at)
         FROM permission_requests WHERE status IN ('allow_once', 'allow_always')",
    )?;
    let rows = stmt
        .query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, String>(4)?,
            ))
        })?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    for (task_id, tool, input, status, when) in rows {
        let input: Value = serde_json::from_str(&input).unwrap_or(Value::Null);
        for (key, subject) in permission_rules_for(&tool, &input) {
            if status == "allow_always" {
                conn.execute(
                    &format!(
                        "INSERT OR IGNORE INTO {rules}.permission_rules
                             (rule_key, tool_name, subject, created_at)
                         VALUES (?1, ?2, ?3, ?4)"
                    ),
                    params![key, tool, subject, when],
                )?;
            } else {
                conn.execute(
                    "INSERT OR IGNORE INTO permission_task_grants
                         (task_id, rule_key, tool_name, subject, created_at)
                     VALUES (?1, ?2, ?3, ?4, ?5)",
                    params![task_id, key, tool, subject, when],
                )?;
            }
        }
    }
    drop(stmt);
    tx.commit()?;
    Ok(())
}

/// Aprobación humana de permisos (ver `vaimaca_protocol::permission`).
impl SqliteStore {
    /// Registra un pedido, salvo que ya lo cubra una regla «siempre» del proyecto o algo que se
    /// aprobó antes en esta misma tarea (exacto, o por el prefijo de cada parte del comando).
    pub fn permission_ask_sync(
        &self,
        task_id: &str,
        provider_id: &str,
        tool_name: &str,
        input: &Value,
    ) -> Result<PermissionTicket> {
        let conn = self.conn.lock().expect("sqlite mutex");
        let error = std::cell::RefCell::new(None);
        let known = |key: &str| -> bool {
            let r = conn
                .query_row(
                    &format!(
                        "SELECT 1 FROM {}.permission_rules WHERE rule_key = ?1
                     UNION ALL
                     SELECT 1 FROM permission_task_grants WHERE task_id = ?2 AND rule_key = ?1
                     LIMIT 1",
                        self.rules
                    ),
                    params![key, task_id],
                    |_| Ok(()),
                )
                .optional();
            match r {
                Ok(found) => found.is_some(),
                Err(e) => {
                    error.borrow_mut().get_or_insert(e);
                    false
                }
            }
        };
        let covered = permission_covered_by(tool_name, input, &known);
        if let Some(e) = error.into_inner() {
            return Err(e.into());
        }
        if covered {
            return Ok(PermissionTicket::PreApproved);
        }
        conn.execute(
            "INSERT INTO permission_requests (task_id, provider_id, tool_name, input_json, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![
                task_id,
                provider_id,
                tool_name,
                input.to_string(),
                Utc::now().to_rfc3339()
            ],
        )?;
        Ok(PermissionTicket::Pending(conn.last_insert_rowid()))
    }

    pub fn permission_poll_sync(&self, id: i64) -> Result<Option<PermissionDecision>> {
        let conn = self.conn.lock().expect("sqlite mutex");
        let status: Option<String> = conn
            .query_row(
                "SELECT status FROM permission_requests WHERE id = ?1",
                params![id],
                |r| r.get(0),
            )
            .optional()?;
        Ok(match status.as_deref() {
            Some("allow_once") | Some("answered") => Some(PermissionDecision::AllowOnce),
            Some("allow_always") => Some(PermissionDecision::AllowAlways),
            Some("deny") | Some("expired") | None => Some(PermissionDecision::Deny),
            _ => None,
        })
    }

    /// Pedidos sin responder, del más viejo al más nuevo.
    pub fn permission_pending(&self) -> Result<Vec<PermissionRequest>> {
        self.permission_with_status("pending")
    }

    /// Pedidos que vencieron sin respuesta (el agente siguió sin ese permiso). Se pueden
    /// aprobar igual con [`Self::permission_decide`] para relanzar la tarea con el permiso.
    pub fn permission_expired(&self) -> Result<Vec<PermissionRequest>> {
        self.permission_with_status("expired")
    }

    fn permission_with_status(&self, status: &str) -> Result<Vec<PermissionRequest>> {
        let conn = self.conn.lock().expect("sqlite mutex");
        let mut stmt = conn.prepare(
            "SELECT id, task_id, provider_id, tool_name, input_json, created_at
             FROM permission_requests WHERE status = ?1 ORDER BY id",
        )?;
        let rows = stmt.query_map(params![status], |r| {
            let input: String = r.get(4)?;
            let created: String = r.get(5)?;
            Ok(PermissionRequest {
                id: r.get(0)?,
                task_id: r.get(1)?,
                provider_id: r.get(2)?,
                tool_name: r.get(3)?,
                input: serde_json::from_str(&input).unwrap_or(Value::String(input)),
                created_at: DateTime::parse_from_rfc3339(&created)
                    .map(|d| d.with_timezone(&Utc))
                    .unwrap_or_else(|_| Utc::now()),
            })
        })?;
        Ok(rows.collect::<std::result::Result<_, _>>()?)
    }

    /// Hay un pedido de esta tarea esperando respuesta (el agente no está colgado: espera).
    pub fn permission_pending_for(&self, task_id: &str) -> bool {
        let conn = self.conn.lock().expect("sqlite mutex");
        conn.query_row(
            "SELECT 1 FROM permission_requests WHERE status = 'pending' AND task_id = ?1 LIMIT 1",
            params![task_id],
            |_| Ok(()),
        )
        .optional()
        .ok()
        .flatten()
        .is_some()
    }

    /// Responde un pedido. Devuelve false si ya estaba resuelto (otra ventana respondió antes).
    /// Un pedido vencido también se puede responder: el permiso queda para cuando se relance.
    /// «Siempre» guarda reglas del proyecto y «una vez» las guarda para el resto de la tarea:
    /// por prefijo de cada parte de un comando de Bash, o exactas (ver `permission_rules_for`).
    pub fn permission_decide(&self, id: i64, decision: PermissionDecision) -> Result<bool> {
        let conn = self.conn.lock().expect("sqlite mutex");
        let status = match decision {
            PermissionDecision::AllowOnce => "allow_once",
            PermissionDecision::AllowAlways => "allow_always",
            PermissionDecision::Deny => "deny",
        };
        let now = Utc::now().to_rfc3339();
        let changed = conn.execute(
            "UPDATE permission_requests SET status = ?1, decided_at = ?2
             WHERE id = ?3 AND status IN ('pending', 'expired')",
            params![status, now, id],
        )?;
        if changed == 1 && decision.allows() {
            let (task_id, tool, input): (String, String, String) = conn.query_row(
                "SELECT task_id, tool_name, input_json FROM permission_requests WHERE id = ?1",
                params![id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )?;
            let input: Value = serde_json::from_str(&input).unwrap_or(Value::Null);
            for (key, subject) in permission_rules_for(&tool, &input) {
                if decision == PermissionDecision::AllowAlways {
                    conn.execute(
                        &format!(
                            "INSERT OR IGNORE INTO {}.permission_rules
                                 (rule_key, tool_name, subject, created_at)
                             VALUES (?1, ?2, ?3, ?4)",
                            self.rules
                        ),
                        params![key, tool, subject, now],
                    )?;
                } else {
                    conn.execute(
                        "INSERT OR IGNORE INTO permission_task_grants
                             (task_id, rule_key, tool_name, subject, created_at)
                         VALUES (?1, ?2, ?3, ?4, ?5)",
                        params![task_id, key, tool, subject, now],
                    )?;
                }
            }
        }
        Ok(changed == 1)
    }

    pub fn permission_expire_sync(&self, id: i64) -> Result<()> {
        let conn = self.conn.lock().expect("sqlite mutex");
        conn.execute(
            "UPDATE permission_requests SET status = 'expired', decided_at = ?1
             WHERE id = ?2 AND status = 'pending'",
            params![Utc::now().to_rfc3339(), id],
        )?;
        Ok(())
    }

    /// Responde un `AskUserQuestion` pendiente con {pregunta: respuesta}. Devuelve false si ya
    /// estaba resuelto (otra ventana respondió, o el agente dejó de esperar).
    pub fn permission_answer(&self, id: i64, answers: &Value) -> Result<bool> {
        let conn = self.conn.lock().expect("sqlite mutex");
        let changed = conn.execute(
            "UPDATE permission_requests SET status = 'answered', answer_json = ?1, decided_at = ?2
             WHERE id = ?3 AND status = 'pending'",
            params![answers.to_string(), Utc::now().to_rfc3339(), id],
        )?;
        Ok(changed == 1)
    }

    pub fn permission_answers_sync(&self, id: i64) -> Result<Option<Value>> {
        let conn = self.conn.lock().expect("sqlite mutex");
        let json: Option<String> = conn
            .query_row(
                "SELECT answer_json FROM permission_requests WHERE id = ?1",
                params![id],
                |r| r.get(0),
            )
            .optional()?
            .flatten();
        Ok(json.and_then(|j| serde_json::from_str(&j).ok()))
    }

    /// Reglas «siempre» del proyecto: (herramienta, lo que permiten).
    pub fn permission_rules(&self) -> Result<Vec<(String, String)>> {
        let conn = self.conn.lock().expect("sqlite mutex");
        let mut stmt = conn.prepare(&format!(
            "SELECT tool_name, subject FROM {}.permission_rules ORDER BY created_at",
            self.rules
        ))?;
        let rows = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?;
        Ok(rows.collect::<std::result::Result<_, _>>()?)
    }
}

#[async_trait]
impl BlackboardStore for SqliteStore {
    async fn post(
        &self,
        key: String,
        author_provider: String,
        task_id: String,
        content: String,
    ) -> Result<BoardEntry> {
        let this = self.clone();
        tokio::task::spawn_blocking(move || {
            this.board_post_sync(key, author_provider, task_id, content)
        })
        .await?
    }

    async fn read(&self, key: &str) -> Result<Option<BoardEntry>> {
        let this = self.clone();
        let key = key.to_string();
        tokio::task::spawn_blocking(move || this.board_read_sync(&key)).await?
    }

    async fn list(&self) -> Result<Vec<BoardEntry>> {
        let this = self.clone();
        tokio::task::spawn_blocking(move || this.board_list_sync()).await?
    }

    async fn permission_ask(
        &self,
        task_id: &str,
        provider_id: &str,
        tool_name: &str,
        input: &Value,
    ) -> Result<PermissionTicket> {
        let this = self.clone();
        let (t, p, n, i) = (
            task_id.to_string(),
            provider_id.to_string(),
            tool_name.to_string(),
            input.clone(),
        );
        tokio::task::spawn_blocking(move || this.permission_ask_sync(&t, &p, &n, &i)).await?
    }

    async fn permission_poll(&self, id: i64) -> Result<Option<PermissionDecision>> {
        let this = self.clone();
        tokio::task::spawn_blocking(move || this.permission_poll_sync(id)).await?
    }

    async fn permission_expire(&self, id: i64) -> Result<()> {
        let this = self.clone();
        tokio::task::spawn_blocking(move || this.permission_expire_sync(id)).await?
    }

    async fn permission_decide(&self, id: i64, decision: PermissionDecision) -> Result<bool> {
        let this = self.clone();
        tokio::task::spawn_blocking(move || this.permission_decide(id, decision)).await?
    }

    async fn permission_answers(&self, id: i64) -> Result<Option<Value>> {
        let this = self.clone();
        tokio::task::spawn_blocking(move || this.permission_answers_sync(id)).await?
    }
}

/// Otra ejecución viva ya tiene la tarea o rutas que se pisan.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClaimConflict {
    pub task_id: String,
    pub holder: String,
    pub reason: String,
}

impl std::fmt::Display for ClaimConflict {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "ocupada: {} (tarea `{}`, ejecución {})",
            self.reason, self.task_id, self.holder
        )
    }
}

impl std::error::Error for ClaimConflict {}

pub(crate) fn this_host() -> String {
    std::fs::read_to_string("/etc/hostname")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .or_else(|| std::env::var("HOSTNAME").ok())
        .unwrap_or_else(|| "localhost".into())
}

/// Identificador de esta ejecución para las reservas: `pid@host#nonce`.
pub fn claim_holder_id() -> String {
    static NONCE: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    let nonce = NONCE.get_or_init(|| {
        format!(
            "{:x}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        )
    });
    format!("{}@{}#{}", std::process::id(), this_host(), nonce)
}

/// Una reserva de esta máquina cuyo proceso ya no existe se considera libre.
pub(crate) fn holder_alive(holder: &str) -> bool {
    let Some((pid, rest)) = holder.split_once('@') else {
        return true;
    };
    let host = rest.split('#').next().unwrap_or("");
    if host != this_host() {
        return true; // otra máquina: se confía en el vencimiento
    }
    match pid.parse::<u32>() {
        Ok(p) => pid_alive(p),
        Err(_) => true,
    }
}

/// El proceso existe en esta máquina. `kill(pid, 0)` no envía señal: ESRCH = no existe;
/// EPERM = existe pero es de otro usuario. A diferencia de `/proc`, sirve también en macOS.
pub(crate) fn pid_alive(pid: u32) -> bool {
    #[cfg(unix)]
    {
        // 0 o fuera de rango no es un pid válido (`kill(0, …)` apuntaría al grupo propio).
        let Ok(pid) = libc::pid_t::try_from(pid) else {
            return false;
        };
        if pid <= 0 {
            return false;
        }
        // SAFETY: con señal 0 kill solo comprueba que el proceso exista.
        let found = unsafe { libc::kill(pid, 0) } == 0;
        found || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
    }
    #[cfg(not(unix))]
    {
        let _ = pid;
        true
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::pid_alive;

    #[test]
    fn pid_alive_distingue_vivo_de_terminado() {
        assert!(pid_alive(std::process::id()));
        let mut child = std::process::Command::new("true").spawn().unwrap();
        let pid = child.id();
        child.wait().unwrap(); // recogido: el pid deja de existir
        assert!(!pid_alive(pid));
        assert!(!pid_alive(0));
    }
}
