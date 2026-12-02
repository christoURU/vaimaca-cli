use crate::catalog::describe_provider;
use crate::error_parser::classify_provider_output;
use crate::probe::probe_cli_descriptor;
use crate::stream_parser::parse_stream_line;
use crate::thinking::ThinkingLineFilter;
use crate::{AgentAdapter, TurnOutcome, TurnRequest};
use async_trait::async_trait;
use chrono::Utc;
use std::process::Stdio;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::Command;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use vaimaca_protocol::PermissionProfile;
use vaimaca_protocol::{
    AdapterCapabilities, AdapterError, AdapterHealth, AgentEvent, ProviderConfig, ProviderKind,
};

/// Unified subprocess adapter supporting all official CLIs and `custom-cli`
/// with per-profile environment isolation, live NDJSON stream parsing, and error normalization.
pub struct GenericCliAdapter {
    id: String,
    config: ProviderConfig,
}

impl GenericCliAdapter {
    pub fn new(id: impl Into<String>, config: ProviderConfig) -> Self {
        Self {
            id: id.into(),
            config,
        }
    }

    fn resolve_binary(&self) -> Option<String> {
        if let Some(cmd) = &self.config.command {
            return Some(cmd.clone());
        }
        describe_provider(self.config.kind)
            .and_then(|d| d.default_binary)
            .map(String::from)
    }

    fn build_full_prompt(req: &TurnRequest) -> String {
        match &req.handoff {
            Some(packet) => format!("{}\n\n---\n\n{}", packet.to_prompt_markdown(), req.prompt),
            None => req.prompt.clone(),
        }
    }

