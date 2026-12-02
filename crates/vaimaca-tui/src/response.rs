//! Da formato legible a la respuesta de un agente en el panel de detalle.
//!
//! Los modelos devuelven Markdown (con secciones como "### Resultados" o "### Requiere tu OK")
//! y, en las tareas de planificación, un bloque JSON con el plan. Acá el JSON del plan se
//! muestra como una lista de tareas, otros JSON como pares clave/valor, y el Markdown con
//! títulos coloreados por sección, viñetas y `código` resaltado.

use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use serde_json::Value;

enum Segment {
    Text(String),
    Code { lang: String, body: String },
}

/// Convierte la respuesta cruda del agente en líneas con estilo.
pub fn format_response(text: &str) -> Vec<Line<'static>> {
    let mut out = Vec::new();
    for seg in split_segments(text) {
        match seg {
            Segment::Text(t) => {
                // Un objeto JSON suelto (sin cerco ```) también se interpreta.
                let trimmed = t.trim();
                if trimmed.starts_with('{') && trimmed.ends_with('}') {
                    if let Ok(v) = serde_json::from_str::<Value>(trimmed) {
                        format_json(&v, &mut out);
                        continue;
                    }
                }
                format_markdown(&t, &mut out);
            }
            Segment::Code { lang, body } => {
                let looks_json = lang.eq_ignore_ascii_case("json")
                    || (lang.is_empty() && body.trim_start().starts_with(['{', '[']));
                match looks_json
                    .then(|| serde_json::from_str::<Value>(body.trim()).ok())
                    .flatten()
                {
                    Some(v) => format_json(&v, &mut out),
                    None => format_code(&lang, &body, &mut out),
                }
            }
        }
    }
    // Sin líneas en blanco repetidas.
    out.dedup_by(|a, b| a.width() == 0 && b.width() == 0);
    out
}

fn split_segments(text: &str) -> Vec<Segment> {
    let mut segs = Vec::new();
    let mut buf = String::new();
    let mut code: Option<(String, String)> = None;
    for line in text.lines() {
        let fence = line.trim_start().strip_prefix("```");
        match (&mut code, fence) {
            (None, Some(lang)) => {
                if !buf.is_empty() {
                    segs.push(Segment::Text(std::mem::take(&mut buf)));
                }
                code = Some((lang.trim().to_string(), String::new()));
            }
            (Some(_), Some(_)) => {
                let (lang, body) = code.take().unwrap();
                segs.push(Segment::Code { lang, body });
            }
            (Some((_, body)), None) => {
                body.push_str(line);
                body.push('\n');
            }
            (None, None) => {
                buf.push_str(line);
                buf.push('\n');
            }
        }
    }
    if let Some((lang, body)) = code {
        segs.push(Segment::Code { lang, body });
    }
    if !buf.is_empty() {
        segs.push(Segment::Text(buf));
    }
    segs
}

fn title(t: &str, color: Color) -> Line<'static> {
    Line::from(Span::styled(
        format!("▌ {t}"),
        Style::default().fg(color).add_modifier(Modifier::BOLD),
    ))
}

/// Color de una sección del informe de cierre según su nombre.
fn section_color(name: &str) -> Color {
    let n = name.to_lowercase();
    if n.contains("requiere") || n.split_whitespace().any(|w| w == "ok") {
        Color::Magenta
    } else if n.contains("pendiente") || n.contains("bloque") || n.contains("riesgo") {
        Color::Yellow
    } else if n.contains("error") || n.contains("fall") {
        Color::Red
    } else if n.contains("resultado") || n.contains("hecho") || n.contains("cambios") {
        Color::Green
    } else {
        Color::Cyan
    }
}

fn format_markdown(text: &str, out: &mut Vec<Line<'static>>) {
    let mut color = Color::White;
    for raw in text.lines() {
        let line = raw.trim_end();
        let t = line.trim_start();
        let hashes = t.chars().take_while(|c| *c == '#').count();
        if hashes > 0 && t[hashes..].starts_with(' ') {
            let name = t[hashes..].trim().trim_matches('*').to_string();
            color = section_color(&name);
            if !out.last().is_some_and(|l| l.width() == 0) && !out.is_empty() {
                out.push(Line::from(""));
            }
            out.push(title(&name, color));
            continue;
        }
        // "**Resultados**" o "**Resultados:**" solo en su renglón también es un título.
        if let Some(name) = t
            .strip_prefix("**")
            .and_then(|r| r.strip_suffix("**").or_else(|| r.strip_suffix("**:")))
            .filter(|n| !n.contains("**") && n.len() < 60)
        {
            let name = name.trim_end_matches(':').to_string();
            color = section_color(&name);
            out.push(Line::from(""));
            out.push(title(&name, color));
            continue;
        }
        if t.is_empty() {
            out.push(Line::from(""));
            continue;
        }
        let indent = (line.len() - t.len()) / 2;
        let pad = "  ".repeat(indent + 1);
        let mut spans = Vec::new();
        let body = if let Some(rest) = t.strip_prefix("- ").or_else(|| t.strip_prefix("* ")) {
            spans.push(Span::raw(pad));
            spans.push(Span::styled("• ", Style::default().fg(color)));
            rest
        } else if let Some((num, rest)) = t
            .split_once(". ")
            .filter(|(n, _)| !n.is_empty() && n.chars().all(|c| c.is_ascii_digit()))
        {
            spans.push(Span::raw(pad));
            spans.push(Span::styled(format!("{num}. "), Style::default().fg(color)));
            rest
        } else {
            spans.push(Span::raw("  "));
            t
        };
        spans.extend(inline_spans(body));
        out.push(Line::from(spans));
    }
}

