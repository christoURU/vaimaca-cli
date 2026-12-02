//! Monitor de agentes atascados.
//!
//! Observa los eventos de un turno (texto, herramientas, uso) y decide si el agente sigue
//! trabajando, si conviene avisar o si hay que cortarlo. No toca procesos: el runner aplica
//! la medida (cancelar el turno, relevar a otro proveedor o bloquear la tarea).

use chrono::{DateTime, Duration, Utc};
use vaimaca_protocol::{tool_input_fingerprint, AgentEvent, WatchdogConfig};

/// Margen para confirmar un bucle: el rechazo por permisos de la última llamada llega unos
/// milisegundos después de la llamada y la descuenta.
const LOOP_CONFIRM_MS: i64 = 2_000;

/// Por qué el monitor considera atascado a un agente.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StuckKind {
    /// No emitió ningún evento durante `idle_seconds`.
    Idle,
    /// Repitió la misma llamada a herramienta `max_repeated_tool_calls` veces seguidas.
    ToolLoop,
    /// El turno superó `max_turn_seconds`.
    TurnTooLong,
}

impl StuckKind {
    pub fn label(self) -> &'static str {
        match self {
            Self::Idle => "sin actividad",
            Self::ToolLoop => "bucle de herramienta",
            Self::TurnTooLong => "turno demasiado largo",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WatchdogVerdict {
    Healthy,
    /// Aviso preventivo (se emite una sola vez por período de inactividad).
    Warn {
        message: String,
    },
    Stuck {
        kind: StuckKind,
        reason: String,
    },
}

/// Estado del monitor para un turno.
#[derive(Debug, Clone)]
pub struct TurnWatchdog {
    cfg: WatchdogConfig,
    started_at: DateTime<Utc>,
    last_activity: DateTime<Utc>,
    warned_idle: bool,
    last_tool: Option<(u64, String)>,
    tool_repeats: u32,
    /// Racha llegó al límite en este instante; se confirma tras `LOOP_CONFIRM_MS` sin rechazo.
    loop_candidate: Option<(DateTime<Utc>, String)>,
    loop_detected: Option<String>,
    /// La última llamada todavía no recibió un rechazo por permisos.
    last_call_open: bool,
    /// Rechazos por permisos seguidos, sin ninguna llamada que se haya ejecutado en medio.
    denied_streak: u32,
    /// Ya hubo trabajo visible (una herramienta o texto con contenido) en este turno.
    productive_seen: bool,
    /// Última herramienta llamada y cuándo, para decir en los avisos qué quedó trabado.
    last_tool_call: Option<(DateTime<Utc>, String)>,
}

impl TurnWatchdog {
    pub fn new(cfg: WatchdogConfig, now: DateTime<Utc>) -> Self {
        Self {
            cfg,
            started_at: now,
            last_activity: now,
            warned_idle: false,
            last_tool: None,
            tool_repeats: 0,
            loop_candidate: None,
            loop_detected: None,
            last_call_open: false,
            denied_streak: 0,
            productive_seen: false,
            last_tool_call: None,
        }
    }

    /// "Bash `wget …` hace 9 min": lo último que lanzó el agente, para los avisos.
    fn last_tool_hint(&self, now: DateTime<Utc>) -> String {
        match &self.last_tool_call {
            Some((at, what)) => format!("; última herramienta: {what} (hace {})", human(now - *at)),
            None => String::new(),
        }
    }

    /// El agente está esperando algo legítimo (p. ej. que el humano apruebe un permiso):
    /// cuenta como actividad para el control de inactividad.
    pub fn touch(&mut self, now: DateTime<Utc>) {
        self.last_activity = now;
        self.warned_idle = false;
    }

    /// Registra un evento del agente como actividad.
    pub fn observe(&mut self, event: &AgentEvent, now: DateTime<Utc>) {
        self.last_activity = now;
        self.warned_idle = false;
        match event {
            AgentEvent::ToolCall {
                tool_name,
                summary,
                input_hash,
                ..
            } => {
                // La huella cubre el input completo; el `summary` está recortado y dos comandos
                // con el mismo `cd /ruta/larga && …` se verían iguales.
                let hash = input_hash.unwrap_or_else(|| tool_input_fingerprint(tool_name, summary));
                self.productive_seen = true;
                let short: String = summary.chars().take(80).collect();
                self.last_tool_call = Some((
                    now,
                    if short.trim().is_empty() {
                        format!("`{tool_name}`")
                    } else {
                        format!("{tool_name} `{}`", short.trim())
                    },
                ));
                if self.last_call_open {
                    // La llamada anterior sí se ejecutó: se corta la racha de rechazos.
                    self.denied_streak = 0;
                }
                self.last_call_open = true;
                if self.last_tool.as_ref().map(|(x, _)| *x) == Some(hash) {
                    self.tool_repeats += 1;
                } else {
                    self.last_tool = Some((hash, tool_name.clone()));
                    self.tool_repeats = 1;
                }
                let limit = self.cfg.max_repeated_tool_calls;
                if limit > 0 && self.tool_repeats >= limit && self.loop_candidate.is_none() {
                    self.loop_candidate = Some((
                        now,
                        format!(
                            "repitió {} veces seguidas la misma llamada a `{tool_name}`",
                            self.tool_repeats
                        ),
                    ));
                }
            }
            // El CLI rechazó la llamada por permisos sin ejecutarla: no cuenta como repetición.
            // El agente suele reintentar con otra forma del comando. Solo si no logra ejecutar
            // nada tras el doble del límite se considera atascado.
            AgentEvent::ToolDenied { .. } => {
                self.last_call_open = false;
                self.denied_streak += 1;
                self.tool_repeats = self.tool_repeats.saturating_sub(1);
                let limit = self.cfg.max_repeated_tool_calls;
                if self.tool_repeats < limit {
                    self.loop_candidate = None;
                }
                if limit > 0 && self.denied_streak >= limit * 2 && self.loop_detected.is_none() {
                    self.loop_detected = Some(format!(
                        "{} llamadas seguidas rechazadas por permisos",
                        self.denied_streak
                    ));
                }
            }
            // Texto o uso entre herramientas: el agente razonó algo nuevo, se corta la racha.
            AgentEvent::TextDelta { text, .. } if !text.trim().is_empty() => {
                self.productive_seen = true;
                self.tool_repeats = 0;
                self.last_tool = None;
                self.loop_candidate = None;
            }
            _ => {}
        }
    }

    pub fn check(&mut self, now: DateTime<Utc>) -> WatchdogVerdict {
        if !self.cfg.enabled {
            return WatchdogVerdict::Healthy;
        }
        if self.loop_detected.is_none() {
            if let Some((at, reason)) = &self.loop_candidate {
                if now - *at >= Duration::milliseconds(LOOP_CONFIRM_MS) {
                    self.loop_detected = Some(reason.clone());
                }
            }
        }
        if let Some(reason) = &self.loop_detected {
            return WatchdogVerdict::Stuck {
                kind: StuckKind::ToolLoop,
                reason: reason.clone(),
            };
        }
        if self.cfg.max_turn_seconds > 0 {
            let elapsed = now - self.started_at;
            if elapsed >= Duration::seconds(self.cfg.max_turn_seconds as i64) {
                return WatchdogVerdict::Stuck {
                    kind: StuckKind::TurnTooLong,
                    reason: format!(
                        "el turno lleva {} y el máximo es {}",
                        human(elapsed),
                        human(Duration::seconds(self.cfg.max_turn_seconds as i64))
                    ),
                };
            }
        }
        // Arranque colgado: emite eventos (uso, latidos) pero ni una herramienta ni una línea de
        // texto. No hace falta esperar el umbral largo de inactividad (opencode, 14 min así).
        if self.cfg.startup_seconds > 0 && !self.productive_seen {
            let waited = now - self.started_at;
            if waited >= Duration::seconds(self.cfg.startup_seconds as i64) {
                return WatchdogVerdict::Stuck {
                    kind: StuckKind::Idle,
                    reason: format!(
                        "no arrancó: {} sin ninguna herramienta ni texto",
                        human(waited)
                    ),
                };
            }
        }
        if self.cfg.idle_seconds > 0 {
            let idle = now - self.last_activity;
            let limit = Duration::seconds(self.cfg.idle_seconds as i64);
            if idle >= limit {
                return WatchdogVerdict::Stuck {
                    kind: StuckKind::Idle,
                    reason: format!(
                        "sin actividad hace {}{}",
                        human(idle),
                        self.last_tool_hint(now)
                    ),
                };
            }
            if !self.warned_idle && idle >= limit / 2 {
                self.warned_idle = true;
                return WatchdogVerdict::Warn {
                    message: format!(
                        "monitor: sin actividad hace {}; se corta a los {}{}",
                        human(idle),
                        human(limit),
                        self.last_tool_hint(now)
                    ),
                };
            }
        }
        WatchdogVerdict::Healthy
    }

    /// Cada cuánto conviene llamar a `check`: lo bastante fino para los umbrales configurados
    /// sin despertar más de una vez cada 30 s en la configuración por defecto.
    pub fn tick_interval(cfg: &WatchdogConfig) -> std::time::Duration {
        let shortest = [cfg.idle_seconds, cfg.max_turn_seconds]
            .into_iter()
            .filter(|s| *s > 0)
            .min()
            .unwrap_or(120);
        let ms = (shortest * 1000 / 4).clamp(200, 30_000);
        std::time::Duration::from_millis(ms)
    }
}

fn human(d: Duration) -> String {
    let secs = d.num_seconds().max(0);
    if secs >= 3600 {
        format!("{} h {} min", secs / 3600, (secs % 3600) / 60)
    } else if secs >= 60 {
        format!("{} min", secs / 60)
    } else {
        format!("{secs} s")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg() -> WatchdogConfig {
        WatchdogConfig {
            enabled: true,
            idle_seconds: 600,
            max_turn_seconds: 3600,
            startup_seconds: 0,
            max_repeated_tool_calls: 3,
            max_recoveries: 1,
        }
    }

    #[test]
    fn arranque_sin_herramientas_se_corta_antes_que_la_inactividad() {
        let t0 = Utc::now();
        let mut w = TurnWatchdog::new(
            WatchdogConfig {
                startup_seconds: 300,
                ..cfg()
            },
            t0,
        );
        // Latidos de uso: hay eventos, pero ningún trabajo visible.
        let usage = AgentEvent::OrchestratorNotice {
            task_id: "t".into(),
            message: "uso".into(),
        };
        w.observe(&usage, t0 + Duration::seconds(200));
        assert_eq!(
            w.check(t0 + Duration::seconds(250)),
            WatchdogVerdict::Healthy
        );
        w.observe(&usage, t0 + Duration::seconds(290));
        match w.check(t0 + Duration::seconds(301)) {
            WatchdogVerdict::Stuck {
                kind: StuckKind::Idle,
                reason,
            } => assert!(reason.contains("no arrancó"), "{reason}"),
            other => panic!("{other:?}"),
        }
        // Con una herramienta ya llamada, el control de arranque no aplica.
        let mut ok = TurnWatchdog::new(
            WatchdogConfig {
                startup_seconds: 300,
                ..cfg()
            },
            t0,
        );
        ok.observe(&tool("ls"), t0 + Duration::seconds(10));
        assert!(!matches!(
            ok.check(t0 + Duration::seconds(400)),
            WatchdogVerdict::Stuck { .. }
        ));
        match ok.check(t0 + Duration::seconds(700)) {
            WatchdogVerdict::Stuck { reason, .. } => {
                assert!(reason.contains("última herramienta"), "{reason}")
            }
            other => panic!("{other:?}"),
        }
    }

    fn tool(summary: &str) -> AgentEvent {
        AgentEvent::ToolCall {
            task_id: "t".into(),
            provider_id: "p".into(),
            tool_name: "Bash".into(),
            summary: summary.into(),
            input_hash: None,
        }
    }

    /// Como lo emite el parser: `summary` recortado a 120 y huella del input completo.
    fn bash(command: &str) -> AgentEvent {
        let input = format!("{{\"command\":\"{command}\"}}");
        AgentEvent::ToolCall {
            task_id: "t".into(),
            provider_id: "p".into(),
            tool_name: "Bash".into(),
            summary: input.chars().take(120).collect(),
            input_hash: Some(tool_input_fingerprint("Bash", &input)),
        }
    }

    fn denied() -> AgentEvent {
        AgentEvent::ToolDenied {
            task_id: "t".into(),
            provider_id: "p".into(),
            reason: "The following parts require approval: echo".into(),
        }
    }

    fn confirm(t0: DateTime<Utc>) -> DateTime<Utc> {
        t0 + Duration::milliseconds(LOOP_CONFIRM_MS)
    }

    fn text(s: &str) -> AgentEvent {
        AgentEvent::TextDelta {
            task_id: "t".into(),
            provider_id: "p".into(),
            text: s.into(),
        }
    }

    #[test]
    fn warns_at_half_idle_then_stops() {
        let t0 = Utc::now();
        let mut wd = TurnWatchdog::new(cfg(), t0);
        assert_eq!(
            wd.check(t0 + Duration::seconds(200)),
            WatchdogVerdict::Healthy
        );
        assert!(matches!(
            wd.check(t0 + Duration::seconds(300)),
            WatchdogVerdict::Warn { .. }
        ));
        // El aviso no se repite.
        assert_eq!(
            wd.check(t0 + Duration::seconds(400)),
            WatchdogVerdict::Healthy
        );
        assert!(matches!(
            wd.check(t0 + Duration::seconds(600)),
            WatchdogVerdict::Stuck {
                kind: StuckKind::Idle,
                ..
            }
        ));
    }

    #[test]
    fn activity_resets_idle() {
        let t0 = Utc::now();
        let mut wd = TurnWatchdog::new(cfg(), t0);
        wd.observe(&text("pensando"), t0 + Duration::seconds(500));
        assert_eq!(
            wd.check(t0 + Duration::seconds(700)),
            WatchdogVerdict::Healthy
        );
    }

    #[test]
    fn detects_identical_tool_loop_but_not_varied_calls() {
        let t0 = Utc::now();
        let mut wd = TurnWatchdog::new(cfg(), t0);
        wd.observe(&tool("cargo test"), t0);
        wd.observe(&tool("cargo test"), t0);
        wd.observe(&tool("cargo build"), t0);
        wd.observe(&tool("cargo build"), t0);
        assert_eq!(wd.check(t0), WatchdogVerdict::Healthy);
        // Texto en el medio corta la racha.
        wd.observe(&text("ajusto el import"), t0);
        wd.observe(&tool("cargo build"), t0);
        wd.observe(&tool("cargo build"), t0);
        assert_eq!(wd.check(t0), WatchdogVerdict::Healthy);
        wd.observe(&tool("cargo build"), t0);
        // Se confirma tras el margen para un posible rechazo por permisos.
        assert_eq!(wd.check(t0), WatchdogVerdict::Healthy);
        assert!(matches!(
            wd.check(confirm(t0)),
            WatchdogVerdict::Stuck {
                kind: StuckKind::ToolLoop,
                ..
            }
        ));
    }

    /// Incidente `verificar-t5` (2026-11-24): tsc, lint y test con el mismo `cd /ruta/larga &&`
    /// compartían los 120 caracteres del summary y el monitor los tomó por un bucle.
    #[test]
    fn distinct_commands_with_long_common_prefix_are_not_a_loop() {
        let t0 = Utc::now();
        let mut wd = TurnWatchdog::new(cfg(), t0);
        let cd =
            "cd /home/u/mi_repo-permisos-p3/.vaimaca/worktrees/verificar-t5/acme/dashboard/frontend &&";
        for cmd in [
            "npx tsc --noEmit",
            "npm run lint",
            "npm test",
            "npm run build",
        ] {
            wd.observe(&bash(&format!("{cd} {cmd}")), t0);
        }
        assert_eq!(wd.check(confirm(t0)), WatchdogVerdict::Healthy);
    }

    /// Incidente `verificar-t5` (2.º intento): los latidos `tool_progress` de una suite larga
    /// se contaban como la misma llamada a `Bash`.
    #[test]
    fn heartbeats_of_a_long_tool_are_activity_not_a_loop() {
        let t0 = Utc::now();
        let mut wd = TurnWatchdog::new(cfg(), t0);
        wd.observe(&bash("npx vitest run"), t0);
        for i in 1..=20 {
            wd.observe(
                &AgentEvent::ToolProgress {
                    task_id: "t".into(),
                    provider_id: "p".into(),
                    tool_name: "Bash".into(),
                    elapsed_seconds: i * 30,
                },
                t0 + Duration::seconds(i as i64 * 30),
            );
        }
        // 10 min de vitest con latidos: ni bucle ni inactividad (idle_seconds = 600).
        assert_eq!(
            wd.check(t0 + Duration::seconds(601)),
            WatchdogVerdict::Healthy
        );
    }

    #[test]
    fn permission_denials_do_not_count_as_repeats() {
        let t0 = Utc::now();
        let mut wd = TurnWatchdog::new(cfg(), t0);
        // El agente reintenta lo mismo tras cada rechazo (límite de repeticiones: 3).
        for _ in 0..4 {
            wd.observe(&bash("npm run lint; echo $?"), t0);
            wd.observe(&denied(), t0);
        }
        assert_eq!(wd.check(confirm(t0)), WatchdogVerdict::Healthy);
        // Una llamada que sí se ejecuta corta la racha de rechazos.
        wd.observe(&bash("npm run lint"), t0);
        wd.observe(&bash("npm test"), t0);
        assert_eq!(wd.check(confirm(t0)), WatchdogVerdict::Healthy);
    }

    #[test]
    fn endless_permission_denials_are_a_loop() {
        let t0 = Utc::now();
        let mut wd = TurnWatchdog::new(cfg(), t0);
        for i in 0..6 {
            wd.observe(&bash(&format!("variante {i}; echo $?")), t0);
            wd.observe(&denied(), t0);
        }
        assert!(matches!(
            wd.check(t0),
            WatchdogVerdict::Stuck { kind: StuckKind::ToolLoop, reason } if reason.contains("rechazadas")
        ));
    }

    #[test]
    fn turn_too_long_even_with_activity() {
        let t0 = Utc::now();
        let mut wd = TurnWatchdog::new(cfg(), t0);
        wd.observe(&text("sigo"), t0 + Duration::seconds(3590));
        assert!(matches!(
            wd.check(t0 + Duration::seconds(3600)),
            WatchdogVerdict::Stuck {
                kind: StuckKind::TurnTooLong,
                ..
            }
        ));
    }

    #[test]
    fn disabled_or_zero_thresholds_never_stop() {
        let t0 = Utc::now();
        let mut off = TurnWatchdog::new(
            WatchdogConfig {
                enabled: false,
                ..cfg()
            },
            t0,
        );
        assert_eq!(off.check(t0 + Duration::days(2)), WatchdogVerdict::Healthy);
        let mut zeros = TurnWatchdog::new(
            WatchdogConfig {
                idle_seconds: 0,
                max_turn_seconds: 0,
                max_repeated_tool_calls: 0,
                ..cfg()
            },
            t0,
        );
        for _ in 0..50 {
            zeros.observe(&tool("x"), t0);
        }
        assert_eq!(
            zeros.check(t0 + Duration::days(2)),
            WatchdogVerdict::Healthy
        );
    }

    #[test]
    fn tick_interval_scales_with_thresholds() {
        assert_eq!(
            TurnWatchdog::tick_interval(&WatchdogConfig::default()),
            std::time::Duration::from_secs(30)
        );
        assert_eq!(
            TurnWatchdog::tick_interval(&WatchdogConfig {
                idle_seconds: 2,
                ..WatchdogConfig::default()
            }),
            std::time::Duration::from_millis(500)
        );
    }
}
