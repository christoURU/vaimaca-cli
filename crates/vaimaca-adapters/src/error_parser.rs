use chrono::{Duration, Utc};
use vaimaca_protocol::{AdapterError, QuotaScope};

/// Classifies raw CLI stdout/stderr output into uniform `AdapterError` variants
/// so `QuotaRouter` can trigger cooldowns and automatic failover reliably across vendors.
pub fn classify_provider_output(exit_code: Option<i32>, combined_output: &str) -> AdapterError {
    let lower = combined_output.to_lowercase();
    let snippet = first_meaningful_line(combined_output);

    // 1. Authentication / eligibility errors
    if lower.contains("unsupported_client")
        || lower.contains("ineligibletiererror")
        || lower.contains("authentication failed")
        || lower.contains("not logged in")
        || lower.contains("please login")
        || lower.contains("invalid api key")
        || lower.contains("401 unauthorized")
        || lower.contains("token expired")
    {
        return AdapterError::AuthExpired { message: snippet };
    }

    // 2. Proveedor caído (servidor local sin levantar, endpoint inalcanzable). Va antes que la
    //    cuota: `atomic-agent` sin su `llama-server` se registraba como "Quota exceeded".
    if lower.contains("health check failed")
        || lower.contains("fetch failed")
        || lower.contains("econnrefused")
        || lower.contains("connection refused")
        || lower.contains("failed to connect")
        || lower.contains("could not connect")
        || lower.contains("couldn't connect")
        || lower.contains("server is not running")
        || lower.contains("no such host")
        || lower.contains("name or service not known")
    {
        return AdapterError::Unavailable {
            message: format!("proveedor no disponible: {snippet}"),
        };
    }

    // 3. Quota / Rate limit / Token & Credit exhaustion (Claude, Gemini/agy, OpenAI/Codex, Copilot, OpenRouter, etc.)
    let hit_limit_phrase =
        (lower.contains("hit your ") || lower.contains("reached your ")) && lower.contains("limit");
    let quota_phrase = lower.contains("quota")
        && (lower.contains("exceed")
            || lower.contains("exhaust")
            || lower.contains("limit")
            || lower.contains("deplet")
            || lower.contains("reset"));

    if lower.contains("rate limit")
        || lower.contains("rate_limit")
        || lower.contains("resource_exhausted")
        || lower.contains("quota exceeded")
        || quota_phrase
        || hit_limit_phrase
        || lower.contains("usage limit")
        || lower.contains("usage cap")
        || lower.contains("5-hour limit")
        || lower.contains("5 hour limit")
        || lower.contains("weekly limit")
        || lower.contains("daily limit")
        || lower.contains("limit reached")
        || lower.contains("too many requests")
        || lower.contains("http 429")
        || lower.contains("status 429")
        || lower.contains("429 ")
        || lower.contains("out of usage credits")
        || lower.contains("out of credits")
        || lower.contains("out of tokens")
        || lower.contains("no credits remaining")
        || lower.contains("insufficient credits")
        || lower.contains("credit balance is too low")
        || lower.contains("insufficient_quota")
        || lower.contains("billing hard limit")
        || lower.contains("billing issue")
        || lower.contains("billing verification")
        || lower.contains("payment required")
        || lower.contains("api error 402")
        || lower.contains("http 402")
        || lower.contains("status 402")
    {
        let scope = if lower.contains("weekly") {
            QuotaScope::Weekly
        } else if lower.contains("daily") || lower.contains("per day") {
            QuotaScope::Daily
        } else if lower.contains("5-hour")
            || lower.contains("5 hour")
            || lower.contains("window")
            || lower.contains("resets ")
            || lower.contains("usage limit")
            || hit_limit_phrase
        {
            QuotaScope::Window
        } else if lower.contains("credit")
            || lower.contains("insufficient_quota")
            || lower.contains("billing")
            || lower.contains("payment required")
            || lower.contains(" 402")
        {
            QuotaScope::Billing
        } else if lower.contains("per minute") || lower.contains("rpm") || lower.contains("tpm") {
            QuotaScope::PerMinute
        } else {
            QuotaScope::Unknown
        };

        let retry_after = extract_retry_seconds(&lower)
            .map(|secs| Utc::now() + Duration::seconds(secs as i64))
            .or_else(|| extract_reset_clock(&lower, chrono::Local::now()));

        return AdapterError::QuotaExceeded {
            retry_after,
            scope,
            message: snippet,
        };
    }

    // 3. Context overflow
    if lower.contains("context length exceeded")
        || lower.contains("maximum context length")
        || lower.contains("prompt is too long")
        || lower.contains("context_length_exceeded")
        || lower.contains("token limit exceeded")
    {
        return AdapterError::ContextOverflow { message: snippet };
    }

    // 4. Transient network / upstream 5xx
    if lower.contains("502 bad gateway")
        || lower.contains("503 service unavailable")
        || lower.contains("504 gateway timeout")
        || lower.contains("overloaded_error")
        || lower.contains("connection reset")
        || lower.contains("timed out")
    {
        return AdapterError::TransientNetworkError { message: snippet };
    }

    AdapterError::ExecutionFailed {
        message: format!(
            "exit={:?}: {}",
            exit_code,
            if snippet.is_empty() {
                "unknown error"
            } else {
                &snippet
            }
        ),
    }
}

