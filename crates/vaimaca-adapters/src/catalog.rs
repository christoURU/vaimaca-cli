use serde::{Deserialize, Serialize};
use vaimaca_protocol::{AdapterCapabilities, AgentRole, ProviderKind, ProviderTier};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProviderCategory {
    OfficialCli,
    GenericProtocol,
    HttpApi,
}

#[derive(Debug, Clone, Serialize)]
pub struct ProviderDescriptor {
    pub kind: ProviderKind,
    pub display_name: &'static str,
    pub vendor: &'static str,
    pub category: ProviderCategory,
    pub default_binary: Option<&'static str>,
    pub default_api_key_env: Option<&'static str>,
    pub default_base_url: Option<&'static str>,
    pub profile_isolation_env: Option<&'static str>,
    pub headless_invocation: &'static str,
    pub recommended_roles: &'static [AgentRole],
    pub default_priority: u8,
    pub default_cooldown_minutes: u64,
    pub capabilities: AdapterCapabilities,
    pub notes: &'static str,
}

/// Nivel de costo típico de cada tipo de proveedor (lo escribe `vaimaca init`; ajústelo a su
/// suscripción real en `vaimaca.toml`).
pub fn default_tier(kind: ProviderKind) -> ProviderTier {
    use ProviderKind::*;
    match kind {
        ClaudeCodeCli | AgyCli | CodexCli | AmpCli | CursorAgentCli => ProviderTier::Pro,
        GeminiCli | QwenCli | OpencodeCli | CopilotCli | GeminiApi => ProviderTier::Free,
        AiderCli | GooseCli | ClineCli | KiloCli | MuseCli | AtomicAgentCli
        | OpenaiCompatibleApi | AnthropicApi | AcpStdio | CustomCli => ProviderTier::PayPerUse,
        Mock => ProviderTier::Local,
    }
}

/// Preajuste de una opción gratuita o local lista para agregar a `vaimaca.toml`.
#[derive(Debug, Clone, Serialize)]
pub struct FreePreset {
    pub slot: &'static str,
    pub kind: ProviderKind,
    pub base_url: Option<&'static str>,
    pub api_key_env: Option<&'static str>,
    /// Modelo sugerido. Los catálogos gratuitos cambian seguido: verifíquelo en el sitio del proveedor.
    pub model: &'static str,
    pub tier: ProviderTier,
    pub roles: &'static [AgentRole],
    pub note: &'static str,
}

/// Opciones gratuitas o locales conocidas. Las APIs HTTP solo devuelven texto (no editan el
/// repositorio), así que se proponen como `handoff-summarizer`: comprimen el contexto antes de
/// pasarlo a una suscripción cara.
pub fn free_presets() -> Vec<FreePreset> {
    use AgentRole::*;
    vec![
        FreePreset {
            slot: "local_ollama",
            kind: ProviderKind::OpenaiCompatibleApi,
            base_url: Some("http://127.0.0.1:11434/v1"),
            api_key_env: None,
            model: "qwen2.5-coder:7b",
            tier: ProviderTier::Local,
            roles: &[HandoffSummarizer],
            note: "Ollama local: costo cero; ideal para resumir relevos.",
        },
        FreePreset {
            slot: "gemini_api_free",
            kind: ProviderKind::GeminiApi,
            base_url: None,
            api_key_env: Some("GEMINI_API_KEY"),
            model: "gemini-2.5-flash",
            tier: ProviderTier::Free,
            roles: &[HandoffSummarizer],
            note: "Nivel gratuito de Google AI Studio (con límites por minuto y por día).",
        },
        FreePreset {
            slot: "groq_free",
            kind: ProviderKind::OpenaiCompatibleApi,
            base_url: Some("https://api.groq.com/openai/v1"),
            api_key_env: Some("GROQ_API_KEY"),
            model: "llama-3.3-70b-versatile",
            tier: ProviderTier::Free,
            roles: &[HandoffSummarizer],
            note: "Groq: nivel gratuito con límites por minuto; muy rápido.",
        },
        FreePreset {
            slot: "cerebras_free",
            kind: ProviderKind::OpenaiCompatibleApi,
            base_url: Some("https://api.cerebras.ai/v1"),
            api_key_env: Some("CEREBRAS_API_KEY"),
            model: "llama-3.3-70b",
            tier: ProviderTier::Free,
            roles: &[HandoffSummarizer],
            note: "Cerebras: nivel gratuito con límites diarios de tokens.",
        },
        FreePreset {
            slot: "openrouter_free",
            kind: ProviderKind::OpenaiCompatibleApi,
            base_url: Some("https://openrouter.ai/api/v1"),
            api_key_env: Some("OPENROUTER_API_KEY"),
            model: "meta-llama/llama-3.3-70b-instruct:free",
            tier: ProviderTier::Free,
            roles: &[HandoffSummarizer],
            note: "OpenRouter: modelos con sufijo `:free` (límites diarios; la lista cambia).",
        },
        FreePreset {
            slot: "github_models",
            kind: ProviderKind::OpenaiCompatibleApi,
            base_url: Some("https://models.github.ai/inference"),
            api_key_env: Some("GITHUB_TOKEN"),
            model: "openai/gpt-4.1-mini",
            tier: ProviderTier::Free,
            roles: &[HandoffSummarizer],
            note: "GitHub Models: gratis con límites para cuentas de GitHub (token con permiso models).",
        },
    ]
}

