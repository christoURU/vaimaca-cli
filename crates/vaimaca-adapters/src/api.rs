use crate::catalog::describe_provider;
use crate::thinking::strip_thinking_tags;
use crate::{AgentAdapter, TurnOutcome, TurnRequest};
use async_trait::async_trait;
use chrono::{Duration, Utc};
use reqwest::Client;
use serde_json::{json, Value};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use vaimaca_protocol::{
    AdapterCapabilities, AdapterError, AdapterHealth, AgentEvent, ProviderConfig, ProviderKind,
    QuotaScope,
};

/// Real HTTP API adapter supporting:
/// - `openai-compatible-api` (OpenAI, OpenRouter, Ollama, LM Studio, Groq, DeepSeek, Mistral, xAI, vLLM)
/// - `anthropic-api` (Anthropic Messages API)
/// - `gemini-api` (Google Gemini REST API)
pub struct HttpApiAdapter {
    id: String,
    config: ProviderConfig,
    client: Client,
}

impl HttpApiAdapter {
    pub fn new(id: impl Into<String>, config: ProviderConfig) -> Self {
        Self {
            id: id.into(),
            config,
            client: Client::new(),
        }
    }

    fn resolved_base_url(&self) -> String {
        if let Some(u) = &self.config.base_url {
            return u.trim_end_matches('/').to_string();
        }
        describe_provider(self.config.kind)
            .and_then(|d| d.default_base_url)
            .unwrap_or("https://api.openai.com/v1")
            .trim_end_matches('/')
            .to_string()
    }

    fn resolved_api_key(&self) -> Option<String> {
        let env_name =
            self.config.api_key_env.as_deref().or_else(|| {
                describe_provider(self.config.kind).and_then(|d| d.default_api_key_env)
            })?;
        std::env::var(env_name).ok().filter(|v| !v.is_empty())
    }

    fn is_local_endpoint(base_url: &str) -> bool {
        base_url.contains("127.0.0.1") || base_url.contains("localhost")
    }

    fn build_prompt(req: &TurnRequest) -> String {
        match &req.handoff {
            Some(h) => format!("{}\n\n---\n\n{}", h.to_prompt_markdown(), req.prompt),
            None => req.prompt.clone(),
        }
    }
}

#[async_trait]
impl AgentAdapter for HttpApiAdapter {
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
        let base_url = self.resolved_base_url();
        let has_key = self.resolved_api_key().is_some();
        let local = Self::is_local_endpoint(&base_url);
        let available = has_key || local;