/// La línea que mejor explica el fallo: la primera que habla de un error y, si ninguna lo
/// hace, la última no vacía. La primera línea suele ser un banner (`muse: workspace root: …`)
/// y escondía la causa real.
fn first_meaningful_line(raw: &str) -> String {
    let lines: Vec<&str> = raw
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();
    let is_error = |l: &&str| {
        let low = l.to_lowercase();
        [
            "error",
            "failed",
            "fatal",
            "denied",
            "refused",
            "unauthorized",
            "exceeded",
            "limit",
            "panic",
            "not found",
            "invalid",
        ]
        .iter()
        .any(|k| low.contains(k))
    };
    lines
        .iter()
        .find(|l| is_error(l))
        .or_else(|| lines.last())
        .copied()
        .unwrap_or("")
        .chars()
        .take(240)
        .collect()
}

fn extract_retry_seconds(lower: &str) -> Option<u64> {
    for marker in [
        "retry after ",
        "retry-after: ",
        "try again in ",
        "resets in ",
        "reset in ",
        "available again in ",
        "please wait ",
    ] {
        if let Some(idx) = lower.find(marker) {
            if let Some(secs) = parse_duration_secs(&lower[idx + marker.len()..]) {
                return Some(secs);
            }
        }
    }
    None
}

/// Interpreta duraciones como `45`, `45 minutes`, `3h 20m`, `2 hours`, `1 hour 5 minutes`, `90s`.
/// Un número sin unidad son segundos (formato de la cabecera Retry-After).
fn parse_duration_secs(rest: &str) -> Option<u64> {
    let mut total: u64 = 0;
    let mut found = false;
    let mut chars = rest.trim_start().chars().peekable();
    loop {
        while chars.peek().is_some_and(|c| *c == ' ' || *c == ',') {
            chars.next();
        }
        let mut digits = String::new();
        while let Some(c) = chars.peek().copied().filter(|c| c.is_ascii_digit()) {
            digits.push(c);
            chars.next();
        }
        if digits.is_empty() {
            break;
        }
        let val: u64 = digits.parse().ok()?;
        while chars.peek() == Some(&' ') {
            chars.next();
        }
        let mut unit = String::new();
        while let Some(c) = chars.peek().copied().filter(|c| c.is_ascii_alphabetic()) {
            unit.push(c);
            chars.next();
        }
        let mult = match unit.as_str() {
            "" | "s" | "sec" | "secs" | "second" | "seconds" => 1,
            "m" | "min" | "mins" | "minute" | "minutes" => 60,
            "h" | "hr" | "hrs" | "hour" | "hours" => 3600,
            "d" | "day" | "days" => 86_400,
            _ => {
                if found {
                    break;
                }
                return None;
            }
        };
        total += val * mult;
        found = true;
        if unit.is_empty() {
            break;
        }
    }
    found.then_some(total)
}

