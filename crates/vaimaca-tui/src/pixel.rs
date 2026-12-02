use crate::app::{AgentMood, TuiApp};
use chrono::Utc;
use ratatui::layout::{Alignment, Constraint, Direction, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Borders, Paragraph, Wrap};
use ratatui::Frame;
use vaimaca_daemon::ProviderStatusSnapshot;
use vaimaca_protocol::{ProviderKind, ProviderState, TaskStatus};

type Rgb = (u8, u8, u8);

/// 2D true-color pixel framebuffer rendered to Ratatui `Line`s using Unicode half-blocks (`▀`, `▄`, `█`)
/// so every terminal row displays 2 crisp vertical pixels.
pub struct PixelGrid {
    width: usize,
    height: usize,
    pixels: Vec<Option<Rgb>>,
}

impl PixelGrid {
    pub fn new(width: usize, height: usize) -> Self {
        Self {
            width,
            height,
            pixels: vec![None; width * height],
        }
    }

    pub fn set(&mut self, x: usize, y: usize, color: Rgb) {
        if x < self.width && y < self.height {
            self.pixels[y * self.width + x] = Some(color);
        }
    }

    pub fn fill_rect(&mut self, x: usize, y: usize, w: usize, h: usize, color: Rgb) {
        for dy in 0..h {
            for dx in 0..w {
                self.set(x + dx, y + dy, color);
            }
        }
    }

    /// Converts the pixel buffer into half-block `Line`s (height / 2 terminal rows).
    pub fn to_lines(&self) -> Vec<Line<'static>> {
        let mut lines = Vec::with_capacity(self.height.div_ceil(2));
        for row_pair in (0..self.height).step_by(2) {
            let mut spans = Vec::with_capacity(self.width);
            for x in 0..self.width {
                let top = self.pixels[row_pair * self.width + x];
                let bot = if row_pair + 1 < self.height {
                    self.pixels[(row_pair + 1) * self.width + x]
                } else {
                    None
                };
                let span = match (top, bot) {
                    (None, None) => Span::raw(" "),
                    (Some((r, g, b)), None) => {
                        Span::styled("▀", Style::default().fg(Color::Rgb(r, g, b)))
                    }
                    (None, Some((r, g, b))) => {
                        Span::styled("▄", Style::default().fg(Color::Rgb(r, g, b)))
                    }
                    (Some((r1, g1, b1)), Some((r2, g2, b2))) if (r1, g1, b1) == (r2, g2, b2) => {
                        Span::styled("█", Style::default().fg(Color::Rgb(r1, g1, b1)))
                    }
                    (Some((r1, g1, b1)), Some((r2, g2, b2))) => Span::styled(
                        "▀",
                        Style::default()
                            .fg(Color::Rgb(r1, g1, b1))
                            .bg(Color::Rgb(r2, g2, b2)),
                    ),
                };
                spans.push(span);
            }
            lines.push(Line::from(spans));
        }
        lines
    }
}

#[derive(Clone, Copy)]
struct CharacterPalette {
    hoodie: Rgb,
    hoodie_dark: Rgb,
    accent: Rgb,
    hair: Rgb,
    skin: Rgb,
    screen_glow: Rgb,
    badge_color: Color,
}

fn palette_for(kind: ProviderKind) -> CharacterPalette {
    match kind {
        ProviderKind::ClaudeCodeCli | ProviderKind::AnthropicApi => CharacterPalette {
            hoodie: (224, 122, 95),
            hoodie_dark: (176, 86, 62),
            accent: (250, 204, 130),
            hair: (74, 46, 36),
            skin: (245, 206, 173),
            screen_glow: (255, 179, 102),
            badge_color: Color::Rgb(224, 122, 95),
        },
        ProviderKind::AgyCli | ProviderKind::GeminiCli | ProviderKind::GeminiApi => {
            CharacterPalette {
                hoodie: (56, 189, 248),
                hoodie_dark: (37, 99, 235),
                accent: (192, 132, 252),
                hair: (30, 41, 79),
                skin: (246, 211, 180),
                screen_glow: (96, 224, 255),
                badge_color: Color::Rgb(56, 189, 248),
            }
        }
        ProviderKind::OpencodeCli => CharacterPalette {
            hoodie: (52, 211, 153),
            hoodie_dark: (16, 145, 98),
            accent: (167, 243, 208),
            hair: (31, 41, 55),
            skin: (239, 198, 165),
            screen_glow: (74, 222, 128),
            badge_color: Color::Rgb(52, 211, 153),
        },
        ProviderKind::MuseCli => CharacterPalette {
            hoodie: (192, 132, 252),
            hoodie_dark: (139, 92, 246),
            accent: (244, 114, 182),
            hair: (59, 28, 82),
            skin: (245, 206, 178),
            screen_glow: (232, 121, 249),
            badge_color: Color::Rgb(192, 132, 252),
        },
        ProviderKind::AtomicAgentCli => CharacterPalette {
            hoodie: (251, 191, 36),
            hoodie_dark: (217, 119, 6),
            accent: (254, 240, 138),
            hair: (68, 44, 24),
            skin: (240, 196, 162),
            screen_glow: (253, 224, 71),
            badge_color: Color::Rgb(251, 191, 36),
        },
        ProviderKind::CodexCli | ProviderKind::CopilotCli => CharacterPalette {
            hoodie: (45, 212, 191),
            hoodie_dark: (15, 118, 110),
            accent: (226, 232, 240),
            hair: (30, 41, 59),
            skin: (243, 202, 170),
            screen_glow: (94, 234, 212),
            badge_color: Color::Rgb(45, 212, 191),
        },
        _ => CharacterPalette {
            hoodie: (148, 163, 184),
            hoodie_dark: (100, 116, 139),
            accent: (125, 211, 252),
            hair: (51, 65, 85),
            skin: (235, 198, 170),
            screen_glow: (147, 197, 253),
            badge_color: Color::Cyan,
        },
    }
}