    /// Constructs provider-specific headless CLI arguments based on our empirical spike.
    pub fn build_args(
        &self,
        req: &TurnRequest,
        full_prompt: &str,
    ) -> (Vec<String>, Option<String>) {
        let mut args = Vec::new();
        let mut stdin_payload = None;
        let model: Option<String> = self.config.model_for(req.complexity).map(String::from);

        match self.config.kind {
            ProviderKind::ClaudeCodeCli => {
                args.extend([
                    "-p".to_string(),
                    full_prompt.to_string(),
                    "--output-format".to_string(),
                    "stream-json".to_string(),
                    "--verbose".to_string(),
                ]);
                args.extend(claude_permission_args(
                    req.permission,
                    &req.verify_commands,
                    &self.config.allowed_commands,
                ));
                if let Some(m) = &model {
                    args.extend(["--model".to_string(), m.clone()]);
                }
                if let Some(e) = &self.config.effort {
                    args.extend(["--effort".to_string(), e.clone()]);
                }
                if let Some(mcp_url) = &req.mcp_endpoint {
                    let mcp_json = serde_json::json!({
                        "mcpServers": {
                            "vaimaca": {
                                "type": "http",
                                "url": mcp_url_for_task(mcp_url, &req.task_id, &self.id),
                                // Un pedido de permiso puede esperar al humano más que el
                                // tope de silencio de Claude (300 s) aunque haya progreso.
                                "timeout": vaimaca_mcp_permission_timeout_ms()
                            }
                        }
                    });
                    args.extend(["--mcp-config".to_string(), mcp_json.to_string()]);
                    args.extend(claude_mcp_allow_args(req.permission));
                    args.extend(claude_permission_prompt_args(req.permission));
                }
            }
            ProviderKind::AgyCli => {
                args.extend([
                    "-p".to_string(),
                    full_prompt.to_string(),
                    "--output-format".to_string(),
                    "stream-json".to_string(),
                ]);
                args.extend(agy_permission_args(req.permission));
                if req.mcp_endpoint.is_some() {
                    args.extend(agy_mcp_allow_args(req.permission));
                }
                if let Some(m) = &model {
                    args.extend(["--model".to_string(), m.clone()]);
                }
                if let Some(e) = &self.config.effort {
                    args.extend(["--effort".to_string(), e.clone()]);
                }
            }
            ProviderKind::GeminiCli => {
                args.extend([
                    "-p".to_string(),
                    full_prompt.to_string(),
                    "-o".to_string(),
                    "stream-json".to_string(),
                    "--approval-mode".to_string(),
                    match req.permission {
                        Some(PermissionProfile::ReadOnly) => "default",
                        Some(PermissionProfile::Full) => "yolo",
                        _ => "auto_edit",
                    }
                    .to_string(),
                ]);
                if let Some(m) = &model {
                    args.extend(["-m".to_string(), m.clone()]);
                }
            }
            ProviderKind::CodexCli => {
                args.extend(["exec".to_string(), "--json".to_string()]);
                if let Some(m) = &model {
                    args.extend(["--model".to_string(), m.clone()]);
                }
                args.push(full_prompt.to_string());
            }
            ProviderKind::OpencodeCli => {
                args.extend([
                    "run".to_string(),
                    "--format".to_string(),
                    "json".to_string(),
                ]);
                if let Some(m) = &model {
                    args.extend(["-m".to_string(), m.clone()]);
                }
                args.push(full_prompt.to_string());
            }
            ProviderKind::MuseCli => {
                args.extend([
                    "exec".to_string(),
                    "--json".to_string(),
                    "--workspace".to_string(),
                    req.worktree_path.display().to_string(),
                    // El worktree es del propio repo del usuario: sin esto muse lo trata como
                    // no confiable (sin skills/reglas del proyecto ni delegación).
                    "--trust-workspace".to_string(),
                ]);
                // Headless no hay a quién preguntar: sin modo explícito, muse queda esperando
                // aprobación (`on-request`).
                match req.permission {
                    Some(PermissionProfile::Full) => args.push("--yolo".to_string()),
                    Some(PermissionProfile::ReadOnly) => args.extend([
                        "--disable-write".to_string(),
                        "--approval-mode".to_string(),
                        "never".to_string(),
                    ]),
                    _ => args.extend(["--approval-mode".to_string(), "never".to_string()]),
                }
                if let Some(m) = &model {
                    args.extend(["--model".to_string(), m.clone()]);
                }
                args.push(full_prompt.to_string());
            }
            ProviderKind::AtomicAgentCli => {
                args.extend([
                    "run".to_string(),
                    "--cwd".to_string(),
                    req.worktree_path.display().to_string(),
                ]);
                if let Some(steps) = req.max_steps {
                    args.extend(["--max-steps".to_string(), steps.to_string()]);
                }
                stdin_payload = Some(full_prompt.to_string());
            }
            ProviderKind::CopilotCli => {
                args.extend(["-p".to_string(), full_prompt.to_string()]);
            }
            ProviderKind::AiderCli => {
                args.extend([
                    "--message".to_string(),
                    full_prompt.to_string(),
                    "--yes-always".to_string(),
                    "--no-auto-commits".to_string(),
                ]);
                if let Some(m) = &model {
                    args.extend(["--model".to_string(), m.clone()]);
                }
            }
            ProviderKind::QwenCli | ProviderKind::CursorAgentCli => {
                args.extend([
                    "-p".to_string(),
                    full_prompt.to_string(),
                    "--output-format".to_string(),
                    "stream-json".to_string(),
                ]);
                if let Some(m) = &model {
                    args.extend(["--model".to_string(), m.clone()]);
                }
            }
            ProviderKind::AmpCli => {
                args.extend([
                    "-x".to_string(),
                    full_prompt.to_string(),
                    "--stream-json".to_string(),
                ]);
            }
            ProviderKind::GooseCli => {
                args.extend([
                    "run".to_string(),
                    "--text".to_string(),
                    full_prompt.to_string(),
                ]);
            }
            ProviderKind::ClineCli => {
                args.extend([
                    "-y".to_string(),
                    "--json".to_string(),
                    full_prompt.to_string(),
                ]);
            }
            ProviderKind::KiloCli => {
                args.extend([
                    "--auto".to_string(),
                    "--json".to_string(),
                    full_prompt.to_string(),
                ]);
            }
            _ => {
                args.push(full_prompt.to_string());
            }
        }

        args.extend(self.config.extra_args.clone());
        (args, stdin_payload)
    }
}

#[async_trait]
impl AgentAdapter for GenericCliAdapter {
    fn id(&self) -> &str {
        &self.id
    }

    fn kind(&self) -> ProviderKind {
        self.config.kind
    }

    fn capabilities(&self) -> AdapterCapabilities {
        describe_provider(self.config.kind)
            .map(|d| d.capabilities)
            .unwrap_or_default()
    }

