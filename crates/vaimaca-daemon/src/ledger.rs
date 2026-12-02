//! Registro de cuentas compartido entre ejecuciones y proyectos.
//!
//! Las cuotas pertenecen a la cuenta (la suscripción), no al repositorio. Este registro guarda,
//! por `ProviderConfig::account_key`, los cooldowns vigentes y los turnos consumidos, para que:
//! - un `vaimaca run` nuevo no reintente una cuenta que ya llegó a su límite;
//! - un límite alcanzado en un proyecto se respete en los demás;
//! - el presupuesto propio por ventana (`budget`) y el panel de ahorro tengan datos reales.
//!
//! Por defecto vive en `$VAIMACA_STATE_DIR` o `~/.local/state/vaimaca/accounts.sqlite`.

use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use rusqlite::{params, Connection, OptionalExtension};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use vaimaca_protocol::{ProviderTier, QuotaScope};

#[derive(Clone)]
pub struct AccountLedger {
    path: PathBuf,
    conn: Arc<Mutex<Connection>>,
}

#[derive(Debug, Clone)]
pub struct StoredCooldown {
    pub account_key: String,
    pub until: DateTime<Utc>,
    pub scope: QuotaScope,
    pub reason: String,
}

#[derive(Debug, Clone, Default)]
pub struct AccountUsage {
    pub account_key: String,
    pub tier: String,
    pub turns: u64,
    pub input_tokens: u64,
    pub output_tokens: u64,
}

impl AccountLedger {
    /// Directorio de estado global: `$VAIMACA_STATE_DIR`, `$XDG_STATE_HOME/vaimaca` o
    /// `~/.local/state/vaimaca`.
    pub fn default_dir() -> PathBuf {
        if let Some(dir) = std::env::var_os("VAIMACA_STATE_DIR") {
            return PathBuf::from(dir);
        }
        if let Some(dir) = std::env::var_os("XDG_STATE_HOME") {
            return PathBuf::from(dir).join("vaimaca");
        }
        std::env::var_os("HOME")
            .map(|h| PathBuf::from(h).join(".local/state/vaimaca"))
            .unwrap_or_else(|| PathBuf::from(".vaimaca"))
    }

    pub fn open_global() -> Result<Self> {
        Self::open_in(Self::default_dir())
    }

