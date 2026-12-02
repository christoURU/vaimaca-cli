//! Resumen de cierre de una tarea: resultados, pendientes y próximos pasos.
//!
//! Se le pide al agente que cierre su respuesta con tres secciones fijas
//! ([`CLOSING_REPORT_INSTRUCTIONS`]) y [`parse_closing_report`] las extrae para el monitor
//! y el informe de la tarea. Si el agente no las escribe, el parser devuelve `None` y quien
//! muestra el resumen arma uno con lo que sabe el orquestador (verificación, revisión, DAG).

/// Instrucción que se agrega al prompt de las tareas del DAG.
pub const CLOSING_REPORT_INSTRUCTIONS: &str = "\n\n---\n\n\
## Cierre obligatorio\n\
Antes de cerrar, resuelve tú mismo todo lo que puedas: corre los tests y el build de lo \
que tocaste y corrige lo que falle. No hace falta commitear: Vaimaca commitea el worktree \
al mergear. No hagas push, deploy, merges a otras ramas ni borres ramas.\n\n\
Termina tu respuesta final con exactamente estas cuatro secciones, en viñetas cortas \
(una idea por viñeta, máximo 6 por sección; escribe \"- Ninguno\" si no hay):\n\n\
### Resultados\n- qué quedó hecho y verificado (archivos, comandos que pasaron)\n\n\
### Pendientes\n- trabajo que quedó sin hacer y que un agente puede hacer en este worktree \
sin permiso de nadie (Vaimaca te lo devuelve para que lo termines)\n\n\
### Requiere tu OK\n- lo que necesita una decisión o acción humana: push, deploy, merge, \
borrar ramas, credenciales, permisos denegados, decisiones de producto\n\n\
### Próximos pasos\n- qué conviene hacer después de esta tarea, en orden\n";

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ClosingReport {
    pub results: Vec<String>,
    pub pending: Vec<String>,
    /// Lo que necesita una decisión o acción humana; no se reenvía a un agente.
    pub needs_human: Vec<String>,
    pub next_steps: Vec<String>,
}

#[derive(Clone, Copy)]
enum Section {
    Results,
    Pending,
    Human,
    Next,
}

fn fold(s: &str) -> String {
    s.chars()
        .map(|c| match c {
            'á' | 'Á' => 'a',
            'é' | 'É' => 'e',
            'í' | 'Í' => 'i',
            'ó' | 'Ó' => 'o',
            'ú' | 'Ú' => 'u',
            c => c.to_ascii_lowercase(),
        })
        .collect()
}

/// Si la línea es un encabezado de sección (`### Resultados`, `**Pendientes:**`,
/// `Próximos pasos:`), devuelve la sección y el texto que siga en la misma línea.
fn heading(line: &str) -> Option<(Section, String)> {
    let t = line.trim();
    let is_md_heading = t.starts_with('#');
    let is_bold = t.starts_with("**");
    let core = t.trim_start_matches('#').trim().trim_start_matches("**");
    let folded = fold(core);
    let names: [(&str, Section); 11] = [
        ("requiere tu ok", Section::Human),
        ("requiere ok", Section::Human),
        ("requiere decision humana", Section::Human),
        ("needs human", Section::Human),
        ("resultados", Section::Results),
        ("results", Section::Results),
        ("pendientes", Section::Pending),
        ("pending", Section::Pending),
        ("proximos pasos", Section::Next),
        ("siguientes pasos", Section::Next),
        ("next steps", Section::Next),
    ];
    for (name, section) in names {
        if let Some(rest) = folded.strip_prefix(name) {
            let rest_trim = rest.trim_start_matches(['*', ':', ' ']);
            // Un texto que solo empieza igual ("Resultados del test: ...") no es encabezado,
            // salvo que venga marcado como encabezado o negrita, o termine en ':'.
            let marked = is_md_heading || is_bold || rest.trim_start_matches('*').starts_with(':');
            if !marked && !rest_trim.is_empty() {
                continue;
            }
            // Recupera el resto en su forma original (mismo largo en caracteres que `folded`).
            let skip = core.chars().count() - rest_trim.chars().count();
            let tail: String = core.chars().skip(skip).collect();
            return Some((section, tail.trim().to_string()));
        }
    }
    None
}