    async fn health_check(&self) -> AdapterHealth {
        if let Some(desc) = describe_provider(self.config.kind) {
            let mut h = probe_cli_descriptor(&desc).await;
            h.provider_id = self.id.clone();
            return h;
        }
        AdapterHealth {
            provider_id: self.id.clone(),
            kind: self.config.kind,
            available: false,
            binary_path: self.resolve_binary(),
            version: None,
            auth_hint: "unknown provider".into(),
            notes: vec![],
        }
    }

    async fn execute_turn(
        &self,
        req: TurnRequest,
        events: mpsc::Sender<AgentEvent>,
        cancel: CancellationToken,
    ) -> Result<TurnOutcome, AdapterError> {
        let Some(binary) = self.resolve_binary() else {
            return Err(AdapterError::Unavailable {
                message: format!("no binary configured for provider '{}'", self.id),
            });
        };

        let full_prompt = Self::build_full_prompt(&req);
        let (args, stdin_payload) = self.build_args(&req, &full_prompt);

        let mut cmd = Command::new(&binary);
        cmd.args(&args)
            .current_dir(&req.worktree_path)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .stdin(if stdin_payload.is_some() {
                Stdio::piped()
            } else {
                Stdio::null()
            });

        // Apply profile isolation directory when configured.
        if let Some(profile_dir) = &self.config.profile_dir {
            if let Some(env_var) =
                describe_provider(self.config.kind).and_then(|d| d.profile_isolation_env)
            {
                cmd.env(env_var, profile_dir);
            }
        }
        for (k, v) in &req.env {
            cmd.env(k, v);
        }
        for (k, v) in &self.config.env {
            cmd.env(k, v);
        }
        // agy no acepta un MCP por sesión: se registra una vez `vaimaca mcp serve --stdio`
        // y el servidor encuentra el Blackboard del repo a partir de VAIMACA_WORKDIR.
        if self.config.kind == ProviderKind::AgyCli && req.mcp_endpoint.is_some() {
            if let Some(message) = self.ensure_agy_blackboard(&binary).await {
                let _ = events
                    .send(AgentEvent::OrchestratorNotice {
                        task_id: req.task_id.clone(),
                        message,
                    })
                    .await;
            }
            cmd.env(AGY_BLACKBOARD_ENV, &req.worktree_path);
        }

        let _ = events
            .send(AgentEvent::TurnStarted {
                task_id: req.task_id.clone(),
                provider_id: self.id.clone(),
                timestamp: Utc::now(),
            })
            .await;

        // Un pedido de permiso espera la respuesta humana dentro de la llamada MCP: el tope
        // por defecto de Claude para un tool MCP la cortaría antes.
        if self.config.kind == ProviderKind::ClaudeCodeCli
            && req.mcp_endpoint.is_some()
            && std::env::var_os("MCP_TOOL_TIMEOUT").is_none()
        {
            let ms = vaimaca_mcp_permission_timeout_ms();
            cmd.env("MCP_TOOL_TIMEOUT", ms.to_string());
        }
        // Grupo propio: al cancelar se termina también lo que el agente lanzó (tests, builds).
        crate::proctree::own_process_group(&mut cmd);
        let mut child = cmd.spawn().map_err(|e| AdapterError::Unavailable {
            message: format!("failed to spawn '{binary}': {e}"),
        })?;

        if let (Some(payload), Some(mut stdin)) = (stdin_payload, child.stdin.take()) {
            let _ = stdin.write_all(payload.as_bytes()).await;
            let _ = stdin.shutdown().await;
        }

        let stdout = child.stdout.take().expect("piped stdout");
        let stderr = child.stderr.take().expect("piped stderr");

        let mut out_reader = BufReader::new(stdout).lines();
        let mut err_reader = BufReader::new(stderr).lines();
        let mut collected = String::new();
        let mut err_collected = String::new();
        let mut final_result: Option<String> = None;
        let mut embedded_error: Option<String> = None;
        let mut total_in: Option<u64> = None;
        let mut total_out: Option<u64> = None;
        let mut streamed_text = String::new();
        let mut pending_line = String::new();
        let mut saw_json = false;
        let mut think_filter = ThinkingLineFilter::new();

        loop {
            tokio::select! {
                _ = cancel.cancelled() => {
                    crate::proctree::kill_tree(&mut child).await;
                    return Err(AdapterError::Cancelled);
                }
                line = out_reader.next_line() => {
                    match line {
                        Ok(Some(l)) => {
                            collected.push_str(&l);
                            collected.push('\n');
                            let parsed = parse_stream_line(&req.task_id, &self.id, &l);
                            if parsed.is_json {
                                saw_json = true;
                            }
                            if let Some(r) = parsed.final_result {
                                final_result = Some(r);
                            }
                            if let Some(e) = parsed.embedded_error {
                                embedded_error = Some(e);
                            }
                            if let Some(i) = parsed.input_tokens {
                                total_in = Some(total_in.unwrap_or(0) + i);
                            }
                            if let Some(o) = parsed.output_tokens {
                                total_out = Some(total_out.unwrap_or(0) + o);
                            }
                            for ev in parsed.events {
                                match ev {
                                    AgentEvent::TextDelta { task_id, provider_id, text } => {
                                        // Buffer sub-line streaming chunks (e.g. `agy` token deltas)
                                        // until newline so logs and responses stay clean and intact.
                                        if self.config.kind == ProviderKind::AgyCli {
                                            pending_line.push_str(&text);
                                            while let Some(nl) = pending_line.find('\n') {
                                                let complete = pending_line[..nl].to_string();
                                                pending_line = pending_line[nl + 1..].to_string();
                                                if let Some(clean) = think_filter.filter(&complete) {
                                                    if !streamed_text.is_empty() {
                                                        streamed_text.push('\n');
                                                    }
                                                    streamed_text.push_str(&clean);
                                                    let _ = events.send(AgentEvent::TextDelta {
                                                        task_id: task_id.clone(),
                                                        provider_id: provider_id.clone(),
                                                        text: clean,
                                                    }).await;
                                                }
                                            }
                                        } else if let Some(clean) = think_filter.filter(&text) {
                                            if !streamed_text.is_empty() {
                                                streamed_text.push('\n');
                                            }
                                            streamed_text.push_str(&clean);
                                            let _ = events.send(AgentEvent::TextDelta {
                                                task_id,
                                                provider_id,
                                                text: clean,
                                            }).await;
                                        }
                                    }
                                    other => {
                                        let _ = events.send(other).await;
                                    }
                                }
                            }
                        }
                        Ok(None) => break,
                        Err(e) => {
                            err_collected.push_str(&e.to_string());
                            break;
                        }
                    }
                }
                line = err_reader.next_line() => {
                    if let Ok(Some(l)) = line {
                        err_collected.push_str(&l);
                        err_collected.push('\n');
                    }
                }
            }
        }

        // Flush any remaining buffered partial line from sub-line streaming CLIs.
        if !pending_line.is_empty() {
            if let Some(clean) = think_filter.filter(&pending_line) {
                if !streamed_text.is_empty() {
                    streamed_text.push('\n');
                }
                streamed_text.push_str(&clean);
                let _ = events
                    .send(AgentEvent::TextDelta {
                        task_id: req.task_id.clone(),
                        provider_id: self.id.clone(),
                        text: clean,
                    })
                    .await;
            }
        }

        // If the CLI only emitted its final answer inside the `result` envelope,
        // emit it once cleanly without duplicating answers already streamed.
        if streamed_text.is_empty() {
            if let Some(res_text) = &final_result {
                if let Some(clean) = think_filter.filter(res_text) {
                    streamed_text.push_str(&clean);
                    let _ = events
                        .send(AgentEvent::TextDelta {
                            task_id: req.task_id.clone(),
                            provider_id: self.id.clone(),
                            text: clean,
                        })
                        .await;
                }
            }
        }

        let status = child
            .wait()
            .await
            .map_err(|e| AdapterError::ExecutionFailed {
                message: e.to_string(),
            })?;

        if let Some(err_str) = embedded_error {
            return Err(classify_provider_output(status.code(), &err_str));
        }

        // Terminado por una señal que no mandó Vaimaca (alguien lo mató a mano, el OOM killer):
        // se trata como cuelgue para relevarlo a otro proveedor en vez de fallar la tarea.
        #[cfg(unix)]
        if let Some(sig) = std::os::unix::process::ExitStatusExt::signal(&status) {
            if !cancel.is_cancelled() {
                return Err(AdapterError::Stalled {
                    message: format!(
                        "el proceso del agente terminó por una señal externa ({sig}); se releva a otro proveedor"
                    ),
                });
            }
        }

        if !status.success() {
            let combined = format!("{err_collected}\n{collected}");
            return Err(classify_provider_output(status.code(), &combined));
        }

        let clean_output = if let Some(res) = final_result.filter(|s| !s.trim().is_empty()) {
            res
        } else if !streamed_text.trim().is_empty() {
            streamed_text
        } else if !saw_json {
            collected
        } else {
            String::new()
        };

        let summary = clean_output
            .lines()
            .find(|l| !l.trim().is_empty())
            .unwrap_or("Turno completado")
            .chars()
            .take(200)
            .collect::<String>();

        let _ = events
            .send(AgentEvent::TurnFinished {
                task_id: req.task_id,
                provider_id: self.id.clone(),
                summary: summary.clone(),
                timestamp: Utc::now(),
            })
            .await;

        Ok(TurnOutcome {
            summary,
            raw_output: clean_output,
            input_tokens: total_in,
            output_tokens: total_out,
            completed_task: true,
        })
    }
}