/// `código` en amarillo y **negrita** en negrita.
fn inline_spans(text: &str) -> Vec<Span<'static>> {
    let mut spans = Vec::new();
    let mut rest = text;
    let normal = Style::default().fg(Color::White);
    while !rest.is_empty() {
        let code = rest.find('`');
        let bold = rest.find("**");
        match (code, bold) {
            (Some(c), b) if b.is_none_or(|b| c < b) => {
                let after = &rest[c + 1..];
                match after.find('`') {
                    Some(end) => {
                        spans.push(Span::styled(rest[..c].to_string(), normal));
                        spans.push(Span::styled(
                            after[..end].to_string(),
                            Style::default().fg(Color::Yellow),
                        ));
                        rest = &after[end + 1..];
                    }
                    None => {
                        spans.push(Span::styled(rest.to_string(), normal));
                        rest = "";
                    }
                }
            }
            (_, Some(b)) => {
                let after = &rest[b + 2..];
                match after.find("**") {
                    Some(end) => {
                        spans.push(Span::styled(rest[..b].to_string(), normal));
                        spans.push(Span::styled(
                            after[..end].to_string(),
                            Style::default()
                                .fg(Color::White)
                                .add_modifier(Modifier::BOLD),
                        ));
                        rest = &after[end + 2..];
                    }
                    None => {
                        spans.push(Span::styled(rest.to_string(), normal));
                        rest = "";
                    }
                }
            }
            _ => {
                spans.push(Span::styled(rest.to_string(), normal));
                rest = "";
            }
        }
    }
    spans.retain(|s| !s.content.is_empty());
    spans
}

fn format_code(lang: &str, body: &str, out: &mut Vec<Line<'static>>) {
    let dim = Style::default().fg(Color::DarkGray);
    out.push(Line::from(Span::styled(
        format!("  ┌─ {}", if lang.is_empty() { "código" } else { lang }),
        dim,
    )));
    for l in body.lines() {
        out.push(Line::from(vec![
            Span::styled("  │ ", dim),
            Span::styled(l.to_string(), Style::default().fg(Color::Gray)),
        ]));
    }
    out.push(Line::from(Span::styled("  └─", dim)));
}

fn str_field<'a>(v: &'a Value, key: &str) -> Option<&'a str> {
    v.get(key).and_then(Value::as_str).filter(|s| !s.is_empty())
}

fn str_list(v: &Value, key: &str) -> Vec<String> {
    v.get(key)
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .map(|x| {
                    x.as_str()
                        .map(String::from)
                        .unwrap_or_else(|| x.to_string())
                })
                .collect()
        })
        .unwrap_or_default()
}

fn format_json(v: &Value, out: &mut Vec<Line<'static>>) {
    match v.get("tasks").and_then(Value::as_array) {
        Some(tasks) => format_plan(v, tasks, out),
        None => format_generic(v, 1, out),
    }
}

