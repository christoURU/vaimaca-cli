//! Monitor de estado: qué se está haciendo, por qué, para qué, qué sigue, qué falta y qué
//! espera una decisión del usuario. Se calcula a partir del estado que ya tiene la TUI
//! (tareas persistidas, proveedores y eventos en vivo) y se muestra en tres lugares:
//! pantalla completa (tecla `o`), franja arriba del dashboard y franja en Pixel HQ.

use crate::app::TuiApp;
use chrono::{DateTime, Local, Utc};
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Paragraph, Wrap};
use ratatui::Frame;
use std::collections::BTreeSet;
use vaimaca_daemon::PersistedRun;
use vaimaca_protocol::{ProviderState, TaskStatus};

#[derive(Debug, Clone, Default)]
pub struct MonitorModel {
    /// Objetivo del plan en foco, tareas terminadas y total.
    pub plan: Option<(String, usize, usize)>,
    pub now: Vec<NowItem>,
    pub next: Vec<String>,
    pub pending: Vec<String>,
    pub your_turn: Vec<String>,
    /// Versión corta de `your_turn` para la franja (p. ej. "merge frontend-p3").
    pub your_turn_short: Vec<String>,
    pub alerts: Vec<String>,
    /// Tareas terminadas del plan en foco, la más reciente primero (máximo 3).
    pub finished: Vec<FinishedItem>,
}

