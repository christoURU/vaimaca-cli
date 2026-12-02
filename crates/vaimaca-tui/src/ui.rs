use crate::app::{ActivePanel, InputMode, TuiApp};
use crate::pixel::render_pixel_office;
use chrono::Utc;
use ratatui::layout::{Constraint, Direction, Layout, Margin, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{
    Block, Borders, Clear, List, ListItem, Paragraph, Scrollbar, ScrollbarOrientation,
    ScrollbarState, Wrap,
};
use ratatui::Frame;
use vaimaca_protocol::{ProviderState, TaskStatus};

/// Renders the complete 4-panel interactive Vaimaca TUI dashboard,
/// fullscreen Response/Diff reader, or live Pixel HQ office stage.
pub fn render_app(frame: &mut Frame<'_>, app: &mut TuiApp) {
    let foot = footer_height(app, frame.area().width);
    if app.processes_view {
        let rows = Layout::default()
            .direction(Direction::Vertical)
            .constraints([Constraint::Min(6), Constraint::Length(foot)])
            .split(frame.area());
        app.tasks_area = Rect::default();
        app.providers_area = Rect::default();
        app.logs_area = Rect::default();
        app.diff_area = Rect::default();
        crate::processes::render_processes(frame, rows[0], app);
        render_footer(frame, rows[1], app);
    } else if app.monitor_view {
        let rows = Layout::default()
            .direction(Direction::Vertical)
            .constraints([Constraint::Min(8), Constraint::Length(foot)])
            .split(frame.area());
        app.tasks_area = Rect::default();
        app.providers_area = Rect::default();
        app.logs_area = Rect::default();
        app.diff_area = Rect::default();
        crate::monitor::render_monitor_full(frame, rows[0], app);
        render_footer(frame, rows[1], app);
    } else if app.pixel_view {
        // Use a single combined Pixel HQ header inside `render_pixel_office`
        // so compact terminals (24-30 rows) maximize vertical space for pixel sprites.
        let rows = Layout::default()
            .direction(Direction::Vertical)
            .constraints([Constraint::Min(15), Constraint::Length(foot)])
            .split(frame.area());

        app.tasks_area = Rect::default();
        app.providers_area = Rect::default();
        app.logs_area = Rect::default();
        app.diff_area = Rect::default();
        render_pixel_office(frame, rows[0], app);
        render_footer(frame, rows[1], app);
    } else if app.diff_fullscreen {
        let rows = Layout::default()
            .direction(Direction::Vertical)
            .constraints([
                Constraint::Length(3),
                Constraint::Min(8),
                Constraint::Length(foot),
            ])
            .split(frame.area());

        render_header(frame, rows[0], app);
        app.tasks_area = Rect::default();
        app.providers_area = Rect::default();
        app.logs_area = Rect::default();
        app.diff_area = rows[1];
        render_diff_panel(frame, rows[1], app);
        render_footer(frame, rows[2], app);
    } else {
        let rows = Layout::default()
            .direction(Direction::Vertical)
            .constraints([
                Constraint::Length(3),
                Constraint::Length(4),
                Constraint::Percentage(48),
                Constraint::Min(8),
                Constraint::Length(foot),
            ])
            .split(frame.area());

        render_header(frame, rows[0], app);
        crate::monitor::render_monitor_strip(frame, rows[1], app);
        let rows = [rows[0], rows[2], rows[3], rows[4]];

        let top_cols = Layout::default()
            .direction(Direction::Horizontal)
            .constraints([Constraint::Percentage(58), Constraint::Percentage(42)])
            .split(rows[1]);

        app.tasks_area = top_cols[0];
        app.providers_area = top_cols[1];
        render_tasks_panel(frame, top_cols[0], app);
        render_providers_panel(frame, top_cols[1], app);

        let bottom_cols = Layout::default()
            .direction(Direction::Horizontal)
            .constraints([Constraint::Percentage(50), Constraint::Percentage(50)])
            .split(rows[2]);

        app.logs_area = bottom_cols[0];
        app.diff_area = bottom_cols[1];
        render_logs_or_board_panel(frame, bottom_cols[0], app);
        render_diff_panel(frame, bottom_cols[1], app);

        render_footer(frame, rows[3], app);
    }

    if app.input_mode == InputMode::NewTaskPrompt {
        render_new_task_modal(frame, app);
    } else if app.input_mode == InputMode::SwarmPrompt {
        render_swarm_modal(frame, app);
    } else if app.input_mode == InputMode::SwarmConfirm {
        render_swarm_confirm_modal(frame, app);
    } else if app.input_mode == InputMode::HumanOk {
        render_ok_modal(frame, app);
    } else if app.input_mode == InputMode::ResumePending {
        render_resume_modal(frame, app);
    } else if app.input_mode == InputMode::PermissionPrompt {
        render_permission_modal(frame, app);
    } else if app.input_mode == InputMode::TaskSummary && app.showing_swarm_summary() {
        render_swarm_summary_modal(frame, app);
    } else if app.input_mode == InputMode::TaskSummary {
        render_summary_modal(frame, app);
    }
}

/// Informe del swarm que acaba de terminar: qué tareas corrieron, para qué, qué hizo cada
/// una y qué espera una decisión del usuario.
fn render_swarm_summary_modal(frame: &mut Frame<'_>, app: &TuiApp) {
    let Some((goal, md)) = &app.swarm_summary else {
        return;
    };
    let area = centered_rect(92, 90, frame.area());
    frame.render_widget(Clear, area);
    let outer = Block::default()
        .title(format!(
            " 🧭 Swarm terminado · {} ",
            crate::monitor::short_text(goal, 70)
        ))
        .borders(Borders::ALL)
        .border_style(Style::default().fg(Color::Cyan));
    let inner = outer.inner(area);
    frame.render_widget(outer, area);
    let parts = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Min(3), Constraint::Length(2)])
        .split(inner);
    let (body_area, actions_area) = (parts[0], parts[1]);
    let lines = crate::response::format_response(md);
    let total = wrapped_line_count(&lines, body_area.width.saturating_sub(1));
    let max_scroll = total.saturating_sub(body_area.height);
    app.summary_max_scroll.set(max_scroll);
    let scroll = app.summary_scroll.min(max_scroll);
    frame.render_widget(
        Paragraph::new(lines)
            .wrap(Wrap { trim: false })
            .scroll((scroll, 0)),
        Rect {
            width: body_area.width.saturating_sub(1),
            ..body_area
        },
    );
    if max_scroll > 0 {
        let mut sb = ScrollbarState::new(max_scroll as usize + 1)
            .position(scroll as usize)
            .viewport_content_length(body_area.height as usize);
        frame.render_stateful_widget(
            Scrollbar::new(ScrollbarOrientation::VerticalRight),
            body_area,
            &mut sb,
        );
    }
    let keys = if max_scroll > 0 {
        "[Enter/Esc] Cerrar   [o] Monitor   ↑↓/PgUp/PgDn desplazar"
    } else {
        "[Enter/Esc] Cerrar   [o] Monitor"
    };
    frame.render_widget(
        Paragraph::new(Line::from(Span::styled(
            keys,
            Style::default().add_modifier(Modifier::BOLD),
        )))
        .block(
            Block::default()
                .borders(Borders::TOP)
                .border_style(Style::default().fg(Color::Cyan)),
        ),
        actions_area,
    );
}

