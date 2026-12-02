use crate::thinking::{strip_thinking_tags, strip_thinking_tags_preserve_ws};
use serde_json::Value;
use vaimaca_protocol::{is_permission_denial, tool_input_fingerprint, AgentEvent};

/// Largo del `summary` que se muestra en el monitor y la TUI.
const TOOL_SUMMARY_CHARS: usize = 120;

/// Arma un `ToolCall` con el resumen recortado para mostrar y la huella del input completo
/// para que el monitor compare llamadas sin confundir comandos con un prefijo común.
pub fn tool_call_event(
    task_id: &str,
    provider_id: &str,
    tool_name: String,
    input: &str,
) -> AgentEvent {
    AgentEvent::ToolCall {
        task_id: task_id.to_string(),
        provider_id: provider_id.to_string(),
        input_hash: Some(tool_input_fingerprint(&tool_name, input)),
        summary: input.chars().take(TOOL_SUMMARY_CHARS).collect(),
        tool_name,
    }
}

/// Texto de un bloque `tool_result` (string o lista de bloques `text`).
fn tool_result_text(block: &Value) -> String {
    match block.get("content") {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(parts)) => parts
            .iter()
            .filter_map(|p| p.get("text").and_then(Value::as_str))
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

#[derive(Debug, Default, Clone)]
pub struct ParsedStreamLine {
    pub events: Vec<AgentEvent>,
    pub final_result: Option<String>,
    pub embedded_error: Option<String>,
    pub input_tokens: Option<u64>,
    pub output_tokens: Option<u64>,
    pub is_json: bool,
}

fn is_thinking_type(kind: &str) -> bool {
    matches!(
        kind.to_ascii_lowercase().as_str(),
        "thinking"
            | "redacted_thinking"
            | "thought"
            | "reasoning"
            | "thinking_delta"
            | "thought_delta"
            | "reasoning_delta"
            | "agent_thought_chunk"
    )
}

/// Parses a single stdout line emitted by official CLIs in `stream-json` / `--json` mode
/// (Claude Code, Antigravity CLI `agy`, Gemini CLI, OpenCode, Codex CLI, Muse)
/// while filtering out all internal thinking/reasoning blocks for a clean UX.
pub fn parse_stream_line(task_id: &str, provider_id: &str, line: &str) -> ParsedStreamLine {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return ParsedStreamLine::default();
    }

    let Ok(val) = serde_json::from_str::<Value>(trimmed) else {
        let clean = strip_thinking_tags(trimmed);
        if clean.is_empty() {
            return ParsedStreamLine::default();
        }
        return ParsedStreamLine {
            events: vec![AgentEvent::TextDelta {
                task_id: task_id.to_string(),
                provider_id: provider_id.to_string(),
                text: clean,
            }],
            is_json: false,
            ..Default::default()
        };
    };

    let mut out = ParsedStreamLine {
        is_json: true,
        ..Default::default()
    };
    let msg_type = val
        .get("type")
        .or_else(|| val.get("event"))
        .and_then(Value::as_str)
        .unwrap_or("");

    // 0. Drop thinking/reasoning events cleanly across all providers
    if is_thinking_type(msg_type)
        || val.get("thought").and_then(Value::as_bool).unwrap_or(false)
        || val
            .get("part")
            .and_then(|p| p.get("type"))
            .and_then(Value::as_str)
            .map(is_thinking_type)
            .unwrap_or(false)
        || val
            .get("item")
            .and_then(|i| i.get("type"))
            .and_then(Value::as_str)
            .map(is_thinking_type)
            .unwrap_or(false)
        || val
            .get("delta")
            .and_then(|d| d.get("type"))
            .and_then(Value::as_str)
            .map(is_thinking_type)
            .unwrap_or(false)
    {
        return out;
    }

    // 1. Handle Antigravity CLI (`agy`) `step_update` streaming events:
    //    - `step_type == "agent_response"` carries `text_delta` and `usage`
    //    - `step_type == "tool"` carries `tool_name` and `tool_info.parameters`
    if msg_type == "step_update" {
        if let Some(su) = val.get("step_update") {
            let step_type = su.get("step_type").and_then(Value::as_str).unwrap_or("");
            if is_thinking_type(step_type) {
                return out;
            }
            if let Some((inp, outp)) = extract_usage(su) {
                out.input_tokens = Some(inp);
                out.output_tokens = Some(outp);
                out.events.push(AgentEvent::UsageUpdate {
                    task_id: task_id.to_string(),
                    provider_id: provider_id.to_string(),
                    input_tokens: inp,
                    output_tokens: outp,
                });
            }
            if step_type == "agent_response" {
                if let Some(td) = su.get("text_delta").and_then(Value::as_str) {
                    let clean = strip_thinking_tags_preserve_ws(td);
                    if !clean.is_empty() {
                        out.events.push(AgentEvent::TextDelta {
                            task_id: task_id.to_string(),
                            provider_id: provider_id.to_string(),
                            text: clean,
                        });
                    }
                }
            } else if step_type == "tool"
                && su.get("state").and_then(Value::as_str) == Some("ACTIVE")
            {
                let name = su
                    .get("tool_name")
                    .and_then(Value::as_str)
                    .unwrap_or("tool")
                    .to_string();
                let input = su
                    .get("tool_info")
                    .and_then(|ti| ti.get("parameters"))
                    .map(|p| p.to_string())
                    .unwrap_or_default();
                out.events
                    .push(tool_call_event(task_id, provider_id, name, &input));
            }
        }
        return out;
    }

    // Claude Code: latido de una herramienta larga (trae `tool_name` pero no es una llamada;
    // antes caía en el caso genérico y el monitor veía la misma llamada repetida).
    if msg_type == "tool_progress" {
        out.events.push(AgentEvent::ToolProgress {
            task_id: task_id.to_string(),
            provider_id: provider_id.to_string(),
            tool_name: val
                .get("tool_name")
                .and_then(Value::as_str)
                .unwrap_or("tool")
                .to_string(),
            elapsed_seconds: val
                .get("elapsed_time_seconds")
                .and_then(Value::as_u64)
                .unwrap_or(0),
        });
        return out;
    }

    // Ignore `init` handshake frames from `agy` / `claude`
    if msg_type == "init" || msg_type == "system" {
        return out;
    }

    // 2. Handle Claude Code `rate_limit_event` telemetry accurately:
    //    `status == "allowed"` is normal quota telemetry, NOT a rate-limit failure.
    if msg_type == "rate_limit_event" {
        let status = val
            .get("rate_limit_info")
            .and_then(|i| i.get("status"))
            .and_then(Value::as_str)
            .unwrap_or("");
        if status.eq_ignore_ascii_case("allowed") {
            return out;
        }
        out.embedded_error = Some(trimmed.to_string());
        return out;
    }

    // 3. Detect embedded error objects across CLIs
    let agy_result_error = msg_type == "result"
        && val
            .get("result")
            .and_then(|r| r.get("status"))
            .and_then(Value::as_str)
            .map(|s| s.eq_ignore_ascii_case("error") || s.eq_ignore_ascii_case("failed"))
            .unwrap_or(false);

    let is_error = val
        .get("is_error")
        .and_then(Value::as_bool)
        .unwrap_or(false)
        || msg_type == "error"
        || agy_result_error
        || val
            .get("subtype")
            .and_then(Value::as_str)
            .map(|s| s.contains("error"))
            .unwrap_or(false);

    if is_error {
        let err_msg = extract_error_message(&val).unwrap_or_else(|| trimmed.to_string());
        out.embedded_error = Some(err_msg);
        return out;
    }

    // 4. Extract token usage if present (`usage` at root, `message.usage`, `result.usage`, or `stats.tokens`)
    if let Some((inp, outp)) = extract_usage(&val) {
        out.input_tokens = Some(inp);
        out.output_tokens = Some(outp);
        out.events.push(AgentEvent::UsageUpdate {
            task_id: task_id.to_string(),
            provider_id: provider_id.to_string(),
            input_tokens: inp,
            output_tokens: outp,
        });
    }

    // 5. Claude Code / Agy / Gemini `result` envelope
    if msg_type == "result" {
        let res_str = val
            .get("result")
            .and_then(Value::as_str)
            .or_else(|| {
                val.get("result")
                    .and_then(|r| r.get("response"))
                    .and_then(Value::as_str)
            })
            .or_else(|| val.get("response").and_then(Value::as_str));

        if let Some(res) = res_str {
            let clean = strip_thinking_tags(res);
            if !clean.is_empty() {
                out.final_result = Some(clean);
            }
        }
        return out;
    }

    // 6. Claude Code `assistant` message with content blocks (skip thinking/redacted_thinking)
    if let Some(blocks) = val
        .get("message")
        .and_then(|m| m.get("content"))
        .and_then(Value::as_array)
    {
        for block in blocks {
            match block.get("type").and_then(Value::as_str) {
                Some("text") => {
                    if let Some(t) = block.get("text").and_then(Value::as_str) {
                        let clean = strip_thinking_tags(t);
                        if !clean.is_empty() {
                            out.events.push(AgentEvent::TextDelta {
                                task_id: task_id.to_string(),
                                provider_id: provider_id.to_string(),
                                text: clean,
                            });
                        }
                    }
                }
                Some("tool_use") => {
                    let name = block
                        .get("name")
                        .and_then(Value::as_str)
                        .unwrap_or("tool")
                        .to_string();
                    let input = block
                        .get("input")
                        .map(|i| i.to_string())
                        .unwrap_or_default();
                    out.events
                        .push(tool_call_event(task_id, provider_id, name, &input));
                }
                // Claude Code devuelve el rechazo por permisos como un `tool_result` con error:
                // la herramienta no llegó a ejecutarse.
                Some("tool_result")
                    if block.get("is_error").and_then(Value::as_bool) == Some(true) =>
                {
                    let text = tool_result_text(block);
                    if is_permission_denial(&text) {
                        out.events.push(AgentEvent::ToolDenied {
                            task_id: task_id.to_string(),
                            provider_id: provider_id.to_string(),
                            reason: text.chars().take(200).collect(),
                        });
                    }
                }
                _ => {}
            }
        }
        return out;
    }

    // 7. Generic streaming text / content / delta fields (gemini, opencode, codex, muse)
    if let Some(tool_name) = val
        .get("tool_name")
        .or_else(|| val.get("tool"))
        .and_then(Value::as_str)
    {
        let input = val
            .get("arguments")
            .or_else(|| val.get("input"))
            .map(|v| v.to_string())
            .unwrap_or_default();
        out.events.push(tool_call_event(
            task_id,
            provider_id,
            tool_name.to_string(),
            &input,
        ));
        return out;
    }

    let text_candidate = val
        .get("text")
        .and_then(Value::as_str)
        .or_else(|| val.get("delta").and_then(Value::as_str))
        .or_else(|| {
            val.get("delta")
                .and_then(|d| d.get("text"))
                .and_then(Value::as_str)
        })
        .or_else(|| val.get("content").and_then(Value::as_str))
        .or_else(|| {
            val.get("part")
                .and_then(|p| p.get("text"))
                .and_then(Value::as_str)
        })
        .or_else(|| {
            val.get("item")
                .and_then(|i| i.get("text"))
                .and_then(Value::as_str)
        });

    if let Some(t) = text_candidate {
        let clean = strip_thinking_tags(t);
        if !clean.is_empty() {
            out.events.push(AgentEvent::TextDelta {
                task_id: task_id.to_string(),
                provider_id: provider_id.to_string(),
                text: clean,
            });
        }
    }

    out
}