/// Resumen de cierre de una tarea terminada (aprobación pendiente, mergeada o detenida).
#[derive(Debug, Clone, Default)]
pub struct FinishedItem {
    pub id: String,
    pub outcome: String,
    pub provider: String,
    pub ago_min: i64,
    pub results: Vec<String>,
    pub pending: Vec<String>,
    /// Lo que el agente dejó para una decisión humana (no se le reenvía).
    pub needs_human: Vec<String>,
    pub next_steps: Vec<String>,
    /// `true` si las secciones vienen del cierre que escribió el agente.
    pub from_agent: bool,
    /// Tarea lanzada con el OK del usuario a lo que pedía esta, si existe.
    pub ok_task: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub struct NowItem {
    pub id: String,
    pub agent: Option<String>,
    pub provider: String,
    pub turn: u32,
    pub elapsed_min: i64,
    pub doing: String,
    pub why: String,
    pub unlocks: Vec<String>,
    pub criteria: Vec<(bool, String)>,
}

fn is_active(s: TaskStatus) -> bool {
    matches!(
        s,
        TaskStatus::Running | TaskStatus::Verifying | TaskStatus::CrossReview
    )
}

/// Texto en una línea, cortado a `max` caracteres con «…».
pub fn short_text(s: &str, max: usize) -> String {
    short(s, max)
}

fn short(s: &str, max: usize) -> String {
    let one_line = s.split_whitespace().collect::<Vec<_>>().join(" ");
    if one_line.chars().count() <= max {
        one_line
    } else {
        let mut out: String = one_line.chars().take(max.saturating_sub(1)).collect();
        out.push('…');
        out
    }
}

fn hhmm(t: DateTime<Utc>) -> String {
    t.with_timezone(&Local).format("%H:%M").to_string()
}

impl MonitorModel {
    pub fn build(app: &TuiApp, now: DateTime<Utc>) -> Self {
        let runs = &app.runs;

        // Plan en foco: el de la primera tarea activa; si no hay, el de la más reciente.
        let focus_goal = runs
            .iter()
            .filter(|r| is_active(r.task.status))
            .find_map(|r| r.task.spec.plan_goal.clone())
            .or_else(|| {
                runs.iter()
                    .filter(|r| r.task.spec.plan_goal.is_some())
                    .max_by_key(|r| r.updated_at)
                    .and_then(|r| r.task.spec.plan_goal.clone())
            });
        let scope: Vec<&PersistedRun> = match &focus_goal {
            Some(g) => runs
                .iter()
                .filter(|r| r.task.spec.plan_goal.as_deref() == Some(g.as_str()))
                .collect(),
            None => runs.iter().collect(),
        };
        let plan = focus_goal.as_ref().map(|g| {
            let done = scope
                .iter()
                .filter(|r| r.task.status == TaskStatus::Merged)
                .count();
            (g.clone(), done, scope.len())
        });

        let status_of = |id: &str| {
            scope
                .iter()
                .find(|r| r.task.spec.id == id)
                .map(|r| r.task.status)
        };

        // AHORA
        let mut now_items = Vec::new();
        for r in runs.iter().filter(|r| is_active(r.task.status)) {
            let provider = r.task.last_provider.clone().unwrap_or_else(|| "-".into());
            // Primero la actividad de esta tarea; el log del proveedor solo si no hay otra
            // tarea suya en curso (si no, mostraría lo que hace la otra).
            let shared = runs
                .iter()
                .filter(|o| {
                    is_active(o.task.status)
                        && o.task.last_provider.as_deref() == Some(provider.as_str())
                })
                .count()
                > 1;
            let last_event = app
                .task_logs
                .get(&r.task.spec.id)
                .and_then(|a| a.log.last().cloned())
                .or_else(|| {
                    (!shared)
                        .then(|| {
                            app.provider_activity
                                .get(&provider)
                                .and_then(|a| a.log.last().cloned().or_else(|| a.bubble.clone()))
                        })
                        .flatten()
                });
            let doing = match r.task.status {
                TaskStatus::Verifying => "verificando con los comandos del proyecto".to_string(),
                TaskStatus::CrossReview => "en revisión cruzada por otro proveedor".to_string(),
                _ => last_event.unwrap_or_else(|| "trabajando (sin eventos en esta sesión)".into()),
            };
            let why = match &r.task.spec.plan_goal {
                Some(g) => format!("{} — parte de: {}", r.task.spec.title, g),
                None => r.task.spec.title.clone(),
            };
            let unlocks = runs
                .iter()
                .filter(|o| o.task.spec.depends_on.iter().any(|d| d == &r.task.spec.id))
                .map(|o| o.task.spec.id.clone())
                .collect();
            let passed_cmd = r
                .last_verification
                .as_ref()
                .filter(|v| v.passed)
                .map(|v| v.last_command.clone());
            let criteria = r
                .task
                .spec
                .acceptance_criteria
                .iter()
                .map(|c| {
                    let ok = passed_cmd
                        .as_deref()
                        .is_some_and(|cmd| !cmd.is_empty() && c.contains(cmd));
                    (ok, c.clone())
                })
                .collect();
            now_items.push(NowItem {
                id: r.task.spec.id.clone(),
                agent: r.task.spec.agent_name.clone(),
                provider,
                turn: r.task.turns_used,
                elapsed_min: (now - r.task.created_at).num_minutes().max(0),
                doing,
                why,
                unlocks,
                criteria,
            });
        }

        // SIGUE / FALTA
        let mut next = Vec::new();
        let mut pending = Vec::new();
        for r in scope
            .iter()
            .filter(|r| matches!(r.task.status, TaskStatus::Pending | TaskStatus::Ready))
        {
            let deps = &r.task.spec.depends_on;
            let failed: Vec<&String> = deps
                .iter()
                .filter(|d| {
                    matches!(
                        status_of(d),
                        Some(TaskStatus::Failed | TaskStatus::Blocked | TaskStatus::Cancelled)
                    )
                })
                .collect();
            let waiting: Vec<&String> = deps
                .iter()
                .filter(|d| status_of(d) != Some(TaskStatus::Merged))
                .collect();
            if !failed.is_empty() {
                pending.push(format!(
                    "{} (bloqueada: falló {})",
                    r.task.spec.id,
                    failed
                        .iter()
                        .map(|s| s.as_str())
                        .collect::<Vec<_>>()
                        .join(", ")
                ));
            } else if waiting.is_empty() {
                next.push(format!("{} (lista para arrancar)", r.task.spec.id));
            } else if waiting.iter().all(|d| {
                matches!(
                    status_of(d),
                    Some(s) if is_active(s) || s == TaskStatus::AwaitingApproval
                )
            }) {
                next.push(format!(
                    "{} (espera a {})",
                    r.task.spec.id,
                    waiting
                        .iter()
                        .map(|s| s.as_str())
                        .collect::<Vec<_>>()
                        .join(", ")
                ));
            } else {
                pending.push(format!(
                    "{} (después de {})",
                    r.task.spec.id,
                    waiting
                        .iter()
                        .map(|s| s.as_str())
                        .collect::<Vec<_>>()
                        .join(", ")
                ));
            }
        }

        // TE TOCA (todas las tareas, no solo el plan en foco)
        let mut your_turn = Vec::new();
        let mut your_turn_short = Vec::new();
        for r in runs {
            match r.task.status {
                TaskStatus::AwaitingApproval => {
                    let mins = (now - r.updated_at).num_minutes().max(0);
                    let unblocks: Vec<String> = runs
                        .iter()
                        .filter(|o| o.task.spec.depends_on.contains(&r.task.spec.id))
                        .map(|o| o.task.spec.id.clone())
                        .collect();
                    let extra = if unblocks.is_empty() {
                        String::new()
                    } else {
                        format!("; desbloquea {}", unblocks.join(", "))
                    };
                    your_turn.push(format!(
                        "revisar y mergear `{}` (terminó hace {mins} min{extra}) → [m] merge · [x] descartar",
                        r.task.spec.id
                    ));
                    your_turn_short.push(format!("merge {}", r.task.spec.id));
                }
                TaskStatus::Failed | TaskStatus::Blocked => {
                    let why = r
                        .stop_reason
                        .as_deref()
                        .map(|s| short(s, 80))
                        .unwrap_or_else(|| "sin detalle".into());
                    your_turn.push(format!(
                        "`{}` se detuvo: {why} → [r] relanzar · [x] descartar",
                        r.task.spec.id
                    ));
                    your_turn_short.push(format!("relanzar {}", r.task.spec.id));
                }
                _ => {}
            }
        }

        // TERMINÓ
        let mut done: Vec<&&PersistedRun> = scope
            .iter()
            .filter(|r| {
                matches!(
                    r.task.status,
                    TaskStatus::AwaitingApproval
                        | TaskStatus::Merged
                        | TaskStatus::Failed
                        | TaskStatus::Blocked
                )
            })
            .collect();
        done.sort_by_key(|r| std::cmp::Reverse(r.updated_at));
        let finished = done
            .into_iter()
            .take(3)
            .map(|r| finished_item(r, runs, now))
            .collect::<Vec<FinishedItem>>();
        for f in finished.iter().filter(|f| f.ok_task.is_none()) {
            for h in &f.needs_human {
                your_turn.push(format!("`{}` pide: {} → [y] dar OK", f.id, short(h, 130)));
            }
            if !f.needs_human.is_empty() {
                your_turn_short.push(format!("OK en {} [y]", f.id));
            }
        }

        // AVISOS
        let mut alerts = Vec::new();
        let enabled: Vec<_> = app
            .providers
            .iter()
            .filter(|p| !matches!(p.state, ProviderState::Disabled { .. }))
            .collect();
        for p in &enabled {
            if let ProviderState::Cooldown { until, reason, .. } = &p.state {
                alerts.push(format!(
                    "{} vuelve {} ({})",
                    p.id,
                    hhmm(*until),
                    short(reason, 50)
                ));
            }
            if let Some((used, max, h)) = p.budget {
                if max > 0 && used * 100 >= max as u64 * 80 {
                    alerts.push(format!(
                        "{} usó {used}/{max} turnos de su presupuesto de {h} h",
                        p.id
                    ));
                }
            }
        }
        if !enabled.is_empty()
            && enabled
                .iter()
                .all(|p| matches!(p.state, ProviderState::Cooldown { .. }))
        {
            let soonest = enabled
                .iter()
                .filter_map(|p| match &p.state {
                    ProviderState::Cooldown { until, .. } => Some(*until),
                    _ => None,
                })
                .min();
            let hasta = soonest
                .map(|t| format!(" hasta {}", hhmm(t)))
                .unwrap_or_default();
            your_turn.push(format!(
                "ninguna cuenta disponible{hasta}: espere o agregue una opción gratis (`vaimaca providers`)"
            ));
            your_turn_short.insert(0, format!("sin cuentas{hasta}"));
        }
        let failing: BTreeSet<&String> = app
            .provider_activity
            .iter()
            .filter(|(_, a)| a.log.last().is_some_and(|l| l.starts_with('⚡')))
            .map(|(id, _)| id)
            .collect();
        for id in failing {
            alerts.push(format!(
                "{id} alcanzó su cuota en esta sesión: hubo failover"
            ));
        }

        Self {
            plan,
            now: now_items,
            next,
            pending,
            your_turn,
            your_turn_short,
            alerts,
            finished,
        }
    }