/// Complete registry of all known CLI, ACP, API, and local AI providers supported by Vaimaca CLI.
pub fn provider_catalog() -> Vec<ProviderDescriptor> {
    use AgentRole::*;

    vec![
        ProviderDescriptor {
            kind: ProviderKind::ClaudeCodeCli,
            display_name: "Claude Code CLI",
            vendor: "Anthropic (Claude Pro / Max)",
            category: ProviderCategory::OfficialCli,
            default_binary: Some("claude"),
            default_api_key_env: Some("ANTHROPIC_API_KEY"),
            default_base_url: None,
            profile_isolation_env: Some("CLAUDE_CONFIG_DIR"),
            headless_invocation: "claude -p <prompt> --output-format stream-json --verbose",
            recommended_roles: &[Architect, Implementer, Debugger, Reviewer],
            default_priority: 10,
            default_cooldown_minutes: 30,
            capabilities: AdapterCapabilities {
                context_window_tokens: 200_000,
                supports_stream_json: true,
                supports_acp: false,
                supports_mcp: true,
                supports_native_tools: true,
                supports_profile_isolation: true,
            },
            notes: "Soporta --mcp-config, --permission-mode, --effort, --model y perfiles vía CLAUDE_CONFIG_DIR.",
        },
        ProviderDescriptor {
            kind: ProviderKind::AgyCli,
            display_name: "Antigravity CLI (agy)",
            vendor: "Google (AI Pro / Antigravity)",
            category: ProviderCategory::OfficialCli,
            default_binary: Some("agy"),
            default_api_key_env: None,
            default_base_url: None,
            profile_isolation_env: Some("XDG_CONFIG_HOME"),
            headless_invocation: "agy -p <prompt> --output-format stream-json",
            recommended_roles: &[Explorer, Implementer, Tester, Docs, Reviewer],
            default_priority: 9,
            default_cooldown_minutes: 15,
            capabilities: AdapterCapabilities {
                context_window_tokens: 1_000_000,
                supports_stream_json: true,
                supports_acp: true,
                supports_mcp: true,
                supports_native_tools: true,
                supports_profile_isolation: true,
            },
            notes: "Cliente oficial para Google AI Pro. Soporta stream-json, agy acp --stdio, --mode, --model y --effort.",
        },
        ProviderDescriptor {
            kind: ProviderKind::GeminiCli,
            display_name: "Gemini CLI",
            vendor: "Google (API Key / Code Assist Enterprise)",
            category: ProviderCategory::OfficialCli,
            default_binary: Some("gemini"),
            default_api_key_env: Some("GEMINI_API_KEY"),
            default_base_url: None,
            profile_isolation_env: Some("XDG_CONFIG_HOME"),
            headless_invocation: "gemini -p <prompt> -o stream-json",
            recommended_roles: &[Explorer, Tester, Docs],
            default_priority: 8,
            default_cooldown_minutes: 15,
            capabilities: AdapterCapabilities {
                context_window_tokens: 1_000_000,
                supports_stream_json: true,
                supports_acp: true,
                supports_mcp: true,
                supports_native_tools: true,
                supports_profile_isolation: true,
            },
            notes: "Requiere API key o Enterprise Code Assist (cuentas personales/AI Pro deben usar agy).",
        },
        ProviderDescriptor {
            kind: ProviderKind::CodexCli,
            display_name: "OpenAI Codex CLI",
            vendor: "OpenAI (ChatGPT Plus / Pro)",
            category: ProviderCategory::OfficialCli,
            default_binary: Some("codex"),
            default_api_key_env: Some("OPENAI_API_KEY"),
            default_base_url: None,
            profile_isolation_env: Some("CODEX_HOME"),
            headless_invocation: "codex exec --json <prompt>",
            recommended_roles: &[Implementer, Debugger, Reviewer],
            default_priority: 9,
            default_cooldown_minutes: 20,
            capabilities: AdapterCapabilities {
                context_window_tokens: 200_000,
                supports_stream_json: true,
                supports_acp: false,
                supports_mcp: true,
                supports_native_tools: true,
                supports_profile_isolation: true,
            },
            notes: "Soporta autenticación con suscripción ChatGPT Plus/Pro o OPENAI_API_KEY y perfiles vía CODEX_HOME.",
        },
        ProviderDescriptor {
            kind: ProviderKind::CopilotCli,
            display_name: "GitHub Copilot CLI",
            vendor: "GitHub (Copilot Pro / Business)",
            category: ProviderCategory::OfficialCli,
            default_binary: Some("copilot"),
            default_api_key_env: Some("GITHUB_TOKEN"),
            default_base_url: None,
            profile_isolation_env: Some("XDG_CONFIG_HOME"),
            headless_invocation: "copilot -p <prompt> --allow-all-tools",
            recommended_roles: &[Implementer, Reviewer, Tester],
            default_priority: 8,
            default_cooldown_minutes: 15,
            capabilities: AdapterCapabilities {
                context_window_tokens: 128_000,
                supports_stream_json: false,
                supports_acp: false,
                supports_mcp: true,
                supports_native_tools: true,
                supports_profile_isolation: true,
            },
            notes: "Invocable directo vía `copilot` o mediante `gh copilot`.",
        },
        ProviderDescriptor {
            kind: ProviderKind::OpencodeCli,
            display_name: "OpenCode CLI",
            vendor: "OpenCode (Multi-provider / Local / Subscriptions)",
            category: ProviderCategory::OfficialCli,
            default_binary: Some("opencode"),
            default_api_key_env: None,
            default_base_url: None,
            profile_isolation_env: Some("XDG_CONFIG_HOME"),
            headless_invocation: "opencode run --format json <prompt>",
            recommended_roles: &[Implementer, Explorer, Tester],
            default_priority: 8,
            default_cooldown_minutes: 15,
            capabilities: AdapterCapabilities {
                context_window_tokens: 200_000,
                supports_stream_json: true,
                supports_acp: true,
                supports_mcp: true,
                supports_native_tools: true,
                supports_profile_isolation: true,
            },
            notes: "Soporta JSON streaming (`--format json`), servidor ACP (`opencode acp`), MCP y modelos provider/model.",
        },
        ProviderDescriptor {
            kind: ProviderKind::MuseCli,
            display_name: "Muse CLI",
            vendor: "Muse Coding Agent",
            category: ProviderCategory::OfficialCli,
            default_binary: Some("muse"),
            default_api_key_env: None,
            default_base_url: None,
            profile_isolation_env: Some("XDG_CONFIG_HOME"),
            headless_invocation: "muse exec --json --workspace <dir> <prompt>",
            recommended_roles: &[Implementer, Debugger],
            default_priority: 7,
            default_cooldown_minutes: 15,
            capabilities: AdapterCapabilities {
                context_window_tokens: 200_000,
                supports_stream_json: true,
                supports_acp: false,
                supports_mcp: false,
                supports_native_tools: true,
                supports_profile_isolation: true,
            },
            notes: "Soporta JSONL headless (`muse exec --json`), `--reasoning-effort` y worktrees nativos.",
        },
        ProviderDescriptor {
            kind: ProviderKind::AtomicAgentCli,
            display_name: "Atomic Agent CLI",
            vendor: "Atomic Agent (Local + Cloud)",
            category: ProviderCategory::OfficialCli,
            default_binary: Some("atomic-agent"),
            default_api_key_env: Some("ATOMIC_AGENT_LLAMA_API_KEY"),
            default_base_url: None,
            profile_isolation_env: Some("ATOMIC_AGENT_STATE_DIR"),
            headless_invocation: "atomic-agent run --cwd <dir> --max-steps <n>",
            recommended_roles: &[Explorer, Tester],
            default_priority: 6,
            default_cooldown_minutes: 10,
            capabilities: AdapterCapabilities {
                context_window_tokens: 128_000,
                supports_stream_json: false,
                supports_acp: false,
                supports_mcp: false,
                supports_native_tools: true,
                supports_profile_isolation: true,
            },
            notes: "Recibe el objetivo por stdin en modo one-shot; perfiles aislados vía ATOMIC_AGENT_STATE_DIR.",
        },
        ProviderDescriptor {
            kind: ProviderKind::AiderCli,
            display_name: "Aider CLI",
            vendor: "Aider (Multi-LLM Git Pair Programmer)",
            category: ProviderCategory::OfficialCli,
            default_binary: Some("aider"),
            default_api_key_env: Some("OPENAI_API_KEY"),
            default_base_url: None,
            profile_isolation_env: Some("XDG_CONFIG_HOME"),
            headless_invocation: "aider --message <prompt> --yes-always --no-auto-commits",
            recommended_roles: &[Implementer, Tester],
            default_priority: 7,
            default_cooldown_minutes: 15,
            capabilities: AdapterCapabilities {
                context_window_tokens: 128_000,
                supports_stream_json: false,
                supports_acp: false,
                supports_mcp: false,
                supports_native_tools: true,
                supports_profile_isolation: true,
            },
            notes: "Excelente para ediciones quirúrgicas con git diffs limpios contra cualquier modelo API/local.",
        },
        ProviderDescriptor {
            kind: ProviderKind::QwenCli,
            display_name: "Qwen Code CLI",
            vendor: "Alibaba Cloud (Qwen)",
            category: ProviderCategory::OfficialCli,
            default_binary: Some("qwen"),
            default_api_key_env: Some("DASHSCOPE_API_KEY"),
            default_base_url: None,
            profile_isolation_env: Some("XDG_CONFIG_HOME"),
            headless_invocation: "qwen -p <prompt> --output-format stream-json",
            recommended_roles: &[Implementer, Explorer, Docs],
            default_priority: 7,
            default_cooldown_minutes: 15,
            capabilities: AdapterCapabilities {
                context_window_tokens: 256_000,
                supports_stream_json: true,
                supports_acp: false,
                supports_mcp: true,
                supports_native_tools: true,
                supports_profile_isolation: true,
            },
            notes: "CLI agéntico de Qwen con cuota gratuita diaria / OAuth y modo stream-json.",
        },
        ProviderDescriptor {
            kind: ProviderKind::AmpCli,
            display_name: "Sourcegraph Amp CLI",
            vendor: "Sourcegraph",
            category: ProviderCategory::OfficialCli,
            default_binary: Some("amp"),
            default_api_key_env: Some("AMP_API_KEY"),
            default_base_url: None,
            profile_isolation_env: Some("XDG_CONFIG_HOME"),
            headless_invocation: "amp -x <prompt> --stream-json",
            recommended_roles: &[Architect, Implementer, Reviewer],
            default_priority: 8,
            default_cooldown_minutes: 20,
            capabilities: AdapterCapabilities {
                context_window_tokens: 200_000,
                supports_stream_json: true,
                supports_acp: false,
                supports_mcp: true,
                supports_native_tools: true,
                supports_profile_isolation: true,
            },
            notes: "Soporta modo execute (`-x`) con salida JSON streaming y MCP.",
        },
        ProviderDescriptor {
            kind: ProviderKind::CursorAgentCli,
            display_name: "Cursor Agent CLI",
            vendor: "Cursor",
            category: ProviderCategory::OfficialCli,
            default_binary: Some("cursor-agent"),
            default_api_key_env: Some("CURSOR_API_KEY"),
            default_base_url: None,
            profile_isolation_env: Some("XDG_CONFIG_HOME"),
            headless_invocation: "cursor-agent -p <prompt> --output-format stream-json",
            recommended_roles: &[Implementer, Reviewer],
            default_priority: 8,
            default_cooldown_minutes: 20,
            capabilities: AdapterCapabilities {
                context_window_tokens: 200_000,
                supports_stream_json: true,
                supports_acp: false,
                supports_mcp: true,
                supports_native_tools: true,
                supports_profile_isolation: true,
            },
            notes: "Permite aprovechar suscripciones de Cursor desde terminal en modo headless.",
        },
        ProviderDescriptor {
            kind: ProviderKind::GooseCli,
            display_name: "Block Goose CLI",
            vendor: "Block (Open Source)",
            category: ProviderCategory::OfficialCli,
            default_binary: Some("goose"),
            default_api_key_env: None,
            default_base_url: None,
            profile_isolation_env: Some("XDG_CONFIG_HOME"),
            headless_invocation: "goose run --text <prompt>",
            recommended_roles: &[Implementer, Explorer],
            default_priority: 6,
            default_cooldown_minutes: 15,
            capabilities: AdapterCapabilities {
                context_window_tokens: 128_000,
                supports_stream_json: false,
                supports_acp: false,
                supports_mcp: true,
                supports_native_tools: true,
                supports_profile_isolation: true,
            },
            notes: "Agente open source nativo con soporte extensible de extensiones MCP.",
        },
        ProviderDescriptor {
            kind: ProviderKind::ClineCli,
            display_name: "Cline CLI",
            vendor: "Cline",
            category: ProviderCategory::OfficialCli,
            default_binary: Some("cline"),
            default_api_key_env: None,
            default_base_url: None,
            profile_isolation_env: Some("XDG_CONFIG_HOME"),
            headless_invocation: "cline -y --json <prompt>",
            recommended_roles: &[Implementer],
            default_priority: 6,
            default_cooldown_minutes: 15,
            capabilities: AdapterCapabilities {
                context_window_tokens: 200_000,
                supports_stream_json: true,
                supports_acp: false,
                supports_mcp: true,
                supports_native_tools: true,
                supports_profile_isolation: true,
            },
            notes: "Modo autónomo headless con múltiples proveedores configurables.",
        },
        ProviderDescriptor {
            kind: ProviderKind::KiloCli,
            display_name: "Kilo Code CLI",
            vendor: "Kilo Code",
            category: ProviderCategory::OfficialCli,
            default_binary: Some("kilocode"),
            default_api_key_env: None,
            default_base_url: None,
            profile_isolation_env: Some("XDG_CONFIG_HOME"),
            headless_invocation: "kilocode --auto --json <prompt>",
            recommended_roles: &[Implementer],
            default_priority: 6,
            default_cooldown_minutes: 15,
            capabilities: AdapterCapabilities {
                context_window_tokens: 200_000,
                supports_stream_json: true,
                supports_acp: false,
                supports_mcp: true,
                supports_native_tools: true,
                supports_profile_isolation: true,
            },
            notes: "Soporta ejecución automática y salida JSON.",
        },
        ProviderDescriptor {
            kind: ProviderKind::AcpStdio,
            display_name: "Generic ACP (stdio)",
            vendor: "Agent Client Protocol Standard",
            category: ProviderCategory::GenericProtocol,
            default_binary: None,
            default_api_key_env: None,
            default_base_url: None,
            profile_isolation_env: Some("XDG_CONFIG_HOME"),
            headless_invocation: "<command> [extra_args...] (JSON-RPC over stdio)",
            recommended_roles: &[Implementer, Reviewer],
            default_priority: 7,
            default_cooldown_minutes: 15,
            capabilities: AdapterCapabilities {
                context_window_tokens: 200_000,
                supports_stream_json: true,
                supports_acp: true,
                supports_mcp: true,
                supports_native_tools: true,
                supports_profile_isolation: true,
            },
            notes: "Conecta cualquier agente futuro que implemente Agent Client Protocol (ACP) por stdio.",
        },
        ProviderDescriptor {
            kind: ProviderKind::CustomCli,
            display_name: "Custom CLI Command",
            vendor: "User-defined",
            category: ProviderCategory::GenericProtocol,
            default_binary: None,
            default_api_key_env: None,
            default_base_url: None,
            profile_isolation_env: None,
            headless_invocation: "<command> [extra_args...] <prompt>",
            recommended_roles: &[Implementer],
            default_priority: 5,
            default_cooldown_minutes: 10,
            capabilities: AdapterCapabilities {
                context_window_tokens: 128_000,
                supports_stream_json: false,
                supports_acp: false,
                supports_mcp: false,
                supports_native_tools: true,
                supports_profile_isolation: true,
            },
            notes: "Permite integrar cualquier CLI propio o wrapper bash/python sin recompilar Vaimaca.",
        },
        ProviderDescriptor {
            kind: ProviderKind::OpenaiCompatibleApi,
            display_name: "OpenAI-Compatible API",
            vendor: "OpenAI / OpenRouter / Ollama / LM Studio / Groq / DeepSeek / Mistral / xAI / vLLM",
            category: ProviderCategory::HttpApi,
            default_binary: None,
            default_api_key_env: Some("OPENAI_API_KEY"),
            default_base_url: Some("https://api.openai.com/v1"),
            profile_isolation_env: None,
            headless_invocation: "POST <base_url>/chat/completions",
            recommended_roles: &[HandoffSummarizer, Docs, Tester, Implementer],
            default_priority: 5,
            default_cooldown_minutes: 5,
            capabilities: AdapterCapabilities {
                context_window_tokens: 128_000,
                supports_stream_json: true,
                supports_acp: false,
                supports_mcp: false,
                supports_native_tools: false,
                supports_profile_isolation: true,
            },
            notes: "Ideal como fallback de bajo costo o con Ollama/LM Studio local para compactar HandoffPackets.",
        },
        ProviderDescriptor {
            kind: ProviderKind::AnthropicApi,
            display_name: "Anthropic Messages API",
            vendor: "Anthropic (Pay-as-you-go)",
            category: ProviderCategory::HttpApi,
            default_binary: None,
            default_api_key_env: Some("ANTHROPIC_API_KEY"),
            default_base_url: Some("https://api.anthropic.com/v1"),
            profile_isolation_env: None,
            headless_invocation: "POST https://api.anthropic.com/v1/messages",
            recommended_roles: &[Architect, Reviewer, HandoffSummarizer],
            default_priority: 4,
            default_cooldown_minutes: 5,
            capabilities: AdapterCapabilities {
                context_window_tokens: 200_000,
                supports_stream_json: true,
                supports_acp: false,
                supports_mcp: false,
                supports_native_tools: false,
                supports_profile_isolation: true,
            },
            notes: "API directa de Anthropic como respaldo cuando las suscripciones CLI están en cooldown.",
        },
        ProviderDescriptor {
            kind: ProviderKind::GeminiApi,
            display_name: "Google Gemini REST API",
            vendor: "Google AI Studio / Vertex AI",
            category: ProviderCategory::HttpApi,
            default_binary: None,
            default_api_key_env: Some("GEMINI_API_KEY"),
            default_base_url: Some("https://generativelanguage.googleapis.com/v1beta"),
            profile_isolation_env: None,
            headless_invocation: "POST <base_url>/models/<model>:generateContent",
            recommended_roles: &[Explorer, Docs, HandoffSummarizer],
            default_priority: 4,
            default_cooldown_minutes: 5,
            capabilities: AdapterCapabilities {
                context_window_tokens: 1_000_000,
                supports_stream_json: true,
                supports_acp: false,
                supports_mcp: false,
                supports_native_tools: false,
                supports_profile_isolation: true,
            },
            notes: "Gran ventana de contexto (1M tokens) útil para resúmenes de repositorios grandes y respaldo.",
        },
    ]
}