/// Comandos git de solo lectura que cualquier perfil puede ejecutar.
const GIT_READ_RULES: &[&str] = &[
    "Bash(git status:*)",
    "Bash(git log:*)",
    "Bash(git diff:*)",
    "Bash(git show:*)",
    "Bash(git grep:*)",
    "Bash(git branch:*)",
    "Bash(ls:*)",
];

/// URL del MCP de Vaimaca con la tarea y el proveedor, para que un pedido de permiso sepa
/// de quién es.
fn mcp_url_for_task(base: &str, task_id: &str, provider_id: &str) -> String {
    let enc = |s: &str| -> String {
        s.bytes()
            .map(|b| match b {
                b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                    (b as char).to_string()
                }
                _ => format!("%{b:02X}"),
            })
            .collect()
    };
    let sep = if base.contains('?') { '&' } else { '?' };
    format!(
        "{base}{sep}task={}&provider={}",
        enc(task_id),
        enc(provider_id)
    )
}

/// Lo que Claude no tiene permitido de antemano se le pregunta al humano por el MCP de
/// Vaimaca (popup en la TUI) en vez de rechazarse. Con `full` no hay nada que preguntar.
fn claude_permission_prompt_args(profile: Option<PermissionProfile>) -> Vec<String> {
    if profile == Some(PermissionProfile::Full) {
        return Vec::new();
    }
    vec![
        "--permission-prompt-tool".into(),
        format!("mcp__vaimaca__{}", vaimaca_protocol::PERMISSION_PROMPT_TOOL),
    ]
}

