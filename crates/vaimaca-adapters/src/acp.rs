use crate::catalog::describe_provider;
use crate::error_parser::classify_provider_output;
use crate::thinking::strip_thinking_tags;
use crate::{AgentAdapter, TurnOutcome, TurnRequest};
use async_trait::async_trait;
use chrono::Utc;
use serde_json::{json, Value};
use std::process::Stdio;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::Command;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use vaimaca_protocol::{
    AdapterCapabilities, AdapterError, AdapterHealth, AgentEvent, ProviderConfig, ProviderKind,
};

/// Real Agent Client Protocol (ACP) JSON-RPC 2.0 over stdio adapter.
/// Compatible with `agy acp --stdio`, `opencode acp`, `gemini --acp`, and any future ACP agent.
pub struct AcpStdioAdapter {
    id: String,
    config: ProviderConfig,
}

impl AcpStdioAdapter {
    pub fn new(id: impl Into<String>, config: ProviderConfig) -> Self {
        Self {
            id: id.into(),
            config,
        }
    }

    fn resolve_command(&self) -> Option<String> {
        self.config.command.clone()
    }

    fn build_full_prompt(req: &TurnRequest) -> String {
        match &req.handoff {
            Some(packet) => format!("{}\n\n---\n\n{}", packet.to_prompt_markdown(), req.prompt),
            None => req.prompt.clone(),
        }
    }
}

#[async_trait]
impl AgentAdapter for AcpStdioAdapter {
    fn id(&self) -> &str {
        &self.id
    }

    fn kind(&self) -> ProviderKind {
        self.config.kind
    }

    fn capabilities(&self) -> AdapterCapabilities {
        describe_provider(ProviderKind::AcpStdio)
            .map(|d| d.capabilities)
            .unwrap_or_default()
    }

    async fn health_check(&self) -> AdapterHealth {
        let Some(cmd) = self.resolve_command() else {
            return AdapterHealth {
                provider_id: self.id.clone(),
                kind: self.config.kind,
                available: false,
                binary_path: None,
                version: None,
                auth_hint: "falta `command` en vaimaca.toml".into(),
                notes: vec![],
            };
        };

        let found = which::which(&cmd).ok();
        AdapterHealth {
            provider_id: self.id.clone(),
            kind: self.config.kind,
            available: found.is_some(),
            binary_path: found.map(|p| p.display().to_string()),
            version: Some("ACP stdio".into()),
            auth_hint: "delegado al binario ACP configurado".into(),
            notes: vec![format!("args: {:?}", self.config.extra_args)],
        }
    }

    async fn execute_turn(
        &self,
        req: TurnRequest,
        events: mpsc::Sender<AgentEvent>,
        cancel: CancellationToken,
    ) -> Result<TurnOutcome, AdapterError> {
        let Some(binary) = self.resolve_command() else {
            return Err(AdapterError::Unavailable {
                message: format!("ACP provider '{}' has no `command` configured", self.id),
            });
        };

        let mut cmd = Command::new(&binary);
        cmd.args(&self.config.extra_args)
            .current_dir(&req.worktree_path)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());

        if let Some(profile_dir) = &self.config.profile_dir {
            cmd.env("XDG_CONFIG_HOME", profile_dir);
        }
        for (k, v) in &req.env {
            cmd.env(k, v);
        }
        for (k, v) in &self.config.env {
            cmd.env(k, v);
        }

        let _ = events
            .send(AgentEvent::TurnStarted {
                task_id: req.task_id.clone(),
                provider_id: self.id.clone(),
                timestamp: Utc::now(),
            })
            .await;

        crate::proctree::own_process_group(&mut cmd);
        let mut child = cmd.spawn().map_err(|e| AdapterError::Unavailable {
            message: format!("failed to spawn ACP server '{binary}': {e}"),
        })?;

        let mut stdin = child.stdin.take().expect("piped stdin");
        let stdout = child.stdout.take().expect("piped stdout");
        let stderr = child.stderr.take().expect("piped stderr");

        let mut out_lines = BufReader::new(stdout).lines();
        let mut err_lines = BufReader::new(stderr).lines();