/// Builds a crisp, compact 18×12 pixel-art workstation scene (6 terminal rows tall)
/// that fits cleanly even inside standard 24–30 row terminals (e.g. VS Code integrated terminal).
pub fn build_workstation_sprite(
    kind: ProviderKind,
    mood: AgentMood,
    frame: u64,
) -> Vec<Line<'static>> {
    let mut g = PixelGrid::new(18, 12);
    let pal = palette_for(kind);

    // Studio backdrop wall + tiled floor
    g.fill_rect(0, 0, 18, 9, (22, 26, 36));
    g.fill_rect(0, 9, 18, 3, (30, 35, 48));
    for x in (1..17).step_by(4) {
        g.set(x, 11, (40, 46, 64));
    }

    // Wall status LED
    let led_color = match mood {
        AgentMood::Typing => (74, 222, 128),
        AgentMood::ToolUse => (250, 204, 21),
        AgentMood::Cooldown => {
            if (frame / 3).is_multiple_of(2) {
                (239, 68, 68)
            } else {
                (120, 30, 30)
            }
        }
        AgentMood::Idle => (56, 189, 248),
        AgentMood::Offline => (55, 65, 81),
    };
    g.fill_rect(1, 0, 2, 1, led_color);

    // --- Character (seated behind desk, x = 6..13, y = 1..8) ---
    if mood != AgentMood::Offline {
        let bob: usize = match mood {
            AgentMood::Typing | AgentMood::ToolUse => usize::from((frame / 2).is_multiple_of(2)),
            AgentMood::Idle => usize::from((frame / 10).is_multiple_of(4)),
            AgentMood::Cooldown => 1,
            AgentMood::Offline => 0,
        };
        let hy = 1 + bob;

        // Provider signature head detail
        if matches!(
            kind,
            ProviderKind::AgyCli | ProviderKind::GeminiCli | ProviderKind::GeminiApi
        ) {
            let star = if (frame / 3).is_multiple_of(2) {
                (250, 240, 137)
            } else {
                pal.accent
            };
            g.set(9, hy.saturating_sub(1), star);
        } else if kind == ProviderKind::MuseCli {
            g.fill_rect(7, hy.saturating_sub(1), 5, 1, pal.accent);
        }

        // Hair
        g.fill_rect(7, hy, 5, 1, pal.hair);
        g.set(7, hy + 1, pal.hair);
        g.set(11, hy + 1, pal.hair);

        // Face
        g.fill_rect(8, hy + 1, 3, 2, pal.skin);
        g.fill_rect(7, hy + 2, 5, 1, pal.skin);

        // Eyes
        let blinking = frame.is_multiple_of(37) || (frame % 37) == 1;
        match mood {
            AgentMood::Cooldown => {
                g.set(8, hy + 2, (239, 68, 68));
                g.set(10, hy + 2, (239, 68, 68));
                let zx = 13 + ((frame / 4) % 2) as usize;
                g.set(zx, 1, (147, 197, 253));
                g.set(zx + 1, 0, (96, 165, 250));
            }
            _ if !blinking => {
                g.set(8, hy + 2, (18, 22, 32));
                g.set(10, hy + 2, (18, 22, 32));
            }
            _ => {
                g.set(8, hy + 2, (125, 95, 80));
                g.set(10, hy + 2, (125, 95, 80));
            }
        }

        // Hoodie torso
        let ty = (hy + 3).min(5);
        g.fill_rect(7, ty, 5, 3, pal.hoodie);
        g.fill_rect(8, ty, 3, 1, pal.accent);
        g.set(7, ty + 2, pal.hoodie_dark);
        g.set(11, ty + 2, pal.hoodie_dark);

        // Animated hands
        match mood {
            AgentMood::Typing | AgentMood::ToolUse => {
                let left_up = (frame / 2).is_multiple_of(2);
                g.set(6, if left_up { 6 } else { 7 }, pal.skin);
                g.set(12, if left_up { 7 } else { 6 }, pal.skin);
            }
            AgentMood::Idle => {
                g.set(6, 7, pal.skin);
                g.set(12, 7, pal.skin);
            }
            AgentMood::Cooldown => {
                g.set(6, 7, pal.skin);
                g.set(12, 7, pal.skin);
            }
            AgentMood::Offline => {}
        }
    } else {
        // Empty pixel chair when disabled
        g.fill_rect(7, 4, 5, 4, (55, 65, 81));
        g.fill_rect(8, 5, 3, 2, (40, 48, 62));
    }

    // --- Monitor (x = 1..6, y = 3..7) ---
    g.fill_rect(1, 3, 5, 4, (51, 65, 85));
    g.fill_rect(3, 7, 1, 1, (71, 85, 105));
    match mood {
        AgentMood::Typing => {
            g.fill_rect(2, 4, 3, 2, (15, 23, 42));
            let b1 = if (frame / 2).is_multiple_of(2) { 3 } else { 2 };
            let b2 = if (frame / 2).is_multiple_of(3) { 2 } else { 3 };
            g.fill_rect(2, 4, b1, 1, pal.screen_glow);
            g.fill_rect(2, 5, b2, 1, (74, 222, 128));
        }
        AgentMood::ToolUse => {
            g.fill_rect(2, 4, 3, 2, (28, 25, 18));
            g.fill_rect(2, 4, 3, 1, (250, 204, 21));
            g.fill_rect(2, 5, 2, 1, (251, 146, 60));
            let s = (frame % 4) as usize;
            g.set(1 + s, 1 + (s % 2), (254, 240, 138));
            g.set(5 - (s % 3), 2, (251, 146, 60));
        }
        AgentMood::Idle => {
            g.fill_rect(2, 4, 3, 2, (20, 34, 54));
            let cx = 2 + ((frame / 6) % 3) as usize;
            g.set(cx, 4, pal.screen_glow);
        }
        AgentMood::Cooldown => {
            g.fill_rect(2, 4, 3, 2, (69, 18, 22));
            if (frame / 3).is_multiple_of(2) {
                g.set(2, 4, (248, 113, 113));
                g.set(4, 4, (248, 113, 113));
                g.set(3, 5, (248, 113, 113));
            }
        }
        AgentMood::Offline => {
            g.fill_rect(2, 4, 3, 2, (17, 24, 39));
        }
    }

    // --- Keyboard (x = 7..12, y = 7) ---
    g.fill_rect(7, 7, 5, 1, (203, 213, 225));
    if matches!(mood, AgentMood::Typing | AgentMood::ToolUse) {
        g.set(7 + (frame % 5) as usize, 7, pal.screen_glow);
    }

    // --- Mug with animated steam (x = 14..16, y = 6..8) ---
    g.fill_rect(14, 6, 2, 2, (226, 232, 240));
    g.set(16, 7, (203, 213, 225));
    if matches!(
        mood,
        AgentMood::Idle | AgentMood::Typing | AgentMood::ToolUse
    ) {
        let sx = 14 + ((frame / 5) % 2) as usize;
        g.set(sx, 5, (203, 213, 225));
        if (frame / 5).is_multiple_of(2) {
            g.set(15 - (sx - 14), 4, (148, 163, 184));
        }
    }

    // --- Wooden desk & legs (y = 8..12) ---
    g.fill_rect(1, 8, 16, 1, (166, 124, 82));
    g.fill_rect(1, 9, 16, 1, (133, 94, 66));
    g.fill_rect(2, 10, 2, 2, (98, 68, 46));
    g.fill_rect(14, 10, 2, 2, (98, 68, 46));

    g.to_lines()
}

/// Renders the full animated Pixel HQ stage (`[p] Pixel HQ`) sized cleanly for both
/// compact VS Code terminals (24–30 rows) and tall fullscreen terminals.
pub fn render_pixel_office(frame: &mut Frame<'_>, area: Rect, app: &TuiApp) {
    let activity_height = if area.height >= 28 { 5 } else { 4 };
    // La franja del monitor solo entra si queda lugar para los avatares (terminales de 30+ filas).
    let monitor_height = if area.height >= 30 { 4 } else { 0 };
    let sections = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(3),
            Constraint::Length(monitor_height),
            Constraint::Min(10),
            Constraint::Length(activity_height),
        ])
        .split(area);

    render_office_banner(frame, sections[0], app);
    if monitor_height > 0 {
        crate::monitor::render_monitor_strip(frame, sections[1], app);
    }
    render_workstation_grid(frame, sections[2], app);
    render_office_activity_bar(frame, sections[3], app);
}