/// Resumen de una tarea que acaba de terminar: qué hizo, qué falta y qué sigue.
fn render_summary_modal(frame: &mut Frame<'_>, app: &TuiApp) {
    let Some(run) = app.summary_task() else {
        return;
    };
    let now = Utc::now();
    let f = crate::monitor::finished_item(run, &app.runs, now);
    let t = &run.task;
    let color = match t.status {
        TaskStatus::AwaitingApproval | TaskStatus::Merged => Color::Green,
        TaskStatus::Failed => Color::Red,
        _ => Color::Yellow,
    };
    let icon = match t.status {
        TaskStatus::AwaitingApproval | TaskStatus::Merged => "✅",
        TaskStatus::Failed => "❌",
        _ => "⚠",
    };

    let area = centered_rect(84, 80, frame.area());
    frame.render_widget(Clear, area);
    let outer = Block::default()
        .title(format!(" {icon} Tarea terminada · {} ", t.spec.id))
        .borders(Borders::ALL)
        .border_style(Style::default().fg(color));
    let inner = outer.inner(area);
    frame.render_widget(outer, area);
    let parts = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Min(3), Constraint::Length(2)])
        .split(inner);
    let (body_area, actions_area) = (parts[0], parts[1]);

    let dim = Style::default().fg(Color::DarkGray);
    let bold = Style::default().add_modifier(Modifier::BOLD);
    let mut lines: Vec<Line<'_>> = Vec::new();
    lines.push(Line::from(Span::styled(t.spec.title.clone(), bold)));
    lines.push(Line::from(vec![
        Span::styled(
            f.outcome.clone(),
            Style::default().fg(color).add_modifier(Modifier::BOLD),
        ),
        Span::raw(format!(
            " · {} · {} turno(s){}",
            f.provider,
            t.turns_used,
            if t.handoffs_used > 0 {
                format!(" · {} handoff(s)", t.handoffs_used)
            } else {
                String::new()
            }
        )),
    ]));
    let mut meta = Vec::new();
    if let Some(start) = app.started_at.get(&t.spec.id) {
        let secs = (run.updated_at - *start).num_seconds().max(0);
        meta.push(if secs < 60 {
            format!("trabajó {secs} s")
        } else {
            format!("trabajó {} min {} s", secs / 60, secs % 60)
        });
    }
    meta.push(format!(
        "terminó {}",
        run.updated_at.with_timezone(&chrono::Local).format("%H:%M")
    ));
    if let Some(a) = app.task_logs.get(&t.spec.id) {
        if a.tokens_in + a.tokens_out > 0 {
            meta.push(format!(
                "tokens {} entrada / {} salida",
                a.tokens_in, a.tokens_out
            ));
        }
    }
    lines.push(Line::from(Span::styled(meta.join(" · "), dim)));
    lines.push(Line::from(""));

    if let Some((files, totals)) = app
        .summary_files
        .get(&t.spec.id)
        .filter(|(files, _)| !files.is_empty())
    {
        lines.push(Line::from(Span::styled(
            format!("Archivos tocados ({}):", files.len()),
            Style::default().fg(Color::Blue),
        )));
        for file in files.iter().take(12) {
            lines.push(Line::from(format!("  • {file}")));
        }
        if files.len() > 12 {
            lines.push(Line::from(Span::styled(
                format!("  … y {} más ([v] ver diff)", files.len() - 12),
                dim,
            )));
        }
        for tot in totals {
            lines.push(Line::from(Span::styled(format!("  {}", tot.trim()), dim)));
        }
        lines.push(Line::from(""));
    }

    for (title, items, c, mark) in [
        ("Resultados", &f.results, Color::Green, "✓"),
        ("Pendientes", &f.pending, Color::Yellow, "○"),
        ("Requiere tu OK", &f.needs_human, Color::Magenta, "✋"),
        ("Próximos pasos", &f.next_steps, Color::Cyan, "→"),
    ] {
        if items.is_empty() && c == Color::Magenta {
            continue;
        }
        let title = match (&f.ok_task, c) {
            (Some(ok), Color::Magenta) => format!("{title} (dado → `{ok}`)"),
            (None, Color::Magenta) => format!("{title} ([y] para aprobar)"),
            _ => title.to_string(),
        };
        lines.push(Line::from(Span::styled(
            title,
            Style::default().fg(c).add_modifier(Modifier::BOLD),
        )));
        if items.is_empty() {
            lines.push(Line::from(Span::styled("  Ninguno", dim)));
        }
        for it in items {
            lines.push(Line::from(format!("  {mark} {it}")));
        }
        lines.push(Line::from(""));
    }
    if !f.from_agent {
        lines.push(Line::from(Span::styled(
            "(el agente no cerró con Resultados/Pendientes: resumen armado por Vaimaca)",
            dim,
        )));
    }

    let total = wrapped_line_count(&lines, body_area.width.saturating_sub(1));
    let max_scroll = total.saturating_sub(body_area.height);
    app.summary_max_scroll.set(max_scroll);
    let scroll = app.summary_scroll.min(max_scroll);
    frame.render_widget(
        Paragraph::new(lines)
            .wrap(Wrap { trim: false })
            .scroll((scroll, 0)),
        Rect {
            width: body_area.width.saturating_sub(1),
            ..body_area
        },
    );
    if max_scroll > 0 {
        let mut sb = ScrollbarState::new(max_scroll as usize + 1)
            .position(scroll as usize)
            .viewport_content_length(body_area.height as usize);
        frame.render_stateful_widget(
            Scrollbar::new(ScrollbarOrientation::VerticalRight),
            body_area,
            &mut sb,
        );
    }

    let mut keys = vec!["[Enter/Esc] Cerrar", "[v] Ver respuesta y diff"];
    if !f.needs_human.is_empty() && f.ok_task.is_none() {
        keys.push("[y] Dar OK");
    }
    keys.push("[o] Monitor");
    if app.summary_queue.len() > 1 {
        keys.push("[a] Saltar los demás");
    }
    if max_scroll > 0 {
        keys.push("↑↓ desplazar");
    }
    let more = app.summary_queue.len().saturating_sub(1);
    let mut action_spans = vec![Span::styled(keys.join("   "), bold)];
    if more > 0 {
        action_spans.push(Span::styled(
            format!("   ({more} resumen(es) más en cola)"),
            Style::default().fg(Color::Yellow),
        ));
    }
    frame.render_widget(
        Paragraph::new(Line::from(action_spans))
            .wrap(Wrap { trim: false })
            .block(
                Block::default()
                    .borders(Borders::TOP)
                    .border_style(Style::default().fg(color)),
            ),
        actions_area,
    );
}

fn render_permission_modal(frame: &mut Frame<'_>, app: &TuiApp) {
    let Some(req) = app.current_permission() else {
        return;
    };
    if vaimaca_protocol::is_question(&req.tool_name) {
        return render_question_modal(frame, app, req);
    }
    let area = centered_rect(80, 50, frame.area());
    frame.render_widget(Clear, area);
    let dim = Style::default().fg(Color::DarkGray);
    let bold = Style::default().add_modifier(Modifier::BOLD);
    let waiting = (chrono::Utc::now() - req.created_at).num_seconds().max(0);
    let mut lines: Vec<Line<'_>> = vec![
        Line::from(vec![
            Span::styled(format!("{} ", req.provider_id), bold),
            Span::raw("pide permiso en la tarea "),
            Span::styled(req.task_id.clone(), bold),
            Span::styled(format!(" · espera hace {}", short_wait(waiting)), dim),
        ]),
        Line::from(""),
        Line::from(Span::styled(
            format!("Herramienta: {}", req.tool_name),
            Style::default().fg(Color::Cyan),
        )),
    ];
    for l in req.what().lines() {
        lines.push(Line::from(Span::styled(
            format!("  {l}"),
            Style::default().fg(Color::Yellow),
        )));
    }
    if let Some(desc) = req.input.get("description").and_then(|v| v.as_str()) {
        lines.push(Line::from(Span::styled(format!("  ({desc})"), dim)));
    }
    let others = app.permission_queue.len().saturating_sub(1);
    lines.push(Line::from(""));
    if others > 0 {
        lines.push(Line::from(Span::styled(
            format!("Hay {others} pedido(s) más en espera."),
            dim,
        )));
    }
    lines.push(Line::from(Span::styled(
        "«Una vez» vale para el resto de esta tarea; «Siempre», para todo el proyecto. En Bash se recuerda cada comando base (sed, git diff…), salvo los peligrosos (rm, ssh, git push…), que quedan exactos.",
        dim,
    )));
    lines.push(Line::from(""));
    let needs_human = vaimaca_protocol::requires_human_answer(&req.tool_name, &req.input);
    if needs_human && vaimaca_mcp::permission_auto_approve().is_some() {
        lines.push(Line::from(vec![
            Span::styled(
                " ✋ Requiere su respuesta ",
                Style::default()
                    .fg(Color::Black)
                    .bg(Color::Red)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                " rm, ssh y git push no se aprueban solos.",
                Style::default().fg(Color::Red),
            ),
        ]));
        lines.push(Line::from(""));
    } else if let Some(auto) = vaimaca_mcp::permission_auto_approve() {
        let left = (auto.as_secs() as i64 - waiting).max(0);
        lines.push(Line::from(vec![
            Span::styled(
                format!(" ⏱ {left} s "),
                Style::default()
                    .fg(Color::Black)
                    .bg(if left <= 5 {
                        Color::Yellow
                    } else {
                        Color::Cyan
                    })
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                if left > 0 {
                    " Si no responde, se aprueba solo como «una vez». [n] lo deniega."
                } else {
                    " Aprobando automáticamente…"
                },
                Style::default().fg(Color::Cyan),
            ),
        ]));
        lines.push(Line::from(""));
    }
    lines.push(Line::from(Span::styled(
        "[y] Permitir una vez   [s] Permitir siempre   [n] Denegar   [Esc] Después ([w] lo vuelve a abrir)",
        bold,
    )));
    let modal = Paragraph::new(lines).wrap(Wrap { trim: false }).block(
        Block::default()
            .title(" 🔐 Permiso solicitado ")
            .borders(Borders::ALL)
            .border_style(Style::default().fg(Color::Magenta)),
    );
    frame.render_widget(modal, area);
}