        // Toda la sesión ACP va en un bloque para terminar el árbol de procesos del servidor
        // (y lo que haya lanzado) en cualquier salida: éxito, error o cancelación.
        let session: Result<(Value, String), AdapterError> = async {
            // Step 1: ACP `initialize`
            send_rpc(
                &mut stdin,
                &json!({
                    "jsonrpc": "2.0",
                    "id": 1,
                    "method": "initialize",
                    "params": {
                        "protocolVersion": 1,
                        "clientCapabilities": {}
                    }
                }),
            )
            .await?;

            let _init_resp = wait_for_id(
                1,
                &req.task_id,
                &self.id,
                &mut out_lines,
                &mut err_lines,
                &mut stdin,
                &events,
                &cancel,
            )
            .await?;

            // Step 2: ACP `session/new`
            let mcp_servers = match &req.mcp_endpoint {
                Some(url) => json!([{ "name": "vaimaca", "type": "http", "url": url }]),
                None => json!([]),
            };
            send_rpc(
                &mut stdin,
                &json!({
                    "jsonrpc": "2.0",
                    "id": 2,
                    "method": "session/new",
                    "params": {
                        "cwd": req.worktree_path.display().to_string(),
                        "mcpServers": mcp_servers
                    }
                }),
            )
            .await?;

            let session_resp = wait_for_id(
                2,
                &req.task_id,
                &self.id,
                &mut out_lines,
                &mut err_lines,
                &mut stdin,
                &events,
                &cancel,
            )
            .await?;

            let session_id = session_resp
                .get("result")
                .and_then(|r| r.get("sessionId"))
                .and_then(Value::as_str)
                .unwrap_or("default-session")
                .to_string();

            // Step 3: ACP `session/prompt`
            let full_prompt = Self::build_full_prompt(&req);
            send_rpc(
                &mut stdin,
                &json!({
                    "jsonrpc": "2.0",
                    "id": 3,
                    "method": "session/prompt",
                    "params": {
                        "sessionId": session_id,
                        "prompt": [{ "type": "text", "text": full_prompt }]
                    }
                }),
            )
            .await?;

            wait_for_prompt_result(
                3,
                &req.task_id,
                &self.id,
                &mut out_lines,
                &mut err_lines,
                &mut stdin,
                &events,
                &cancel,
            )
            .await
        }
        .await;

        crate::proctree::kill_tree(&mut child).await;
        let (prompt_resp, collected_text) = session?;

        if let Some(err_obj) = prompt_resp.get("error") {
            return Err(classify_provider_output(None, &err_obj.to_string()));
        }

        let summary = collected_text
            .lines()
            .rev()
            .find(|l| !l.trim().is_empty())
            .unwrap_or("ACP turn completed")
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
            raw_output: collected_text,
            input_tokens: None,
            output_tokens: None,
            completed_task: true,
        })
    }
}

async fn send_rpc(
    stdin: &mut tokio::process::ChildStdin,
    payload: &Value,
) -> Result<(), AdapterError> {
    let mut line = serde_json::to_string(payload).map_err(|e| AdapterError::ExecutionFailed {
        message: e.to_string(),
    })?;
    line.push('\n');
    stdin
        .write_all(line.as_bytes())
        .await
        .map_err(|e| AdapterError::ExecutionFailed {
            message: format!("ACP stdin write failed: {e}"),
        })?;
    stdin
        .flush()
        .await
        .map_err(|e| AdapterError::ExecutionFailed {
            message: format!("ACP stdin flush failed: {e}"),
        })
}

#[allow(clippy::too_many_arguments)]
async fn wait_for_id(
    target_id: u64,
    task_id: &str,
    provider_id: &str,
    out_lines: &mut tokio::io::Lines<BufReader<tokio::process::ChildStdout>>,
    err_lines: &mut tokio::io::Lines<BufReader<tokio::process::ChildStderr>>,
    stdin: &mut tokio::process::ChildStdin,
    events: &mpsc::Sender<AgentEvent>,
    cancel: &CancellationToken,
) -> Result<Value, AdapterError> {
    let (resp, _) = wait_for_prompt_result(
        target_id,
        task_id,
        provider_id,
        out_lines,
        err_lines,
        stdin,
        events,
        cancel,
    )
    .await?;
    Ok(resp)
}