fn bullet(line: &str) -> Option<String> {
    let t = line.trim();
    let t = t
        .strip_prefix("- [ ] ")
        .or_else(|| t.strip_prefix("- [x] "))
        .or_else(|| t.strip_prefix("- "))
        .or_else(|| t.strip_prefix("* "))
        .or_else(|| t.strip_prefix("• "))
        .or_else(|| {
            let digits = t.chars().take_while(|c| c.is_ascii_digit()).count();
            (digits > 0)
                .then(|| {
                    t[digits..]
                        .strip_prefix(". ")
                        .or(t[digits..].strip_prefix(") "))
                })
                .flatten()
        })?;
    let t = t.trim();
    (!t.is_empty()).then(|| t.to_string())
}

fn is_none_marker(s: &str) -> bool {
    matches!(
        fold(s.trim_end_matches('.')).as_str(),
        "ninguno" | "ninguna" | "nada" | "none" | "n/a" | "-"
    )
}

/// Extrae el resumen de cierre de la respuesta del agente. Toma la última aparición de
/// cada sección (el cierre va al final). `None` si no aparece ninguna de las tres.
pub fn parse_closing_report(text: &str) -> Option<ClosingReport> {
    let mut report = ClosingReport::default();
    let mut seen = false;
    let mut current: Option<Section> = None;
    for line in text.lines() {
        if let Some((section, inline)) = heading(line) {
            seen = true;
            current = Some(section);
            let list = match section {
                Section::Results => &mut report.results,
                Section::Pending => &mut report.pending,
                Section::Human => &mut report.needs_human,
                Section::Next => &mut report.next_steps,
            };
            list.clear();
            if !inline.is_empty() && !is_none_marker(&inline) {
                list.push(inline);
            }
            continue;
        }
        let Some(section) = current else { continue };
        let t = line.trim();
        if t.starts_with('#') || t == "---" {
            current = None;
            continue;
        }
        let list = match section {
            Section::Results => &mut report.results,
            Section::Pending => &mut report.pending,
            Section::Human => &mut report.needs_human,
            Section::Next => &mut report.next_steps,
        };
        if let Some(b) = bullet(t) {
            if !is_none_marker(&b) {
                list.push(b);
            }
        } else if !t.is_empty() && !is_none_marker(t) {
            // Texto suelto: continuación de la viñeta anterior o un ítem en prosa.
            match list.last_mut() {
                Some(last) if line.starts_with([' ', '\t']) => {
                    last.push(' ');
                    last.push_str(t);
                }
                _ => list.push(t.to_string()),
            }
        }
    }
    seen.then_some(report)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_markdown_sections() {
        let text = "Hice cambios.\n\n### Resultados\n- Endpoint `/roles` creado\n- `./mvnw test` en verde\n\n\
                    ### Pendientes\n- Ninguno\n\n### Próximos pasos\n1. Mergear\n2. Probar en staging\n   con datos reales\n";
        let r = parse_closing_report(text).unwrap();
        assert_eq!(
            r.results,
            vec!["Endpoint `/roles` creado", "`./mvnw test` en verde"]
        );
        assert!(r.pending.is_empty());
        assert!(r.needs_human.is_empty());
        assert_eq!(
            r.next_steps,
            vec!["Mergear", "Probar en staging con datos reales"]
        );
    }

    #[test]
    fn parses_bold_and_inline_variants_and_keeps_last() {
        let text =
            "**Resultados:** borrador\n\nmás trabajo\n\n**Resultados:**\n* migración aplicada\n\
                    **Pendientes:** tests de UI\nProximos pasos: revisar con QA\n";
        let r = parse_closing_report(text).unwrap();
        assert_eq!(r.results, vec!["migración aplicada"]);
        assert_eq!(r.pending, vec!["tests de UI"]);
        assert_eq!(r.next_steps, vec!["revisar con QA"]);
    }

    #[test]
    fn separates_agent_work_from_human_decisions() {
        let text = "### Pendientes\n- correr `./mvnw test`\n\n### Requiere tu OK\n- permiso para push a `release`\n";
        let r = parse_closing_report(text).unwrap();
        assert_eq!(r.pending, vec!["correr `./mvnw test`"]);
        assert_eq!(r.needs_human, vec!["permiso para push a `release`"]);
    }

    #[test]
    fn ignores_text_without_sections() {
        assert!(parse_closing_report("Resultados del test: 3 fallos").is_none());
        assert!(parse_closing_report("todo listo").is_none());
    }

    #[test]
    fn instructions_are_parseable_shape() {
        let r = parse_closing_report(CLOSING_REPORT_INSTRUCTIONS).unwrap();
        assert_eq!(r.results.len(), 1);
        assert_eq!(r.pending.len(), 1);
        assert_eq!(r.needs_human.len(), 1);
        assert_eq!(r.next_steps.len(), 1);
    }
}
