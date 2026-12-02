use crate::catalog::{provider_catalog, ProviderCategory, ProviderDescriptor};
use serde::{Deserialize, Serialize};
use std::net::SocketAddr;
use std::time::Duration;
use tokio::net::TcpStream;
use tokio::process::Command;
use vaimaca_protocol::{AdapterHealth, ProviderKind};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ApiKeyCheck {
    pub env_var: String,
    pub present: bool,
    pub providers: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LocalEndpointCheck {
    pub name: String,
    pub address: String,
    pub reachable: bool,
}

/// Probes all CLI providers in the catalog concurrently.
pub async fn probe_all_cli_providers() -> Vec<AdapterHealth> {
    let cli_descriptors: Vec<ProviderDescriptor> = provider_catalog()
        .into_iter()
        .filter(|d| d.category == ProviderCategory::OfficialCli)
        .collect();

    let mut handles = Vec::with_capacity(cli_descriptors.len());
    for desc in cli_descriptors {
        handles.push(tokio::spawn(
            async move { probe_cli_descriptor(&desc).await },
        ));
    }

    let mut results = Vec::with_capacity(handles.len());
    for h in handles {
        if let Ok(health) = h.await {
            results.push(health);
        }
    }
    results
}

pub async fn probe_cli_descriptor(desc: &ProviderDescriptor) -> AdapterHealth {
    let Some(binary) = desc.default_binary else {
        return AdapterHealth {
            provider_id: desc.kind.as_str().to_string(),
            kind: desc.kind,
            available: false,
            binary_path: None,
            version: None,
            auth_hint: "n/a".into(),
            notes: vec![],
        };
    };

    let found_path = which::which(binary).ok();
    let Some(path) = found_path else {
        return AdapterHealth {
            provider_id: desc.kind.as_str().to_string(),
            kind: desc.kind,
            available: false,
            binary_path: None,
            version: None,
            auth_hint: "no instalado".into(),
            notes: vec![],
        };
    };

    let mut notes = Vec::new();
    let mut version = probe_binary_version(&path, desc.kind).await;

    // Detect known launcher stubs (e.g. /usr/bin/copilot before first download).
    let mut available = true;
    if let Some(v) = &version {
        if v.to_lowercase().contains("was not found") {
            available = false;
            version = Some("stub (sin descargar)".into());
            notes.push("stub instalado; ejecuta el binario una vez para descargarlo".into());
        }
    }

    let auth_hint = detect_auth_hint(desc.kind);
    if desc.kind == ProviderKind::GeminiCli {
        notes.push("cuentas personales/AI Pro deben usar `agy-cli`".into());
    }

    AdapterHealth {
        provider_id: desc.kind.as_str().to_string(),
        kind: desc.kind,
        available,
        binary_path: Some(path.display().to_string()),
        version,
        auth_hint,
        notes,
    }
}

async fn probe_binary_version(path: &std::path::Path, kind: ProviderKind) -> Option<String> {
    let mut cmd = Command::new(path);
    cmd.arg("--version");
    // Some CLIs (e.g. opencode) try to create XDG_CONFIG_HOME on startup; use a temp dir if needed.
    if kind == ProviderKind::OpencodeCli {
        cmd.env(
            "XDG_CONFIG_HOME",
            std::env::temp_dir().join("vaimaca-probe"),
        );
    }

    let fut = cmd.output();
    match tokio::time::timeout(Duration::from_secs(4), fut).await {
        Ok(Ok(out)) => {
            let stdout = String::from_utf8_lossy(&out.stdout);
            let stderr = String::from_utf8_lossy(&out.stderr);
            let line = stdout
                .lines()
                .chain(stderr.lines())
                .map(str::trim)
                .find(|l| !l.is_empty() && !l.contains("Sistema de ficheros de sólo lectura"));
            line.map(|s| s.chars().take(100).collect())
        }
        _ => None,
    }
}

fn detect_auth_hint(kind: ProviderKind) -> String {
    let home = dirs::home_dir();
    let has_env = |k: &str| std::env::var(k).map(|v| !v.is_empty()).unwrap_or(false);

    match kind {
        ProviderKind::ClaudeCodeCli => {
            let has_creds = home
                .as_ref()
                .map(|h| {
                    h.join(".claude/.credentials.json").exists() || h.join(".claude.json").exists()
                })
                .unwrap_or(false);
            if has_env("ANTHROPIC_API_KEY") {
                "ANTHROPIC_API_KEY configurada".into()
            } else if has_creds {
                "sesión local detectada (~/.claude)".into()
            } else {
                "sin sesión detectada (ejecuta `claude` para loguear)".into()
            }
        }
        ProviderKind::AgyCli => {
            let has_creds = home
                .as_ref()
                .map(|h| {
                    h.join(".gemini/antigravity-cli").exists()
                        || h.join(".gemini/oauth_creds.json").exists()
                })
                .unwrap_or(false);
            if has_creds {
                "sesión local detectada (~/.gemini)".into()
            } else {
                "sin sesión detectada (ejecuta `agy`)".into()
            }
        }
        ProviderKind::GeminiCli => {
            if has_env("GEMINI_API_KEY") || has_env("GOOGLE_API_KEY") {
                "API key configurada".into()
            } else {
                "solo OAuth local (usa `agy` para AI Pro)".into()
            }
        }
        ProviderKind::CodexCli => {
            let has_cfg = home
                .as_ref()
                .map(|h| {
                    h.join(".codex/auth.json").exists() || h.join(".codex/config.toml").exists()
                })
                .unwrap_or(false);
            if has_env("OPENAI_API_KEY") {
                "OPENAI_API_KEY configurada".into()
            } else if has_cfg {
                "config local detectada (~/.codex)".into()
            } else {
                "sin sesión detectada".into()
            }
        }
        ProviderKind::CopilotCli => {
            let has_cfg = home
                .as_ref()
                .map(|h| h.join(".copilot/config.json").exists())
                .unwrap_or(false);
            if has_cfg {
                "config local detectada (~/.copilot)".into()
            } else {
                "sin sesión detectada".into()
            }
        }
        ProviderKind::OpencodeCli => {
            let has_db = home
                .as_ref()
                .map(|h| h.join(".local/share/opencode/opencode.db").exists())
                .unwrap_or(false);
            if has_db {
                "estado local detectado (~/.local/share/opencode)".into()
            } else {
                "configurar con `opencode providers`".into()
            }
        }
        ProviderKind::AtomicAgentCli => {
            let has_cfg = home
                .as_ref()
                .map(|h| h.join(".atomic-agent/config.json").exists())
                .unwrap_or(false);
            if has_cfg {
                "config local detectada (~/.atomic-agent)".into()
            } else {
                "sin config detectada".into()
            }
        }
        ProviderKind::MuseCli => {
            let has_dir = home
                .as_ref()
                .map(|h| h.join(".local/share/muse").exists())
                .unwrap_or(false);
            if has_dir {
                "estado local detectado (~/.local/share/muse)".into()
            } else {
                "configurar con `muse login`".into()
            }
        }
        _ => "verificar auth del CLI".into(),
    }
}

/// Checks presence of common API key environment variables (never prints secret values).
pub fn probe_api_env_vars() -> Vec<ApiKeyCheck> {
    let entries = [
        (
            "ANTHROPIC_API_KEY",
            vec!["anthropic-api", "claude-code-cli"],
        ),
        (
            "OPENAI_API_KEY",
            vec!["openai-compatible-api", "codex-cli", "aider-cli"],
        ),
        ("GEMINI_API_KEY", vec!["gemini-api", "gemini-cli"]),
        (
            "OPENROUTER_API_KEY",
            vec!["openai-compatible-api (OpenRouter)"],
        ),
        ("GROQ_API_KEY", vec!["openai-compatible-api (Groq)"]),
        ("DEEPSEEK_API_KEY", vec!["openai-compatible-api (DeepSeek)"]),
        ("MISTRAL_API_KEY", vec!["openai-compatible-api (Mistral)"]),
        ("XAI_API_KEY", vec!["openai-compatible-api (xAI)"]),
        ("DASHSCOPE_API_KEY", vec!["qwen-cli"]),
        ("AMP_API_KEY", vec!["amp-cli"]),
    ];

    entries
        .into_iter()
        .map(|(env_var, providers)| ApiKeyCheck {
            env_var: env_var.to_string(),
            present: std::env::var(env_var)
                .map(|v| !v.is_empty())
                .unwrap_or(false),
            providers: providers.into_iter().map(String::from).collect(),
        })
        .collect()
}

/// Checks whether common local inference servers (Ollama, LM Studio, vLLM) are listening.
pub async fn probe_local_endpoints() -> Vec<LocalEndpointCheck> {
    let targets = [
        ("Ollama", "127.0.0.1:11434"),
        ("LM Studio", "127.0.0.1:1234"),
        ("vLLM / Local OpenAI", "127.0.0.1:8000"),
    ];

    let mut out = Vec::with_capacity(targets.len());
    for (name, addr) in targets {
        let reachable = match addr.parse::<SocketAddr>() {
            Ok(sock) => tokio::time::timeout(Duration::from_millis(250), TcpStream::connect(sock))
                .await
                .map(|r| r.is_ok())
                .unwrap_or(false),
            Err(_) => false,
        };
        out.push(LocalEndpointCheck {
            name: name.to_string(),
            address: addr.to_string(),
            reachable,
        });
    }
    out
}
