//! El watchdog de Pixel HQ: un bulldog que vigila a los agentes.
//!
//! Duerme si no hay tareas en curso, vigila (mueve la cola) mientras trabajan, gruñe cuando el
//! monitor avisa inactividad y ladra cuando corta a un agente atascado.

use crate::app::TuiApp;
use crate::pixel::PixelGrid;
use chrono::{Duration, Utc};
use ratatui::layout::{Alignment, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Paragraph, Wrap};
use ratatui::Frame;
use vaimaca_protocol::TaskStatus;

type Rgb = (u8, u8, u8);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DogMood {
    Sleeping,
    Watching,
    Growling,
    Barking,
}

const FAWN: Rgb = (201, 148, 96);
const FAWN_DARK: Rgb = (150, 102, 62);
const WHITE: Rgb = (240, 232, 218);
const NOSE: Rgb = (28, 26, 30);
const EYE: Rgb = (24, 22, 28);
const COLLAR: Rgb = (196, 38, 46);
const STUD: Rgb = (226, 232, 240);
const TONGUE: Rgb = (236, 112, 140);
const WALL: Rgb = (22, 26, 36);
const FLOOR: Rgb = (30, 35, 48);

/// Estado del bulldog según los avisos del monitor y las tareas en curso.
pub fn dog_mood(app: &TuiApp) -> DogMood {
    let now = Utc::now();
    let running = app.runs.iter().any(|r| {
        matches!(
            r.task.status,
            TaskStatus::Running | TaskStatus::Verifying | TaskStatus::CrossReview
        )
    });
    if let Some(alert) = &app.watchdog_alert {
        let age = now - alert.at;
        if alert.severe && age < Duration::minutes(10) {
            return DogMood::Barking;
        }
        if !alert.severe && running && age < Duration::minutes(5) {
            return DogMood::Growling;
        }
    }
    // Tareas que el monitor bloqueó desde otra ventana o proceso.
    let blocked_by_monitor = app.runs.iter().any(|r| {
        r.task.status == TaskStatus::Blocked
            && r.stop_reason
                .as_deref()
                .is_some_and(|s| s.starts_with("Monitor:"))
            && now - r.updated_at < Duration::minutes(10)
    });
    if blocked_by_monitor {
        DogMood::Barking
    } else if running {
        DogMood::Watching
    } else {
        DogMood::Sleeping
    }
}

/// Bulldog sentado de frente, 18×12 píxeles (6 filas de terminal), del mismo tamaño que las
/// estaciones de los agentes. Se dibuja desde una plantilla de caracteres:
/// `f` pelaje, `d` pelaje oscuro, `w` blanco, `N` nariz/boca, `E` ojo, `s` tacha, `t` diente,
/// `c` collar, `T` lengua, `.` transparente (queda la pared).
const BASE: [&str; 12] = [
    "..................",
    "....dd..ffff..dd..",
    "...dddfffwwfffddd.",
    "....ffEffwwffEff..",
    "...ffffwwNNwwffff.",
    "...dfwwwwwwwwwwfd.",
    "....dwwwwddwwwwd..",
    "....cscccsscccsc..",
    "...ffffwwwwwwffff.",
    "...fffffwwwwfffff.",
    ".....fff....fff...",
    ".....www....www...",
];

fn put_row(g: &mut PixelGrid, y: usize, row: &str, eye: Rgb, stud: Rgb) {
    for (x, ch) in row.chars().enumerate() {
        let color = match ch {
            'f' => FAWN,
            'd' => FAWN_DARK,
            'w' => WHITE,
            'N' => NOSE,
            'E' => eye,
            's' => stud,
            't' => STUD,
            'c' => COLLAR,
            'T' => TONGUE,
            _ => continue,
        };
        g.set(x, y, color);
    }
}