/// `AskUserQuestion`: la pregunta actual con sus opciones y «Otro» para escribir.
fn render_question_modal(
    frame: &mut Frame<'_>,
    app: &TuiApp,
    req: &vaimaca_protocol::PermissionRequest,
) {
    let area = centered_rect(80, 70, frame.area());
    frame.render_widget(Clear, area);
    let dim = Style::default().fg(Color::DarkGray);
    let bold = Style::default().add_modifier(Modifier::BOLD);
    let qs = vaimaca_protocol::questions_of(&req.input);
    let fresh = crate::app::QuestionForm::new(req.id);
    let form = app
        .question_form
        .as_ref()
        .filter(|f| f.req_id == req.id)
        .unwrap_or(&fresh);
    let waiting = (chrono::Utc::now() - req.created_at).num_seconds().max(0);
    let mut lines: Vec<Line<'_>> = vec![Line::from(vec![
        Span::styled(format!("{} ", req.provider_id), bold),
        Span::raw("le pregunta en la tarea "),
        Span::styled(req.task_id.clone(), bold),
        Span::styled(format!(" · espera hace {}", short_wait(waiting)), dim),
    ])];
    if let Some(q) = qs.get(form.step) {
        lines.push(Line::from(""));
        let mut head = Vec::new();
        if qs.len() > 1 {
            head.push(Span::styled(
                format!("({}/{}) ", form.step + 1, qs.len()),
                dim,
            ));
        }
        if !q.header.is_empty() {
            head.push(Span::styled(
                format!(" {} ", q.header),
                Style::default().fg(Color::Black).bg(Color::Cyan),
            ));
            head.push(Span::raw(" "));
        }
        head.push(Span::styled(q.question.clone(), bold));
        lines.push(Line::from(head));
        if q.multi_select {
            lines.push(Line::from(Span::styled("  Puede elegir varias.", dim)));
        }
        lines.push(Line::from(""));
        let rows = q
            .options
            .iter()
            .map(|(l, d)| (l.clone(), d.clone()))
            .chain(std::iter::once((
                "Otro (escribir)".to_string(),
                String::new(),
            )));
        for (i, (label, desc)) in rows.enumerate() {
            let here = i == form.cursor;
            let mark = if q.multi_select {
                if form.checked.get(i).copied().unwrap_or(false) {
                    "[x] "
                } else {
                    "[ ] "
                }
            } else {
                ""
            };
            let style = if here {
                Style::default()
                    .fg(Color::Yellow)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default()
            };
            lines.push(Line::from(vec![
                Span::styled(if here { "❯ " } else { "  " }, style),
                Span::styled(format!("{}. {mark}{label}", i + 1), style),
            ]));
            if !desc.is_empty() {
                lines.push(Line::from(Span::styled(format!("      {desc}"), dim)));
            }
            if i == q.options.len() && (form.typing || !form.other.is_empty()) {
                lines.push(Line::from(vec![
                    Span::raw("      › "),
                    Span::styled(form.other.clone(), Style::default().fg(Color::Yellow)),
                    Span::styled(if form.typing { "▏" } else { "" }, bold),
                ]));
            }
        }
    }
    lines.push(Line::from(""));
    let others = app.permission_queue.len().saturating_sub(1);
    if others > 0 {
        lines.push(Line::from(Span::styled(
            format!("Hay {others} pedido(s) más en espera."),
            dim,
        )));
    }
    let multi = qs.get(form.step).is_some_and(|q| q.multi_select);
    lines.push(Line::from(Span::styled(
        if form.typing {
            "Escriba su respuesta · [Enter] Confirmar   [Esc] Dejar de escribir"
        } else if multi {
            "[↑↓] Mover   [Espacio/1-9] Marcar   [Enter] Confirmar   [n] No responder   [Esc] Después"
        } else {
            "[↑↓] Mover   [Enter/1-9] Elegir   [n] No responder   [Esc] Después ([w] la vuelve a abrir)"
        },
        bold,
    )));
    let modal = Paragraph::new(lines).wrap(Wrap { trim: false }).block(
        Block::default()
            .title(" ❓ Pregunta del agente ")
            .borders(Borders::ALL)
            .border_style(Style::default().fg(Color::Cyan)),
    );
    frame.render_widget(modal, area);
}

fn short_wait(secs: i64) -> String {
    if secs >= 60 {
        format!("{} min", secs / 60)
    } else {
        format!("{secs} s")
    }
}

pub(crate) fn wrapped_line_count(lines: &[Line<'_>], width: u16) -> u16 {
    let w = width.max(1) as usize;
    let total: usize = lines
        .iter()
        .map(|l| {
            let lw = l.width();
            if lw == 0 {
                1
            } else {
                lw.div_ceil(w)
            }
        })
        .sum();
    total.min(u16::MAX as usize) as u16
}

fn panel_border_style(focused: bool) -> Style {
    if focused {
        Style::default().fg(Color::Cyan)
    } else {
        Style::default().fg(Color::DarkGray)
    }
}

fn render_header(frame: &mut Frame<'_>, area: Rect, app: &TuiApp) {
    let ready_count = app
        .providers
        .iter()
        .filter(|p| matches!(p.state, ProviderState::Ready))
        .count();
    let awaiting = app
        .runs
        .iter()
        .filter(|r| r.task.status == TaskStatus::AwaitingApproval)
        .count();
    let agent_label = app.current_agent_name().unwrap_or("general");

    let text = format!(
        " VAIMACA CLI | {} ({}) | Ruteo: {} | Ready: {}/{} | HITL: {} | Agente: {} ({} disp.) | Cross-Review: {} ",
        app.project_name,
        app.base_branch,
        if app.routing_strategy.is_empty() { "-" } else { &app.routing_strategy },
        ready_count,
        app.providers.len(),
        awaiting,
        agent_label,
        app.agents.len(),
        if app.cross_review_enabled { "ON" } else { "OFF" },
    );
    let mut spans = vec![Span::styled(
        text,
        Style::default()
            .fg(Color::Cyan)
            .add_modifier(Modifier::BOLD),
    )];
    if !app.other_active.is_empty() {
        spans.push(Span::styled(
            format!(
                " ⚠ también corren tareas en: {} ",
                app.other_active.join(", ")
            ),
            Style::default().fg(Color::Yellow),
        ));
    }
    let mut block = Block::default().borders(Borders::ALL);
    if !app.workdir.is_empty() {
        block = block.title(Span::styled(
            format!(" {} ", app.workdir),
            Style::default().fg(Color::DarkGray),
        ));
    }
    let header = Paragraph::new(Line::from(spans)).block(block);
    frame.render_widget(header, area);
}

fn render_tasks_panel(frame: &mut Frame<'_>, area: Rect, app: &TuiApp) {
    let focused = app.active_panel == ActivePanel::Tasks;
    let depths = if app.dag_view {
        app.dag_depths()
    } else {
        Default::default()
    };
    let items: Vec<ListItem<'_>> = if app.runs.is_empty() {
        vec![ListItem::new(Line::from(Span::styled(
            "  (Sin tareas aún — pulsa `n` para crear y lanzar una tarea)",
            Style::default().fg(Color::DarkGray),
        )))]
    } else {
        app.runs
            .iter()
            .enumerate()
            .map(|(idx, r)| {
                let (icon, color) = match r.task.status {
                    TaskStatus::Running | TaskStatus::Verifying | TaskStatus::CrossReview => {
                        ("●", Color::Yellow)
                    }
                    TaskStatus::AwaitingApproval => ("⚑", Color::Magenta),
                    TaskStatus::Merged => ("✓", Color::Green),
                    TaskStatus::Blocked | TaskStatus::Failed => ("✗", Color::Red),
                    TaskStatus::Pending | TaskStatus::Ready | TaskStatus::Cancelled => {
                        ("○", Color::DarkGray)
                    }
                };
                let prov = r.task.last_provider.as_deref().unwrap_or("-");
                let agent_tag = r
                    .task
                    .spec
                    .agent_name
                    .as_deref()
                    .map(|a| format!(" @{a}"))
                    .unwrap_or_default();
                let rev = match &r.last_review {
                    Some(rv) if rv.approved => " [CR:OK]",
                    Some(_) => " [CR:FIX]",
                    None => "",
                };
                let (indent, deps) = if app.dag_view {
                    let d = depths.get(&r.task.spec.id).copied().unwrap_or(0);
                    let indent = if d == 0 {
                        String::new()
                    } else {
                        format!("{}└ ", "  ".repeat(d - 1))
                    };
                    let deps = if r.task.spec.depends_on.is_empty() {
                        String::new()
                    } else {
                        format!(" ← {}", r.task.spec.depends_on.join(","))
                    };
                    (indent, deps)
                } else {
                    (String::new(), String::new())
                };
                let line = Line::from(vec![
                    Span::styled(format!("{icon} "), Style::default().fg(color)),
                    Span::raw(indent),
                    Span::styled(
                        format!("{:<18} ", r.task.spec.id),
                        Style::default().add_modifier(Modifier::BOLD),
                    ),
                    Span::raw(format!(
                        "{:<10} t:{} h:{}{}{} ",
                        prov, r.task.turns_used, r.handoff_count, agent_tag, rev
                    )),
                    Span::styled(
                        r.task.spec.title.chars().take(28).collect::<String>(),
                        Style::default().fg(Color::Gray),
                    ),
                    Span::styled(deps, Style::default().fg(Color::Cyan)),
                ]);
                let item = ListItem::new(line);
                if idx == app.selected_task {
                    item.style(
                        Style::default()
                            .bg(Color::DarkGray)
                            .fg(Color::White)
                            .add_modifier(Modifier::BOLD),
                    )
                } else {
                    item
                }
            })
            .collect()
    };

    let list = List::new(items).block(
        Block::default()
            .title(format!(
                " Tareas ({}){} ",
                app.runs.len(),
                if app.dag_view { " · vista DAG" } else { "" }
            ))
            .borders(Borders::ALL)
            .border_style(panel_border_style(focused)),
    );
    frame.render_widget(list, area);
}