    /// La tarea terminada más reciente con "Requiere tu OK" todavía sin aprobar.
    pub fn ok_candidate(&self) -> Option<&FinishedItem> {
        self.finished
            .iter()
            .find(|f| !f.needs_human.is_empty() && f.ok_task.is_none())
    }

    fn header_title(&self) -> String {
        match &self.plan {
            Some((goal, done, total)) => {
                let pct = (done * 100).checked_div(*total).unwrap_or(0);
                format!(" Monitor · {} · {done}/{total} ({pct}%) ", short(goal, 60))
            }
            None => " Monitor ".to_string(),
        }
    }
}

pub fn finished_item(r: &PersistedRun, runs: &[PersistedRun], now: DateTime<Utc>) -> FinishedItem {
    let id = &r.task.spec.id;
    let outcome = match r.task.status {
        TaskStatus::AwaitingApproval => "lista para mergear",
        TaskStatus::Merged => "mergeada",
        TaskStatus::Blocked => "bloqueada",
        TaskStatus::Cancelled => "cancelada",
        _ => "falló",
    }
    .to_string();
    let parsed = r
        .last_response
        .as_deref()
        .and_then(vaimaca_protocol::parse_closing_report);
    let from_agent = parsed.is_some();
    let ok_task = runs
        .iter()
        .filter(|o| o.task.spec.approved_from.as_deref() == Some(id.as_str()))
        .max_by_key(|o| o.updated_at)
        .map(|o| o.task.spec.id.clone());
    let mut item = FinishedItem {
        id: id.clone(),
        ok_task,
        outcome,
        provider: r.task.last_provider.clone().unwrap_or_else(|| "-".into()),
        ago_min: (now - r.updated_at).num_minutes().max(0),
        from_agent,
        ..Default::default()
    };
    if let Some(c) = parsed {
        item.results = c.results;
        item.pending = c.pending;
        item.needs_human = c.needs_human;
        item.next_steps = c.next_steps;
    } else if let Some(s) = r.last_summary.as_deref().filter(|s| !s.trim().is_empty()) {
        item.results.push(short(s, 160));
    }

    // Lo que sabe el orquestador se suma a lo que dijo el agente.
    if let Some(v) = &r.last_verification {
        if v.passed {
            item.results
                .push(format!("verificación `{}` en verde", v.last_command));
        } else {
            let detail = v
                .error_summary
                .as_deref()
                .map(|e| format!(": {}", short(e, 100)))
                .unwrap_or_default();
            item.pending
                .push(format!("verificación `{}` falló{detail}", v.last_command));
        }
    }
    if let Some(rev) = &r.last_review {
        if rev.approved {
            item.results.push(format!(
                "revisión cruzada aprobada por {}",
                rev.reviewer_provider
            ));
        } else {
            item.pending.push(format!(
                "revisión cruzada rechazada por {}",
                rev.reviewer_provider
            ));
            item.pending
                .extend(rev.issues.iter().map(|i| short(i, 120)));
        }
    }
    if matches!(r.task.status, TaskStatus::Failed | TaskStatus::Blocked) {
        if let Some(reason) = &r.stop_reason {
            item.pending
                .push(format!("se detuvo: {}", short(reason, 100)));
        }
    }

    let dependents: Vec<&PersistedRun> = runs
        .iter()
        .filter(|o| o.task.spec.depends_on.contains(id))
        .collect();
    let dep_ids = |v: &[&PersistedRun]| {
        v.iter()
            .map(|o| o.task.spec.id.as_str())
            .collect::<Vec<_>>()
            .join(", ")
    };
    let orchestrator_step = match r.task.status {
        TaskStatus::AwaitingApproval if dependents.is_empty() => {
            Some("revisar el diff y mergear con [m]".to_string())
        }
        TaskStatus::AwaitingApproval => Some(format!(
            "revisar el diff y mergear con [m] para desbloquear {}",
            dep_ids(&dependents)
        )),
        TaskStatus::Merged => {
            let waiting: Vec<&PersistedRun> = dependents
                .iter()
                .copied()
                .filter(|o| matches!(o.task.status, TaskStatus::Pending | TaskStatus::Ready))
                .collect();
            (!waiting.is_empty()).then(|| format!("el plan sigue con {}", dep_ids(&waiting)))
        }
        _ => Some("relanzar con [r] o descartar con [x]".to_string()),
    };
    if let Some(step) = orchestrator_step {
        item.next_steps.insert(0, step);
    }
    item
}

fn label(text: &str, color: Color) -> Span<'static> {
    Span::styled(
        text.to_string(),
        Style::default().fg(color).add_modifier(Modifier::BOLD),
    )
}

