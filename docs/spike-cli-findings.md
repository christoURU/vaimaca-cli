# Hito 0 — Hallazgos del Spike de CLIs Locales

Fecha de relevamiento: `2026-11-23` (Fedora Linux 45 Workstation).

## Herramientas detectadas en la máquina

| Herramienta | Ruta | Versión | Modo Headless / JSON | ACP | MCP | Notas clave |
| :--- | :--- | :--- | :--- | :--- | :--- | :--- |
| **Claude Code (`claude`)** | `~/.local/bin/claude` | `2.1.330` | `claude -p <prompt> --output-format stream-json --input-format stream-json` | No | `--mcp-config <json\|file>` | Soporta `--permission-mode`, `--effort`, `--model`, `--fallback-model`, `--max-budget-usd`, `--no-session-persistence`, `--bare`, `CLAUDE_CONFIG_DIR`. |
| **Antigravity CLI (`agy`)** | `~/.local/bin/agy` | `1.5.15` | `agy -p <prompt> --output-format stream-json --input-format stream-json` | Sí (`agy acp --stdio`) | `agy mcp add/list` | Reemplaza a `gemini-cli` para cuentas personales / Google AI Pro. Soporta `--mode accept-edits\|auto\|plan`, `--model`, `--effort`, `--add-dir`, `--sandbox`. |
| **Gemini CLI (`gemini`)** | `/usr/local/bin/gemini` | `0.70.0` | `gemini -p <prompt> -o stream-json` | Sí (`gemini --acp`) | `gemini mcp` | Rechaza login personal/AI Pro (`UNSUPPORTED_CLIENT`); válido con API key / Enterprise Code Assist. Soporta `--approval-mode`, `-w/--worktree`. |
| **OpenCode (`opencode`)** | `~/.opencode/bin/opencode` | instalada (Bun) | `opencode run --format json <msg>` | Sí (`opencode acp`) | `opencode mcp` | Soporta `--dir`, `-m provider/model`, `--variant`, `--attach` y `opencode serve`. Respeta `XDG_CONFIG_HOME` para aislar perfiles. |
| **Muse (`muse`)** | `~/.local/bin/muse` | instalada | `muse exec --json --workspace <path>` | No | — | Soporta `--prompt-file`, `--model`, `--reasoning-effort`, `--worktree`, `--max-model-steps`. |
| **Atomic Agent (`atomic-agent` / `atag`)** | `~/.local/bin/atomic-agent` | instalada | `echo "<goal>" \| atomic-agent run --cwd <path>` | No | — | Soporta `ATOMIC_AGENT_STATE_DIR` para perfiles aislados, `--max-steps`, `--no-approval`. |
| **GitHub Copilot (`copilot` / `gh copilot`)** | `/usr/bin/copilot` (stub) | pendiente descarga | `gh copilot -p <prompt> --allow-tool ...` | No | — | Launcher presente; binario completo descargable vía `copilot` o `gh copilot`. |
| **Git (`git`)** | `/usr/bin/git` | `2.56.1` | Nativo | — | — | Soporte completo de `git worktree`. |

## Herramientas no instaladas localmente (soportadas en catálogo)

`codex`, `aider`, `qwen`, `amp`, `cursor-agent`, `goose`, `cline`, `kilocode`, `ollama`, más adaptadores genéricos `acp-stdio`, `custom-cli`, `openai-compatible-api`, `anthropic-api` y `gemini-api`.

## Conclusiones arquitectónicas del spike

1. **Tres protocolos principales cubren casi todo el ecosistema:**
   - **Stream-JSON headless** (`claude`, `agy`, `gemini`, `opencode`, `muse`, `codex`, `qwen`, `amp`, `cursor-agent`).
   - **ACP (Agent Client Protocol) por stdio** (`agy acp --stdio`, `gemini --acp`, `opencode acp`, y cualquier agente futuro compatible con ACP).
   - **APIs HTTP estándar** (`openai-compatible-api` para OpenAI/OpenRouter/Ollama/Groq/DeepSeek/LM Studio, `anthropic-api`, `gemini-api`).
2. **Aislamiento de múltiples cuentas por perfil:**
   - Claude Code: `CLAUDE_CONFIG_DIR`
   - OpenCode / Gemini / otros XDG: `XDG_CONFIG_HOME` y `XDG_DATA_HOME`
   - Antigravity CLI: `--app-data-dir` / `--gemini-dir`
   - Atomic Agent: `ATOMIC_AGENT_STATE_DIR`
3. **Entorno de compilación:**
   - En esta máquina Fedora 45 no estaba instalado `gcc` ni `rustup`. Con `rustup` + target `x86_64-unknown-linux-musl` se puede compilar y testear Rust puro de inmediato con `rust-lld`; para enlazado GNU nativo y futuras dependencias C (como SQLite en Hito 2) conviene ejecutar `sudo dnf install -y gcc`.