fn render_providers_panel(frame: &mut Frame<'_>, area: Rect, app: &TuiApp) {
    let focused = app.active_panel == ActivePanel::Providers;
    let now = Utc::now();

    let items: Vec<ListItem<'_>> = if app.providers.is_empty() {
        vec![ListItem::new(Line::from(Span::styled(
            "  (Sin proveedores configurados — ejecuta `vaimaca init`)",
            Style::default().fg(Color::DarkGray),
        )))]
    } else {
        app.providers
            .iter()
            .map(|p| {
                let (badge, color) = match &p.state {
                    ProviderState::Ready => ("● READY".to_string(), Color::Green),
                    ProviderState::Busy { task_id, .. } => {
                        (format!("◐ BUSY({task_id})"), Color::Yellow)
                    }
                    ProviderState::Cooldown { until, .. } => {
                        let rem = (*until - now).num_minutes().max(0);
                        (
                            format!(
                                "⏱ vuelve {} ({}h{:02}m)",
                                until.with_timezone(&chrono::Local).format("%H:%M"),
                                rem / 60,
                                rem % 60
                            ),
                            Color::Red,
                        )
                    }
                    ProviderState::Degraded { .. } => ("▲ DEGRADED".to_string(), Color::LightRed),
                    ProviderState::Disabled { .. } => ("○ DISABLED".to_string(), Color::DarkGray),
                };
                let roles = p
                    .roles
                    .iter()
                    .take(3)
                    .map(|r| r.to_string())
                    .collect::<Vec<_>>()
                    .join(",");
                let tier_color = match p.tier.as_str() {
                    "free" | "local" => Color::Green,
                    "pro" => Color::Yellow,
                    _ => Color::LightRed,
                };
                let budget = p
                    .budget
                    .map(|(used, max, h)| format!(" b={used}/{max}@{h}h"))
                    .unwrap_or_default();
                ListItem::new(Line::from(vec![
                    Span::styled(
                        format!("{:<15} ", p.id),
                        Style::default().add_modifier(Modifier::BOLD),
                    ),
                    Span::styled(
                        format!(
                            "{:<5} ",
                            if p.tier.is_empty() {
                                "-"
                            } else {
                                p.tier.as_str()
                            }
                        ),
                        Style::default().fg(tier_color),
                    ),
                    Span::styled(format!("{:<9} ", badge), Style::default().fg(color)),
                    Span::styled(
                        format!(
                            "24h={}{} p={} q={} [{}]",
                            p.window_turns, budget, p.priority, p.quota_hits, roles
                        ),
                        Style::default().fg(Color::Gray),
                    ),
                ]))
            })
            .collect()
    };

    let list = List::new(items).block(
        Block::default()
            .title({
                let total: u64 = app.providers.iter().map(|p| p.window_turns).sum();
                let free: u64 = app
                    .providers
                    .iter()
                    .filter(|p| p.tier == "free" || p.tier == "local")
                    .map(|p| p.window_turns)
                    .sum();
                let pct = (free * 100).checked_div(total).unwrap_or(0);
                format!(
                    " Proveedores y Cuotas ({}) · 24h: {total} turnos, {pct}% gratis ",
                    app.providers.len()
                )
            })
            .borders(Borders::ALL)
            .border_style(panel_border_style(focused)),
    );
    frame.render_widget(list, area);
}

fn render_logs_or_board_panel(frame: &mut Frame<'_>, area: Rect, app: &TuiApp) {
    let focused = app.active_panel == ActivePanel::Logs;
    if app.show_blackboard {
        let lines: Vec<Line<'_>> = if app.board.is_empty() {
            vec![Line::from(Span::styled(
                "(Blackboard MCP vacío — los agentes publican contratos aquí)",
                Style::default().fg(Color::DarkGray),
            ))]
        } else {
            app.board
                .iter()
                .map(|b| {
                    Line::from(vec![
                        Span::styled(
                            format!("{} ", b.key),
                            Style::default()
                                .fg(Color::Cyan)
                                .add_modifier(Modifier::BOLD),
                        ),
                        Span::styled(
                            format!("[{}] ", b.author_provider),
                            Style::default().fg(Color::Yellow),
                        ),
                        Span::raw(b.content.clone()),
                    ])
                })
                .collect()
        };
        let p = Paragraph::new(lines).wrap(Wrap { trim: true }).block(
            Block::default()
                .title(format!(" Blackboard MCP ({}) [b:Logs] ", app.board.len()))
                .borders(Borders::ALL)
                .border_style(panel_border_style(focused)),
        );
        frame.render_widget(p, area);
    } else {
        let max_lines = area.height.saturating_sub(2) as usize;
        let skip = app.logs.len().saturating_sub(max_lines);
        let lines: Vec<Line<'_>> = app
            .logs
            .iter()
            .skip(skip)
            .map(|l| Line::from(l.as_str()))
            .collect();
        let p = Paragraph::new(lines).wrap(Wrap { trim: false }).block(
            Block::default()
                .title(" Live Stream de Logs [b:Blackboard] ")
                .borders(Borders::ALL)
                .border_style(panel_border_style(focused)),
        );
        frame.render_widget(p, area);
    }
}

/// El Blackboard en una columna angosta (Pixel HQ, debajo del watchdog): la nota más nueva
/// arriba, con quién la dejó y para qué tarea.
pub(crate) fn render_board_compact(frame: &mut Frame<'_>, area: Rect, app: &TuiApp) {
    let dim = Style::default().fg(Color::DarkGray);
    let mut entries: Vec<_> = app.board.iter().collect();
    entries.sort_by_key(|e| std::cmp::Reverse(e.updated_at));
    let lines: Vec<Line<'_>> = if entries.is_empty() {
        vec![Line::from(Span::styled(
            "(vacío: acá aparecen los contratos, resultados y bloqueos que dejan los agentes)",
            dim,
        ))]
    } else {
        entries
            .iter()
            .flat_map(|b| {
                let hora = b
                    .updated_at
                    .with_timezone(&chrono::Local)
                    .format("%H:%M")
                    .to_string();
                [
                    Line::from(Span::styled(
                        b.key.clone(),
                        Style::default()
                            .fg(Color::Cyan)
                            .add_modifier(Modifier::BOLD),
                    )),
                    Line::from(Span::styled(
                        format!("{hora} · {} · {}", b.author_provider, b.task_id),
                        Style::default().fg(Color::Yellow),
                    )),
                    Line::from(b.content.chars().take(280).collect::<String>()),
                    Line::from(""),
                ]
            })
            .collect()
    };
    let p = Paragraph::new(lines).wrap(Wrap { trim: true }).block(
        Block::default()
            .title(format!(" 📋 Blackboard ({}) ", app.board.len()))
            .borders(Borders::ALL)
            .border_style(Style::default().fg(Color::Cyan)),
    );
    frame.render_widget(p, area);
}

fn render_diff_panel(frame: &mut Frame<'_>, area: Rect, app: &mut TuiApp) {
    let focused = app.active_panel == ActivePanel::Diff || app.diff_fullscreen;
    let mut lines: Vec<Line<'_>> = Vec::new();

    if let Some(run) = app.current_run() {
        lines.push(Line::from(vec![
            Span::styled("Tarea: ", Style::default().fg(Color::Cyan)),
            Span::styled(
                run.task.spec.id.clone(),
                Style::default().add_modifier(Modifier::BOLD),
            ),
            Span::raw(format!("  ({:?})", run.task.status)),
        ]));
        lines.push(Line::from(vec![
            Span::styled("Rama: ", Style::default().fg(Color::Cyan)),
            Span::raw(format!("{} -> {}", run.task.branch, run.base_branch)),
        ]));
        if let Some(agent) = &run.task.spec.agent_name {
            lines.push(Line::from(vec![
                Span::styled("Agente: ", Style::default().fg(Color::Cyan)),
                Span::styled(agent.clone(), Style::default().fg(Color::Green)),
            ]));
        }
        if let Some(rev) = &run.last_review {
            let color = if rev.approved {
                Color::Green
            } else {
                Color::Red
            };
            lines.push(Line::from(vec![
                Span::styled("Cross-Review: ", Style::default().fg(Color::Cyan)),
                Span::styled(
                    format!(
                        "{} ({}) — {}",
                        if rev.approved {
                            "APROBADO"
                        } else {
                            "RECHAZADO"
                        },
                        rev.reviewer_provider,
                        rev.summary
                    ),
                    Style::default().fg(color),
                ),
            ]));
        }
        if let Some(reason) = &run.stop_reason {
            lines.push(Line::from(vec![
                Span::styled("Nota: ", Style::default().fg(Color::Yellow)),
                Span::raw(reason.clone()),
            ]));
        }
        if let Some(c) = run.task.spec.complexity {
            lines.push(Line::from(vec![
                Span::styled("Complejidad: ", Style::default().fg(Color::Cyan)),
                Span::raw(c.to_string()),
            ]));
        }
        for r in &run.task.routing_log {
            lines.push(Line::from(vec![
                Span::styled("Ruteo: ", Style::default().fg(Color::Cyan)),
                Span::styled(r.clone(), Style::default().fg(Color::DarkGray)),
            ]));
        }
        if let Some(resp) = run
            .last_response
            .as_deref()
            .filter(|s| !s.trim().is_empty())
        {
            lines.push(Line::from(""));
            lines.push(Line::from(Span::styled(
                "━━ Respuesta del agente ━━",
                Style::default()
                    .fg(Color::Cyan)
                    .add_modifier(Modifier::BOLD),
            )));
            lines.extend(crate::response::format_response(resp));
        }
        lines.push(Line::from(""));
    }

    for l in app.selected_diff.lines() {
        let color = if l.starts_with('+') {
            Color::Green
        } else if l.starts_with('-') {
            Color::Red
        } else {
            Color::Gray
        };
        lines.push(Line::from(Span::styled(
            l.to_string(),
            Style::default().fg(color),
        )));
    }

    let inner_width = area.width.saturating_sub(2).max(1);
    let inner_height = area.height.saturating_sub(2).max(1);

    let total_lines = wrapped_line_count(&lines, inner_width);
    let paragraph = Paragraph::new(lines).wrap(Wrap { trim: false });
    let max_scroll = total_lines.saturating_sub(inner_height);
    app.detail_max_scroll = max_scroll;
    app.detail_page_size = inner_height.saturating_sub(2).max(5);
    app.detail_scroll = app.detail_scroll.min(max_scroll);

    let zoom_label = if app.diff_fullscreen {
        "z:Volver"
    } else {
        "z:Ampliar"
    };
    let title = if max_scroll > 0 {
        let first_line = app.detail_scroll + 1;
        let last_line = app
            .detail_scroll
            .saturating_add(inner_height)
            .min(total_lines);
        format!(
            " Respuesta / Diff [L{first_line}-{last_line}/{total_lines} | Rueda/PgUp/PgDn/↑↓ | {zoom_label}] "
        )
    } else {
        format!(" Respuesta / Diff y HITL [{zoom_label} | m:Merge | x:Descartar] ")
    };

    let widget = paragraph.scroll((app.detail_scroll, 0)).block(
        Block::default()
            .title(title)
            .borders(Borders::ALL)
            .border_style(panel_border_style(focused)),
    );
    frame.render_widget(widget, area);

    if max_scroll > 0 {
        let mut sb_state = ScrollbarState::new(max_scroll as usize + 1)
            .position(app.detail_scroll as usize)
            .viewport_content_length(inner_height as usize);
        let scrollbar = Scrollbar::new(ScrollbarOrientation::VerticalRight)
            .begin_symbol(Some("▲"))
            .end_symbol(Some("▼"))
            .thumb_style(Style::default().fg(Color::Cyan));
        frame.render_stateful_widget(
            scrollbar,
            area.inner(Margin {
                vertical: 1,
                horizontal: 0,
            }),
            &mut sb_state,
        );
    }
}