/// Pantalla completa (tecla `o`).
pub fn render_monitor_full(frame: &mut Frame<'_>, area: Rect, app: &TuiApp) {
    let m = MonitorModel::build(app, Utc::now());
    let mut lines: Vec<Line<'static>> = Vec::new();

    let section = |lines: &mut Vec<Line<'static>>,
                   title: &str,
                   color: Color,
                   items: &[String],
                   empty: &str| {
        lines.push(Line::from(label(title, color)));
        if items.is_empty() {
            lines.push(Line::from(Span::styled(
                format!("  {empty}"),
                Style::default().fg(Color::DarkGray),
            )));
        }
        for i in items {
            lines.push(Line::from(format!("  • {i}")));
        }
        lines.push(Line::from(""));
    };

    // Lo que espera al usuario va primero: con muchas tareas en curso quedaría fuera de vista.
    if !m.your_turn.is_empty() {
        section(
            &mut lines,
            &format!("✋ TE TOCA ({})", m.your_turn.len()),
            Color::Magenta,
            &m.your_turn,
            "",
        );
    }

    // Con más de 2 tareas en curso, AHORA se compacta a dos líneas por tarea.
    let compact = m.now.len() > 2;
    lines.push(Line::from(label(
        &format!("▶ AHORA ({})", m.now.len()),
        Color::Yellow,
    )));
    if m.now.is_empty() {
        lines.push(Line::from(Span::styled(
            "  No hay tareas en curso.",
            Style::default().fg(Color::DarkGray),
        )));
    }
    for n in &m.now {
        let agent = n
            .agent
            .as_deref()
            .map(|a| format!(" · @{a}"))
            .unwrap_or_default();
        let extra = if compact {
            let ok = n.criteria.iter().filter(|(ok, _)| *ok).count();
            let mut e = String::new();
            if !n.criteria.is_empty() {
                e.push_str(&format!(" · listo si {ok}/{}", n.criteria.len()));
            }
            if !n.unlocks.is_empty() {
                e.push_str(&format!(" · desbloquea {}", n.unlocks.join(", ")));
            }
            e
        } else {
            String::new()
        };
        lines.push(Line::from(vec![
            Span::styled(
                format!("  {}", n.id),
                Style::default().add_modifier(Modifier::BOLD),
            ),
            Span::raw(format!(
                "{agent} · {} · turno {} · {} min{extra}",
                n.provider, n.turn, n.elapsed_min
            )),
        ]));
        lines.push(Line::from(vec![
            Span::styled("    Qué hace:  ", Style::default().fg(Color::Cyan)),
            Span::raw(short(&n.doing, 200)),
        ]));
        if compact {
            continue;
        }
        lines.push(Line::from(vec![
            Span::styled("    Por qué:   ", Style::default().fg(Color::Cyan)),
            Span::raw(short(&n.why, 200)),
        ]));
        let para = if n.unlocks.is_empty() {
            "cierra su parte del plan (nada depende de ella)".to_string()
        } else {
            format!("desbloquea {}", n.unlocks.join(", "))
        };
        lines.push(Line::from(vec![
            Span::styled("    Para qué:  ", Style::default().fg(Color::Cyan)),
            Span::raw(para),
        ]));
        if !n.criteria.is_empty() {
            lines.push(Line::from(Span::styled(
                "    Listo si:",
                Style::default().fg(Color::Cyan),
            )));
            for (ok, c) in &n.criteria {
                lines.push(Line::from(Span::styled(
                    format!("      {} {}", if *ok { "☑" } else { "☐" }, short(c, 160)),
                    Style::default().fg(if *ok { Color::Green } else { Color::Gray }),
                )));
            }
        }
        lines.push(Line::from(""));
    }

    if compact {
        lines.push(Line::from(""));
    }
    if !m.finished.is_empty() {
        lines.push(Line::from(label("✅ TERMINÓ", Color::Green)));
        for (i, f) in m.finished.iter().enumerate() {
            let source = if f.from_agent {
                ""
            } else {
                " · sin cierre del agente"
            };
            lines.push(Line::from(vec![
                Span::styled(
                    format!("  {}", f.id),
                    Style::default().add_modifier(Modifier::BOLD),
                ),
                Span::raw(format!(
                    " · {} · {} · hace {} min{source}",
                    f.outcome, f.provider, f.ago_min
                )),
            ]));
            // La más reciente completa; las anteriores, solo conteos.
            if i > 0 {
                lines.push(Line::from(Span::styled(
                    format!(
                        "    {} resultados · {} pendientes · {} próximos pasos",
                        f.results.len(),
                        f.pending.len(),
                        f.next_steps.len()
                    ),
                    Style::default().fg(Color::DarkGray),
                )));
                continue;
            }
            for (title, items, color, mark) in [
                ("Resultados:", &f.results, Color::Green, "✓"),
                ("Pendientes:", &f.pending, Color::Yellow, "○"),
                ("Requiere tu OK:", &f.needs_human, Color::Magenta, "✋"),
                ("Próximos pasos:", &f.next_steps, Color::Cyan, "→"),
            ] {
                if items.is_empty() && color == Color::Magenta {
                    continue;
                }
                let title = match (&f.ok_task, color) {
                    (Some(t), Color::Magenta) => format!("Requiere tu OK (dado → `{t}`):"),
                    (None, Color::Magenta) => "Requiere tu OK ([y] para aprobar):".to_string(),
                    _ => title.to_string(),
                };
                lines.push(Line::from(Span::styled(
                    format!("    {title}"),
                    Style::default().fg(color),
                )));
                if items.is_empty() {
                    lines.push(Line::from(Span::styled(
                        "      Ninguno",
                        Style::default().fg(Color::DarkGray),
                    )));
                }
                for it in items.iter().take(6) {
                    lines.push(Line::from(format!("      {mark} {}", short(it, 160))));
                }
                if items.len() > 6 {
                    lines.push(Line::from(Span::styled(
                        format!(
                            "      … y {} más (`vaimaca show {}`)",
                            items.len() - 6,
                            f.id
                        ),
                        Style::default().fg(Color::DarkGray),
                    )));
                }
            }
        }
        lines.push(Line::from(""));
    }

    if app.swarm_running.is_some() || app.swarm_report.is_some() {
        lines.push(Line::from(label("🧭 SWARM", Color::Cyan)));
        if let Some(t) = &app.swarm_running {
            lines.push(Line::from(format!("  En curso: {t}")));
        }
        if let Some(r) = &app.swarm_report {
            lines.push(Line::from(format!("  Último informe: {r}")));
        }
        for n in &app.swarm_next_steps {
            lines.push(Line::from(format!("  → {n}")));
        }
        lines.push(Line::from(""));
    }
    section(
        &mut lines,
        "⏭ SIGUE",
        Color::Green,
        &m.next,
        "Nada en cola inmediata.",
    );
    section(
        &mut lines,
        "⏳ FALTA",
        Color::Gray,
        &m.pending,
        "Nada más en el plan.",
    );
    section(&mut lines, "⚠ AVISOS", Color::Red, &m.alerts, "Sin avisos.");

    if m.your_turn.is_empty() {
        section(
            &mut lines,
            "✋ TE TOCA",
            Color::Magenta,
            &m.your_turn,
            "Nada pendiente de su parte.",
        );
    }

    let max_scroll = crate::ui::wrapped_line_count(&lines, area.width.saturating_sub(2))
        .saturating_sub(area.height.saturating_sub(2));
    app.monitor_max_scroll.set(max_scroll);
    let p = Paragraph::new(lines)
        .wrap(Wrap { trim: false })
        .scroll((app.monitor_scroll.min(max_scroll), 0))
        .block(
            Block::default()
                .title(format!(
                    "{}[j/k: desplazar · o/Esc: volver] ",
                    m.header_title()
                ))
                .borders(Borders::ALL)
                .border_style(Style::default().fg(Color::Cyan)),
        );
    frame.render_widget(p, area);
}