/// Espera máxima de un pedido de permiso, más un margen, en ms (para `MCP_TOOL_TIMEOUT`).
fn vaimaca_mcp_permission_timeout_ms() -> u64 {
    let secs = std::env::var("VAIMACA_PERMISSION_TIMEOUT_SECS")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(30 * 60);
    (secs + 120) * 1000
}

/// Traduce un `PermissionProfile` a flags de Claude Code en modo `-p`.
/// En modo headless lo que no está permitido se deniega solo, así que basta con la lista.
/// - sin perfil: `acceptEdits` (comportamiento histórico);
/// - `read-only`: leer, buscar, git de lectura y los comandos de verificación, sin editar;
/// - `edit`: `acceptEdits`;
/// - `edit-test`: `acceptEdits` + verificación + `allowed_commands` + git de lectura;
/// - `full`: `bypassPermissions`.
pub fn claude_permission_args(
    profile: Option<PermissionProfile>,
    verify_commands: &[String],
    allowed_commands: &[String],
) -> Vec<String> {
    let command_rules = || {
        verify_commands
            .iter()
            .chain(allowed_commands.iter())
            .map(|c| c.trim())
            .filter(|c| !c.is_empty())
            .map(|c| format!("Bash({c}:*)"))
            .chain(GIT_READ_RULES.iter().map(|r| r.to_string()))
            .collect::<Vec<_>>()
    };
    let mut args = Vec::new();
    match profile {
        None | Some(PermissionProfile::Edit) => {
            args.extend(["--permission-mode".into(), "acceptEdits".into()]);
        }
        Some(PermissionProfile::ReadOnly) => {
            args.extend(["--permission-mode".into(), "default".into()]);
            args.push("--allowedTools".into());
            args.extend(["Read".into(), "Grep".into(), "Glob".into()]);
            args.extend(command_rules());
            args.push("--disallowedTools".into());
            args.extend(["Edit".into(), "Write".into(), "NotebookEdit".into()]);
            args.extend(NEVER_TOOLS.iter().map(|t| t.to_string()));
        }
        Some(PermissionProfile::EditTest) => {
            args.extend(["--permission-mode".into(), "acceptEdits".into()]);
            args.push("--allowedTools".into());
            args.extend(command_rules());
        }
        Some(PermissionProfile::Full) => {
            args.extend(["--permission-mode".into(), "bypassPermissions".into()]);
        }
    }
    if profile != Some(PermissionProfile::ReadOnly) {
        args.push("--disallowedTools".into());
        args.extend(NEVER_TOOLS.iter().map(|t| t.to_string()));
    }
    args
}