#[allow(clippy::too_many_arguments)]
async fn wait_for_prompt_result(
    target_id: u64,
    task_id: &str,
    provider_id: &str,
    out_lines: &mut tokio::io::Lines<BufReader<tokio::process::ChildStdout>>,
    err_lines: &mut tokio::io::Lines<BufReader<tokio::process::ChildStderr>>,
    stdin: &mut tokio::process::ChildStdin,
    events: &mpsc::Sender<AgentEvent>,
    cancel: &CancellationToken,
) -> Result<(Value, String), AdapterError> {
    let mut collected_text = String::new();
    let mut stderr_buf = String::new();

    loop {
        tokio::select! {
            _ = cancel.cancelled() => return Err(AdapterError::Cancelled),
            line = out_lines.next_line() => {
                match line {
                    Ok(Some(raw)) => {
                        let trimmed = raw.trim();
                        if trimmed.is_empty() {
                            continue;
                        }
                        let Ok(val) = serde_json::from_str::<Value>(trimmed) else {
                            continue;
                        };

                        // Handle incoming server-to-client permission request in headless mode.
                        if val.get("method").and_then(Value::as_str) == Some("session/request_permission") {
                            if let Some(req_id) = val.get("id").cloned() {
                                let option_id = val
                                    .get("params")
                                    .and_then(|p| p.get("options"))
                                    .and_then(Value::as_array)
                                    .and_then(|arr| arr.first())
                                    .and_then(|o| o.get("optionId"))
                                    .and_then(Value::as_str)
                                    .unwrap_or("allow_once");
                                let _ = send_rpc(stdin, &json!({
                                    "jsonrpc": "2.0",
                                    "id": req_id,
                                    "result": { "outcome": { "outcome": "selected", "optionId": option_id } }
                                })).await;
                            }
                            continue;
                        }

                        // Handle streaming `session/update` notifications.
                        if val.get("method").and_then(Value::as_str) == Some("session/update") {
                            if let Some(update) = val.get("params").and_then(|p| p.get("update")) {
                                let kind = update.get("sessionUpdate").and_then(Value::as_str).unwrap_or("");
                                if kind == "agent_message_chunk" {
                                    if let Some(text) = update
                                        .get("content")
                                        .and_then(|c| c.get("text"))
                                        .and_then(Value::as_str)
                                    {
                                        let clean = strip_thinking_tags(text);
                                        if !clean.is_empty() {
                                            collected_text.push_str(&clean);
                                            let _ = events.send(AgentEvent::TextDelta {
                                                task_id: task_id.to_string(),
                                                provider_id: provider_id.to_string(),
                                                text: clean,
                                            }).await;
                                        }
                                    }
                                } else if kind == "tool_call" {
                                    let title = update
                                        .get("title")
                                        .and_then(Value::as_str)
                                        .unwrap_or("tool")
                                        .to_string();
                                    // El título suele ser genérico ("Run command"): la huella
                                    // usa todo el `tool_call` menos su id para distinguir llamadas.
                                    let mut input = update.clone();
                                    if let Some(obj) = input.as_object_mut() {
                                        obj.remove("toolCallId");
                                    }
                                    let _ = events
                                        .send(crate::stream_parser::tool_call_event(
                                            task_id,
                                            provider_id,
                                            title,
                                            &input.to_string(),
                                        ))
                                        .await;
                                }
                            }
                            continue;
                        }

                        if val.get("id").and_then(Value::as_u64) == Some(target_id) {
                            return Ok((val, collected_text));
                        }
                    }
                    Ok(None) => {
                        return Err(classify_provider_output(
                            None,
                            if stderr_buf.is_empty() { "ACP process closed stdout unexpectedly" } else { &stderr_buf },
                        ));
                    }
                    Err(e) => {
                        return Err(AdapterError::ExecutionFailed { message: e.to_string() });
                    }
                }
            }
            err = err_lines.next_line() => {
                if let Ok(Some(l)) = err {
                    stderr_buf.push_str(&l);
                    stderr_buf.push('\n');
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;
    use std::path::PathBuf;

    #[tokio::test]
    async fn acp_stdio_handshake_streams_updates_and_completes() {
        // Minimal mock ACP server written in inline python3 speaking real JSON-RPC over stdio.
        let py_script = r#"
import sys, json
for line in sys.stdin:
    msg = json.loads(line)
    m = msg.get("method")
    i = msg.get("id")
    if m == "initialize":
        print(json.dumps({"jsonrpc":"2.0","id":i,"result":{"protocolVersion":1}}), flush=True)
    elif m == "session/new":
        print(json.dumps({"jsonrpc":"2.0","id":i,"result":{"sessionId":"s-42"}}), flush=True)
    elif m == "session/prompt":
        print(json.dumps({"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"s-42","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"ACP hello from agent"}}}}), flush=True)
        print(json.dumps({"jsonrpc":"2.0","id":i,"result":{"stopReason":"end_turn"}}), flush=True)
        break
"#;

        let cfg = ProviderConfig {
            kind: ProviderKind::AcpStdio,
            enabled: true,
            command: Some("python3".into()),
            base_url: None,
            api_key_env: None,
            model: None,
            effort: None,
            roles: vec![],
            priority: 8,
            default_cooldown_minutes: 10,
            profile_dir: None,
            extra_args: vec!["-u".into(), "-c".into(), py_script.into()],
            env: BTreeMap::new(),
            ..Default::default()
        };

        let adapter = AcpStdioAdapter::new("mock_acp", cfg);
        let (tx, mut rx) = mpsc::channel(16);
        let req = TurnRequest {
            task_id: "t-acp".into(),
            worktree_path: PathBuf::from("."),
            prompt: "Say hello".into(),
            handoff: None,
            mcp_endpoint: None,
            max_steps: Some(4),
            ..Default::default()
        };

        let outcome = adapter
            .execute_turn(req, tx, CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(outcome.raw_output, "ACP hello from agent");

        let mut saw_delta = false;
        while let Ok(ev) = rx.try_recv() {
            if matches!(ev, AgentEvent::TextDelta { ref text, .. } if text == "ACP hello from agent")
            {
                saw_delta = true;
            }
        }
        assert!(saw_delta);
    }
}