/// Franja compacta (dashboard y Pixel HQ): 2 líneas de contenido.
pub fn render_monitor_strip(frame: &mut Frame<'_>, area: Rect, app: &TuiApp) {
    let m = MonitorModel::build(app, Utc::now());
    let width = area.width.saturating_sub(4) as usize;

    let first = match m.now.first() {
        Some(n) => {
            let more = if m.now.len() > 1 {
                format!(" (+{} más)", m.now.len() - 1)
            } else {
                String::new()
            };
            let agent = n
                .agent
                .as_deref()
                .map(|a| format!("@{a} · "))
                .unwrap_or_default();
            Line::from(vec![
                label("▶ ", Color::Yellow),
                Span::styled(n.id.clone(), Style::default().add_modifier(Modifier::BOLD)),
                Span::raw(" · "),
                Span::raw(short(
                    &format!("{agent}{} · {}{more}", n.provider, n.doing),
                    width.saturating_sub(n.id.chars().count() + 5),
                )),
            ])
        }
        None => Line::from(Span::styled(
            "▶ Sin tareas en curso",
            Style::default().fg(Color::DarkGray),
        )),
    };

    let mut parts: Vec<Span<'static>> = Vec::new();
    let mut push = |icon: &str, color: Color, text: String| {
        if !parts.is_empty() {
            parts.push(Span::styled(" │ ", Style::default().fg(Color::DarkGray)));
        }
        parts.push(label(icon, color));
        parts.push(Span::raw(text));
    };
    if let Some(f) = m.finished.first().filter(|f| f.ago_min <= 30) {
        push(
            "✅ ",
            Color::Green,
            short(
                &if f.results.is_empty() && f.pending.is_empty() {
                    format!("terminó {} ({})", f.id, f.outcome)
                } else {
                    format!(
                        "terminó {}: {} hechos, {} pendientes",
                        f.id,
                        f.results.len(),
                        f.pending.len()
                    )
                },
                44,
            ),
        );
    }
    if !m.your_turn_short.is_empty() {
        push(
            "✋ ",
            Color::Magenta,
            short(&format!("te toca: {}", m.your_turn_short.join(", ")), 48),
        );
    }
    if !m.next.is_empty() {
        let ids: Vec<&str> = m
            .next
            .iter()
            .map(|s| s.split(" (").next().unwrap_or(s))
            .collect();
        push(
            "⏭ ",
            Color::Green,
            short(&format!("sigue: {}", ids.join(", ")), 36),
        );
    }
    if !m.pending.is_empty() {
        push("⏳ ", Color::Gray, format!("faltan {}", m.pending.len()));
    }
    if let Some(a) = m.alerts.first() {
        push("⚠ ", Color::Red, short(a, 40));
    }
    if parts.is_empty() {
        parts.push(Span::styled(
            "Nada pendiente.",
            Style::default().fg(Color::DarkGray),
        ));
    }

    let swarm = app
        .swarm_running
        .as_deref()
        .map(|t| format!("· swarm en curso: {} ", short(t, 40)))
        .unwrap_or_default();
    let p = Paragraph::new(vec![first, Line::from(parts)]).block(
        Block::default()
            .title(format!("{}{swarm}[o: detalle] ", m.header_title()))
            .borders(Borders::ALL)
            .border_style(Style::default().fg(Color::Cyan)),
    );
    frame.render_widget(p, area);
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::backend::TestBackend;
    use ratatui::Terminal;
    use vaimaca_daemon::ProviderStatusSnapshot;
    use vaimaca_protocol::{
        AgentEvent, AgentRole, ProviderKind, QuotaScope, TaskRecord, TaskSpec, VerificationStatus,
    };

    const GOAL: &str = "Permisos configurables por rol";

    fn run(id: &str, status: TaskStatus, deps: &[&str]) -> PersistedRun {
        let mut task = TaskRecord::new(TaskSpec {
            id: id.into(),
            title: format!("Tarea {id}"),
            goal: id.into(),
            depends_on: deps.iter().map(|d| d.to_string()).collect(),
            plan_goal: Some(GOAL.into()),
            ..Default::default()
        });
        task.status = status;
        PersistedRun {
            task,
            base_branch: "main".into(),
            use_worktree: true,
            last_summary: None,
            last_response: None,
            last_verification: None,
            last_review: None,
            handoff_count: 0,
            stop_reason: None,
            updated_at: Utc::now(),
        }
    }

    fn scenario() -> TuiApp {
        let mut app = TuiApp::new("mi_repo", "main");
        let mut back = run("backend-p3", TaskStatus::Running, &["db"]);
        back.task.last_provider = Some("agy_cli".into());
        back.task.turns_used = 2;
        back.task.spec.agent_name = Some("acme-backend".into());
        back.task.spec.acceptance_criteria = vec![
            "./mvnw test en verde".into(),
            "las 5 reglas de §5.7 cubiertas".into(),
        ];
        back.last_verification = Some(VerificationStatus {
            last_command: "./mvnw test".into(),
            passed: true,
            error_summary: None,
            error_hash: None,
            ran_at: Utc::now(),
        });
        let mut failed = run("otra", TaskStatus::Failed, &[]);
        failed.task.spec.plan_goal = None;
        failed.stop_reason = Some("Execution failed: boom".into());
        app.runs = vec![
            run("db", TaskStatus::Merged, &[]),
            back,
            run("frontend-p3", TaskStatus::AwaitingApproval, &["db"]),
            run(
                "review-p3",
                TaskStatus::Pending,
                &["backend-p3", "frontend-p3"],
            ),
            run("gate", TaskStatus::Pending, &["review-p3"]),
            failed,
        ];
        let p = |id: &str, kind, state| ProviderStatusSnapshot {
            id: id.into(),
            kind,
            priority: 10,
            roles: vec![AgentRole::Implementer],
            state,
            turns_completed: 0,
            quota_hits: 0,
            tier: "pro".into(),
            window_turns: 0,
            budget: None,
        };
        app.providers = vec![
            p(
                "claude_code_cli",
                ProviderKind::ClaudeCodeCli,
                ProviderState::Cooldown {
                    until: Utc::now() + chrono::Duration::hours(2),
                    scope: QuotaScope::Window,
                    reason: "5-hour limit".into(),
                },
            ),
            p(
                "agy_cli",
                ProviderKind::AgyCli,
                ProviderState::Busy {
                    task_id: "backend-p3".into(),
                    since: Utc::now(),
                },
            ),
        ];
        app.on_agent_event(&AgentEvent::ToolCall {
            task_id: "backend-p3".into(),
            provider_id: "agy_cli".into(),
            tool_name: "Bash".into(),
            summary: "./mvnw test".into(),
            input_hash: None,
        });
        app
    }

    #[test]
    fn explains_now_why_next_missing_and_user_actions() {
        let app = scenario();
        let m = MonitorModel::build(&app, Utc::now());
        assert_eq!(m.plan, Some((GOAL.to_string(), 1, 5)));
        let n = &m.now[0];
        assert_eq!(n.id, "backend-p3");
        assert!(n.doing.contains("Bash ./mvnw test"));
        assert!(n.why.contains(GOAL));
        assert_eq!(n.unlocks, vec!["review-p3"]);
        assert!(n.criteria[0].0, "el comando verificado marca el criterio");
        assert!(!n.criteria[1].0);
        assert!(m
            .next
            .iter()
            .any(|s| s.starts_with("review-p3 (espera a backend-p3, frontend-p3)")));
        assert!(m
            .pending
            .iter()
            .any(|s| s.starts_with("gate (después de review-p3)")));
        assert!(m
            .your_turn
            .iter()
            .any(|s| s.contains("mergear `frontend-p3`") && s.contains("desbloquea review-p3")));
        assert!(m.your_turn.iter().any(|s| s.contains("`otra` se detuvo")));
        assert!(m
            .alerts
            .iter()
            .any(|s| s.starts_with("claude_code_cli vuelve")));
    }

    #[test]
    fn summarizes_finished_tasks_with_results_pending_and_next_steps() {
        let mut app = scenario();
        let front = app
            .runs
            .iter_mut()
            .find(|r| r.task.spec.id == "frontend-p3")
            .unwrap();
        front.last_response = Some(
            "Listo.\n\n### Resultados\n- Pantalla de roles\n\n### Pendientes\n- Textos en inglés\n\n\
             ### Próximos pasos\n- Probar con QA\n"
                .into(),
        );
        front.updated_at = Utc::now();
        let m = MonitorModel::build(&app, Utc::now());
        let f = &m.finished[0];
        assert_eq!(f.id, "frontend-p3");
        assert!(f.from_agent);
        assert_eq!(f.results, vec!["Pantalla de roles"]);
        assert_eq!(f.pending, vec!["Textos en inglés"]);
        assert!(f.next_steps[0].contains("desbloquear review-p3"));
        assert_eq!(f.next_steps[1], "Probar con QA");
        // `db` (mergeada, sin cierre del agente) también aparece, con el paso del plan.
        let db = m.finished.iter().find(|f| f.id == "db").unwrap();
        assert!(!db.from_agent);
        assert!(
            db.next_steps.is_empty(),
            "sus dependientes no están en Pending"
        );

        let mut t = Terminal::new(TestBackend::new(140, 50)).unwrap();
        t.draw(|f| render_monitor_full(f, f.area(), &app)).unwrap();
        let screen: String = t
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|c| c.symbol())
            .collect();
        for s in [
            "TERMINÓ",
            "Resultados:",
            "Pantalla de roles",
            "Pendientes:",
            "Próximos pasos:",
            "Probar con QA",
        ] {
            assert!(screen.contains(s), "falta {s}");
        }
    }

    #[test]
    fn human_ok_is_offered_until_an_approved_task_exists() {
        let mut app = scenario();
        let front = app
            .runs
            .iter_mut()
            .find(|r| r.task.spec.id == "frontend-p3")
            .unwrap();
        front.last_response =
            Some("### Resultados\n- listo\n\n### Requiere tu OK\n- push a `release`\n".into());
        front.updated_at = Utc::now();
        let m = MonitorModel::build(&app, Utc::now());
        assert_eq!(m.ok_candidate().unwrap().id, "frontend-p3");
        assert!(m
            .your_turn
            .iter()
            .any(|s| s.contains("`frontend-p3` pide: push a `release`") && s.contains("[y]")));

        app.open_ok();
        assert_eq!(app.input_mode, crate::app::InputMode::HumanOk);
        app.toggle_ok_item(1);
        assert!(!app.ok_selection.as_ref().unwrap().items[0].0);

        let mut ok = run("frontend-p3-ok", TaskStatus::Running, &[]);
        ok.task.spec.approved_from = Some("frontend-p3".into());
        app.runs.push(ok);
        let m = MonitorModel::build(&app, Utc::now());
        assert!(m.ok_candidate().is_none());
        assert!(!m.your_turn.iter().any(|s| s.contains("pide:")));
        let f = m.finished.iter().find(|f| f.id == "frontend-p3").unwrap();
        assert_eq!(f.ok_task.as_deref(), Some("frontend-p3-ok"));
    }

    #[test]
    fn many_running_tasks_keep_your_turn_visible_and_activity_per_task() {
        let mut app = scenario();
        for (id, prov) in [
            ("t5", "claude_code_cli"),
            ("t6", "agy_cli"),
            ("t7", "claude_code_cli"),
        ] {
            let mut r = run(id, TaskStatus::Running, &[]);
            r.task.last_provider = Some(prov.into());
            r.task.spec.acceptance_criteria = vec!["a".into(), "b".into(), "c".into()];
            app.runs.push(r);
        }
        app.on_agent_event(&AgentEvent::ToolCall {
            task_id: "t6".into(),
            provider_id: "agy_cli".into(),
            tool_name: "Read".into(),
            summary: "pom.xml".into(),
            input_hash: None,
        });
        let m = MonitorModel::build(&app, Utc::now());
        let doing = |id: &str| m.now.iter().find(|n| n.id == id).unwrap().doing.clone();
        assert!(doing("t6").contains("Read pom.xml"));
        assert!(
            doing("backend-p3").contains("./mvnw test"),
            "no se pisa con t6"
        );
        assert!(
            !doing("t5").contains("pom.xml") && !doing("t7").contains("pom.xml"),
            "sin actividad propia no hereda la de otra tarea"
        );

        let mut t = Terminal::new(TestBackend::new(140, 24)).unwrap();
        t.draw(|f| render_monitor_full(f, f.area(), &app)).unwrap();
        let rows: Vec<String> = t
            .backend()
            .buffer()
            .content()
            .chunks(140)
            .map(|r| r.iter().map(|c| c.symbol()).collect())
            .collect();
        if std::env::var_os("VAIMACA_DUMP").is_some() {
            for r in &rows {
                eprintln!("{}", r.trim_end());
            }
        }
        let row_of = |needle: &str| rows.iter().position(|r| r.contains(needle));
        let te_toca = row_of("TE TOCA (").expect("TE TOCA visible en 24 filas");
        let ahora = row_of("AHORA (4)").expect("AHORA visible");
        assert!(te_toca < ahora);
        assert!(
            rows.iter().any(|r| r.contains("listo si 0/3")),
            "AHORA compacto"
        );
        assert!(!rows.iter().any(|r| r.contains("Por qué:")));
    }

    #[test]
    fn renders_full_screen_and_strip_in_dashboard_and_pixel() {
        let mut app = scenario();
        let mut t = Terminal::new(TestBackend::new(140, 40)).unwrap();
        t.draw(|f| render_monitor_full(f, f.area(), &app)).unwrap();
        let screen: String = t
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|c| c.symbol())
            .collect();
        if std::env::var_os("VAIMACA_DUMP").is_some() {
            for row in t.backend().buffer().content().chunks(140) {
                eprintln!("{}", row.iter().map(|c| c.symbol()).collect::<String>());
            }
        }
        for s in [
            "AHORA",
            "Por qué:",
            "Para qué:",
            "desbloquea review-p3",
            "TE TOCA",
            "SIGUE",
            "FALTA",
            "AVISOS",
            "1/5 (20%)",
        ] {
            assert!(screen.contains(s), "falta {s}");
        }

        for pixel in [false, true] {
            app.pixel_view = pixel;
            let mut t = Terminal::new(TestBackend::new(140, 40)).unwrap();
            t.draw(|f| crate::ui::render_app(f, &mut app)).unwrap();
            let screen: String = t
                .backend()
                .buffer()
                .content()
                .iter()
                .map(|c| c.symbol())
                .collect();
            if std::env::var_os("VAIMACA_DUMP").is_some() {
                for row in t.backend().buffer().content().chunks(140).take(9) {
                    eprintln!("{}", row.iter().map(|c| c.symbol()).collect::<String>());
                }
            }
            assert!(
                screen.contains("Monitor ·"),
                "franja ausente (pixel={pixel})"
            );
            assert!(screen.contains("backend-p3"));
        }
    }
}