pub fn build_bulldog_sprite(mood: DogMood, frame: u64) -> Vec<Line<'static>> {
    let mut g = PixelGrid::new(18, 12);
    g.fill_rect(0, 0, 18, 10, WALL);
    g.fill_rect(0, 10, 18, 2, FLOOR);

    let mut rows: Vec<String> = BASE.iter().map(|r| r.to_string()).collect();
    let set = |rows: &mut Vec<String>, y: usize, x: usize, ch: char| {
        let mut chars: Vec<char> = rows[y].chars().collect();
        chars[x] = ch;
        rows[y] = chars.into_iter().collect();
    };

    let barking_open = mood == DogMood::Barking && (frame / 2).is_multiple_of(2);
    let mut eye = EYE;
    match mood {
        DogMood::Sleeping => {
            // Ojos cerrados (rayita) y la cabeza un poco caída.
            rows[3] = "....ffddfwwfddff..".into();
        }
        DogMood::Watching => {
            let blink = (frame % 41) < 2;
            if blink {
                rows[3] = "....ffdffwwffdff..".into();
            } else {
                // Mira a un lado y al otro.
                let look: isize = match (frame / 12) % 4 {
                    1 => -1,
                    3 => 1,
                    _ => 0,
                };
                rows[3] = "....fffffwwfffff..".into();
                let (l, r) = ((6 + look) as usize, (13 + look) as usize);
                set(&mut rows, 3, l, 'E');
                set(&mut rows, 3, r, 'E');
            }
        }
        DogMood::Growling | DogMood::Barking => {
            // Orejas paradas, ceño fruncido, ojos encendidos y dientes de abajo a la vista.
            rows[0] = "....d.........d...".into();
            rows[2] = "...dddddfwwfddddd.".into();
            eye = if mood == DogMood::Barking {
                (248, 113, 113)
            } else {
                (250, 204, 21)
            };
            rows[6] = if barking_open {
                "....dtNNNTTNNNtd..".into()
            } else {
                "....dNtNNNNNNtNd..".into()
            };
        }
    }

    // Al ladrar salta: todo el perro sube un píxel (la pared queda igual).
    let lift = usize::from(barking_open);
    let stud = if mood == DogMood::Barking && frame.is_multiple_of(2) {
        (254, 240, 138)
    } else {
        STUD
    };
    for (y, row) in rows.iter().enumerate() {
        let target = if y >= 10 { y } else { y.saturating_sub(lift) };
        put_row(&mut g, target, row, eye, stud);
    }

    // Cola: se mueve mientras vigila.
    let tail_y = match mood {
        DogMood::Watching if (frame / 2).is_multiple_of(2) => 7,
        DogMood::Watching => 9,
        DogMood::Growling | DogMood::Barking => 7,
        DogMood::Sleeping => 9,
    };
    g.set(17, tail_y, FAWN_DARK);
    g.set(17, 8, FAWN_DARK);

    // Plato de agua.
    g.fill_rect(15, 11, 3, 1, (56, 189, 248));

    // Zzz al dormir; "!" al ladrar; vibración al gruñir.
    match mood {
        DogMood::Sleeping => {
            let zy = 3 - ((frame / 6) % 2) as usize;
            g.set(1, zy, (147, 197, 253));
            g.set(2, zy - 1, (96, 165, 250));
            g.set(3, zy - 2, (59, 130, 246));
        }
        DogMood::Barking => {
            if (frame / 2).is_multiple_of(2) {
                g.fill_rect(1, 2, 1, 3, (239, 68, 68));
                g.set(1, 6, (239, 68, 68));
            }
        }
        DogMood::Growling => {
            g.set(1, 5 + (frame % 2) as usize, (250, 204, 21));
            g.set(17, 6 - (frame % 2) as usize, (250, 204, 21));
        }
        DogMood::Watching => {}
    }

    // LED de la caseta, como en las estaciones.
    let led = match mood {
        DogMood::Sleeping => (55, 65, 81),
        DogMood::Watching => (74, 222, 128),
        DogMood::Growling => (250, 204, 21),
        DogMood::Barking if (frame / 2).is_multiple_of(2) => (239, 68, 68),
        DogMood::Barking => (120, 30, 30),
    };
    g.fill_rect(0, 0, 2, 1, led);

    g.to_lines()
}

