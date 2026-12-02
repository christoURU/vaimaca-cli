use chrono::Utc;
use serde::Deserialize;
use vaimaca_protocol::{ReviewOutcome, TaskRecord};

#[derive(Debug, Deserialize)]
struct RawReviewVerdict {
    approved: bool,
    #[serde(default)]
    summary: String,
    #[serde(default)]
    issues: Vec<String>,
}

/// Builds a concise, structured prompt for Cross-Review by an independent provider.
pub fn build_cross_review_prompt(
    task: &TaskRecord,
    author_provider: &str,
    diff: &str,
    agent_response: Option<&str>,
) -> String {
    let criteria = if task.spec.acceptance_criteria.is_empty() {
        "- Código limpio, seguro y alineado al objetivo.".to_string()
    } else {
        task.spec
            .acceptance_criteria
            .iter()
            .map(|c| format!("- {c}"))
            .collect::<Vec<_>>()
            .join("\n")
    };

    let response_block = match agent_response.map(str::trim).filter(|s| !s.is_empty()) {
        Some(resp) => {
            let clipped: String = resp.chars().take(4_000).collect();
            format!("\nResumen del autor:\n{clipped}\n")
        }
        None => String::new(),
    };

    format!(
        "Eres el revisor independiente (Cross-Review) de Vaimaca CLI.\n\
         La tarea `{}` fue implementada por `{}`.\n\
         Objetivo: {}\n\n\
         Criterios de aceptación:\n{}\n{}\n\
         Diff a revisar:\n```diff\n{}\n```\n\n\
         Responde ÚNICAMENTE con un objeto JSON válido con este formato exacto:\n\
         {{\"approved\": true, \"summary\": \"resumen breve\", \"issues\": []}}\n\
         Si encuentras bugs, riesgos de seguridad o criterios sin cumplir, devuelve `\"approved\": false` y lista cada problema concreto en `issues`.",
        task.spec.id, author_provider, task.spec.goal, criteria, response_block, diff
    )
}

/// Parses the reviewer agent's output into a normalized `ReviewOutcome`.
/// Accepts raw JSON, JSON inside ```json fences, or plain-text fallback.
pub fn parse_review_response(reviewer_provider: &str, raw_output: &str) -> ReviewOutcome {
    let trimmed = raw_output.trim();
    if let Some(json_slice) = extract_json_object(trimmed) {
        if let Ok(parsed) = serde_json::from_str::<RawReviewVerdict>(json_slice) {
            return ReviewOutcome {
                reviewer_provider: reviewer_provider.to_string(),
                approved: parsed.approved,
                summary: if parsed.summary.is_empty() {
                    if parsed.approved {
                        "Cross-review aprobado".into()
                    } else {
                        "Cross-review solicitó cambios".into()
                    }
                } else {
                    parsed.summary
                },
                issues: parsed.issues,
                reviewed_at: Utc::now(),
            };
        }
    }

    let lower = trimmed.to_lowercase();
    let rejected = lower.contains("rejected")
        || lower.contains("changes requested")
        || lower.contains("not approved")
        || lower.contains("rechazado");

    ReviewOutcome {
        reviewer_provider: reviewer_provider.to_string(),
        approved: !rejected,
        summary: trimmed
            .lines()
            .find(|l| !l.trim().is_empty())
            .unwrap_or("Cross-review completado")
            .chars()
            .take(200)
            .collect(),
        issues: if rejected {
            vec![trimmed.chars().take(300).collect()]
        } else {
            vec![]
        },
        reviewed_at: Utc::now(),
    }
}

fn extract_json_object(s: &str) -> Option<&str> {
    let start = s.find('{')?;
    let end = s.rfind('}')?;
    if end >= start {
        Some(&s[start..=end])
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_fenced_json_review_rejection() {
        let raw = "Aquí está mi revisión:\n```json\n{\"approved\": false, \"summary\": \"Falta validar exp\", \"issues\": [\"Verificar claim exp en auth.rs:42\"]}\n```";
        let res = parse_review_response("agy_pro", raw);
        assert!(!res.approved);
        assert_eq!(res.reviewer_provider, "agy_pro");
        assert_eq!(res.issues.len(), 1);
    }

    #[test]
    fn parses_clean_json_approval() {
        let raw = r#"{"approved": true, "summary": "LGTM, tests completos", "issues": []}"#;
        let res = parse_review_response("claude_pro", raw);
        assert!(res.approved);
        assert!(res.issues.is_empty());
    }
}
