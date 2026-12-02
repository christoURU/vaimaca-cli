use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fmt;
use thiserror::Error;

/// All supported AI provider integrations in Vaimaca CLI.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ProviderKind {
    // Official subscription / agentic CLIs
    ClaudeCodeCli,
    AgyCli,
    GeminiCli,
    CodexCli,
    CopilotCli,
    OpencodeCli,
    MuseCli,
    AtomicAgentCli,
    AiderCli,
    QwenCli,
    AmpCli,
    CursorAgentCli,
    GooseCli,
    ClineCli,
    KiloCli,
    // Generic protocols & custom binaries
    AcpStdio,
    CustomCli,
    // Direct HTTP APIs & local inference servers
    OpenaiCompatibleApi,
    AnthropicApi,
    GeminiApi,
    // Deterministic testing adapter
    Mock,
}

impl ProviderKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::ClaudeCodeCli => "claude-code-cli",
            Self::AgyCli => "agy-cli",
            Self::GeminiCli => "gemini-cli",
            Self::CodexCli => "codex-cli",
            Self::CopilotCli => "copilot-cli",
            Self::OpencodeCli => "opencode-cli",
            Self::MuseCli => "muse-cli",
            Self::AtomicAgentCli => "atomic-agent-cli",
            Self::AiderCli => "aider-cli",
            Self::QwenCli => "qwen-cli",
            Self::AmpCli => "amp-cli",
            Self::CursorAgentCli => "cursor-agent-cli",
            Self::GooseCli => "goose-cli",
            Self::ClineCli => "cline-cli",
            Self::KiloCli => "kilo-cli",
            Self::AcpStdio => "acp-stdio",
            Self::CustomCli => "custom-cli",
            Self::OpenaiCompatibleApi => "openai-compatible-api",
            Self::AnthropicApi => "anthropic-api",
            Self::GeminiApi => "gemini-api",
            Self::Mock => "mock",
        }
    }

    pub fn is_cli(&self) -> bool {
        !matches!(
            self,
            Self::OpenaiCompatibleApi | Self::AnthropicApi | Self::GeminiApi | Self::Mock
        )
    }

    pub fn is_api(&self) -> bool {
        matches!(
            self,
            Self::OpenaiCompatibleApi | Self::AnthropicApi | Self::GeminiApi
        )
    }
}

impl fmt::Display for ProviderKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Specialization roles used by QuotaRouter to calculate RoleAffinity.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum AgentRole {
    Architect,
    Explorer,
    Implementer,
    Debugger,
    Tester,
    Reviewer,
    Docs,
    HandoffSummarizer,
}

impl fmt::Display for AgentRole {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let s = match self {
            Self::Architect => "architect",
            Self::Explorer => "explorer",
            Self::Implementer => "implementer",
            Self::Debugger => "debugger",
            Self::Tester => "tester",
            Self::Reviewer => "reviewer",
            Self::Docs => "docs",
            Self::HandoffSummarizer => "handoff-summarizer",
        };
        f.write_str(s)
    }
}

/// Technical capabilities reported by an adapter.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AdapterCapabilities {
    pub context_window_tokens: u32,
    pub supports_stream_json: bool,
    pub supports_acp: bool,
    pub supports_mcp: bool,
    pub supports_native_tools: bool,
    pub supports_profile_isolation: bool,
}

impl Default for AdapterCapabilities {
    fn default() -> Self {
        Self {
            context_window_tokens: 200_000,
            supports_stream_json: false,
            supports_acp: false,
            supports_mcp: false,
            supports_native_tools: true,
            supports_profile_isolation: false,
        }
    }
}

/// Live operational state of a provider account in QuotaRouter.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum ProviderState {
    Ready,
    Busy {
        task_id: String,
        since: DateTime<Utc>,
    },
    Cooldown {
        until: DateTime<Utc>,
        scope: QuotaScope,
        reason: String,
    },
    Degraded {
        consecutive_failures: u32,
        last_error: String,
    },
    Disabled {
        reason: String,
    },
}

/// Scope of an exhausted quota or rate limit.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QuotaScope {
    PerMinute,
    Window,
    Daily,
    Weekly,
    Billing,
    Unknown,
}

/// Health report produced by an adapter probe or `vaimaca doctor`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AdapterHealth {
    pub provider_id: String,
    pub kind: ProviderKind,
    pub available: bool,
    pub binary_path: Option<String>,
    pub version: Option<String>,
    pub auth_hint: String,
    pub notes: Vec<String>,
}