/// Herramienta con la que el CLI lanza subagentes propios en modo headless, si la tiene
/// (verificado en vivo: Claude Code `Agent`, agy `invoke_subagent`; opencode trae
/// subagentes `explore`/`general` que se invocan con su herramienta `task`).
pub fn subagent_tool(kind: ProviderKind) -> Option<&'static str> {
    match kind {
        ProviderKind::ClaudeCodeCli => Some("Agent"),
        ProviderKind::AgyCli => Some("invoke_subagent"),
        ProviderKind::OpencodeCli => Some("task"),
        _ => None,
    }
}

/// Subagentes simultáneos efectivos de un proveedor (0 = no usa subagentes).
pub fn effective_max_subagents(cfg: &vaimaca_protocol::ProviderConfig) -> u8 {
    match subagent_tool(cfg.kind) {
        Some(_) => cfg.max_subagents.unwrap_or(3),
        None => 0,
    }
}

/// Bloque del prompt que le explica al agente cuándo conviene delegar en sus subagentes.
/// `None` si el proveedor no los tiene o están desactivados (`max_subagents = 0`).
pub fn subagent_guidance(
    cfg: &vaimaca_protocol::ProviderConfig,
    project_agents_dir: Option<&str>,
) -> Option<String> {
    let tool = subagent_tool(cfg.kind)?;
    let max = effective_max_subagents(cfg);
    if max == 0 {
        return None;
    }
    let mut out = format!(
        "\n\n---\n\n## Subagentes\n\
         Puedes delegar en subagentes con la herramienta `{tool}` (máximo {max} a la vez). \
         Úsalos cuando el trabajo se divide en partes independientes que ganan con el paralelismo: \
         explorar zonas distintas del código, verificar backend y frontend por separado, \
         revisar tu cambio con ojos frescos, investigar alternativas. \
         No los uses para pasos cortos, para partes que dependen una de otra ni para editar \
         los mismos archivos en paralelo. Dales un encargo concreto y autocontenido; \
         tú integras lo que devuelven, verificas y escribes el cierre. \
         No termines tu turno mientras un subagente o una tarea tuya en segundo plano siga \
         corriendo: lo que quede vivo al cerrar el turno se pierde. Espera sus resultados (o \
         hazlo tú) antes de escribir el cierre. Lánzalos en primer plano (sin la opción de \
         segundo plano) y no los esperes con temporizadores ni despertadores: en este modo nadie \
         te despierta. Antes del cierre, revisa `git status` y commitea también lo que \
         escribieron ellos.\n"
    );
    if let Some(dir) = project_agents_dir {
        out.push_str(&format!(
            "Los agentes del proyecto definidos en `{dir}` están disponibles como subagentes \
             especializados: elige el que corresponda a cada parte.\n"
        ));
    }
    Some(out)
}

pub fn describe_provider(kind: ProviderKind) -> Option<ProviderDescriptor> {
    provider_catalog().into_iter().find(|d| d.kind == kind)
}

#[cfg(test)]
mod tests {
    use super::*;
    use vaimaca_protocol::ProviderConfig;

    #[test]
    fn subagent_guidance_only_for_capable_providers_and_respects_limit() {
        let cfg = |kind, max| ProviderConfig {
            kind,
            max_subagents: max,
            ..Default::default()
        };
        let g = subagent_guidance(&cfg(ProviderKind::AgyCli, None), None).unwrap();
        assert!(g.contains("`invoke_subagent` (máximo 3 a la vez)"));
        assert!(!g.contains(".claude/agents"));
        let g = subagent_guidance(
            &cfg(ProviderKind::ClaudeCodeCli, Some(5)),
            Some(".claude/agents/"),
        )
        .unwrap();
        assert!(g.contains("`Agent` (máximo 5 a la vez)") && g.contains(".claude/agents/"));
        assert!(subagent_guidance(&cfg(ProviderKind::ClaudeCodeCli, Some(0)), None).is_none());
        assert!(subagent_guidance(&cfg(ProviderKind::GeminiCli, None), None).is_none());
    }
}
