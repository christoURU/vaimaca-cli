/// Strips inline reasoning/thinking XML-style blocks (`<think>`, `<thinking>`, `<thought>`, `<reasoning>`)
/// from model outputs so only user-facing answers are shown.
const TAG_NAMES: [&str; 4] = ["think", "thinking", "thought", "reasoning"];

/// Removes all complete (or trailing unclosed) thinking tag blocks from a text snippet.
pub fn strip_thinking_tags(input: &str) -> String {
    strip_thinking_tags_preserve_ws(input).trim().to_string()
}

/// Removes thinking tag blocks while preserving leading/trailing whitespace (for streaming deltas).
pub fn strip_thinking_tags_preserve_ws(input: &str) -> String {
    let mut current = input.to_string();
    for tag in TAG_NAMES {
        current = strip_single_tag(&current, tag);
    }
    current
}

fn strip_single_tag(input: &str, tag: &str) -> String {
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");
    let mut out = String::with_capacity(input.len());
    let mut rest = input;

    loop {
        let lower = rest.to_ascii_lowercase();
        let Some(start) = lower.find(&open) else {
            out.push_str(rest);
            break;
        };
        out.push_str(&rest[..start]);
        let after_open = &rest[start + open.len()..];
        let after_lower = &lower[start + open.len()..];
        if let Some(end) = after_lower.find(&close) {
            rest = &after_open[end + close.len()..];
        } else {
            // Unclosed thinking tag: hide everything after it.
            break;
        }
    }
    out
}

/// Stateful line-by-line filter that suppresses multi-line `<think>...</think>` blocks
/// during live streaming.
#[derive(Debug, Default)]
pub struct ThinkingLineFilter {
    active_tag: Option<&'static str>,
}

impl ThinkingLineFilter {
    pub fn new() -> Self {
        Self::default()
    }

    /// Filters a streamed text chunk/line, returning `None` if the entire chunk is
    /// inside a thinking block or empty after stripping.
    pub fn filter(&mut self, text: &str) -> Option<String> {
        let mut out = String::with_capacity(text.len());
        let mut rest = text;

        while !rest.is_empty() {
            if let Some(tag) = self.active_tag {
                let close = format!("</{tag}>");
                let lower = rest.to_ascii_lowercase();
                if let Some(end) = lower.find(&close) {
                    rest = &rest[end + close.len()..];
                    self.active_tag = None;
                } else {
                    // Entire remaining line is inside the active thinking block.
                    break;
                }
            } else {
                let lower = rest.to_ascii_lowercase();
                let next_open = TAG_NAMES
                    .iter()
                    .filter_map(|&t| {
                        let pat = format!("<{t}>");
                        lower.find(&pat).map(|pos| (pos, t, pat.len()))
                    })
                    .min_by_key(|(pos, _, _)| *pos);

                match next_open {
                    Some((pos, tag, pat_len)) => {
                        out.push_str(&rest[..pos]);
                        rest = &rest[pos + pat_len..];
                        self.active_tag = Some(tag);
                    }
                    None => {
                        out.push_str(rest);
                        break;
                    }
                }
            }
        }

        let trimmed = out.trim();
        if trimmed.is_empty() {
            None
        } else {
            Some(trimmed.to_string())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strips_inline_and_multiline_thinking_tags() {
        let raw = "<think>\nLet me reason step by step...\n</think>\nRespuesta final limpia.";
        assert_eq!(strip_thinking_tags(raw), "Respuesta final limpia.");

        let mixed = "Inicio <thinking>razonamiento interno</thinking> y cierre.";
        assert_eq!(strip_thinking_tags(mixed), "Inicio  y cierre.");
    }

    #[test]
    fn stateful_filter_hides_multiline_streamed_thinking() {
        let mut f = ThinkingLineFilter::new();
        assert_eq!(f.filter("<think>"), None);
        assert_eq!(f.filter("analizando archivo auth.rs..."), None);
        assert_eq!(
            f.filter("</think>Listo, archivo actualizado."),
            Some("Listo, archivo actualizado.".into())
        );
        assert_eq!(f.filter("Tests pasando."), Some("Tests pasando.".into()));
    }
}
