use crate::provider::ProviderConfig;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::Path;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum ConfigError {
    #[error("Failed to read config file {path}: {source}")]
    Io {
        path: String,
        #[source]
        source: std::io::Error,
    },
    #[error("Failed to parse TOML config: {0}")]
    Toml(#[from] toml::de::Error),
    #[error("Invalid configuration: {0}")]
    Validation(String),
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct VaimacaConfig {
    #[serde(default)]
    pub project: ProjectConfig,
    #[serde(default)]
    pub guardrails: GuardrailsConfig,
    #[serde(default)]
    pub routing: RoutingConfig,
    #[serde(default)]
    pub providers: BTreeMap<String, ProviderConfig>,
    /// Archivos ignorados por git que cada worktree de tarea necesita (`[worktree]`).
    #[serde(default, skip_serializing_if = "WorktreeConfig::is_empty")]
    pub worktree: WorktreeConfig,
}

/// Qué traer del repo principal a cada worktree nuevo. `git worktree add` solo copia lo
/// versionado: el wrapper de Maven, `node_modules` o un `.env` de pruebas ignorados faltan y el
/// agente pierde tiempo (o se cuelga) intentando conseguirlos.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct WorktreeConfig {
    /// Rutas relativas a la raíz del repo que se copian (archivos o directorios).
    #[serde(default)]
    pub copy: Vec<String>,
    /// Rutas relativas que se enlazan (symlink), para directorios pesados como `node_modules`.
    #[serde(default)]
    pub symlink: Vec<String>,
}

impl WorktreeConfig {
    pub fn is_empty(&self) -> bool {
        self.copy.is_empty() && self.symlink.is_empty()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectConfig {
    #[serde(default = "default_project_name")]
    pub name: String,
    #[serde(default = "default_base_branch")]
    pub base_branch: String,
    #[serde(default)]
    pub verify_commands: Vec<String>,
    #[serde(default = "default_true")]
    pub require_human_merge_approval: bool,
    /// Variables de entorno del proyecto para los agentes y los comandos de verificación
    /// (p. ej. `JAVA_HOME` del JDK que pide el proyecto). Las del proveedor tienen prioridad.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub env: BTreeMap<String, String>,
}

impl Default for ProjectConfig {
    fn default() -> Self {
        Self {
            name: default_project_name(),
            base_branch: default_base_branch(),
            verify_commands: Vec::new(),
            require_human_merge_approval: true,
            env: BTreeMap::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GuardrailsConfig {
    #[serde(default = "default_max_parallel")]
    pub max_parallel_agents: usize,
    #[serde(default = "default_max_turns")]
    pub max_turns_per_task: u32,
    #[serde(default = "default_max_handoffs")]
    pub max_handoffs_per_task: u32,
    #[serde(default = "default_max_wall_minutes")]
    pub max_wall_time_minutes: u64,
    #[serde(default = "default_stall_limit")]
    pub stall_repeat_limit: u32,
    /// Rondas extra en las que el agente resuelve los "Pendientes" de su propio cierre
    /// antes de pasar a aprobación (0 = apagado). Lo de "Requiere tu OK" nunca se reenvía.
    #[serde(default = "default_followup_rounds")]
    pub max_followup_rounds: u32,
    /// Monitor de agentes atascados (`[guardrails.watchdog]`).
    #[serde(default)]
    pub watchdog: WatchdogConfig,
}

/// Monitor que vigila cada turno de un agente y corta los que se atascan.
/// Cualquier umbral en 0 apaga ese control.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WatchdogConfig {
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// Segundos sin ningún evento del agente (texto, herramienta, uso) para darlo por colgado.
    /// A la mitad se emite un aviso. Debe superar al comando más largo que corra el agente
    /// (un build o una suite de tests no emite eventos mientras corre).
    #[serde(default = "default_watchdog_idle")]
    pub idle_seconds: u64,
    /// Duración máxima de un turno, aunque el agente siga emitiendo eventos.
    #[serde(default = "default_watchdog_turn")]
    pub max_turn_seconds: u64,
    /// Segundos desde el arranque del turno sin ninguna herramienta ni texto para darlo por
    /// colgado al arrancar (más corto que `idle_seconds`: un agente que ya venía trabajando
    /// puede estar corriendo un build largo, uno que nunca arrancó no).
    #[serde(default = "default_watchdog_startup")]
    pub startup_seconds: u64,
    /// Llamadas idénticas consecutivas a la misma herramienta (mismo nombre y argumentos)
    /// que se consideran un bucle.
    #[serde(default = "default_watchdog_repeats")]
    pub max_repeated_tool_calls: u32,
    /// Veces que el monitor puede relevar a otro proveedor una tarea atascada antes de
    /// bloquearla para revisión humana.
    #[serde(default = "default_watchdog_recoveries")]
    pub max_recoveries: u32,
}

impl Default for WatchdogConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            idle_seconds: default_watchdog_idle(),
            max_turn_seconds: default_watchdog_turn(),
            startup_seconds: default_watchdog_startup(),
            max_repeated_tool_calls: default_watchdog_repeats(),
            max_recoveries: default_watchdog_recoveries(),
        }
    }
}

impl Default for GuardrailsConfig {
    fn default() -> Self {
        Self {
            max_parallel_agents: default_max_parallel(),
            max_turns_per_task: default_max_turns(),
            max_handoffs_per_task: default_max_handoffs(),
            max_wall_time_minutes: default_max_wall_minutes(),
            stall_repeat_limit: default_stall_limit(),
            max_followup_rounds: default_followup_rounds(),
            watchdog: WatchdogConfig::default(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "kebab-case")]
pub enum RoutingStrategy {
    /// Distributes new tasks evenly across accounts with similar affinity/priority (least-used / LRU)
    /// while keeping follow-up turns within the same task sticky to avoid handoff overhead.
    #[default]
    Balanced,
    /// Always prefers the highest priority provider until Busy or Cooldown.
    Priority,
    /// Prefiere la cuenta más barata capaz de la tarea: lo gratis para tareas simples y
    /// lo pro para las complejas (usa `tier`, `cost_weight` y la complejidad de la tarea).
    CheapestCapable,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RoutingConfig {
    #[serde(default)]
    pub strategy: RoutingStrategy,
    #[serde(default = "default_load_balance_weight")]
    pub load_balance_weight: f64,
    #[serde(default = "default_true")]
    pub cross_review_require_different_provider: bool,
    #[serde(default = "default_handoff_penalty")]
    pub handoff_penalty: f64,
    /// Peso de la penalización por costo en `cheapest-capable`.
    #[serde(default = "default_cost_factor")]
    pub cost_factor: f64,
}

fn default_cost_factor() -> f64 {
    0.6
}

impl Default for RoutingConfig {
    fn default() -> Self {
        Self {
            strategy: RoutingStrategy::Balanced,
            load_balance_weight: default_load_balance_weight(),
            cross_review_require_different_provider: true,
            handoff_penalty: default_handoff_penalty(),
            cost_factor: default_cost_factor(),
        }
    }
}

impl VaimacaConfig {
    pub fn from_file(path: impl AsRef<Path>) -> Result<Self, ConfigError> {
        let p = path.as_ref();
        let raw = std::fs::read_to_string(p).map_err(|source| ConfigError::Io {
            path: p.display().to_string(),
            source,
        })?;
        let cfg: Self = toml::from_str(&raw)?;
        cfg.validate()?;
        Ok(cfg)
    }

    pub fn validate(&self) -> Result<(), ConfigError> {
        if self.guardrails.max_parallel_agents == 0 {
            return Err(ConfigError::Validation(
                "guardrails.max_parallel_agents must be >= 1".into(),
            ));
        }
        if self.guardrails.max_turns_per_task == 0 {
            return Err(ConfigError::Validation(
                "guardrails.max_turns_per_task must be >= 1".into(),
            ));
        }
        if !(0.0..=1.0).contains(&self.routing.handoff_penalty) {
            return Err(ConfigError::Validation(
                "routing.handoff_penalty must be between 0.0 and 1.0".into(),
            ));
        }
        let enabled_count = self.providers.values().filter(|p| p.enabled).count();
        if !self.providers.is_empty() && enabled_count == 0 {
            return Err(ConfigError::Validation(
                "at least one provider must be enabled".into(),
            ));
        }
        for (id, p) in &self.providers {
            if p.enabled && p.kind.is_api() && p.model.is_none() {
                return Err(ConfigError::Validation(format!(
                    "enabled API provider '{}' must specify `model`",
                    id
                )));
            }
        }
        Ok(())
    }
}

fn default_project_name() -> String {
    "vaimaca-project".to_string()
}

fn default_base_branch() -> String {
    "main".to_string()
}

fn default_true() -> bool {
    true
}

fn default_max_parallel() -> usize {
    3
}

fn default_max_turns() -> u32 {
    12
}

fn default_max_handoffs() -> u32 {
    3
}

fn default_max_wall_minutes() -> u64 {
    20
}

fn default_followup_rounds() -> u32 {
    2
}

fn default_watchdog_idle() -> u64 {
    20 * 60
}

fn default_watchdog_turn() -> u64 {
    90 * 60
}

fn default_watchdog_startup() -> u64 {
    6 * 60
}

fn default_watchdog_repeats() -> u32 {
    8
}

fn default_watchdog_recoveries() -> u32 {
    1
}

fn default_stall_limit() -> u32 {
    2
}

fn default_handoff_penalty() -> f64 {
    0.35
}

fn default_load_balance_weight() -> f64 {
    0.15
}