fn footer_keys(app: &TuiApp) -> String {
    let nav_hint = if app.processes_view {
        "[↑/↓] Elegir · [t] Cancelar · [l] Relevar · [r] Relanzar · [v/Esc] Volver"
    } else if app.pixel_view {
        "[←/→] Estación · [↑/↓/PgUp/PgDn/Rueda] Log · [p/Esc] Dashboard"
    } else if app.active_panel == ActivePanel::Diff || app.diff_fullscreen {
        "[↑/↓/PgUp/PgDn/Rueda] Scroll"
    } else {
        "[↑/↓] Tarea · [PgUp/PgDn/Rueda] Scroll"
    };
    let pending = app.permission_queue.len();
    let permits = if pending > 0 {
        format!("🔐 {pending} permiso(s) esperan [w] · ")
    } else {
        String::new()
    };
    format!(
        "{permits}{nav_hint} · [o] Monitor · [y] Dar OK · [p] Pixel HQ · [z] Ampliar · [d] DAG · [v] Procesos · [e] Exportar · [n] Nueva · [s] Swarm · [S] Reanudar · [r] Relanzar · [t] Cancelar · [l] Relevar · [a] Agente · [m] Merge · [x] Descartar · [q] Salir"
    )
}

/// Alto del pie para el ancho dado: estado + teclas envueltas (máx. 3 renglones) + bordes.
pub(crate) fn footer_height(app: &TuiApp, width: u16) -> u16 {
    let w = width.saturating_sub(2).max(1) as usize;
    let keys = Line::from(footer_keys(app)).width().div_ceil(w).clamp(1, 3) as u16;
    keys + 1 + 2
}

fn render_footer(frame: &mut Frame<'_>, area: Rect, app: &TuiApp) {
    let status = Line::from(vec![
        Span::styled("● ", Style::default().fg(Color::Cyan)),
        Span::styled(
            app.status_message.clone(),
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        ),
    ]);
    let keys = Line::from(Span::styled(
        footer_keys(app),
        Style::default().fg(Color::Gray),
    ));
    let footer = Paragraph::new(vec![status, keys])
        .wrap(Wrap { trim: true })
        .block(Block::default().borders(Borders::ALL));
    frame.render_widget(footer, area);
}

fn render_swarm_modal(frame: &mut Frame<'_>, app: &TuiApp) {
    let area = centered_rect(76, 30, frame.area());
    frame.render_widget(Clear, area);
    let body = format!(
        "Escriba un objetivo o la ruta de un plan (.md). El orquestador aplica el flujo del\n\
         proyecto con sus {} agentes y le muestra el plan antes de ejecutar (Cross-Review={}):\n\n\
         > {}_\n\n\
         [Enter] Planificar (vista previa)   [Esc] Cancelar   ·   [S] fuera de aquí: reanudar el último plan",
        app.agents.len(),
        if app.cross_review_enabled {
            "ON"
        } else {
            "OFF"
        },
        app.prompt_buffer
    );
    let modal = Paragraph::new(body)
        .wrap(Wrap { trim: false })
        .style(Style::default().fg(Color::White))
        .block(
            Block::default()
                .title(" Swarm · orquestador de Vaimaca ")
                .borders(Borders::ALL)
                .border_style(Style::default().fg(Color::Magenta)),
        );
    frame.render_widget(modal, area);
}

fn render_new_task_modal(frame: &mut Frame<'_>, app: &TuiApp) {
    let area = centered_rect(72, 28, frame.area());
    frame.render_widget(Clear, area);
    let agent_label = app.current_agent_name().unwrap_or("ninguno (general)");
    let body = format!(
        "Agente: {}  |  Cross-Review: {}\nEscribe el objetivo o consulta:\n\n> {}_\n\n[Enter] Lanzar en worktree aislado   [Esc] Cancelar",
        agent_label,
        if app.cross_review_enabled { "ON" } else { "OFF" },
        app.prompt_buffer
    );
    let modal = Paragraph::new(body)
        .wrap(Wrap { trim: false })
        .style(Style::default().fg(Color::White))
        .block(
            Block::default()
                .title(" Nueva Tarea Vaimaca ")
                .borders(Borders::ALL)
                .border_style(Style::default().fg(Color::Cyan)),
        );
    frame.render_widget(modal, area);
}

fn render_resume_modal(frame: &mut Frame<'_>, app: &TuiApp) {
    let Some(sel) = &app.resume_selection else {
        return;
    };
    let area = centered_rect(84, 60, frame.area());
    frame.render_widget(Clear, area);
    let dim = Style::default().fg(Color::DarkGray);
    let mut lines: Vec<Line<'_>> = Vec::new();
    if !sel.work.items.is_empty() {
        lines.push(Line::from(
            "Quedó trabajo sin terminar de una sesión anterior. ¿Qué continúo?",
        ));
        lines.push(Line::from(""));
    }
    let now = chrono::Utc::now();
    for (i, (item, on)) in sel.work.items.iter().zip(&sel.selected).enumerate() {
        let days = (now - item.last_activity).num_days();
        let when = match days {
            0 => "hoy".to_string(),
            1 => "ayer".to_string(),
            d => format!("hace {d} días"),
        };
        lines.push(Line::from(vec![
            Span::styled(
                format!(
                    "  [{}] {}. {}",
                    if *on { "x" } else { " " },
                    i + 1,
                    item.label
                ),
                Style::default().fg(if *on { Color::Green } else { Color::Gray }),
            ),
            Span::styled(format!(" · {when}"), dim),
        ]));
    }
    if !sel.work.running_elsewhere.is_empty() {
        lines.push(Line::from(""));
        lines.push(Line::from(Span::styled(
            format!(
                "En curso en otra ventana de Vaimaca (no se tocan): {}",
                sel.work.running_elsewhere.join(", ")
            ),
            Style::default().fg(Color::Yellow),
        )));
    }
    if !sel.work.awaiting_merge.is_empty() {
        lines.push(Line::from(Span::styled(
            format!(
                "Esperan su merge ([m]): {}",
                sel.work.awaiting_merge.join(", ")
            ),
            dim,
        )));
    }
    lines.push(Line::from(""));
    lines.push(Line::from(Span::styled(
        "Los planes se reanudan (saltean lo mergeado) y las tareas siguen en su mismo worktree: nada se duplica.",
        dim,
    )));
    lines.push(Line::from(""));
    lines.push(Line::from(Span::styled(
        "[1-9] Marcar/desmarcar   [Enter] Continuar lo marcado   [v] Ver el monitor   [Esc] Ahora no",
        Style::default().add_modifier(Modifier::BOLD),
    )));
    let modal = Paragraph::new(lines).wrap(Wrap { trim: false }).block(
        Block::default()
            .title(" Trabajo pendiente ")
            .borders(Borders::ALL)
            .border_style(Style::default().fg(Color::Yellow)),
    );
    frame.render_widget(modal, area);
}