/// Uniform error contract across all CLI and API adapters.
#[derive(Debug, Error, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "error_kind", rename_all = "snake_case")]
pub enum AdapterError {
    #[error("Quota exceeded ({scope:?}): {message}")]
    QuotaExceeded {
        retry_after: Option<DateTime<Utc>>,
        scope: QuotaScope,
        message: String,
    },
    #[error("Authentication expired or missing: {message}")]
    AuthExpired { message: String },
    #[error("Context window overflow: {message}")]
    ContextOverflow { message: String },
    #[error("Turn budget exceeded: {message}")]
    TurnBudgetExceeded { message: String },
    #[error("Transient network/service error: {message}")]
    TransientNetworkError { message: String },
    #[error("Provider binary or endpoint unavailable: {message}")]
    Unavailable { message: String },
    #[error("Execution cancelled")]
    Cancelled,
    #[error("Execution failed: {message}")]
    ExecutionFailed { message: String },
    /// El monitor (watchdog) cortó el turno: el agente quedó colgado o en bucle.
    #[error("Agent stalled (watchdog): {message}")]
    Stalled { message: String },
}

impl AdapterError {
    pub fn triggers_failover(&self) -> bool {
        matches!(
            self,
            Self::QuotaExceeded { .. }
                | Self::AuthExpired { .. }
                | Self::ContextOverflow { .. }
                | Self::TransientNetworkError { .. }
                | Self::Unavailable { .. }
                | Self::Stalled { .. }
        )
    }
}

/// Provider configuration entry inside `vaimaca.toml`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderConfig {
    pub kind: ProviderKind,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default)]
    pub command: Option<String>,
    #[serde(default)]
    pub base_url: Option<String>,
    #[serde(default)]
    pub api_key_env: Option<String>,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub effort: Option<String>,
    #[serde(default)]
    pub roles: Vec<AgentRole>,
    #[serde(default = "default_priority")]
    pub priority: u8,
    #[serde(default = "default_cooldown_minutes")]
    pub default_cooldown_minutes: u64,
    #[serde(default)]
    pub profile_dir: Option<String>,
    #[serde(default)]
    pub extra_args: Vec<String>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    /// Nivel de costo de la cuenta (free, pro, max, pay-per-use, local). Lo usa la estrategia
    /// `cheapest-capable` para preferir lo gratis en tareas simples.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tier: Option<ProviderTier>,
    /// Peso de costo explícito 0-100 (sobreescribe el valor por defecto del `tier`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost_weight: Option<u8>,
    /// Modelo según la complejidad de la tarea (`low`, `medium`, `high`); cae en `model` si falta.
    #[serde(default, skip_serializing_if = "ModelsByComplexity::is_empty")]
    pub models: ModelsByComplexity,
    /// Permisos en modo headless (read-only, edit, edit-test, full). Sin valor conserva el
    /// comportamiento histórico de cada CLI.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub permission_profile: Option<PermissionProfile>,
    /// Comandos que el perfil `edit-test` permite ejecutar (además de `verify_commands`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub allowed_commands: Vec<String>,
    /// Presupuesto propio por ventana: Vaimaca desvía tareas antes de chocar con el límite real.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub budget: Option<QuotaBudget>,
    /// Subagentes nativos simultáneos que una tarea puede lanzar (Claude `Agent`, agy
    /// `invoke_subagent`, opencode). Sin valor: 3 si el CLI los tiene; 0 los desactiva.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_subagents: Option<u8>,
    /// Tareas que esta cuenta corre a la vez, sumando todos los procesos de Vaimaca de la
    /// máquina (`vaimaca run`, TUI, swarm). Sin valor sale del `tier` (ver
    /// [`ProviderTier::default_capacity`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_concurrent: Option<u8>,
}

impl ProviderConfig {
    /// Capacidad efectiva (al menos 1): `max_concurrent`, o la típica de su `tier`.
    pub fn capacity(&self) -> usize {
        self.max_concurrent
            .map(usize::from)
            .unwrap_or_else(|| self.tier().default_capacity())
            .max(1)
    }
}

impl Default for ProviderConfig {
    fn default() -> Self {
        Self {
            kind: ProviderKind::CustomCli,
            enabled: true,
            command: None,
            base_url: None,
            api_key_env: None,
            model: None,
            effort: None,
            roles: Vec::new(),
            priority: default_priority(),
            default_cooldown_minutes: default_cooldown_minutes(),
            profile_dir: None,
            extra_args: Vec::new(),
            env: BTreeMap::new(),
            tier: None,
            cost_weight: None,
            models: ModelsByComplexity::default(),
            permission_profile: None,
            allowed_commands: Vec::new(),
            budget: None,
            max_subagents: None,
            max_concurrent: None,
        }
    }
}