    pub fn open_in(dir: impl AsRef<Path>) -> Result<Self> {
        let dir = dir.as_ref();
        std::fs::create_dir_all(dir)
            .with_context(|| format!("no se pudo crear {}", dir.display()))?;
        let path = dir.join("accounts.sqlite");
        let conn = Connection::open(&path)
            .with_context(|| format!("no se pudo abrir {}", path.display()))?;
        conn.execute_batch(
            "PRAGMA journal_mode = WAL;
             PRAGMA synchronous = NORMAL;
             PRAGMA busy_timeout = 5000;

             CREATE TABLE IF NOT EXISTS cooldowns (
                 account_key TEXT PRIMARY KEY,
                 until TEXT NOT NULL,
                 scope TEXT NOT NULL,
                 reason TEXT NOT NULL,
                 updated_at TEXT NOT NULL
             );

             CREATE TABLE IF NOT EXISTS turns (
                 id INTEGER PRIMARY KEY AUTOINCREMENT,
                 account_key TEXT NOT NULL,
                 provider_id TEXT NOT NULL,
                 tier TEXT NOT NULL,
                 input_tokens INTEGER NOT NULL,
                 output_tokens INTEGER NOT NULL,
                 created_at TEXT NOT NULL
             );
             CREATE INDEX IF NOT EXISTS idx_turns_account_time ON turns(account_key, created_at);

             -- Tareas que cada proceso de Vaimaca corre ahora en cada cuenta (ocupación compartida).
             CREATE TABLE IF NOT EXISTS leases (
                 account_key TEXT NOT NULL,
                 pid INTEGER NOT NULL,
                 host TEXT NOT NULL,
                 active INTEGER NOT NULL,
                 updated_at TEXT NOT NULL,
                 PRIMARY KEY (account_key, pid, host)
             );",
        )?;
        Ok(Self {
            path,
            conn: Arc::new(Mutex::new(conn)),
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Publica cuántas tareas corre este proceso en una cuenta (0 borra la fila).
    pub fn set_lease(&self, account_key: &str, active: usize) -> Result<()> {
        let conn = self.conn.lock().expect("ledger mutex");
        let (pid, host) = (std::process::id(), crate::db::this_host());
        if active == 0 {
            conn.execute(
                "DELETE FROM leases WHERE account_key = ?1 AND pid = ?2 AND host = ?3",
                params![account_key, pid, host],
            )?;
        } else {
            conn.execute(
                "INSERT INTO leases (account_key, pid, host, active, updated_at)
                 VALUES (?1, ?2, ?3, ?4, ?5)
                 ON CONFLICT(account_key, pid, host) DO UPDATE SET
                    active = excluded.active, updated_at = excluded.updated_at",
                params![
                    account_key,
                    pid,
                    host,
                    active as i64,
                    Utc::now().to_rfc3339()
                ],
            )?;
        }
        Ok(())
    }

    /// Tareas que los OTROS procesos vivos corren en esta cuenta. Las filas de procesos de esta
    /// máquina que ya no existen se borran; las de otra máquina valen 6 h desde su última
    /// actualización.
    pub fn external_load(&self, account_key: &str) -> Result<usize> {
        let conn = self.conn.lock().expect("ledger mutex");
        let (me, host) = (std::process::id(), crate::db::this_host());
        let mut stmt = conn
            .prepare("SELECT pid, host, active, updated_at FROM leases WHERE account_key = ?1")?;
        let rows = stmt
            .query_map(params![account_key], |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, i64>(2)?,
                    r.get::<_, String>(3)?,
                ))
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        drop(stmt);
        let cutoff = Utc::now() - chrono::Duration::hours(6);
        let mut total = 0usize;
        for (pid, h, active, updated) in rows {
            if h == host {
                if pid as u32 == me {
                    continue;
                }
                if !Path::new(&format!("/proc/{pid}")).exists() {
                    conn.execute(
                        "DELETE FROM leases WHERE account_key = ?1 AND pid = ?2 AND host = ?3",
                        params![account_key, pid, h],
                    )?;
                    continue;
                }
            } else if DateTime::parse_from_rfc3339(&updated)
                .map(|d| d.with_timezone(&Utc) < cutoff)
                .unwrap_or(true)
            {
                continue;
            }
            total += active.max(0) as usize;
        }
        Ok(total)
    }

    pub fn record_cooldown(
        &self,
        account_key: &str,
        until: DateTime<Utc>,
        scope: QuotaScope,
        reason: &str,
    ) -> Result<()> {
        let scope = serde_json::to_string(&scope)?;
        let conn = self.conn.lock().expect("ledger mutex");
        conn.execute(
            "INSERT INTO cooldowns (account_key, until, scope, reason, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(account_key) DO UPDATE SET
                until = excluded.until, scope = excluded.scope,
                reason = excluded.reason, updated_at = excluded.updated_at",
            params![
                account_key,
                until.to_rfc3339(),
                scope,
                reason,
                Utc::now().to_rfc3339()
            ],
        )?;
        Ok(())
    }

    /// Borra el cooldown de una cuenta (por ejemplo, porque respondió bien antes de lo previsto).
    pub fn clear_cooldown(&self, account_key: &str) -> Result<()> {
        let conn = self.conn.lock().expect("ledger mutex");
        conn.execute(
            "DELETE FROM cooldowns WHERE account_key = ?1",
            params![account_key],
        )?;
        Ok(())
    }

    pub fn cooldown_for(
        &self,
        account_key: &str,
        now: DateTime<Utc>,
    ) -> Result<Option<StoredCooldown>> {
        let conn = self.conn.lock().expect("ledger mutex");
        let row: Option<(String, String, String)> = conn
            .query_row(
                "SELECT until, scope, reason FROM cooldowns WHERE account_key = ?1",
                params![account_key],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()?;
        let Some((until, scope, reason)) = row else {
            return Ok(None);
        };
        let until = DateTime::parse_from_rfc3339(&until)?.with_timezone(&Utc);
        if until <= now {
            return Ok(None);
        }
        Ok(Some(StoredCooldown {
            account_key: account_key.to_string(),
            until,
            scope: serde_json::from_str(&scope).unwrap_or(QuotaScope::Unknown),
            reason,
        }))
    }

    pub fn record_turn(
        &self,
        account_key: &str,
        provider_id: &str,
        tier: ProviderTier,
        input_tokens: u64,
        output_tokens: u64,
    ) -> Result<()> {
        let conn = self.conn.lock().expect("ledger mutex");
        conn.execute(
            "INSERT INTO turns (account_key, provider_id, tier, input_tokens, output_tokens, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![
                account_key,
                provider_id,
                tier.as_str(),
                input_tokens as i64,
                output_tokens as i64,
                Utc::now().to_rfc3339()
            ],
        )?;
        Ok(())
    }

    /// Turnos de una cuenta desde `since`, y el más antiguo de ellos.
    pub fn turns_since(
        &self,
        account_key: &str,
        since: DateTime<Utc>,
    ) -> Result<(u64, Option<DateTime<Utc>>)> {
        let conn = self.conn.lock().expect("ledger mutex");
        let (count, oldest): (i64, Option<String>) = conn.query_row(
            "SELECT COUNT(*), MIN(created_at) FROM turns
             WHERE account_key = ?1 AND created_at >= ?2",
            params![account_key, since.to_rfc3339()],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        let oldest = oldest
            .and_then(|s| DateTime::parse_from_rfc3339(&s).ok())
            .map(|d| d.with_timezone(&Utc));
        Ok((count.max(0) as u64, oldest))
    }

    /// Consumo agregado por cuenta desde `since` (para el panel de ahorro).
    pub fn usage_since(&self, since: DateTime<Utc>) -> Result<Vec<AccountUsage>> {
        let conn = self.conn.lock().expect("ledger mutex");
        let mut stmt = conn.prepare(
            "SELECT account_key, MAX(tier), COUNT(*), SUM(input_tokens), SUM(output_tokens)
             FROM turns WHERE created_at >= ?1 GROUP BY account_key ORDER BY account_key",
        )?;
        let rows = stmt.query_map(params![since.to_rfc3339()], |r| {
            Ok(AccountUsage {
                account_key: r.get(0)?,
                tier: r.get(1)?,
                turns: r.get::<_, i64>(2)?.max(0) as u64,
                input_tokens: r.get::<_, Option<i64>>(3)?.unwrap_or(0).max(0) as u64,
                output_tokens: r.get::<_, Option<i64>>(4)?.unwrap_or(0).max(0) as u64,
            })
        })?;
        Ok(rows.filter_map(|r| r.ok()).collect())
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn la_ocupacion_propia_no_cuenta_y_la_de_un_proceso_muerto_se_borra() {
        let dir = std::env::temp_dir().join(format!("vaimaca-lease-{}", std::process::id()));
        let l = AccountLedger::open_in(&dir).unwrap();
        l.set_lease("claude:default", 2).unwrap();
        assert_eq!(
            l.external_load("claude:default").unwrap(),
            0,
            "lo propio no es externo"
        );
        let host = crate::db::this_host();
        let conn = l.conn.lock().unwrap();
        // Un proceso vivo (el padre de los tests) y uno que no existe.
        let parent = std::os::unix::process::parent_id() as i64;
        for (pid, n) in [(parent, 1i64), (999_999_999i64, 5)] {
            conn.execute(
                "INSERT INTO leases (account_key, pid, host, active, updated_at) VALUES ('claude:default', ?1, ?2, ?3, ?4)",
                rusqlite::params![pid, host, n, Utc::now().to_rfc3339()],
            )
            .unwrap();
        }
        drop(conn);
        assert_eq!(l.external_load("claude:default").unwrap(), 1);
        l.set_lease("claude:default", 0).unwrap();
        let _ = std::fs::remove_dir_all(dir);
    }

    use super::*;
    use chrono::Duration;

    fn temp_ledger(tag: &str) -> AccountLedger {
        let dir = std::env::temp_dir().join(format!("vaimaca-ledger-{tag}-{}", uuid_like()));
        AccountLedger::open_in(dir).unwrap()
    }

    fn uuid_like() -> u128 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    }

    #[test]
    fn cooldown_survives_reopen_and_expires() {
        let l = temp_ledger("cd");
        let now = Utc::now();
        l.record_cooldown(
            "claude-code-cli:default",
            now + Duration::hours(2),
            QuotaScope::Window,
            "5-hour limit",
        )
        .unwrap();
        let reopened = AccountLedger::open_in(l.path().parent().unwrap()).unwrap();
        let cd = reopened
            .cooldown_for("claude-code-cli:default", now)
            .unwrap()
            .unwrap();
        assert_eq!(cd.scope, QuotaScope::Window);
        assert!(reopened
            .cooldown_for("claude-code-cli:default", now + Duration::hours(3))
            .unwrap()
            .is_none());
        reopened.clear_cooldown("claude-code-cli:default").unwrap();
        assert!(reopened
            .cooldown_for("claude-code-cli:default", now)
            .unwrap()
            .is_none());
    }

    #[test]
    fn counts_turns_in_window_and_aggregates_usage() {
        let l = temp_ledger("turns");
        for _ in 0..3 {
            l.record_turn("agy-cli:default", "agy_cli", ProviderTier::Pro, 10, 5)
                .unwrap();
        }
        l.record_turn("ollama", "local", ProviderTier::Local, 1, 1)
            .unwrap();
        let since = Utc::now() - Duration::hours(1);
        let (n, oldest) = l.turns_since("agy-cli:default", since).unwrap();
        assert_eq!(n, 3);
        assert!(oldest.is_some());
        let usage = l.usage_since(since).unwrap();
        assert_eq!(usage.len(), 2);
        let agy = usage
            .iter()
            .find(|u| u.account_key == "agy-cli:default")
            .unwrap();
        assert_eq!(
            (agy.turns, agy.input_tokens, agy.output_tokens),
            (3, 30, 15)
        );
    }
}