/// Herramientas de Claude que en `-p` solo traban la tarea: `ScheduleWakeup` duerme esperando
/// un subagente hasta que el watchdog la corta por inactividad (VM-027).
const NEVER_TOOLS: [&str; 1] = ["ScheduleWakeup"];

/// Variable que Vaimaca le pasa a agy (y agy hereda a sus servidores MCP) para que
/// `vaimaca mcp serve --stdio` abra el Blackboard del repo de la tarea.
pub const AGY_BLACKBOARD_ENV: &str = "VAIMACA_WORKDIR";

/// Perfiles de agy (binario + directorio de perfil) en los que ya se comprobó el registro.
static AGY_MCP_CHECKED: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());

impl GenericCliAdapter {
    /// Registra el Blackboard en agy (`agy mcp add vaimaca <vaimaca> mcp serve --stdio`)
    /// si todavía no está. Se comprueba una vez por perfil y proceso; un fallo solo se avisa.
    async fn ensure_agy_blackboard(&self, binary: &str) -> Option<String> {
        let key = format!(
            "{binary}|{}",
            self.config.profile_dir.as_deref().unwrap_or_default()
        );
        {
            let mut checked = AGY_MCP_CHECKED.lock().expect("agy mcp lock");
            if checked.contains(&key) {
                return None;
            }
            checked.push(key);
        }
        let with_env = |args: &[&str]| {
            let mut c = Command::new(binary);
            c.args(args).stdin(Stdio::null());
            if let Some(profile_dir) = &self.config.profile_dir {
                if let Some(var) =
                    describe_provider(self.config.kind).and_then(|d| d.profile_isolation_env)
                {
                    c.env(var, profile_dir);
                }
            }
            for (k, v) in &self.config.env {
                c.env(k, v);
            }
            c
        };
        let listed = with_env(&["mcp", "list"]).output().await;
        if matches!(&listed, Ok(o) if String::from_utf8_lossy(&o.stdout).contains("vaimaca")) {
            return None;
        }
        let exe = std::env::current_exe().ok()?;
        let exe = exe.display().to_string();
        let fail = |why: String| format!("no se pudo registrar el Blackboard en agy: {why}");
        Some(
            match with_env(&["mcp", "add", "vaimaca", &exe, "mcp", "serve", "--stdio"])
                .output()
                .await
            {
                Ok(o) if o.status.success() => {
                    "Blackboard registrado en agy (`agy mcp add vaimaca`)".to_string()
                }
                Ok(o) => fail(String::from_utf8_lossy(&o.stderr).trim().to_string()),
                Err(e) => fail(e.to_string()),
            },
        )
    }
}

/// Habilita las herramientas del Blackboard de Vaimaca (servidor MCP `vaimaca`). En `-p`
/// Claude deniega toda herramienta MCP que no esté permitida explícitamente, aunque el
/// servidor venga en `--mcp-config`. En `read-only` solo se permite leer el Blackboard.
pub fn claude_mcp_allow_args(profile: Option<PermissionProfile>) -> Vec<String> {
    let rule = match profile {
        Some(PermissionProfile::ReadOnly) => "mcp__vaimaca__vaimaca_board_read",
        Some(PermissionProfile::Full) => return Vec::new(),
        _ => "mcp__vaimaca",
    };
    vec!["--allowedTools".into(), rule.into()]
}

/// Permite el Blackboard en agy headless (sin esto lo deniega solo). Sin perfil o con
/// `full` agy ya corre con `--dangerously-skip-permissions` y no hace falta.
pub fn agy_mcp_allow_args(profile: Option<PermissionProfile>) -> Vec<String> {
    let rule = match profile {
        None | Some(PermissionProfile::Full) => return Vec::new(),
        Some(PermissionProfile::ReadOnly) => "mcp(vaimaca/vaimaca_board_read)",
        _ => "mcp(vaimaca/*)",
    };
    vec![
        "--settings".into(),
        serde_json::json!({ "permissions": { "allow": [rule] } }).to_string(),
    ]
}