fn render_ok_modal(frame: &mut Frame<'_>, app: &TuiApp) {
    let Some(sel) = &app.ok_selection else {
        return;
    };
    let area = centered_rect(80, 50, frame.area());
    frame.render_widget(Clear, area);
    let mut lines: Vec<Line<'_>> = vec![
        Line::from(format!("`{}` necesita su OK para:", sel.task_id)),
        Line::from(""),
    ];
    for (i, (on, item)) in sel.items.iter().enumerate() {
        lines.push(Line::from(Span::styled(
            format!("  [{}] {}. {item}", if *on { "x" } else { " " }, i + 1),
            Style::default().fg(if *on { Color::Green } else { Color::DarkGray }),
        )));
    }
    lines.push(Line::from(""));
    lines.push(Line::from(Span::styled(
        "Lo marcado lo ejecuta una tarea nueva con permisos completos (shell, git push), \
         en su propio worktree y con el mismo agente.",
        Style::default().fg(Color::Yellow),
    )));
    lines.push(Line::from(""));
    lines.push(Line::from(Span::styled(
        "[1-9] Marcar/desmarcar   [Enter] Dar OK y ejecutar   [Esc] Cancelar",
        Style::default().add_modifier(Modifier::BOLD),
    )));
    let modal = Paragraph::new(lines).wrap(Wrap { trim: false }).block(
        Block::default()
            .title(" Dar OK ")
            .borders(Borders::ALL)
            .border_style(Style::default().fg(Color::Magenta)),
    );
    frame.render_widget(modal, area);
}

fn render_swarm_confirm_modal(frame: &mut Frame<'_>, app: &TuiApp) {
    let Some(p) = &app.swarm_preview else {
        return;
    };
    let area = centered_rect(92, 90, frame.area());
    frame.render_widget(Clear, area);
    let outer = Block::default()
        .title(if app.swarm_resume {
            " Swarm · reanudar plan "
        } else {
            " Swarm · vista previa "
        })
        .borders(Borders::ALL)
        .border_style(Style::default().fg(Color::Magenta));
    let inner = outer.inner(area);
    frame.render_widget(outer, area);

    // Abajo, siempre visibles: la decisión de auto-merge y las teclas.
    let parts = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Min(3), Constraint::Length(4)])
        .split(inner);
    let (body_area, actions_area) = (parts[0], parts[1]);

    let dim = Style::default().fg(Color::DarkGray);
    let mut lines: Vec<Line<'_>> = Vec::new();
    let head = |t: &str| {
        Line::from(Span::styled(
            t.to_string(),
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        ))
    };
    lines.push(head(if app.swarm_resume {
        "Reanudar plan"
    } else {
        "Plan"
    }));
    lines.push(Line::from(Span::styled(
        format!("  {}", p.title),
        Style::default().add_modifier(Modifier::BOLD),
    )));
    lines.push(Line::from(Span::styled(
        format!("  {}", p.plan_path.display()),
        dim,
    )));
    lines.push(Line::from(""));
    lines.push(head("Flujo de trabajo"));
    for l in p.workflow.lines() {
        lines.push(Line::from(format!("  {}", l.trim_start())));
    }
    if !p.gates.is_empty() {
        lines.push(Line::from(""));
        lines.push(head("Agregado por el orquestador"));
        for g in &p.gates {
            lines.push(Line::from(format!("  {g}")));
        }
    }
    lines.push(Line::from(""));
    lines.push(head(&format!("Tareas ({})", p.plan.tasks.len())));
    for (i, t) in p.plan.tasks.iter().enumerate() {
        let who = t
            .agent_name
            .clone()
            .map(|a| format!("@{a}"))
            .unwrap_or_else(|| t.role.to_string());
        lines.push(Line::from(vec![
            Span::styled(format!("  {:>2}. ", i + 1), dim),
            Span::styled(t.id.clone(), Style::default().add_modifier(Modifier::BOLD)),
            Span::styled(format!("  {who}"), Style::default().fg(Color::Green)),
        ]));
        lines.push(Line::from(Span::styled(
            format!("      {}", t.title),
            Style::default().fg(Color::Gray),
        )));
        if !t.depends_on.is_empty() {
            lines.push(Line::from(vec![
                Span::styled("      espera a: ", dim),
                Span::styled(t.depends_on.join(", "), Style::default().fg(Color::Cyan)),
            ]));
        }
    }

    // Cuerpo desplazable.
    let total = wrapped_line_count(&lines, body_area.width.saturating_sub(1));
    let max_scroll = total.saturating_sub(body_area.height);
    app.swarm_max_scroll.set(max_scroll);
    app.swarm_page
        .set(body_area.height.saturating_sub(2).max(1));
    let scroll = app.swarm_scroll.min(max_scroll);
    let text_area = Rect {
        width: body_area.width.saturating_sub(1),
        ..body_area
    };
    frame.render_widget(
        Paragraph::new(lines)
            .wrap(Wrap { trim: false })
            .scroll((scroll, 0)),
        text_area,
    );
    if max_scroll > 0 {
        let mut sb = ScrollbarState::new(max_scroll as usize + 1)
            .position(scroll as usize)
            .viewport_content_length(body_area.height as usize);
        frame.render_stateful_widget(
            Scrollbar::new(ScrollbarOrientation::VerticalRight)
                .begin_symbol(Some("▲"))
                .end_symbol(Some("▼"))
                .thumb_style(Style::default().fg(Color::Magenta)),
            body_area,
            &mut sb,
        );
    }

    let am = if app.swarm_auto_merge {
        Span::styled(
            "SÍ: cada tarea se mergea a la rama base al terminar",
            Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
        )
    } else {
        Span::styled(
            "NO: usted aprueba cada tarea con [m]",
            Style::default().fg(Color::Green),
        )
    };
    let key = |k: &str, label: &str, color: Color| {
        vec![
            Span::styled(
                format!(" {k} "),
                Style::default()
                    .fg(Color::Black)
                    .bg(color)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::raw(format!(" {label}   ")),
        ]
    };
    let mut keys: Vec<Span<'_>> = Vec::new();
    keys.extend(key("Enter", "Ejecutar", Color::Green));
    keys.extend(key("a", "Auto-merge sí/no", Color::Yellow));
    keys.extend(key("Esc", "Guardar sin ejecutar", Color::Gray));
    let scroll_hint = if max_scroll > 0 {
        format!(
            "↑↓/PgUp/PgDn/Rueda: desplazar · {}%",
            (u32::from(scroll) * 100 / u32::from(max_scroll.max(1))).min(100)
        )
    } else {
        String::new()
    };
    let actions = Paragraph::new(vec![
        Line::from(vec![
            Span::styled(
                "Auto-merge: ",
                Style::default().add_modifier(Modifier::BOLD),
            ),
            am,
            Span::styled(format!("   {scroll_hint}"), dim),
        ]),
        Line::from(""),
        Line::from(keys),
    ])
    .wrap(Wrap { trim: false })
    .block(
        Block::default()
            .borders(Borders::TOP)
            .border_style(Style::default().fg(Color::Magenta)),
    );
    frame.render_widget(actions, actions_area);
}