impl ProviderConfig {
    /// Nivel de costo declarado (o `pro` si no se declaró; el runner completa el valor por
    /// defecto del catálogo según el tipo de proveedor).
    pub fn tier(&self) -> ProviderTier {
        self.tier.unwrap_or_default()
    }

    /// Peso de costo efectivo en [0, 1].
    pub fn effective_cost(&self) -> f64 {
        match self.cost_weight {
            Some(c) => (c.min(100) as f64) / 100.0,
            None => self.tier().default_cost_weight(),
        }
    }

    /// Modelo a usar para una complejidad dada (cae en `model`).
    pub fn model_for(&self, complexity: Option<Complexity>) -> Option<&str> {
        let by = match complexity {
            Some(Complexity::Low) => self.models.low.as_deref(),
            Some(Complexity::Medium) => self.models.medium.as_deref(),
            Some(Complexity::High) => self.models.high.as_deref(),
            None => self.models.medium.as_deref(),
        };
        by.or(self.model.as_deref())
    }

    /// Identidad de la cuenta real detrás del proveedor. Dos proyectos que usan la misma
    /// suscripción comparten esta clave, así un límite alcanzado en uno se respeta en el otro.
    pub fn account_key(&self) -> String {
        let profile = self
            .profile_dir
            .clone()
            .or_else(|| {
                [
                    "CLAUDE_CONFIG_DIR",
                    "CODEX_HOME",
                    "XDG_CONFIG_HOME",
                    "ATOMIC_AGENT_STATE_DIR",
                ]
                .iter()
                .find_map(|k| self.env.get(*k).cloned())
            })
            .unwrap_or_else(|| "default".into());
        if self.kind.is_api() {
            format!(
                "{}:{}:{}",
                self.kind.as_str(),
                self.base_url.as_deref().unwrap_or("-"),
                self.api_key_env.as_deref().unwrap_or("-")
            )
        } else {
            format!("{}:{}", self.kind.as_str(), profile)
        }
    }
}

/// Nivel de costo de una cuenta o suscripción.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "kebab-case")]
pub enum ProviderTier {
    Free,
    #[default]
    Pro,
    Max,
    PayPerUse,
    Local,
}

impl ProviderTier {
    /// Tareas simultáneas razonables por plan cuando `max_concurrent` no se fija: las cuentas
    /// gratis y los modelos locales de a una; Pro dos; Max y pago por uso tres.
    pub fn default_capacity(&self) -> usize {
        match self {
            Self::Free | Self::Local => 1,
            Self::Pro => 2,
            Self::Max | Self::PayPerUse => 3,
        }
    }

    pub fn default_cost_weight(&self) -> f64 {
        match self {
            Self::Free | Self::Local => 0.0,
            Self::Pro => 0.5,
            Self::Max => 0.8,
            Self::PayPerUse => 1.0,
        }
    }

    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Free => "free",
            Self::Pro => "pro",
            Self::Max => "max",
            Self::PayPerUse => "pay-per-use",
            Self::Local => "local",
        }
    }

    pub fn is_free(&self) -> bool {
        matches!(self, Self::Free | Self::Local)
    }
}

/// Complejidad declarada de una tarea: elige modelo y modula el ruteo por costo.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Complexity {
    Low,
    Medium,
    High,
}

impl fmt::Display for Complexity {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct ModelsByComplexity {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub low: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub medium: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub high: Option<String>,
}

impl ModelsByComplexity {
    pub fn is_empty(&self) -> bool {
        self.low.is_none() && self.medium.is_none() && self.high.is_none()
    }
}

/// Qué puede hacer un agente en modo headless.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum PermissionProfile {
    /// Solo leer el repositorio y comandos git de lectura.
    ReadOnly,
    /// Editar archivos dentro del worktree, sin ejecutar comandos.
    Edit,
    /// Editar y ejecutar los comandos de verificación / `allowed_commands`.
    EditTest,
    /// Sin restricciones (equivale a saltear permisos).
    Full,
}

impl PermissionProfile {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::ReadOnly => "read-only",
            Self::Edit => "edit",
            Self::EditTest => "edit-test",
            Self::Full => "full",
        }
    }
}

/// Presupuesto propio de turnos por ventana deslizante.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct QuotaBudget {
    pub window_hours: u32,
    pub max_turns: u32,
}

fn default_true() -> bool {
    true
}

fn default_priority() -> u8 {
    5
}

fn default_cooldown_minutes() -> u64 {
    15
}