fn render_office_banner(frame: &mut Frame<'_>, area: Rect, app: &TuiApp) {
    // Agentes trabajando = estaciones con un agente lanzado (varios pueden compartir proveedor).
    let busy_count = stations(app)
        .iter()
        .filter(|s| matches!(s, Station::Agent { .. }))
        .count();
    let ready_count = app
        .providers
        .iter()
        .filter(|p| matches!(p.state, ProviderState::Ready))
        .count();
    let cooldown_count = app
        .providers
        .iter()
        .filter(|p| matches!(p.state, ProviderState::Cooldown { .. }))
        .count();
    let disabled_names: Vec<&str> = app
        .providers
        .iter()
        .filter(|p| matches!(p.state, ProviderState::Disabled { .. }))
        .map(|p| p.id.as_str())
        .collect();
    let active_tasks = app
        .runs
        .iter()
        .filter(|r| {
            matches!(
                r.task.status,
                TaskStatus::Running | TaskStatus::Verifying | TaskStatus::CrossReview
            )
        })
        .count();

    let sky = match (app.anim_frame / 8) % 4 {
        0 => "✦ · ☁  · ✦",
        1 => "· ✦  ☁ ✦ ·",
        2 => "✦  · ☁ · ✦",
        _ => "· ✦ ☁  ✦ ·",
    };

    let mut spans = vec![
        Span::styled(
            format!(" 🏢 VAIMACA PIXEL HQ · {} ", app.project_name),
            Style::default()
                .fg(Color::Rgb(250, 204, 21))
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled(format!("│ {sky} │ "), Style::default().fg(Color::Cyan)),
        Span::styled(
            format!("Trabajando:{busy_count} "),
            Style::default()
                .fg(if busy_count > 0 {
                    Color::Green
                } else {
                    Color::Gray
                })
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled(
            format!("Listos:{ready_count} "),
            Style::default().fg(Color::Cyan),
        ),
        Span::styled(
            format!("Cooldown:{cooldown_count} "),
            Style::default().fg(if cooldown_count > 0 {
                Color::Red
            } else {
                Color::DarkGray
            }),
        ),
        Span::styled(
            format!("Activas:{active_tasks} "),
            Style::default().fg(Color::Yellow),
        ),
        Span::styled(
            format!("Agentes:{} ", app.agents.len()),
            Style::default().fg(Color::Magenta),
        ),
    ];

    if !disabled_names.is_empty() {
        spans.push(Span::styled(
            format!("│ Off: {}", disabled_names.join(",")),
            Style::default().fg(Color::DarkGray),
        ));
    }

    let w = Paragraph::new(Line::from(spans))
        .alignment(Alignment::Center)
        .block(
            Block::default()
                .borders(Borders::ALL)
                .border_style(Style::default().fg(Color::Magenta)),
        );
    frame.render_widget(w, area);
}

/// Lo que ocupa una estación de la oficina: el orquestador del swarm, un agente lanzado
/// (tarea en curso) o un proveedor sin tareas (libre, en cooldown, degradado).
enum Station<'a> {
    Orchestrator,
    Agent {
        task_id: String,
        run: Option<&'a vaimaca_daemon::PersistedRun>,
        provider: Option<&'a ProviderStatusSnapshot>,
        provider_id: String,
    },
    Provider(&'a ProviderStatusSnapshot),
    /// Tarea que corre en otro worktree (registro global).
    External(&'a crate::app::ExternalTask),
}

fn is_running(s: TaskStatus) -> bool {
    matches!(
        s,
        TaskStatus::Running | TaskStatus::Verifying | TaskStatus::CrossReview
    )
}

/// Una estación por cada agente lanzado (aunque compartan proveedor) y, después, una por
/// cada proveedor habilitado que no tiene tareas en curso.
fn stations(app: &TuiApp) -> Vec<Station<'_>> {
    let mut out = Vec::new();
    // El orquestador va primero mientras hay un swarm (de esta TUI o de otro proceso) o ya
    // avisó algo en esta sesión.
    if app.swarm_running.is_some()
        || !app.external_swarms.is_empty()
        || !app.orchestrator.log.is_empty()
    {
        out.push(Station::Orchestrator);
    }
    let mut seen_tasks: Vec<&str> = Vec::new();
    let mut busy_providers: Vec<&str> = Vec::new();
    let find_provider = |id: &str| app.providers.iter().find(|p| p.id == id);

    for r in app.runs.iter().filter(|r| is_running(r.task.status)) {
        let provider_id = r.task.last_provider.clone().unwrap_or_else(|| "-".into());
        seen_tasks.push(&r.task.spec.id);
        out.push(Station::Agent {
            task_id: r.task.spec.id.clone(),
            run: Some(r),
            provider: find_provider(&provider_id),
            provider_id,
        });
    }
    // Proveedores ocupados con una tarea que todavía no figura en las ejecuciones guardadas.
    for p in &app.providers {
        if let ProviderState::Busy { task_id, .. } = &p.state {
            busy_providers.push(&p.id);
            if !seen_tasks.contains(&task_id.as_str()) {
                out.push(Station::Agent {
                    task_id: task_id.clone(),
                    run: None,
                    provider: Some(p),
                    provider_id: p.id.clone(),
                });
            }
        }
    }
    // Tareas de otros worktrees en curso, después de las propias.
    for t in app
        .external_tasks
        .iter()
        .filter(|t| !t.entry.lost && t.run.as_ref().is_none_or(|r| is_running(r.task.status)))
    {
        out.push(Station::External(t));
    }
    let with_agent: Vec<String> = out
        .iter()
        .filter_map(|s| match s {
            Station::Agent { provider_id, .. } => Some(provider_id.clone()),
            Station::Provider(_) | Station::Orchestrator | Station::External(_) => None,
        })
        .collect();

    let mut idle: Vec<&ProviderStatusSnapshot> = app
        .providers
        .iter()
        .filter(|p| !matches!(p.state, ProviderState::Disabled { .. }))
        .filter(|p| !with_agent.contains(&p.id) && !busy_providers.contains(&p.id.as_str()))
        .collect();
    if out.is_empty() && idle.is_empty() {
        idle = app.providers.iter().collect();
    }
    idle.sort_by_key(|p| match p.state {
        ProviderState::Ready => 0,
        ProviderState::Degraded { .. } => 1,
        ProviderState::Cooldown { .. } => 2,
        _ => 3,
    });
    out.extend(idle.into_iter().map(Station::Provider));
    out
}

fn render_workstation_grid(frame: &mut Frame<'_>, area: Rect, app: &TuiApp) {
    let ordered = stations(app);
    app.pixel_station_count.set(ordered.len());
    app.pixel_station_areas.borrow_mut().clear();
    if ordered.is_empty() {
        let empty = Paragraph::new(
            "No hay proveedores configurados todavía. Ejecuta `vaimaca init` para poblar la oficina.",
        )
        .alignment(Alignment::Center)
        .block(
            Block::default()
                .title(" Oficina de Agentes ")
                .borders(Borders::ALL),
        );
        frame.render_widget(empty, area);
        return;
    }

    // Our 18×12 sprite needs ~22 cols per card, so up to 5–6 stations fit in 1 row on wide terminals.
    let min_card_width: u16 = 22;
    // Con lugar, la primera columna es el watchdog y, debajo, el Blackboard; el resto, la grilla.
    let sidebar_w: u16 = 34;
    if area.width >= sidebar_w + 2 * min_card_width && area.height >= 18 {
        let cols = Layout::default()
            .direction(Direction::Horizontal)
            .constraints([
                Constraint::Length(sidebar_w),
                Constraint::Min(min_card_width),
            ])
            .split(area);
        let side = Layout::default()
            .direction(Direction::Vertical)
            .constraints([
                Constraint::Length(16.min(area.height / 2)),
                Constraint::Min(4),
            ])
            .split(cols[0]);
        crate::bulldog::render_watchdog_card(frame, side[0], app);
        crate::ui::render_board_compact(frame, side[1], app);
        render_station_cells(frame, cols[1], app, &ordered, min_card_width, false);
        return;
    }
    render_station_cells(frame, area, app, &ordered, min_card_width, true);
}

/// Alto mínimo de una fila de estaciones: avatar, estado, tarea y unas líneas de log. Si no
/// entran todas las filas, la grilla muestra las que caben alrededor de la estación elegida.
const MIN_ROW_HEIGHT: u16 = 12;

/// La grilla de puestos; con `with_watchdog` la primera celda es el watchdog.
fn render_station_cells(
    frame: &mut Frame<'_>,
    area: Rect,
    app: &TuiApp,
    ordered: &[Station<'_>],
    min_card_width: u16,
    with_watchdog: bool,
) {
    let offset = usize::from(with_watchdog);
    let cells = ordered.len() + offset;
    let max_cols_by_width = (area.width / min_card_width).max(1) as usize;
    let cols = max_cols_by_width.min(cells).min(6);
    let rows_needed = cells.div_ceil(cols).max(1);
    let selected = app.pixel_selected.min(ordered.len().saturating_sub(1));

    // Filas que entran; si faltan, la última línea dice cuáles se ven y cómo moverse.
    let mut grid = area;
    let mut rows_fit = rows_needed;
    if rows_needed as u16 * MIN_ROW_HEIGHT > area.height {
        grid.height = area.height.saturating_sub(1);
        rows_fit = ((grid.height / MIN_ROW_HEIGHT).max(1) as usize).min(rows_needed);
    }
    let sel_row = (selected + offset) / cols;
    let first_row = sel_row.saturating_sub(rows_fit - 1);
    if rows_fit < rows_needed {
        let first = (first_row * cols).saturating_sub(offset) + 1;
        let last = ((first_row + rows_fit) * cols)
            .min(cells)
            .saturating_sub(offset);
        let hint = format!(
            "{}{} estaciones {first}–{last} de {} · ←/→ cambiar de estación",
            if first_row > 0 { "▲ " } else { "" },
            if first_row + rows_fit < rows_needed {
                "▼ "
            } else {
                ""
            },
            ordered.len()
        );
        frame.render_widget(
            Paragraph::new(hint)
                .alignment(Alignment::Center)
                .style(Style::default().fg(Color::DarkGray)),
            Rect {
                y: area.y + grid.height,
                height: 1,
                ..area
            },
        );
    }

    let row_constraints: Vec<Constraint> = (0..rows_fit)
        .map(|_| Constraint::Ratio(1, rows_fit as u32))
        .collect();
    let row_areas = Layout::default()
        .direction(Direction::Vertical)
        .constraints(row_constraints)
        .split(grid);

    for (r_idx, row_area) in row_areas.iter().enumerate() {
        let start = (first_row + r_idx) * cols;
        if start >= cells {
            break;
        }
        let col_constraints: Vec<Constraint> = (0..cols)
            .map(|_| Constraint::Ratio(1, cols as u32))
            .collect();
        let col_areas = Layout::default()
            .direction(Direction::Horizontal)
            .constraints(col_constraints)
            .split(*row_area);
        for (c_idx, cell) in (start..(start + cols).min(cells)).enumerate() {
            if with_watchdog && cell == 0 {
                crate::bulldog::render_watchdog_card(frame, col_areas[c_idx], app);
            } else {
                let idx = cell - offset;
                app.pixel_station_areas
                    .borrow_mut()
                    .push((idx, col_areas[c_idx]));
                render_workstation_card(
                    frame,
                    col_areas[c_idx],
                    &ordered[idx],
                    app,
                    idx == selected,
                );
            }
        }
    }
}

fn render_workstation_card(
    frame: &mut Frame<'_>,
    area: Rect,
    station: &Station<'_>,
    app: &TuiApp,
    selected: bool,
) {
    let now = Utc::now();
    let spinner = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧"][(app.anim_frame as usize) % 8];

    // Datos comunes: sprite, actividad propia, estado, globo, título y línea de detalle.
    let (
        kind,
        activity,
        run,
        title,
        log_title,
        mood,
        border_color,
        status_text,
        bubble_text,
        stats,
        detail,
    ) = match station {
        Station::Orchestrator => {
            let o = &app.orchestrator;
            let lost = app.external_swarms.iter().find(|e| e.lost);
            let live: Vec<_> = app.external_swarms.iter().filter(|e| !e.lost).collect();
            let swarming = app.swarm_running.is_some() || !live.is_empty();
            let alert = o.mood == AgentMood::Cooldown || lost.is_some();
            let place = |e: &vaimaca_daemon::SwarmEntry| {
                e.repo_root
                    .file_name()
                    .map(|n| n.to_string_lossy().to_string())
                    .unwrap_or_default()
            };
            let next = match lost {
                Some(e) => Some(format!("cortado: «{}» · {}", e.title, place(e))),
                None => o
                    .log
                    .iter()
                    .rev()
                    .find(|l| l.contains("Sigue:"))
                    .cloned()
                    .or_else(|| app.swarm_running.clone())
                    .or_else(|| {
                        live.first()
                            .map(|e| format!("«{}» · {} ({})", e.title, place(e), e.base_branch))
                    }),
            };
            let swarms = usize::from(app.swarm_running.is_some()) + live.len();
            (
                ProviderKind::Mock,
                Some(o),
                None,
                "🧭 orquestador".to_string(),
                "orquestador".to_string(),
                if swarming || alert {
                    if alert {
                        AgentMood::Cooldown
                    } else {
                        o.mood
                    }
                } else {
                    AgentMood::Idle
                },
                if alert {
                    Color::LightRed
                } else {
                    Color::Magenta
                },
                if lost.is_some() {
                    "⚠ SWARM CORTADO".to_string()
                } else if alert {
                    "⚠ TE NECESITA".to_string()
                } else if swarming {
                    format!("{spinner} SWARM")
                } else {
                    "● EN ESPERA".to_string()
                },
                o.bubble
                    .clone()
                    .unwrap_or_else(|| "👀 mirando el plan".into()),
                format!(" {swarms} swarm · {} avisos", o.log.len()),
                next,
            )
        }
        Station::External(t) => {
            let provider_id = t
                .run
                .as_ref()
                .and_then(|r| r.task.last_provider.clone())
                .unwrap_or_else(|| "-".into());
            let kind = app
                .providers
                .iter()
                .find(|p| p.id == provider_id)
                .map(|p| p.kind)
                .unwrap_or(ProviderKind::Mock);
            let activity = app.task_logs.get(&t.key);
            let mood = activity
                .map(|a| a.mood)
                .filter(|m| matches!(m, AgentMood::Typing | AgentMood::ToolUse))
                .unwrap_or(AgentMood::Typing);
            let mins = (now - t.entry.started_at).num_minutes().max(0);
            (
                kind,
                activity,
                t.run.as_ref(),
                format!("{} · {}", t.worktree, t.entry.task_id),
                t.key.clone(),
                mood,
                Color::LightBlue,
                format!("{spinner} OTRO WT"),
                activity
                    .and_then(|a| a.bubble.clone())
                    .unwrap_or_else(|| "✍ trabajando...".into()),
                format!(" {provider_id} {mins}m"),
                Some(format!("{} · {}", t.entry.base_branch, t.entry.title)),
            )
        }
        Station::Agent {
            task_id,
            run,
            provider,
            provider_id,
        } => {
            let kind = provider.map(|p| p.kind).unwrap_or(ProviderKind::Mock);
            let activity = app.task_logs.get(task_id);
            let mood = activity
                .map(|a| a.mood)
                .filter(|m| matches!(m, AgentMood::Typing | AgentMood::ToolUse))
                .unwrap_or(AgentMood::Typing);
            let phase = match run.map(|r| r.task.status) {
                Some(TaskStatus::Verifying) => "VERIF",
                Some(TaskStatus::CrossReview) => "REVIEW",
                _ if mood == AgentMood::ToolUse => "TOOL",
                _ => "ACTIVO",
            };
            let mins = run
                .map(|r| (now - r.task.created_at).num_minutes().max(0))
                .unwrap_or(0);
            let turns = run.map(|r| r.task.turns_used).unwrap_or(0);
            let bubble = activity
                .and_then(|a| a.bubble.clone())
                .unwrap_or_else(|| "✍ programando...".into());
            let detail = run.map(|r| {
                let agent = r
                    .task
                    .spec
                    .agent_name
                    .as_deref()
                    .map(|a| format!("@{a} · "))
                    .unwrap_or_default();
                format!("{agent}{}", r.task.spec.title)
            });
            (
                kind,
                activity,
                *run,
                task_id.clone(),
                task_id.clone(),
                mood,
                Color::Yellow,
                format!("{spinner} {phase}"),
                bubble,
                format!(" {provider_id} t:{turns} {mins}m"),
                detail,
            )
        }
        Station::Provider(prov) => {
            let pal = palette_for(prov.kind);
            let activity = app.provider_activity.get(&prov.id);
            let (mood, color, status, default_bubble) = match &prov.state {
                ProviderState::Cooldown { until, .. } => {
                    let rem = (*until - now).num_seconds().max(0);
                    (
                        AgentMood::Cooldown,
                        Color::Red,
                        format!("⏱ {}m{}s", rem / 60, rem % 60),
                        "⚡ sin cuota".to_string(),
                    )
                }
                ProviderState::Degraded { .. } => (
                    AgentMood::Cooldown,
                    Color::LightRed,
                    "▲ DEGRAD".to_string(),
                    "⚠ reintento".to_string(),
                ),
                ProviderState::Disabled { .. } => (
                    AgentMood::Offline,
                    Color::DarkGray,
                    "○ OFF".to_string(),
                    "zZz".to_string(),
                ),
                _ => (
                    AgentMood::Idle,
                    pal.badge_color,
                    "● LISTO".to_string(),
                    "☕ listo".to_string(),
                ),
            };
            let bubble = match &prov.state {
                ProviderState::Cooldown { .. } | ProviderState::Disabled { .. } => default_bubble,
                _ => activity
                    .and_then(|a| a.bubble.clone())
                    .filter(|b| !b.is_empty())
                    .unwrap_or(default_bubble),
            };
            let detail = activity
                .filter(|a| a.tokens_in > 0 || a.tokens_out > 0)
                .map(|a| format!("📊 in:{} out:{}", a.tokens_in, a.tokens_out));
            (
                prov.kind,
                activity,
                None,
                prov.id.clone(),
                prov.id.clone(),
                mood,
                color,
                status,
                bubble,
                format!(
                    " p:{} t:{} q:{}",
                    prov.priority, prov.turns_completed, prov.quota_hits
                ),
                detail,
            )
        }
    };

    let inner_w = area.width.saturating_sub(4).max(8) as usize;
    let inner_h = area.height.saturating_sub(2);
    let mut lines: Vec<Line<'static>> = Vec::new();

    // Globo arriba del sprite si entran sprite (6) + estado (1) + globo (1) = 8 filas.
    if inner_h >= 8 {
        let bubble_short: String = bubble_text.chars().take(inner_w).collect();
        lines.push(Line::from(Span::styled(
            format!("💬 {bubble_short}"),
            Style::default().fg(match mood {
                AgentMood::ToolUse => Color::Yellow,
                AgentMood::Typing => Color::Green,
                AgentMood::Cooldown => Color::Red,
                AgentMood::Idle => Color::Cyan,
                AgentMood::Offline => Color::DarkGray,
            }),
        )));
    }
    lines.extend(build_workstation_sprite(kind, mood, app.anim_frame));
    if inner_h >= 7 {
        lines.push(Line::from(vec![
            Span::styled(
                status_text,
                Style::default()
                    .fg(border_color)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(stats, Style::default().fg(Color::Gray)),
        ]));
    }
    if inner_h >= 9 {
        if let Some(d) = detail {
            lines.push(Line::from(Span::styled(
                d.chars().take(inner_w).collect::<String>(),
                Style::default().fg(Color::White),
            )));
        }
    }

    let short_name: String = title.chars().take(inner_w).collect();
    // La estación elegida (←/→, clic) lleva borde grueso: ↑/↓ y la rueda mueven su log.
    let block = Block::default()
        .title(format!(
            " {}{short_name} ",
            if selected { "▶ " } else { "" }
        ))
        .borders(Borders::ALL)
        .border_type(if selected {
            BorderType::Thick
        } else {
            BorderType::Plain
        })
        .border_style(if selected {
            Style::default()
                .fg(border_color)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(border_color)
        });
    let inner = block.inner(area);
    frame.render_widget(block, area);

    // Cabecera centrada (globo, avatar, estado, tarea) y, debajo, el log propio del agente.
    let header_h = (lines.len() as u16).min(inner.height);
    let header_area = Rect {
        height: header_h,
        ..inner
    };
    frame.render_widget(
        Paragraph::new(lines).alignment(Alignment::Center),
        header_area,
    );
    let log_area = Rect {
        y: inner.y + header_h,
        height: inner.height.saturating_sub(header_h),
        ..inner
    };
    if log_area.height >= 2 && log_area.width >= 8 {
        let scroll = if selected { app.pixel_log_scroll } else { 0 };
        let max = render_agent_log(
            frame,
            log_area,
            &log_title,
            run,
            activity,
            border_color,
            scroll,
        );
        if selected {
            app.pixel_log_max.set(max);
        }
    } else if selected {
        app.pixel_log_max.set(0);
    }
}

/// Log en vivo del agente debajo de su avatar: separador y las líneas que entran (con ajuste
/// de línea), la más reciente abajo. `scroll` sube esa cantidad de líneas hacia lo más viejo.
/// Sin eventos en esta sesión, muestra la última respuesta guardada de su tarea. Devuelve
/// cuánto se puede subir como máximo.
fn render_agent_log(
    frame: &mut Frame<'_>,
    area: Rect,
    log_title: &str,
    active_run: Option<&vaimaca_daemon::PersistedRun>,
    activity: Option<&crate::app::ProviderActivity>,
    accent: Color,
    scroll: usize,
) -> usize {
    let width = area.width as usize;
    let mut source: Vec<(String, Style)> = Vec::new();
    let live = activity.map(|a| a.log.as_slice()).unwrap_or(&[]);
    if !live.is_empty() {
        for l in live {
            let style = if l.starts_with('⚙') {
                Style::default().fg(Color::Yellow)
            } else if l.starts_with('⚡') {
                Style::default().fg(Color::Red)
            } else if l.starts_with('▶') || l.starts_with('✓') {
                Style::default().fg(Color::Cyan)
            } else {
                Style::default().fg(Color::Gray)
            };
            source.push((l.clone(), style));
        }
    } else if let Some(resp) = active_run
        .and_then(|r| r.last_response.as_deref())
        .filter(|s| !s.trim().is_empty())
    {
        for l in resp.lines().filter(|l| !l.trim().is_empty()) {
            source.push((l.to_string(), Style::default().fg(Color::DarkGray)));
        }
    }

    let body_h = area.height.saturating_sub(1) as usize;
    let mut all: Vec<Line<'static>> = Vec::new();
    for (text, style) in &source {
        for chunk in wrap_chars(text, width) {
            all.push(Line::from(Span::styled(chunk, *style)));
        }
    }
    let max = all.len().saturating_sub(body_h);
    let scroll = scroll.min(max);
    let end = all.len() - scroll;
    let start = end.saturating_sub(body_h);

    // El separador dice si hay más arriba o abajo de lo que se ve.
    let mut title = format!("─ log {log_title} ");
    if start > 0 {
        title.push_str(&format!("↑{start} "));
    }
    if scroll > 0 {
        title.push_str(&format!("↓{scroll} "));
    }
    let sep: String = title
        .chars()
        .chain(std::iter::repeat('─'))
        .take(width)
        .collect();
    let mut out: Vec<Line<'static>> =
        vec![Line::from(Span::styled(sep, Style::default().fg(accent)))];
    if all.is_empty() {
        out.push(Line::from(Span::styled(
            "(sin actividad en esta sesión)",
            Style::default().fg(Color::DarkGray),
        )));
    } else {
        out.extend(all.drain(start..end));
    }
    frame.render_widget(Paragraph::new(out), area);
    max
}

/// Parte una línea en trozos de `width` caracteres (aproximación suficiente para el log).
fn wrap_chars(text: &str, width: usize) -> Vec<String> {
    let width = width.max(1);
    let chars: Vec<char> = text.chars().collect();
    if chars.is_empty() {
        return vec![String::new()];
    }
    chars.chunks(width).map(|c| c.iter().collect()).collect()
}

fn render_office_activity_bar(frame: &mut Frame<'_>, area: Rect, app: &TuiApp) {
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
            .title(" Actividad en Vivo [←/→:Estación | ↑/↓/Rueda:Log | n:Nueva | s:Swarm | p/Esc:Dashboard] ")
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
    use vaimaca_protocol::AgentRole;

    #[test]
    fn pixel_grid_encodes_half_blocks_accurately() {
        let mut g = PixelGrid::new(4, 4);
        g.set(0, 0, (255, 0, 0));
        g.set(1, 1, (0, 255, 0));
        g.set(2, 0, (0, 0, 255));
        g.set(2, 1, (0, 0, 255));
        let lines = g.to_lines();
        assert_eq!(lines.len(), 2);
        let row0: String = lines[0].spans.iter().map(|s| s.content.as_ref()).collect();
        assert_eq!(row0, "▀▄█ ");
    }

    #[test]
    fn renders_pixel_office_cleanly_on_compact_vscode_terminal() {
        // Standard VS Code integrated terminal size: 130 cols x 28 rows
        let backend = TestBackend::new(130, 28);
        let mut terminal = Terminal::new(backend).unwrap();

        let mut app = TuiApp::new("mi_repo", "main");
        app.pixel_view = true;
        app.providers = vec![
            ProviderStatusSnapshot {
                id: "claude_code_cli".into(),
                kind: ProviderKind::ClaudeCodeCli,
                priority: 10,
                roles: vec![AgentRole::Architect, AgentRole::Implementer],
                state: ProviderState::Cooldown {
                    until: Utc::now() + chrono::Duration::minutes(20),
                    scope: vaimaca_protocol::QuotaScope::Window,
                    reason: "5-hour limit".into(),
                },
                turns_completed: 2,
                quota_hits: 1,
                tier: "pro".into(),
                window_turns: 0,
                budget: None,
            },
            ProviderStatusSnapshot {
                id: "agy_cli".into(),
                kind: ProviderKind::AgyCli,
                priority: 10,
                roles: vec![AgentRole::Explorer, AgentRole::Implementer],
                state: ProviderState::Busy {
                    task_id: "task-1".into(),
                    since: Utc::now(),
                },
                turns_completed: 4,
                quota_hits: 0,
                tier: "pro".into(),
                window_turns: 0,
                budget: None,
            },
            ProviderStatusSnapshot {
                id: "opencode_cli".into(),
                kind: ProviderKind::OpencodeCli,
                priority: 8,
                roles: vec![AgentRole::Implementer],
                state: ProviderState::Ready,
                turns_completed: 1,
                quota_hits: 0,
                tier: "pro".into(),
                window_turns: 0,
                budget: None,
            },
            ProviderStatusSnapshot {
                id: "muse_cli".into(),
                kind: ProviderKind::MuseCli,
                priority: 7,
                roles: vec![AgentRole::Implementer],
                state: ProviderState::Ready,
                turns_completed: 0,
                quota_hits: 0,
                tier: "pro".into(),
                window_turns: 0,
                budget: None,
            },
            ProviderStatusSnapshot {
                id: "atomic_agent_cli".into(),
                kind: ProviderKind::AtomicAgentCli,
                priority: 6,
                roles: vec![AgentRole::Explorer],
                state: ProviderState::Ready,
                turns_completed: 0,
                quota_hits: 0,
                tier: "pro".into(),
                window_turns: 0,
                budget: None,
            },
            ProviderStatusSnapshot {
                id: "gemini_cli".into(),
                kind: ProviderKind::GeminiCli,
                priority: 8,
                roles: vec![AgentRole::Explorer],
                state: ProviderState::Disabled {
                    reason: "disabled".into(),
                },
                turns_completed: 0,
                quota_hits: 0,
                tier: "pro".into(),
                window_turns: 0,
                budget: None,
            },
        ];

        for f in 0..6 {
            app.anim_frame = f;
            terminal
                .draw(|frame| render_pixel_office(frame, frame.area(), &app))
                .unwrap();
        }
        let buf = terminal.backend().buffer();
        let text: String = buf.content().iter().map(|c| c.symbol()).collect();
        assert!(text.contains("VAIMACA PIXEL HQ"));
        assert!(text.contains("agy_cli"));
        assert!(text.contains("ACTIVO"));
        assert!(text.contains("LISTO"));
        assert!(text.contains("Off: gemini_cli"));
    }

    #[test]
    fn el_blackboard_aparece_debajo_del_watchdog() {
        let mut terminal = Terminal::new(TestBackend::new(150, 40)).unwrap();
        let mut app = TuiApp::new("mi_repo", "main");
        app.pixel_view = true;
        app.providers = vec![ProviderStatusSnapshot {
            id: "claude_code_cli".into(),
            kind: ProviderKind::ClaudeCodeCli,
            priority: 10,
            roles: vec![AgentRole::Implementer],
            state: ProviderState::Ready,
            turns_completed: 0,
            quota_hits: 0,
            tier: "pro".into(),
            window_turns: 0,
            budget: None,
        }];
        app.board = vec![vaimaca_mcp::BoardEntry {
            key: "contract:suite-backend-G-C".into(),
            author_provider: "human".into(),
            task_id: "release-gate-p3-2".into(),
            content: "G-C ya corrido".into(),
            updated_at: Utc::now(),
        }];
        terminal
            .draw(|frame| render_pixel_office(frame, frame.area(), &app))
            .unwrap();
        let buf = terminal.backend().buffer();
        let width = buf.area.width as usize;
        let rows: Vec<String> = buf
            .content()
            .chunks(width)
            .map(|r| r.iter().map(|c| c.symbol()).collect())
            .collect();
        let fila = |s: &str| rows.iter().position(|r| r.contains(s));
        let (dog, board) = (fila("watchdog").unwrap(), fila("Blackboard (1)").unwrap());
        assert!(board > dog, "el Blackboard va debajo del watchdog");
        assert!(fila("contract:suite-backend-G-C").is_some());
        assert!(
            fila("claude_code_cli").is_some(),
            "los puestos siguen al lado"
        );
        // En una terminal angosta se vuelve a la grilla de siempre, sin el panel.
        let mut chico = Terminal::new(TestBackend::new(70, 24)).unwrap();
        chico
            .draw(|frame| render_pixel_office(frame, frame.area(), &app))
            .unwrap();
        let txt: String = chico
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|c| c.symbol())
            .collect();
        assert!(txt.contains("watchdog") && !txt.contains("Blackboard ("));
    }

    #[test]
    fn each_agent_shows_its_own_log_under_the_avatar() {
        use vaimaca_protocol::AgentEvent;
        let mut terminal = Terminal::new(TestBackend::new(150, 40)).unwrap();
        let mut app = TuiApp::new("mi_repo", "main");
        app.pixel_view = true;
        let busy = |id: &str, kind| ProviderStatusSnapshot {
            id: id.into(),
            kind,
            priority: 10,
            roles: vec![AgentRole::Implementer],
            state: ProviderState::Busy {
                task_id: format!("t-{id}"),
                since: Utc::now(),
            },
            turns_completed: 0,
            quota_hits: 0,
            tier: "pro".into(),
            window_turns: 0,
            budget: None,
        };
        app.providers = vec![
            busy("agy_cli", ProviderKind::AgyCli),
            busy("claude_code_cli", ProviderKind::ClaudeCodeCli),
        ];
        app.on_agent_event(&AgentEvent::ToolCall {
            task_id: "t-agy_cli".into(),
            provider_id: "agy_cli".into(),
            tool_name: "read_file".into(),
            summary: "RolesTab.tsx".into(),
            input_hash: None,
        });
        for i in 0..40 {
            app.on_agent_event(&AgentEvent::TextDelta {
                task_id: "t-claude_code_cli".into(),
                provider_id: "claude_code_cli".into(),
                text: format!("paso {i} de la revisión"),
            });
        }
        terminal
            .draw(|f| render_pixel_office(f, f.area(), &app))
            .unwrap();
        let rows: Vec<String> = terminal
            .backend()
            .buffer()
            .content()
            .chunks(150)
            .map(|r| r.iter().map(|c| c.symbol()).collect())
            .collect();
        let screen = rows.join("\n");
        assert!(screen.contains("log t-agy_cli"));
        assert!(screen.contains("read_file RolesTab.tsx"));
        // Se ve lo más reciente de claude y no lo más viejo.
        assert!(screen.contains("paso 39 de la revisión"));
        assert!(!screen.contains("paso 0 de la revisión"));
        // El log de agy queda en su columna (izquierda) y el de claude en la suya.
        let agy_row = rows
            .iter()
            .find(|r| r.contains("read_file RolesTab"))
            .unwrap();
        let col = agy_row.find("read_file").unwrap();
        assert!(col < agy_row.find("paso").unwrap_or(usize::MAX));
        // El búfer por agente está acotado.
        for i in 0..400 {
            app.on_agent_event(&AgentEvent::TextDelta {
                task_id: "t".into(),
                provider_id: "agy_cli".into(),
                text: format!("l{i}"),
            });
        }
        assert_eq!(
            app.provider_activity["agy_cli"].log.len(),
            crate::app::AGENT_LOG_CAPACITY
        );
    }

    #[test]
    fn each_launched_agent_gets_its_own_station_even_on_the_same_provider() {
        use vaimaca_daemon::PersistedRun;
        use vaimaca_protocol::{AgentEvent, TaskRecord, TaskSpec};
        let mut app = TuiApp::new("mi_repo", "main");
        app.pixel_view = true;
        let snap = |id: &str, kind, state| ProviderStatusSnapshot {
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
            snap(
                "agy_cli",
                ProviderKind::AgyCli,
                ProviderState::Busy {
                    task_id: "verificar-t4".into(),
                    since: Utc::now(),
                },
            ),
            snap(
                "claude_code_cli",
                ProviderKind::ClaudeCodeCli,
                ProviderState::Busy {
                    task_id: "verificar-t5".into(),
                    since: Utc::now(),
                },
            ),
            snap(
                "opencode_cli",
                ProviderKind::OpencodeCli,
                ProviderState::Ready,
            ),
        ];
        let run = |id: &str, provider: &str, agent: &str| {
            let mut task = TaskRecord::new(TaskSpec {
                id: id.into(),
                title: format!("Título {id}"),
                agent_name: Some(agent.into()),
                ..Default::default()
            });
            task.status = TaskStatus::Running;
            task.last_provider = Some(provider.into());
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
        };
        app.runs = vec![
            run("verificar-t4", "agy_cli", "acme-backend"),
            run("task-112320", "agy_cli", "acme-frontend"),
            run("verificar-t5", "claude_code_cli", "acme-frontend"),
        ];
        let tool = |task: &str, prov: &str, what: &str| AgentEvent::ToolCall {
            task_id: task.into(),
            provider_id: prov.into(),
            tool_name: "run_command".into(),
            summary: what.into(),
            input_hash: None,
        };
        app.on_agent_event(&tool("verificar-t4", "agy_cli", "mvnw-t4"));
        app.on_agent_event(&tool("task-112320", "agy_cli", "vitest-112320"));
        app.on_agent_event(&tool("verificar-t5", "claude_code_cli", "tsc-t5"));

        let names: Vec<String> = stations(&app)
            .iter()
            .map(|s| match s {
                Station::Agent { task_id, .. } => task_id.clone(),
                Station::Provider(p) => p.id.clone(),
                Station::Orchestrator => "orquestador".into(),
                Station::External(t) => t.key.clone(),
            })
            .collect();
        assert_eq!(
            names,
            vec![
                "verificar-t4",
                "task-112320",
                "verificar-t5",
                "opencode_cli"
            ],
            "una estación por agente lanzado y los proveedores libres al final"
        );

        let mut terminal = Terminal::new(TestBackend::new(200, 40)).unwrap();
        terminal
            .draw(|f| render_pixel_office(f, f.area(), &app))
            .unwrap();
        let rows: Vec<String> = terminal
            .backend()
            .buffer()
            .content()
            .chunks(200)
            .map(|r| r.iter().map(|c| c.symbol()).collect())
            .collect();
        let screen = rows.join("\n");
        if std::env::var_os("VAIMACA_DUMP").is_some() {
            eprintln!("{screen}");
        }
        for s in [
            "log verificar-t4",
            "log task-112320",
            "log verificar-t5",
            "@acme-backend",
        ] {
            assert!(screen.contains(s), "falta {s}");
        }
        // Cada log muestra solo lo de su agente: el de t4 está en su columna, a la izquierda del de 112320.
        let row = rows
            .iter()
            .find(|r| r.contains("⚙ run_command mvnw-t4") && r.contains("vitest-112320"))
            .expect("los logs de t4 y 112320 en la misma fila, en columnas distintas");
        assert!(row.find("mvnw-t4").unwrap() < row.find("vitest-112320").unwrap());
        assert!(screen.contains("Trabajando:3"));
        assert_eq!(app.task_logs["verificar-t4"].log.len(), 1);
        assert_eq!(app.provider_activity["agy_cli"].log.len(), 2);
    }

    fn screen_of(terminal: &Terminal<TestBackend>, width: usize) -> String {
        terminal
            .backend()
            .buffer()
            .content()
            .chunks(width)
            .map(|r| r.iter().map(|c| c.symbol()).collect::<String>())
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn el_orquestador_tiene_estacion_y_su_log_se_desplaza() {
        use vaimaca_protocol::AgentEvent;
        let mut terminal = Terminal::new(TestBackend::new(150, 40)).unwrap();
        let mut app = TuiApp::new("mi_repo", "main");
        app.pixel_view = true;
        app.swarm_running = Some("Permisos por rol".into());
        for i in 0..60 {
            app.on_agent_event(&AgentEvent::OrchestratorNotice {
                task_id: String::new(),
                message: format!("Sigue: corriendo `t{i}`"),
            });
        }
        app.on_agent_event(&AgentEvent::OrchestratorNotice {
            task_id: "t5".into(),
            message: format!(
                "{} `t5` atascado esperando tu OK",
                vaimaca_daemon::overseer::OVERSEER_PREFIX
            ),
        });
        terminal
            .draw(|f| render_pixel_office(f, f.area(), &app))
            .unwrap();
        let screen = screen_of(&terminal, 150);
        assert!(screen.contains("orquestador") && screen.contains("log orquestador"));
        assert!(screen.contains("TE NECESITA"));
        assert!(screen.contains("t5` atascado"));
        assert!(!screen.contains("corriendo `t0`"));
        assert!(app.pixel_log_max.get() > 0, "hay más log del que entra");

        // Subir hasta arriba muestra lo más viejo; bajar vuelve a lo último.
        app.pixel_scroll_log(isize::MAX);
        terminal
            .draw(|f| render_pixel_office(f, f.area(), &app))
            .unwrap();
        let screen = screen_of(&terminal, 150);
        assert!(screen.contains("corriendo `t0`"), "{screen}");
        // El separador avisa que abajo hay más (lo más reciente).
        assert!(screen.contains(&format!("log orquestador ↓{}", app.pixel_log_max.get())));
        app.pixel_scroll_log(-10_000);
        assert_eq!(app.pixel_log_scroll, 0);
    }

    #[test]
    fn con_muchas_estaciones_la_grilla_sigue_a_la_elegida() {
        let mut terminal = Terminal::new(TestBackend::new(120, 30)).unwrap();
        let mut app = TuiApp::new("mi_repo", "main");
        app.pixel_view = true;
        app.providers = (0..14)
            .map(|i| ProviderStatusSnapshot {
                id: format!("prov{i:02}"),
                kind: ProviderKind::ClaudeCodeCli,
                priority: 10,
                roles: vec![AgentRole::Implementer],
                state: ProviderState::Ready,
                turns_completed: 0,
                quota_hits: 0,
                tier: "pro".into(),
                window_turns: 0,
                budget: None,
            })
            .collect();
        terminal
            .draw(|f| render_pixel_office(f, f.area(), &app))
            .unwrap();
        let screen = screen_of(&terminal, 120);
        assert!(
            screen.contains("prov00") && !screen.contains("prov13"),
            "{screen}"
        );
        assert!(screen.contains("de 14"), "{screen}");

        // Elegir la última (← desde la primera da la vuelta) la trae a la vista.
        app.pixel_select(-1);
        terminal
            .draw(|f| render_pixel_office(f, f.area(), &app))
            .unwrap();
        let screen = screen_of(&terminal, 120);
        assert!(screen.contains("▶ prov13"), "{screen}");
        assert!(!screen.contains("prov00"));
    }

    #[test]
    fn el_orquestador_muestra_swarms_de_otros_worktrees_y_los_cortados() {
        let mut terminal = Terminal::new(TestBackend::new(150, 40)).unwrap();
        let mut app = TuiApp::new("mi_repo", "main");
        app.pixel_view = true;
        let entry = |holder: &str, lost| vaimaca_daemon::SwarmEntry {
            holder: holder.into(),
            title: "Permisos por rol".into(),
            repo_root: "/home/u/mi_repo-permisos-integ".into(),
            base_branch: "integ/release".into(),
            event_log: "/tmp/x/events.jsonl".into(),
            started_at: Utc::now(),
            heartbeat_at: Utc::now(),
            lost,
        };
        let own = std::path::Path::new("/home/u/mi_repo");
        app.set_external_swarms(vec![entry("1@h#a:swarm", false)], own);
        terminal
            .draw(|f| render_pixel_office(f, f.area(), &app))
            .unwrap();
        let screen = screen_of(&terminal, 150);
        assert!(
            screen.contains("SWARM") && screen.contains("1 swarm"),
            "{screen}"
        );
        assert!(
            screen.contains("mi_repo-permisos-integ (integ/release)"),
            "{screen}"
        );

        // Su proceso murió: se avisa una sola vez y la estación lo marca.
        app.set_external_swarms(vec![entry("1@h#a:swarm", true)], own);
        app.set_external_swarms(vec![entry("1@h#a:swarm", true)], own);
        terminal
            .draw(|f| render_pixel_office(f, f.area(), &app))
            .unwrap();
        let screen = screen_of(&terminal, 150);
        assert!(screen.contains("SWARM CORTADO"), "{screen}");
        assert_eq!(
            app.orchestrator
                .log
                .iter()
                .filter(|l| l.contains("se cortó"))
                .count(),
            1
        );
        assert!(app.status_message.contains("vaimaca swarm --resume"));
    }

    #[test]
    fn un_plan_parado_sin_swarm_vivo_se_avisa_una_vez_por_parada() {
        let mut app = TuiApp::new("mi_repo", "main");
        let plan = vaimaca_daemon::DagPlanFile {
            goal: "Pase a Dev".into(),
            base_branch: Some("dev".into()),
            tasks: vec![],
        };
        let item = || {
            vec![(
                std::path::PathBuf::from(".vaimaca/plans/p.toml"),
                plan.clone(),
            )]
        };
        let avisos = |app: &TuiApp| {
            app.logs
                .iter()
                .filter(|l| l.contains("ningún swarm vivo"))
                .count()
        };
        app.set_stalled_plans(item());
        app.set_stalled_plans(item());
        assert_eq!(avisos(&app), 1);
        assert!(app
            .status_message
            .contains("vaimaca swarm --resume .vaimaca/plans/p.toml --auto-merge --base dev"));
        // Se reanudó (ya no está parado) y vuelve a parar: nuevo aviso.
        app.set_stalled_plans(vec![]);
        app.set_stalled_plans(item());
        assert_eq!(avisos(&app), 2);
    }

    #[test]
    fn las_tareas_de_otros_worktrees_tienen_estacion_y_sus_permisos_se_enrutan() {
        use vaimaca_protocol::AgentEvent;
        let mut terminal = Terminal::new(TestBackend::new(150, 40)).unwrap();
        let mut app = TuiApp::new("mi_repo", "main");
        app.pixel_view = true;
        let other = std::path::PathBuf::from("/home/u/mi_repo-dev-feature");
        let task = crate::app::ExternalTask {
            key: "mi_repo-dev-feature/b1".into(),
            worktree: "mi_repo-dev-feature".into(),
            entry: vaimaca_daemon::TaskEntry {
                holder: "1@h#a:0".into(),
                task_id: "b1".into(),
                title: "Alta de rol".into(),
                repo_root: other.clone(),
                base_branch: "dev-feature".into(),
                event_log: "/x".into(),
                started_at: Utc::now(),
                heartbeat_at: Utc::now(),
                lost: false,
            },
            run: None,
        };
        let req = vaimaca_protocol::PermissionRequest {
            id: 7,
            task_id: "b1".into(),
            provider_id: "claude".into(),
            tool_name: "Bash".into(),
            input: serde_json::json!({"command": "./mvnw test"}),
            created_at: Utc::now(),
        };
        app.set_external_tasks(vec![task], vec![(other.clone(), req)]);
        app.on_agent_event(&AgentEvent::ToolCall {
            task_id: "mi_repo-dev-feature/b1".into(),
            provider_id: "claude".into(),
            tool_name: "Bash".into(),
            summary: "./mvnw test".into(),
            input_hash: None,
        });
        terminal
            .draw(|f| render_pixel_office(f, f.area(), &app))
            .unwrap();
        let screen = screen_of(&terminal, 150);
        assert!(screen.contains("mi_repo-dev-feature · b1"), "{screen}");
        assert!(screen.contains("Bash ./mvnw test"), "{screen}");

        // El pedido entra con id propio (negativo) que se traduce al worktree y al id real.
        let p = &app.external_permissions[0];
        assert!(p.id < 0 && p.task_id == "mi_repo-dev-feature/b1");
        assert_eq!(app.permission_origin[&p.id], (other, 7));
        let id = p.id;
        app.resolve_permission(id);
        assert!(app.external_permissions.is_empty());
    }
}