/// Traduce un `PermissionProfile` a flags de `agy`. Sin perfil conserva el comportamiento
/// histórico (`--sandbox --dangerously-skip-permissions`).
pub fn agy_permission_args(profile: Option<PermissionProfile>) -> Vec<String> {
    let v: &[&str] = match profile {
        None => &["--sandbox", "--dangerously-skip-permissions"],
        Some(PermissionProfile::ReadOnly) => &["--mode", "plan", "--sandbox"],
        Some(PermissionProfile::Edit) => &["--mode", "accept-edits", "--sandbox"],
        Some(PermissionProfile::EditTest) => &["--mode", "auto", "--sandbox"],
        Some(PermissionProfile::Full) => &["--dangerously-skip-permissions"],
    };
    v.iter().map(|s| s.to_string()).collect()
}

#[cfg(test)]
mod permission_tests {
    use super::*;

    #[test]
    fn claude_pregunta_permisos_por_el_mcp_salvo_en_full() {
        assert_eq!(
            claude_permission_prompt_args(Some(PermissionProfile::EditTest)),
            vec![
                "--permission-prompt-tool",
                "mcp__vaimaca__vaimaca_permission_prompt"
            ]
        );
        assert_eq!(claude_permission_prompt_args(None).len(), 2);
        assert!(claude_permission_prompt_args(Some(PermissionProfile::Full)).is_empty());
        assert_eq!(
            mcp_url_for_task("http://127.0.0.1:9/mcp", "verificar-t5", "claude code"),
            "http://127.0.0.1:9/mcp?task=verificar-t5&provider=claude%20code"
        );
    }

    #[test]
    fn permission_profiles_map_to_claude_and_agy_flags() {
        let ro = claude_permission_args(
            Some(PermissionProfile::ReadOnly),
            &["./mvnw clean test".into()],
            &[],
        );
        assert!(ro.contains(&"Bash(./mvnw clean test:*)".to_string()));
        assert!(ro.contains(&"--disallowedTools".to_string()));
        // VM-027: en `-p` ScheduleWakeup solo duerme hasta que el watchdog corta la tarea.
        for profile in [
            None,
            Some(PermissionProfile::ReadOnly),
            Some(PermissionProfile::Edit),
            Some(PermissionProfile::EditTest),
            Some(PermissionProfile::Full),
        ] {
            let args = claude_permission_args(profile, &[], &[]);
            let i = args.iter().position(|a| a == "--disallowedTools");
            assert!(
                i.is_some_and(|i| args[i + 1..]
                    .iter()
                    .take_while(|a| !a.starts_with("--"))
                    .any(|a| a == "ScheduleWakeup")),
                "{profile:?}: {args:?}"
            );
            assert_eq!(args.iter().filter(|a| *a == "--disallowedTools").count(), 1);
        }
        assert_eq!(
            claude_mcp_allow_args(None),
            vec!["--allowedTools", "mcp__vaimaca"]
        );
        assert_eq!(
            claude_mcp_allow_args(Some(PermissionProfile::ReadOnly)),
            vec!["--allowedTools", "mcp__vaimaca__vaimaca_board_read"]
        );
        assert!(claude_mcp_allow_args(Some(PermissionProfile::Full)).is_empty());
        assert!(agy_mcp_allow_args(None).is_empty());
        assert_eq!(
            agy_mcp_allow_args(Some(PermissionProfile::EditTest))[1],
            r#"{"permissions":{"allow":["mcp(vaimaca/*)"]}}"#
        );
        assert!(!ro.contains(&"acceptEdits".to_string()));
        let legacy = claude_permission_args(None, &[], &[]);
        assert_eq!(
            legacy,
            vec![
                "--permission-mode",
                "acceptEdits",
                "--disallowedTools",
                "ScheduleWakeup"
            ]
        );
        assert_eq!(
            agy_permission_args(None),
            vec!["--sandbox", "--dangerously-skip-permissions"]
        );
        assert_eq!(
            agy_permission_args(Some(PermissionProfile::ReadOnly)),
            vec!["--mode", "plan", "--sandbox"]
        );
    }
}