fn extract_error_message(val: &Value) -> Option<String> {
    val.get("error")
        .and_then(|e| {
            e.as_str()
                .map(String::from)
                .or_else(|| e.get("message").and_then(Value::as_str).map(String::from))
        })
        .or_else(|| {
            val.get("result")
                .and_then(|r| r.get("error"))
                .and_then(Value::as_str)
                .map(String::from)
        })
        .or_else(|| val.get("message").and_then(Value::as_str).map(String::from))
        .or_else(|| val.get("result").and_then(Value::as_str).map(String::from))
}

fn extract_usage(val: &Value) -> Option<(u64, u64)> {
    let u = val
        .get("usage")
        .or_else(|| val.get("message").and_then(|m| m.get("usage")))
        .or_else(|| val.get("result").and_then(|r| r.get("usage")))
        .or_else(|| val.get("stats").and_then(|s| s.get("tokens")))?;

    let inp = u
        .get("input_tokens")
        .or_else(|| u.get("prompt_tokens"))
        .or_else(|| u.get("input"))
        .and_then(Value::as_u64)?;
    let outp = u
        .get("output_tokens")
        .or_else(|| u.get("completion_tokens"))
        .or_else(|| u.get("output"))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    Some((inp, outp))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_agy_step_update_text_delta_and_tool_call() {
        let text_line = r#"{"event":"step_update","step_update":{"step_index":3,"state":"ACTIVE","step_type":"agent_response","text_delta":"HOLA"}}"#;
        let parsed = parse_stream_line("t1", "agy_cli", text_line);
        assert!(matches!(&parsed.events[0], AgentEvent::TextDelta { text, .. } if text == "HOLA"));

        let tool_line = r#"{"event":"step_update","step_update":{"step_index":2,"state":"ACTIVE","step_type":"tool","tool_name":"write_file","tool_info":{"name":"write_file","parameters":{"Path":"foo.rs"}}}}"#;
        let parsed_tool = parse_stream_line("t1", "agy_cli", tool_line);
        assert!(
            matches!(&parsed_tool.events[0], AgentEvent::ToolCall { tool_name, .. } if tool_name == "write_file")
        );
    }

    #[test]
    fn parses_claude_assistant_text_and_tool_use_and_hides_thinking() {
        let line = r#"{"type":"assistant","message":{"content":[{"type":"thinking","thinking":"secret chain of thought"},{"type":"text","text":"Editing auth.rs"},{"type":"tool_use","name":"Edit","input":{"file":"src/auth.rs"}}],"usage":{"input_tokens":1200,"output_tokens":340}}}"#;
        let parsed = parse_stream_line("t1", "claude_pro", line);
        assert_eq!(parsed.input_tokens, Some(1200));
        assert_eq!(parsed.output_tokens, Some(340));
        assert_eq!(parsed.events.len(), 3);
        assert!(
            matches!(&parsed.events[1], AgentEvent::TextDelta { text, .. } if text == "Editing auth.rs")
        );
        assert!(
            matches!(&parsed.events[2], AgentEvent::ToolCall { tool_name, .. } if tool_name == "Edit")
        );
    }

    #[test]
    fn suppresses_thinking_events_across_providers() {
        for raw in [
            r#"{"event":"thinking","text":"internal reasoning"}"#,
            r#"{"type":"reasoning","part":{"type":"reasoning","text":"opencode reasoning"}}"#,
            r#"{"type":"item.completed","item":{"type":"reasoning","text":"codex reasoning"}}"#,
            r#"{"type":"content_block_delta","delta":{"type":"thinking_delta","text":"claude delta"}}"#,
            r#"{"thought":true,"text":"gemini thought"}"#,
        ] {
            let parsed = parse_stream_line("t1", "any", raw);
            assert!(parsed.events.is_empty(), "expected empty for: {raw}");
            assert!(parsed.final_result.is_none());
        }
    }

    #[test]
    fn distinguishes_claude_allowed_rate_limit_telemetry_from_real_limit() {
        let allowed = r#"{"type":"rate_limit_event","rate_limit_info":{"status":"allowed","rateLimitType":"five_hour"}}"#;
        let ok = parse_stream_line("t1", "claude_pro", allowed);
        assert!(ok.embedded_error.is_none());

        let rejected = r#"{"type":"rate_limit_event","rate_limit_info":{"status":"rejected","rateLimitType":"five_hour"}}"#;
        let err = parse_stream_line("t1", "claude_pro", rejected);
        assert!(err.embedded_error.is_some());
    }

    #[test]
    fn parses_agy_event_result_envelope_and_strips_inline_think() {
        let agy_line = r#"{"event":"result","result":{"conversation_id":"abc","status":"SUCCESS","response":"<think>hidden</think>{\"approved\": true, \"summary\": \"LGTM\", \"issues\": []}","usage":{"input_tokens":8944,"output_tokens":210}}}"#;
        let parsed = parse_stream_line("t1", "agy_cli", agy_line);
        assert!(parsed.embedded_error.is_none());
        assert_eq!(parsed.input_tokens, Some(8944));
        assert_eq!(parsed.output_tokens, Some(210));
        let res = parsed.final_result.unwrap();
        assert!(!res.contains("hidden"));
        assert!(res.contains("\"approved\": true"));
    }

    #[test]
    fn parses_result_envelope_and_embedded_quota_error() {
        let ok_line = r#"{"type":"result","is_error":false,"result":"All tests green","usage":{"input_tokens":500,"output_tokens":100}}"#;
        let ok = parse_stream_line("t1", "agy_pro", ok_line);
        assert_eq!(ok.final_result.as_deref(), Some("All tests green"));
        assert!(ok.embedded_error.is_none());

        let err_line = r#"{"type":"result","is_error":true,"result":"You have hit your limit for the 5-hour usage window"}"#;
        let err = parse_stream_line("t1", "claude_pro", err_line);
        assert!(err
            .embedded_error
            .as_deref()
            .unwrap()
            .contains("hit your limit"));
    }

    #[test]
    fn parses_opencode_and_plain_text_fallback() {
        let oc = r#"{"type":"text","part":{"text":"Running cargo check"}}"#;
        let parsed = parse_stream_line("t1", "opencode_cli", oc);
        assert!(
            matches!(&parsed.events[0], AgentEvent::TextDelta { text, .. } if text == "Running cargo check")
        );

        let plain = parse_stream_line("t1", "aider_cli", "Applied edit to src/main.rs");
        assert!(
            matches!(&plain.events[0], AgentEvent::TextDelta { text, .. } if text == "Applied edit to src/main.rs")
        );
    }

    #[test]
    fn claude_bash_con_prefijo_largo_comun_tiene_huellas_distintas() {
        let dir =
            "/home/u/mi_repo-permisos-p3/.vaimaca/worktrees/verificar-t5/acme/dashboard/frontend";
        let line = |cmd: &str| {
            format!(
                r#"{{"type":"assistant","message":{{"content":[{{"type":"tool_use","id":"x","name":"Bash","input":{{"command":"cd {dir} && {cmd}"}}}}]}}}}"#
            )
        };
        let hash = |cmd: &str| match &parse_stream_line("t", "claude", &line(cmd)).events[0] {
            AgentEvent::ToolCall {
                input_hash,
                summary,
                ..
            } => {
                assert!(summary.chars().count() <= TOOL_SUMMARY_CHARS);
                input_hash.expect("huella")
            }
            other => panic!("esperaba ToolCall: {other:?}"),
        };
        assert_ne!(hash("npx tsc --noEmit"), hash("npm run lint"));
        assert_eq!(hash("npm test"), hash("npm test"));
    }

    #[test]
    fn claude_tool_result_rechazado_por_permisos_emite_tool_denied() {
        let denied = r#"{"type":"user","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"x","is_error":true,"content":"This Bash command contains multiple operations. The following parts require approval: npm run lint, echo \"LINT_EXIT=$?\""}]}}"#;
        let parsed = parse_stream_line("t", "claude", denied);
        assert!(
            matches!(&parsed.events[..], [AgentEvent::ToolDenied { reason, .. }] if reason.contains("require approval"))
        );

        let failed = r#"{"type":"user","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"y","is_error":true,"content":[{"type":"text","text":"Exit code 1\nlint error"}]}]}}"#;
        assert!(parse_stream_line("t", "claude", failed).events.is_empty());
    }

    #[test]
    fn claude_tool_progress_es_un_latido_no_una_llamada() {
        let line = r#"{"type":"tool_progress","tool_use_id":"toolu_1","tool_name":"Bash","parent_tool_use_id":null,"elapsed_time_seconds":95,"heartbeat":true,"session_id":"s","uuid":"u"}"#;
        let parsed = parse_stream_line("t", "claude", line);
        assert!(matches!(
            &parsed.events[..],
            [AgentEvent::ToolProgress { tool_name, elapsed_seconds: 95, .. }] if tool_name == "Bash"
        ));
    }
}