/// Plan del orquestador: objetivo y cada tarea con agente, dependencias y criterios.
fn format_plan(plan: &Value, tasks: &[Value], out: &mut Vec<Line<'static>>) {
    let dim = Style::default().fg(Color::DarkGray);
    out.push(title("Plan propuesto", Color::Magenta));
    if let Some(goal) = str_field(plan, "goal") {
        out.push(Line::from(vec![
            Span::styled("  Objetivo: ", Style::default().fg(Color::Cyan)),
            Span::styled(
                goal.to_string(),
                Style::default().add_modifier(Modifier::BOLD),
            ),
        ]));
    }
    out.push(Line::from(""));
    out.push(title(&format!("Tareas ({})", tasks.len()), Color::Cyan));
    for (i, t) in tasks.iter().enumerate() {
        let id = str_field(t, "id").unwrap_or("?");
        let who = str_field(t, "agent_name")
            .map(|a| format!("@{a}"))
            .or_else(|| str_field(t, "role").map(String::from))
            .unwrap_or_default();
        let mut head = vec![
            Span::styled(format!("  {:>2}. ", i + 1), dim),
            Span::styled(
                id.to_string(),
                Style::default()
                    .fg(Color::White)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(format!("  {who}"), Style::default().fg(Color::Green)),
        ];
        if let Some(c) = str_field(t, "complexity") {
            head.push(Span::styled(format!("  [{c}]"), dim));
        }
        out.push(Line::from(head));
        if let Some(title) = str_field(t, "title") {
            out.push(Line::from(Span::styled(
                format!("      {title}"),
                Style::default().fg(Color::Gray),
            )));
        }
        let deps = str_list(t, "depends_on");
        if !deps.is_empty() {
            out.push(Line::from(vec![
                Span::styled("      espera a: ", dim),
                Span::styled(deps.join(", "), Style::default().fg(Color::Cyan)),
            ]));
        }
        let acc = str_list(t, "acceptance_criteria");
        if !acc.is_empty() {
            out.push(Line::from(Span::styled(
                "      Criterios de aceptación:",
                dim,
            )));
            for a in acc {
                out.push(Line::from(vec![
                    Span::styled("        ✓ ", Style::default().fg(Color::Green)),
                    Span::styled(a, Style::default().fg(Color::Gray)),
                ]));
            }
        }
        out.push(Line::from(""));
    }
    out.push(Line::from(Span::styled(
        "  (instrucciones completas de cada tarea: en el archivo del plan)",
        dim,
    )));
}

/// Cualquier otro JSON: claves en cian, listas con viñetas, anidado con sangría.
fn format_generic(v: &Value, depth: usize, out: &mut Vec<Line<'static>>) {
    let pad = "  ".repeat(depth);
    let key_style = Style::default().fg(Color::Cyan);
    match v {
        Value::Object(map) => {
            for (k, val) in map {
                match val {
                    Value::Object(_) | Value::Array(_) => {
                        out.push(Line::from(Span::styled(format!("{pad}{k}:"), key_style)));
                        format_generic(val, depth + 1, out);
                    }
                    _ => out.push(Line::from(vec![
                        Span::styled(format!("{pad}{k}: "), key_style),
                        Span::styled(scalar(val), Style::default().fg(Color::White)),
                    ])),
                }
            }
        }
        Value::Array(items) => {
            for item in items {
                match item {
                    Value::Object(_) | Value::Array(_) => {
                        out.push(Line::from(Span::styled(format!("{pad}•"), key_style)));
                        format_generic(item, depth + 1, out);
                    }
                    _ => out.push(Line::from(vec![
                        Span::styled(format!("{pad}• "), key_style),
                        Span::styled(scalar(item), Style::default().fg(Color::White)),
                    ])),
                }
            }
        }
        _ => out.push(Line::from(format!("{pad}{}", scalar(v)))),
    }
}

fn scalar(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Null => "—".into(),
        other => other.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn plain(lines: &[Line<'_>]) -> String {
        lines
            .iter()
            .map(|l| {
                l.spans
                    .iter()
                    .map(|s| s.content.as_ref())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn plan_json_becomes_task_list() {
        let text = "```json\n{\"goal\":\"Roles a DEV\",\"tasks\":[{\"id\":\"arch\",\"title\":\"Diseño\",\"agent_name\":\"acme-architect\",\"depends_on\":[],\"acceptance_criteria\":[\"Lista de commits\"]},{\"id\":\"db\",\"title\":\"Migración\",\"role\":\"implementer\",\"depends_on\":[\"arch\"]}]}\n```";
        let out = plain(&format_response(text));
        assert!(out.contains("Plan propuesto"));
        assert!(out.contains("Objetivo: Roles a DEV"));
        assert!(out.contains("arch  @acme-architect"));
        assert!(out.contains("espera a: arch"));
        assert!(out.contains("✓ Lista de commits"));
        assert!(!out.contains('{'), "{out}");
    }

    #[test]
    fn markdown_sections_bullets_and_code() {
        let text = "Listo.\n\n### Resultados\n- `RolController.java` existe\n\n### Requiere tu OK\n- push a **release**\n";
        let lines = format_response(text);
        let out = plain(&lines);
        assert!(out.contains("▌ Resultados"));
        assert!(out.contains("• RolController.java existe"));
        assert!(out.contains("▌ Requiere tu OK"));
        let ok = lines
            .iter()
            .find(|l| plain(std::slice::from_ref(l)).contains("Requiere"))
            .unwrap();
        assert_eq!(ok.spans[0].style.fg, Some(Color::Magenta));
    }

    #[test]
    fn non_json_code_block_is_framed_and_bad_json_survives() {
        let out = plain(&format_response(
            "```bash\ngit status\n```\n```json\n{roto\n```",
        ));
        assert!(out.contains("┌─ bash"));
        assert!(out.contains("│ git status"));
        assert!(out.contains("│ {roto"));
    }
}