/// Interpreta una hora absoluta de reinicio (`resets 6:10pm`, `resets at 18:10`, `reset at 6 pm`)
/// en la zona horaria local y devuelve su próxima ocurrencia. La zona entre paréntesis que
/// informan algunos CLIs (p. ej. `(America/Montevideo)`) suele ser la del usuario: se usa la local.
fn extract_reset_clock(
    lower: &str,
    now: chrono::DateTime<chrono::Local>,
) -> Option<chrono::DateTime<Utc>> {
    use chrono::{Local, NaiveTime, TimeZone};
    for marker in [
        "resets at ",
        "reset at ",
        "resets ",
        "reset ",
        "available at ",
        "until ",
    ] {
        let mut search_from = 0;
        while let Some(rel) = lower[search_from..].find(marker) {
            let idx = search_from + rel + marker.len();
            search_from = idx;
            let rest = lower[idx..].trim_start();
            let token: String = rest
                .chars()
                .take_while(|c| {
                    c.is_ascii_digit()
                        || *c == ':'
                        || *c == ' '
                        || *c == 'a'
                        || *c == 'p'
                        || *c == 'm'
                        || *c == '.'
                })
                .collect();
            let token = token.replace('.', "");
            let token = token.trim();
            if token.is_empty() || !token.starts_with(|c: char| c.is_ascii_digit()) {
                continue;
            }
            let (clock, meridiem) = if let Some(t) = token.strip_suffix("am") {
                (t.trim(), Some(false))
            } else if let Some(t) = token.strip_suffix("pm") {
                (t.trim(), Some(true))
            } else {
                (token.split_whitespace().next().unwrap_or(""), None)
            };
            let mut parts = clock.split(':');
            let Some(h) = parts.next().and_then(|h| h.trim().parse::<u32>().ok()) else {
                continue;
            };
            let m = parts
                .next()
                .and_then(|m| m.trim().parse::<u32>().ok())
                .unwrap_or(0);
            // Sin am/pm ni minutos, "resets 5" es ambiguo: no se interpreta.
            if meridiem.is_none() && !clock.contains(':') {
                continue;
            }
            let hour = match meridiem {
                Some(true) if h < 12 => h + 12,
                Some(false) if h == 12 => 0,
                _ => h,
            };
            let Some(t) = NaiveTime::from_hms_opt(hour, m, 0) else {
                continue;
            };
            let mut date = now.date_naive();
            let mut candidate = Local.from_local_datetime(&date.and_time(t)).earliest()?;
            if candidate <= now {
                date = date.succ_opt()?;
                candidate = Local.from_local_datetime(&date.and_time(t)).earliest()?;
            }
            return Some(candidate.with_timezone(&Utc));
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_claude_window_limit() {
        let err = classify_provider_output(
            Some(1),
            "Error: You have hit your limit for the 5-hour usage window. Try again in 45 minutes.",
        );
        match err {
            AdapterError::QuotaExceeded {
                retry_after, scope, ..
            } => {
                assert_eq!(scope, QuotaScope::Window);
                assert!(retry_after.is_some());
            }
            other => panic!("unexpected variant: {other:?}"),
        }
    }

    #[test]
    fn classifies_claude_5_hour_limit_and_out_of_usage_credits() {
        let err = classify_provider_output(
            Some(1),
            "You've hit your 5-hour limit · resets 6:10pm (America/Montevideo) · out of usage credits",
        );
        assert!(err.triggers_failover());
        match err {
            AdapterError::QuotaExceeded { scope, .. } => {
                assert_eq!(scope, QuotaScope::Window);
            }
            other => panic!("unexpected variant: {other:?}"),
        }

        let credits_err =
            classify_provider_output(Some(1), "Error: out of credits on this account");
        assert!(matches!(
            credits_err,
            AdapterError::QuotaExceeded {
                scope: QuotaScope::Billing,
                ..
            }
        ));
    }

    /// VM-030: el 402 de facturación de muse caía como error genérico (sin cooldown ni relevo).
    #[test]
    fn classifies_cli_402_billing_issue_as_billing_quota() {
        let err = classify_provider_output(
            Some(1),
            "API error 402 {\"error\":\"Billing verification failed. Billing Issue. To use this API key, your team needs to resolve a billing issue first\"}",
        );
        assert!(err.triggers_failover());
        assert!(matches!(
            err,
            AdapterError::QuotaExceeded {
                scope: QuotaScope::Billing,
                ..
            }
        ));
        assert!(matches!(
            classify_provider_output(Some(1), "HTTP 402 Payment Required"),
            AdapterError::QuotaExceeded {
                scope: QuotaScope::Billing,
                ..
            }
        ));
    }

    #[test]
    fn classifies_gemini_unsupported_client_as_auth_expired() {
        let err = classify_provider_output(
            Some(1),
            "IneligibleTierError: UNSUPPORTED_CLIENT for personal account",
        );
        assert!(matches!(err, AdapterError::AuthExpired { .. }));
    }

    #[test]
    fn classifies_http_429_resource_exhausted() {
        let err =
            classify_provider_output(Some(1), "API error 429 RESOURCE_EXHAUSTED retry after 30s");
        match err {
            AdapterError::QuotaExceeded { retry_after, .. } => {
                assert!(retry_after.is_some());
            }
            other => panic!("unexpected variant: {other:?}"),
        }
    }

    #[test]
    fn classifies_context_overflow() {
        let err = classify_provider_output(Some(1), "invalid_request_error: prompt is too long");
        assert!(matches!(err, AdapterError::ContextOverflow { .. }));
    }

    #[test]
    fn parses_claude_reset_clock_in_local_time() {
        use chrono::{Local, TimeZone};
        let now = Local.with_ymd_and_hms(2026, 11, 23, 15, 0, 0).unwrap();
        let at = extract_reset_clock(
            "you've hit your 5-hour limit · resets 6:10pm (america/montevideo)",
            now,
        )
        .unwrap();
        assert_eq!(
            at.with_timezone(&Local),
            Local.with_ymd_and_hms(2026, 11, 23, 18, 10, 0).unwrap()
        );
        // Si la hora ya pasó hoy, es mañana.
        let late = Local.with_ymd_and_hms(2026, 11, 23, 19, 0, 0).unwrap();
        let next = extract_reset_clock("limit reached, resets at 18:10", late).unwrap();
        assert_eq!(
            next.with_timezone(&Local),
            Local.with_ymd_and_hms(2026, 11, 24, 18, 10, 0).unwrap()
        );
        assert!(extract_reset_clock("resets 5", now).is_none());
    }

    #[test]
    fn parses_compound_durations() {
        assert_eq!(extract_retry_seconds("try again in 3h 20m"), Some(12_000));
        assert_eq!(extract_retry_seconds("resets in 2 hours"), Some(7_200));
        assert_eq!(extract_retry_seconds("retry after 30"), Some(30));
        assert_eq!(
            extract_retry_seconds("try again in 1 hour 5 minutes."),
            Some(3_900)
        );
        assert_eq!(extract_retry_seconds("try again in a while"), None);
    }

    #[test]
    fn claude_five_hour_message_gets_real_reset_time() {
        let err = classify_provider_output(
            Some(1),
            "You've hit your 5-hour limit · resets 6:10pm (America/Montevideo) · out of usage credits",
        );
        match err {
            AdapterError::QuotaExceeded { retry_after, .. } => assert!(retry_after.is_some()),
            other => panic!("se esperaba QuotaExceeded, llegó {other:?}"),
        }
    }

    #[test]
    fn servidor_local_caido_no_es_cuota() {
        let out = "atomic-agent v0.3\nhealth check failed for http://127.0.0.1:8080: fetch failed\nquota: n/a";
        match classify_provider_output(Some(1), out) {
            AdapterError::Unavailable { message } => {
                assert!(message.contains("health check"), "{message}")
            }
            other => panic!("se esperaba Unavailable, vino {other:?}"),
        }
    }

    #[test]
    fn el_banner_no_tapa_la_causa() {
        let out = "muse: workspace root: /x/.vaimaca/worktrees/t (explicit)\nmuse: Agent delegation: auto unavailable\nmuse: error: model not configured";
        match classify_provider_output(Some(1), out) {
            AdapterError::ExecutionFailed { message } => {
                assert!(message.contains("model not configured"), "{message}")
            }
            other => panic!("{other:?}"),
        }
    }
}