fn centered_rect(percent_x: u16, percent_y: u16, r: Rect) -> Rect {
    let vertical = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Percentage((100 - percent_y) / 2),
            Constraint::Percentage(percent_y),
            Constraint::Percentage((100 - percent_y) / 2),
        ])
        .split(r);

    Layout::default()
        .direction(Direction::Horizontal)
        .constraints([
            Constraint::Percentage((100 - percent_x) / 2),
            Constraint::Percentage(percent_x),
            Constraint::Percentage((100 - percent_x) / 2),
        ])
        .split(vertical[1])[1]
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::backend::TestBackend;
    use ratatui::Terminal;
    use vaimaca_core::ProjectAgentSummary;
    use vaimaca_daemon::ProviderStatusSnapshot;
    use vaimaca_protocol::{AgentRole, ProviderKind};

    #[test]
    fn renders_full_dashboard_and_modal_without_panicking() {
        let backend = TestBackend::new(120, 36);
        let mut terminal = Terminal::new(backend).unwrap();

        let mut app = TuiApp::new("vaimaca-cli", "main");
        app.providers.push(ProviderStatusSnapshot {
            id: "claude_pro".into(),
            kind: ProviderKind::ClaudeCodeCli,
            priority: 10,
            roles: vec![AgentRole::Architect, AgentRole::Implementer],
            state: ProviderState::Ready,
            turns_completed: 3,
            quota_hits: 0,
            tier: "pro".into(),
            window_turns: 0,
            budget: None,
        });
        app.agents.push(ProjectAgentSummary {
            name: "acme-architect".into(),
            description: "Arquitecto".into(),
            model_hint: Some("opus".into()),
            source_path: ".claude/agents/acme-architect.md".into(),
        });
        app.cycle_agent();

        app.selected_diff = (1..=60)
            .map(|i| format!("+ línea larga de respuesta/diff #{i}"))
            .collect::<Vec<_>>()
            .join("\n");

        terminal.draw(|f| render_app(f, &mut app)).unwrap();
        assert!(app.detail_max_scroll > 0);
        app.scroll_detail_down(10);
        assert_eq!(app.detail_scroll, 10);
        app.toggle_diff_fullscreen();
        terminal.draw(|f| render_app(f, &mut app)).unwrap();
        app.toggle_diff_fullscreen();

        app.open_new_task_modal();
        app.prompt_buffer.push_str("Implementar API REST");
        app.cycle_panel();
        app.toggle_blackboard();
        terminal.draw(|f| render_app(f, &mut app)).unwrap();

        let buf = terminal.backend().buffer();
        let content: String = buf.content().iter().map(|c| c.symbol()).collect();
        assert!(content.contains("VAIMACA CLI"));
        assert!(content.contains("acme-architect"));
        assert!(content.contains("Nueva Tarea Vaimaca"));
    }

    #[test]
    fn dag_view_orders_by_dependencies_and_shows_quota_title() {
        use chrono::Utc;
        use vaimaca_daemon::PersistedRun;
        use vaimaca_protocol::{TaskRecord, TaskSpec};

        let run = |id: &str, deps: &[&str]| PersistedRun {
            task: TaskRecord::new(TaskSpec {
                id: id.into(),
                title: id.into(),
                goal: id.into(),
                depends_on: deps.iter().map(|d| d.to_string()).collect(),
                ..Default::default()
            }),
            base_branch: "main".into(),
            use_worktree: true,
            last_summary: None,
            last_response: None,
            last_verification: None,
            last_review: None,
            handoff_count: 0,
            stop_reason: None,
            updated_at: Utc::now(),
        };
        let mut app = TuiApp::new("p", "main");
        app.runs = vec![
            run("review", &["back", "front"]),
            run("front", &["db"]),
            run("db", &[]),
            run("back", &["db"]),
        ];
        app.providers.push(ProviderStatusSnapshot {
            id: "groq_free".into(),
            kind: ProviderKind::OpenaiCompatibleApi,
            priority: 4,
            roles: vec![AgentRole::HandoffSummarizer],
            state: ProviderState::Ready,
            turns_completed: 0,
            quota_hits: 0,
            tier: "free".into(),
            window_turns: 3,
            budget: None,
        });
        app.providers.push(ProviderStatusSnapshot {
            id: "claude".into(),
            kind: ProviderKind::ClaudeCodeCli,
            priority: 10,
            roles: vec![AgentRole::Implementer],
            state: ProviderState::Ready,
            turns_completed: 0,
            quota_hits: 0,
            tier: "pro".into(),
            window_turns: 1,
            budget: Some((1, 20, 5)),
        });
        app.selected_task = 0; // "review"
        app.toggle_dag_view();
        let order: Vec<_> = app.runs.iter().map(|r| r.task.spec.id.as_str()).collect();
        assert_eq!(order, vec!["db", "back", "front", "review"]);
        assert_eq!(app.current_run().unwrap().task.spec.id, "review");
        assert_eq!(app.dag_depths()["review"], 2);

        let mut terminal = Terminal::new(TestBackend::new(140, 36)).unwrap();
        terminal.draw(|f| render_app(f, &mut app)).unwrap();
        let content: String = terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|c| c.symbol())
            .collect();
        assert!(content.contains("vista DAG"));
        assert!(content.contains("75% gratis"));
        let rows: Vec<String> = content
            .chars()
            .collect::<Vec<_>>()
            .chunks(140)
            .map(|c| c.iter().collect())
            .collect();
        let claude_row = rows
            .iter()
            .find(|r| r.contains("claude "))
            .cloned()
            .unwrap_or_default();
        assert!(claude_row.contains("b=1/20@5h"), "{claude_row}");
    }

    #[test]
    fn swarm_preview_shows_workflow_gates_tasks_and_auto_merge_off() {
        use vaimaca_daemon::{DagPlanFile, SwarmPreview};
        use vaimaca_protocol::TaskSpec;
        let mut app = TuiApp::new("mi_repo", "main");
        let plan = DagPlanFile {
            goal: "Permisos por rol".into(),
            base_branch: Some("main".into()),
            tasks: vec![
                TaskSpec {
                    id: "back".into(),
                    title: "API de roles".into(),
                    agent_name: Some("acme-backend".into()),
                    ..Default::default()
                },
                TaskSpec {
                    id: "back-revision".into(),
                    title: "Revisión de back".into(),
                    role: AgentRole::Reviewer,
                    depends_on: vec!["back".into()],
                    agent_name: Some("acme-abogado-del-diablo".into()),
                    ..Default::default()
                },
            ],
        };
        app.open_swarm_preview(
            SwarmPreview {
                title: "Permisos por rol".into(),
                plan,
                plan_path: ".vaimaca/plans/plan-1.toml".into(),
                workflow: "Flujo: documentos del proyecto (AGENTS.md)\n  revisión: acme-abogado-del-diablo".into(),
                gates: vec!["+ `back-revision`: revisión de `back`".into()],
            },
            false,
        );
        assert!(!app.swarm_auto_merge);
        let mut t = Terminal::new(TestBackend::new(140, 44)).unwrap();
        t.draw(|f| render_app(f, &mut app)).unwrap();
        let screen: String = t
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|c| c.symbol())
            .collect();
        for s in [
            "vista previa",
            "AGENTS.md",
            "back-revision",
            "@acme-abogado-del-diablo",
            "espera a: back",
            "Auto-merge: NO",
            "Enter  Ejecutar",
        ] {
            assert!(screen.contains(s), "falta {s}");
        }
        app.swarm_auto_merge = true;
        t.draw(|f| render_app(f, &mut app)).unwrap();
        let screen: String = t
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|c| c.symbol())
            .collect();
        assert!(screen.contains("Auto-merge: SÍ"));
    }

    #[test]
    fn long_swarm_preview_keeps_actions_visible_and_scrolls() {
        use vaimaca_daemon::{DagPlanFile, SwarmPreview};
        use vaimaca_protocol::TaskSpec;
        let mut app = TuiApp::new("p", "main");
        let tasks = (0..30)
            .map(|i| TaskSpec {
                id: format!("tarea-{i}"),
                title: format!("Título {i}"),
                depends_on: if i > 0 {
                    vec![format!("tarea-{}", i - 1)]
                } else {
                    vec![]
                },
                ..Default::default()
            })
            .collect();
        app.open_swarm_preview(
            SwarmPreview {
                title: "Largo".into(),
                plan: DagPlanFile {
                    goal: "x".into(),
                    base_branch: None,
                    tasks,
                },
                plan_path: "plan.toml".into(),
                workflow: "Flujo".into(),
                gates: vec![],
            },
            false,
        );
        let mut t = Terminal::new(TestBackend::new(100, 30)).unwrap();
        let screen = |t: &Terminal<TestBackend>| -> String {
            t.backend()
                .buffer()
                .content()
                .iter()
                .map(|c| c.symbol())
                .collect()
        };
        t.draw(|f| render_app(f, &mut app)).unwrap();
        let s = screen(&t);
        assert!(s.contains("Enter  Ejecutar"), "acciones ocultas");
        assert!(s.contains("Auto-merge: NO"));
        assert!(!s.contains("tarea-29"));
        assert!(app.swarm_max_scroll.get() > 0);
        app.scroll_swarm(i32::MAX / 2);
        t.draw(|f| render_app(f, &mut app)).unwrap();
        let s = screen(&t);
        assert!(s.contains("tarea-29"));
        assert!(s.contains("Enter  Ejecutar"));
    }

    #[test]
    fn permission_popup_opens_snoozes_and_closes() {
        let mut app = TuiApp::new("p", "main");
        let req = |id: i64| vaimaca_protocol::PermissionRequest {
            id,
            task_id: "verificar-t5".into(),
            provider_id: "claude_code_cli".into(),
            tool_name: "Bash".into(),
            input: serde_json::json!({"command": format!("npm test #{id}")}),
            created_at: chrono::Utc::now(),
        };
        assert!(
            app.set_permission_queue(vec![req(1), req(2)]),
            "pedido nuevo"
        );
        assert_eq!(app.input_mode, InputMode::PermissionPrompt);
        assert_eq!(app.current_permission().map(|r| r.id), Some(1));
        assert!(
            !app.set_permission_queue(vec![req(1), req(2)]),
            "no vuelve a sonar"
        );

        app.snooze_permission();
        assert_eq!(app.current_permission().map(|r| r.id), Some(2));
        app.resolve_permission(2);
        assert_eq!(app.input_mode, InputMode::Normal, "solo queda el pospuesto");
        app.set_permission_queue(vec![req(1)]);
        assert_eq!(
            app.input_mode,
            InputMode::Normal,
            "pospuesto no reabre solo"
        );
        assert!(app.reopen_permissions());
        assert_eq!(app.input_mode, InputMode::PermissionPrompt);

        // Otra ventana lo respondió: desaparece de la cola y se cierra.
        app.set_permission_queue(vec![]);
        assert_eq!(app.input_mode, InputMode::Normal);
        // No interrumpe si se está escribiendo una tarea nueva.
        app.input_mode = InputMode::NewTaskPrompt;
        app.set_permission_queue(vec![req(3)]);
        assert_eq!(app.input_mode, InputMode::NewTaskPrompt);
    }

    #[test]
    fn question_popup_answers_like_claude_code() {
        let mut app = TuiApp::new("p", "main");
        let input = serde_json::json!({ "questions": [
            { "question": "¿Quién configura?", "header": "Config", "multiSelect": false,
              "options": [{ "label": "Admin", "description": "solo admin" },
                          { "label": "Gerente", "description": "" }] },
            { "question": "¿Qué estados?", "header": "Estados", "multiSelect": true,
              "options": [{ "label": "Pagado", "description": "" },
                          { "label": "Enviado", "description": "" }] }
        ]});
        let req = vaimaca_protocol::PermissionRequest {
            id: 7,
            task_id: "arch-estados".into(),
            provider_id: "claude_code_cli".into(),
            tool_name: vaimaca_protocol::ASK_USER_QUESTION_TOOL.into(),
            input: input.clone(),
            created_at: chrono::Utc::now(),
        };
        app.set_permission_queue(vec![req]);
        assert_eq!(app.input_mode, InputMode::PermissionPrompt);
        let mut t = Terminal::new(TestBackend::new(140, 44)).unwrap();
        t.draw(|f| render_app(f, &mut app)).unwrap();
        let s: String = t
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|c| c.symbol())
            .collect();
        assert!(s.contains("Pregunta del agente"), "{s}");
        assert!(s.contains("¿Quién configura?"));
        assert!(s.contains("2. Gerente"));
        assert!(s.contains("3. Otro (escribir)"));

        let qs = vaimaca_protocol::questions_of(&input);
        let mut f = crate::app::QuestionForm::new(7);
        // Primera: «Otro» con texto libre.
        assert!(!f.pick(3, &qs));
        assert!(f.typing);
        assert!(!f.enter(&qs), "vacío no se confirma");
        f.other.push_str("Nadie");
        assert!(!f.enter(&qs));
        assert_eq!(f.step, 1);
        // Segunda, múltiple: Pagado + Otro escrito.
        f.pick(1, &qs);
        f.pick(3, &qs);
        f.other.push_str("Retirado");
        assert!(f.enter(&qs));
        assert_eq!(f.answers["¿Quién configura?"], "Nadie");
        assert_eq!(f.answers["¿Qué estados?"], "Pagado, Retirado");

        // Elegir con flechas y Enter.
        let mut f = crate::app::QuestionForm::new(7);
        f.down(&qs);
        assert!(!f.enter(&qs));
        assert!(!f.enter(&qs), "múltiple sin marcar no avanza");
        assert_eq!(f.answers["¿Quién configura?"], "Gerente");
    }

    #[test]
    fn resume_popup_lists_items_and_returns_only_marked_ones() {
        use vaimaca_daemon::{PendingItem, PendingKind, PendingWork};
        let plan = vaimaca_daemon::DagPlanFile {
            goal: "Permisos".into(),
            base_branch: None,
            tasks: vec![],
        };
        let item = |label: &str, suggested| PendingItem {
            kind: PendingKind::Plan {
                path: "p.toml".into(),
                plan: plan.clone(),
            },
            label: label.into(),
            last_activity: chrono::Utc::now(),
            suggested,
        };
        let mut app = TuiApp::new("demo", "main");
        app.offer_pending_work(PendingWork::default());
        assert_eq!(
            app.input_mode,
            InputMode::Normal,
            "sin trabajo no hay popup"
        );
        app.offer_pending_work(PendingWork {
            items: vec![item("Plan «Permisos»", true), item("Plan «Viejo»", false)],
            running_elsewhere: vec!["en-otra".into()],
            awaiting_merge: vec![],
        });
        assert_eq!(app.input_mode, InputMode::ResumePending);

        let mut t = Terminal::new(TestBackend::new(120, 36)).unwrap();
        t.draw(|f| render_app(f, &mut app)).unwrap();
        let screen: String = t
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|c| c.symbol())
            .collect();
        for s in [
            "Trabajo pendiente",
            "[x] 1. Plan «Permisos»",
            "[ ] 2. Plan «Viejo»",
            "en-otra",
        ] {
            assert!(screen.contains(s), "falta {s}");
        }

        app.toggle_resume_item(1);
        app.toggle_resume_item(2);
        let chosen = app.take_resume_choice();
        assert_eq!(chosen.len(), 1);
        assert_eq!(chosen[0].label, "Plan «Viejo»");
        assert_eq!(app.input_mode, InputMode::Normal);
    }

    #[test]
    fn summary_popup_opens_when_a_running_task_finishes() {
        use vaimaca_daemon::{DaemonSnapshot, PersistedRun};
        use vaimaca_protocol::{TaskRecord, TaskSpec};
        let run = |status: TaskStatus, response: Option<&str>| {
            let mut task = TaskRecord::new(TaskSpec {
                id: "roles-ui".into(),
                title: "Pantalla de roles".into(),
                goal: "roles".into(),
                ..Default::default()
            });
            task.status = status;
            task.last_provider = Some("claude_code_cli".into());
            task.turns_used = 2;
            PersistedRun {
                task,
                base_branch: "main".into(),
                use_worktree: true,
                last_summary: None,
                last_response: response.map(String::from),
                last_verification: None,
                last_review: None,
                handoff_count: 0,
                stop_reason: None,
                updated_at: Utc::now(),
            }
        };
        let snap = |runs: Vec<PersistedRun>| DaemonSnapshot {
            project_name: "p".into(),
            repo_root: "/tmp".into(),
            base_branch: "main".into(),
            providers: vec![],
            agents: vec![],
            runs,
            board: vec![],
            recent_logs: vec![],
            swarm_report: None,
            swarm_next_steps: vec![],
            swarm_running: None,
        };
        let mut app = TuiApp::new("p", "main");
        // Ya terminada al abrir la TUI: no es "recién terminada".
        app.apply_snapshot(snap(vec![run(TaskStatus::Merged, None)]));
        assert!(!app.maybe_open_summary());

        let mut app = TuiApp::new("p", "main");
        app.apply_snapshot(snap(vec![run(TaskStatus::Running, None)]));
        assert!(!app.maybe_open_summary());
        app.apply_snapshot(snap(vec![run(
            TaskStatus::AwaitingApproval,
            Some(
                "Listo.\n\n### Resultados\n- Pantalla de roles creada\n\n### Pendientes\n- Ninguno\n\n\
                 ### Requiere tu OK\n- push a `release`\n\n### Próximos pasos\n- probar en staging\n",
            ),
        )]));
        app.summary_files.insert(
            "roles-ui".into(),
            (
                vec!["src/roles.tsx".into()],
                vec![" 1 file changed, 40 insertions(+)".into()],
            ),
        );
        // No interrumpe si se está escribiendo.
        app.input_mode = InputMode::NewTaskPrompt;
        assert!(!app.maybe_open_summary());
        app.input_mode = InputMode::Normal;
        assert!(app.maybe_open_summary());
        assert_eq!(app.input_mode, InputMode::TaskSummary);

        let mut t = Terminal::new(TestBackend::new(120, 40)).unwrap();
        t.draw(|f| render_app(f, &mut app)).unwrap();
        let s: String = t
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|c| c.symbol())
            .collect();
        for want in [
            "Tarea terminada",
            "roles-ui",
            "lista para mergear",
            "Pantalla de roles creada",
            "push a `release`",
            "probar en staging",
            "src/roles.tsx",
            "[y] Dar OK",
        ] {
            assert!(s.contains(want), "falta «{want}» en el resumen");
        }

        assert!(app.open_ok_for("roles-ui"), "[y] abre el OK de esa tarea");
        assert_eq!(app.input_mode, InputMode::HumanOk);
        app.input_mode = InputMode::TaskSummary;
        assert_eq!(app.close_summary().as_deref(), Some("roles-ui"));
        assert_eq!(app.input_mode, InputMode::Normal);
        assert!(!app.maybe_open_summary(), "la cola quedó vacía");
    }

    #[test]
    fn swarm_summary_popup_after_task_summaries() {
        let dir = std::env::temp_dir().join(format!("vaimaca-swarm-sum-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let report = dir.join("swarm.md");
        std::fs::write(
            &report,
            "# Swarm: Roles a dev\n\n## En resumen\n\n- 2 tareas: 1 mergeadas\n\n\
             ## Requiere tu OK\n\n- `db`: aplicar V67\n",
        )
        .unwrap();
        let snap = |running: Option<&str>, report: Option<String>| vaimaca_daemon::DaemonSnapshot {
            project_name: "p".into(),
            repo_root: "/tmp".into(),
            base_branch: "main".into(),
            providers: vec![],
            agents: vec![],
            runs: vec![],
            board: vec![],
            recent_logs: vec![],
            swarm_report: report,
            swarm_next_steps: vec![],
            swarm_running: running.map(String::from),
        };
        let mut app = TuiApp::new("p", "main");
        app.apply_snapshot(snap(Some("Roles a dev"), None));
        assert!(!app.maybe_open_summary());
        app.summary_queue.push_back("db".into());
        app.apply_snapshot(snap(None, Some(report.display().to_string())));
        assert!(app.maybe_open_summary());
        assert!(
            !app.showing_swarm_summary(),
            "primero los resúmenes de tareas"
        );
        app.skip_task_summaries();
        assert!(app.showing_swarm_summary());
        assert_eq!(app.input_mode, InputMode::TaskSummary);

        let mut t = Terminal::new(TestBackend::new(110, 30)).unwrap();
        t.draw(|f| render_app(f, &mut app)).unwrap();
        let s: String = t
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|c| c.symbol())
            .collect();
        assert!(s.contains("Swarm terminado"));
        assert!(s.contains("aplicar V67"));

        app.close_summary();
        assert_eq!(app.input_mode, InputMode::Normal);
        assert!(app.swarm_summary.is_none());
        assert!(!app.maybe_open_summary());
        let _ = std::fs::remove_dir_all(dir);
    }
}