        AdapterHealth {
            provider_id: self.id.clone(),
            kind: self.config.kind,
            available,
            binary_path: Some(base_url),
            version: self.config.model.clone(),
            auth_hint: if local {
                "endpoint local (sin API key requerida)".into()
            } else if has_key {
                "API key detectada en entorno".into()
            } else {
                format!(
                    "falta variable {}",
                    self.config.api_key_env.as_deref().unwrap_or("API_KEY")
                )
            },
            notes: vec![],
        }
    }

    async fn execute_turn(
        &self,
        req: TurnRequest,
        events: mpsc::Sender<AgentEvent>,
        cancel: CancellationToken,
    ) -> Result<TurnOutcome, AdapterError> {
        let model = self
            .config
            .model_for(req.complexity)
            .map(String::from)
            .ok_or_else(|| AdapterError::Unavailable {
                message: format!("provider '{}' missing `model` in config", self.id),
            })?;

        let base_url = self.resolved_base_url();
        let api_key = self.resolved_api_key();
        if api_key.is_none() && !Self::is_local_endpoint(&base_url) {
            return Err(AdapterError::AuthExpired {
                message: format!("API key not found in env for provider '{}'", self.id),
            });
        }

        let _ = events
            .send(AgentEvent::TurnStarted {
                task_id: req.task_id.clone(),
                provider_id: self.id.clone(),
                timestamp: Utc::now(),
            })
            .await;

        let prompt = Self::build_prompt(&req);

        let request_builder = match self.config.kind {
            ProviderKind::OpenaiCompatibleApi => {
                let mut rb = self
                    .client
                    .post(format!("{base_url}/chat/completions"))
                    .json(&json!({
                        "model": model,
                        "messages": [
                            {"role": "system", "content": "You are an expert software engineering agent coordinated by Vaimaca CLI."},
                            {"role": "user", "content": prompt}
                        ]
                    }));
                if let Some(key) = &api_key {
                    rb = rb.bearer_auth(key);
                }
                rb
            }
            ProviderKind::AnthropicApi => {
                let key = api_key.as_deref().unwrap_or_default();
                self.client
                    .post(format!("{base_url}/messages"))
                    .header("x-api-key", key)
                    .header("anthropic-version", "2023-06-01")
                    .json(&json!({
                        "model": model,
                        "max_tokens": 4096,
                        "messages": [{"role": "user", "content": prompt}]
                    }))
            }
            ProviderKind::GeminiApi => {
                let key = api_key.as_deref().unwrap_or_default();
                self.client
                    .post(format!("{base_url}/models/{model}:generateContent"))
                    .header("x-goog-api-key", key)
                    .json(&json!({
                        "contents": [{"parts": [{"text": prompt}]}]
                    }))
            }
            other => {
                return Err(AdapterError::Unavailable {
                    message: format!("HttpApiAdapter does not support kind {other}"),
                });
            }
        };

        let response = tokio::select! {
            _ = cancel.cancelled() => return Err(AdapterError::Cancelled),
            res = request_builder.send() => res.map_err(|e| AdapterError::TransientNetworkError {
                message: e.to_string(),
            })?,
        };

        let status = response.status();
        let retry_after_hdr = response
            .headers()
            .get("retry-after")
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.parse::<i64>().ok())
            .map(|secs| Utc::now() + Duration::seconds(secs));

        let body_text = response
            .text()
            .await
            .map_err(|e| AdapterError::TransientNetworkError {
                message: e.to_string(),
            })?;

        if !status.is_success() {
            return Err(map_http_error(status.as_u16(), retry_after_hdr, &body_text));
        }

        let json_val: Value =
            serde_json::from_str(&body_text).map_err(|e| AdapterError::ExecutionFailed {
                message: format!("invalid JSON from API: {e}"),
            })?;

        let (text, input_tokens, output_tokens) = extract_api_response(self.config.kind, &json_val);

        let _ = events
            .send(AgentEvent::TextDelta {
                task_id: req.task_id.clone(),
                provider_id: self.id.clone(),
                text: text.clone(),
            })
            .await;

        if let (Some(inp), Some(outp)) = (input_tokens, output_tokens) {
            let _ = events
                .send(AgentEvent::UsageUpdate {
                    task_id: req.task_id.clone(),
                    provider_id: self.id.clone(),
                    input_tokens: inp,
                    output_tokens: outp,
                })
                .await;
        }

        let summary = text
            .lines()
            .find(|l| !l.trim().is_empty())
            .unwrap_or("API turn completed")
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
            raw_output: text,
            input_tokens,
            output_tokens,
            completed_task: true,
        })
    }
}

fn map_http_error(
    status: u16,
    retry_after: Option<chrono::DateTime<Utc>>,
    body: &str,
) -> AdapterError {
    let snippet: String = body.chars().take(240).collect();
    match status {
        401 | 403 => AdapterError::AuthExpired {
            message: format!("HTTP {status}: {snippet}"),
        },
        402 => AdapterError::QuotaExceeded {
            retry_after,
            scope: QuotaScope::Billing,
            message: format!("HTTP 402: {snippet}"),
        },
        429 => AdapterError::QuotaExceeded {
            retry_after,
            scope: QuotaScope::PerMinute,
            message: format!("HTTP 429: {snippet}"),
        },
        400 if body.to_lowercase().contains("credit")
            || body.to_lowercase().contains("quota")
            || body.to_lowercase().contains("out of tokens") =>
        {
            AdapterError::QuotaExceeded {
                retry_after,
                scope: QuotaScope::Billing,
                message: format!("HTTP 400: {snippet}"),
            }
        }
        400 if body.to_lowercase().contains("context") || body.to_lowercase().contains("token") => {
            AdapterError::ContextOverflow {
                message: format!("HTTP 400: {snippet}"),
            }
        }
        500..=599 => AdapterError::TransientNetworkError {
            message: format!("HTTP {status}: {snippet}"),
        },
        _ => AdapterError::ExecutionFailed {
            message: format!("HTTP {status}: {snippet}"),
        },
    }
}