/// Estación del watchdog en Pixel HQ: el bulldog, su estado y los últimos avisos del monitor.
pub fn render_watchdog_card(frame: &mut Frame<'_>, area: Rect, app: &TuiApp) {
    let mood = dog_mood(app);
    let running = app
        .runs
        .iter()
        .filter(|r| {
            matches!(
                r.task.status,
                TaskStatus::Running | TaskStatus::Verifying | TaskStatus::CrossReview
            )
        })
        .count();
    let (color, status, bubble) = match mood {
        DogMood::Sleeping => (
            Color::DarkGray,
            "💤 DUERME".to_string(),
            "zZz nadie a quien vigilar".to_string(),
        ),
        DogMood::Watching => (
            Color::Green,
            "🐶 VIGILA".to_string(),
            format!(
                "👀 vigilando {running} agente{}",
                if running == 1 { "" } else { "s" }
            ),
        ),
        DogMood::Growling => (
            Color::Yellow,
            "⚠ GRUÑE".to_string(),
            app.watchdog_alert
                .as_ref()
                .map(|a| format!("grrr… {}", a.message))
                .unwrap_or_else(|| "grrr…".into()),
        ),
        DogMood::Barking => (
            Color::Red,
            "🚨 ¡GUAU!".to_string(),
            app.watchdog_alert
                .as_ref()
                .filter(|a| a.severe)
                .map(|a| format!("¡GUAU! {}", a.message))
                .unwrap_or_else(|| "¡GUAU! tarea bloqueada por atasco".into()),
        ),
    };

    let block = Block::default()
        .title(" 🐶 watchdog ")
        .borders(Borders::ALL)
        .border_style(Style::default().fg(color));
    let inner = block.inner(area);
    frame.render_widget(block, area);
    let inner_w = inner.width.saturating_sub(2).max(8) as usize;

    let mut lines: Vec<Line<'static>> = Vec::new();
    if inner.height >= 8 {
        lines.push(Line::from(Span::styled(
            format!("💬 {}", bubble.chars().take(inner_w).collect::<String>()),
            Style::default().fg(color),
        )));
    }
    lines.extend(build_bulldog_sprite(mood, app.anim_frame));
    if inner.height >= 7 {
        lines.push(Line::from(Span::styled(
            status,
            Style::default().fg(color).add_modifier(Modifier::BOLD),
        )));
    }
    let header_h = (lines.len() as u16).min(inner.height);
    frame.render_widget(
        Paragraph::new(lines).alignment(Alignment::Center),
        Rect {
            height: header_h,
            ..inner
        },
    );

    // Debajo, los últimos avisos del monitor (más reciente abajo).
    let log_area = Rect {
        y: inner.y + header_h,
        height: inner.height.saturating_sub(header_h),
        ..inner
    };
    if log_area.height >= 2 {
        let entries: Vec<Line<'static>> = app
            .logs
            .iter()
            .filter(|l| l.starts_with("🐶"))
            .rev()
            .take(log_area.height as usize)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .map(|l| Line::from(Span::styled(l.clone(), Style::default().fg(Color::Gray))))
            .collect();
        let body = if entries.is_empty() {
            vec![Line::from(Span::styled(
                "sin avisos",
                Style::default().fg(Color::DarkGray),
            ))]
        } else {
            entries
        };
        frame.render_widget(Paragraph::new(body).wrap(Wrap { trim: true }), log_area);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::WatchdogAlert;

    #[test]
    fn sprite_is_six_rows_in_every_mood() {
        for mood in [
            DogMood::Sleeping,
            DogMood::Watching,
            DogMood::Growling,
            DogMood::Barking,
        ] {
            for f in 0..4 {
                let lines = build_bulldog_sprite(mood, f);
                assert_eq!(lines.len(), 6);
                assert!(lines.iter().all(|l| l.spans.len() == 18));
            }
        }
    }

    #[test]
    fn barks_after_a_stall_and_sleeps_without_tasks() {
        let mut app = TuiApp::new("demo", "main");
        assert_eq!(dog_mood(&app), DogMood::Sleeping);
        app.watchdog_alert = Some(WatchdogAlert {
            message: "claude quedó atascado (sin actividad: sin actividad hace 20 min)".into(),
            at: Utc::now(),
            severe: true,
        });
        assert_eq!(dog_mood(&app), DogMood::Barking);
        app.watchdog_alert.as_mut().unwrap().at = Utc::now() - Duration::minutes(30);
        assert_eq!(dog_mood(&app), DogMood::Sleeping);
    }
}