fn extract_api_response(kind: ProviderKind, v: &Value) -> (String, Option<u64>, Option<u64>) {
    match kind {
        ProviderKind::OpenaiCompatibleApi => {
            let raw = v["choices"][0]["message"]["content"].as_str().unwrap_or("");
            let text = strip_thinking_tags(raw);
            let inp = v["usage"]["prompt_tokens"].as_u64();
            let outp = v["usage"]["completion_tokens"].as_u64();
            (text, inp, outp)
        }
        ProviderKind::AnthropicApi => {
            // Skip `thinking` / `redacted_thinking` content blocks and keep only user-facing `text`.
            let text = v["content"]
                .as_array()
                .map(|blocks| {
                    blocks
                        .iter()
                        .filter(|b| b.get("type").and_then(Value::as_str) == Some("text"))
                        .filter_map(|b| b.get("text").and_then(Value::as_str))
                        .map(strip_thinking_tags)
                        .filter(|s| !s.is_empty())
                        .collect::<Vec<_>>()
                        .join("\n")
                })
                .unwrap_or_default();
            let inp = v["usage"]["input_tokens"].as_u64();
            let outp = v["usage"]["output_tokens"].as_u64();
            (text, inp, outp)
        }
        ProviderKind::GeminiApi => {
            // Skip parts marked with `"thought": true` from Gemini thinking models.
            let text = v["candidates"][0]["content"]["parts"]
                .as_array()
                .map(|parts| {
                    parts
                        .iter()
                        .filter(|p| !p.get("thought").and_then(Value::as_bool).unwrap_or(false))
                        .filter_map(|p| p.get("text").and_then(Value::as_str))
                        .map(strip_thinking_tags)
                        .filter(|s| !s.is_empty())
                        .collect::<Vec<_>>()
                        .join("\n")
                })
                .unwrap_or_default();
            let inp = v["usageMetadata"]["promptTokenCount"].as_u64();
            let outp = v["usageMetadata"]["candidatesTokenCount"].as_u64();
            (text, inp, outp)
        }
        _ => (String::new(), None, None),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filters_thinking_blocks_in_anthropic_gemini_and_openai_responses() {
        let anthropic = json!({
            "content": [
                {"type": "thinking", "thinking": "private chain"},
                {"type": "text", "text": "Respuesta final de Claude"}
            ],
            "usage": {"input_tokens": 100, "output_tokens": 20}
        });
        let (txt, _, _) = extract_api_response(ProviderKind::AnthropicApi, &anthropic);
        assert_eq!(txt, "Respuesta final de Claude");

        let gemini = json!({
            "candidates": [{
                "content": {
                    "parts": [
                        {"thought": true, "text": "razonamiento interno"},
                        {"text": "Respuesta final de Gemini"}
                    ]
                }
            }]
        });
        let (txt, _, _) = extract_api_response(ProviderKind::GeminiApi, &gemini);
        assert_eq!(txt, "Respuesta final de Gemini");

        let deepseek = json!({
            "choices": [{
                "message": {
                    "reasoning_content": "oculto",
                    "content": "<think>pensando...</think>Respuesta final limpia"
                }
            }]
        });
        let (txt, _, _) = extract_api_response(ProviderKind::OpenaiCompatibleApi, &deepseek);
        assert_eq!(txt, "Respuesta final limpia");
    }
}
