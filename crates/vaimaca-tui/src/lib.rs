pub mod app;
pub mod bulldog;
pub mod monitor;
pub mod pixel;
pub mod processes;
pub mod response;
pub mod ui;

pub use app::*;
pub use pixel::*;
pub use ui::*;

use anyhow::Result;
use crossterm::event::{
    self, DisableMouseCapture, EnableMouseCapture, Event, KeyCode, KeyEventKind, KeyModifiers,
    MouseButton, MouseEventKind,
};
use crossterm::execute;
use crossterm::terminal::{
    disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen,
};
use ratatui::backend::CrosstermBackend;
use ratatui::layout::Position;
use ratatui::Terminal;
use std::io;
use std::path::PathBuf;
use std::time::{Duration, Instant};
use vaimaca_daemon::{format_event_line, start_daemon_server, DaemonRuntime, TaskRunner};
use vaimaca_protocol::{AgentRole, PermissionDecision};

/// Launches the interactive Vaimaca Ratatui TUI backed by an embedded local Daemon
/// (exposing live `/rpc`, `/ws`, and `/mcp` endpoints on an ephemeral localhost port).
pub async fn run_tui(runner: TaskRunner, base_branch: String) -> Result<()> {
    run_tui_with_options(runner, base_branch, false).await
}

/// Launches the interactive Vaimaca TUI with optional initial Pixel HQ view (`--pixel`).
/// Otros worktrees del mismo repo (p. ej. `mi_repo-convergencia`) con tareas que alguna
/// ejecución viva tiene tomadas: la TUI solo ve su propio `state.sqlite` y no los mostraría.
async fn other_worktrees_with_active_tasks(repo_root: &std::path::Path) -> Vec<String> {
    let Ok(out) = tokio::process::Command::new("git")
        .args(["worktree", "list", "--porcelain"])
        .current_dir(repo_root)
        .output()
        .await
    else {
        return Vec::new();
    };
    let me = std::fs::canonicalize(repo_root).unwrap_or_else(|_| repo_root.to_path_buf());
    let mut found = Vec::new();
    for line in String::from_utf8_lossy(&out.stdout).lines() {
        let Some(path) = line.strip_prefix("worktree ") else {
            continue;
        };
        let path = std::path::PathBuf::from(path);
        let canon = std::fs::canonicalize(&path).unwrap_or_else(|_| path.clone());
        // Los worktrees de tareas viven dentro de `.vaimaca/worktrees/` y comparten el estado.
        if canon == me || path.components().any(|c| c.as_os_str() == ".vaimaca") {
            continue;
        }
        if !path.join(".vaimaca/state.sqlite").exists() {
            continue;
        }
        let Ok(store) = vaimaca_daemon::SqliteStore::open(&path) else {
            continue;
        };
        let active = store
            .list_runs()
            .unwrap_or_default()
            .iter()
            .filter(|r| store.claim_holder(&r.task.spec.id).ok().flatten().is_some())
            .count();
        if active > 0 {
            let name = path
                .file_name()
                .map(|n| n.to_string_lossy().to_string())
                .unwrap_or_else(|| path.display().to_string());
            found.push(format!("{name} ({active})"));
        }
    }
    found
}

pub async fn run_tui_with_options(
    runner: TaskRunner,
    base_branch: String,
    start_in_pixel: bool,
) -> Result<()> {
    let daemon = start_daemon_server(0, runner, base_branch.clone()).await?;
    let runtime = daemon.runtime.clone();
    let mut events_rx = runtime.subscribe();

    let mut app = TuiApp::new(&runtime.runner().config().project.name, &base_branch);
    app.daemon_url = Some(format!("http://{}", daemon.addr));
    app.repo_root = runtime.runner().git().repo_root().to_path_buf();
    app.workdir = runtime
        .runner()
        .store()
        .sqlite()
        .db_path()
        .display()
        .to_string();
    app.routing_strategy =
        format!("{:?}", runtime.runner().config().routing.strategy).to_lowercase();
    app.other_active = other_worktrees_with_active_tasks(runtime.runner().git().repo_root()).await;
    if start_in_pixel {
        app.toggle_pixel_view();
    }

    if let Ok(snap) = runtime.snapshot().await {
        app.apply_snapshot(snap);
        refresh_selected_diff(&runtime, &mut app).await;
    }
    // Trabajo de una sesión anterior: preguntar antes de que se relance algo duplicado.
    app.offer_pending_work(vaimaca_daemon::find_pending_work(runtime.runner()).await);

    enable_raw_mode()?;
    let mut stdout = io::stdout();
    execute!(stdout, EnterAlternateScreen, EnableMouseCapture)?;
    let backend = CrosstermBackend::new(stdout);
    let mut terminal = Terminal::new(backend)?;

    let res = tui_event_loop(&mut terminal, &runtime, &mut events_rx, &mut app).await;

    disable_raw_mode()?;
    execute!(
        terminal.backend_mut(),
        LeaveAlternateScreen,
        DisableMouseCapture
    )?;
    terminal.show_cursor()?;
    // Las tareas lanzadas desde esta TUI corren en este proceso y sus agentes en su propia
    // sesión: sin cancelarlas, al salir quedarían agentes (y sus builds) huérfanos.
    if runtime.has_local_tasks_running() {
        println!("Cerrando: se cancelan las tareas lanzadas desde esta ventana…");
        runtime.cancel_all();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        while runtime.has_local_tasks_running() && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    }
    daemon.shutdown();

    res
}

/// Sigue los `events.jsonl` de las tareas que otra ejecución tiene tomadas y los avisos de
/// los orquestadores de swarms de otros procesos (de cualquier worktree o rama, por el
/// registro global), desde donde quedó la última lectura. Al descubrir un archivo arranca
/// cerca del final (las últimas líneas) para no repetir toda su historia.
#[derive(Default)]
struct ExternalEventTail {
    offsets: std::collections::HashMap<std::path::PathBuf, u64>,
    last_scan: Option<Instant>,
    last_registry: Option<Instant>,
    registry: Option<vaimaca_daemon::SwarmRegistry>,
    /// `state.sqlite` de otros worktrees, abiertos una vez.
    stores: std::collections::HashMap<std::path::PathBuf, vaimaca_daemon::SqliteStore>,
}

/// Lo que el registro global dice de otros procesos (se lee cada ~3 s).
struct ExternalScan {
    swarms: Vec<vaimaca_daemon::SwarmEntry>,
    tasks: Vec<crate::app::ExternalTask>,
    permissions: Vec<(std::path::PathBuf, vaimaca_protocol::PermissionRequest)>,
}

/// Cambia el id de tarea de un evento (los de otro worktree pasan a `worktree/tarea`).
fn retag_task(ev: &mut vaimaca_protocol::AgentEvent, key: &str) {
    use vaimaca_protocol::AgentEvent as E;
    match ev {
        E::TurnStarted { task_id, .. }
        | E::TextDelta { task_id, .. }
        | E::ToolCall { task_id, .. }
        | E::ToolProgress { task_id, .. }
        | E::ToolDenied { task_id, .. }
        | E::UsageUpdate { task_id, .. }
        | E::TurnFinished { task_id, .. }
        | E::OrchestratorNotice { task_id, .. } => *task_id = key.to_string(),
        E::QuotaWarning { .. } => {}
    }
}

impl ExternalEventTail {
    const BACKLOG_BYTES: u64 = 8 * 1024;

    /// Eventos nuevos y, cada ~3 s, lo que hay en otros procesos (`None` si no tocaba).
    fn poll(
        &mut self,
        runtime: &DaemonRuntime,
    ) -> (Vec<vaimaca_protocol::AgentEvent>, Option<ExternalScan>) {
        if self
            .last_scan
            .is_some_and(|t| t.elapsed() < Duration::from_millis(700))
        {
            return (Vec::new(), None);
        }
        self.last_scan = Some(Instant::now());
        let me = format!("{}:", vaimaca_daemon::claim_holder_id());
        let sqlite = runtime.runner().store().sqlite();
        let repo_root = runtime.runner().git().repo_root().to_path_buf();
        let runs_dir = repo_root.join(".vaimaca/runs");
        let mut out = Vec::new();
        for run in sqlite.list_runs().unwrap_or_default() {
            let id = &run.task.spec.id;
            let Some(holder) = sqlite.claim_holder(id).ok().flatten() else {
                continue;
            };
            if holder.starts_with(&me) {
                continue;
            }
            let path = runs_dir.join(id).join(vaimaca_daemon::EVENT_LOG_FILE);
            out.extend(self.read_new(&path, &me).into_iter().map(|(_, ev)| ev));
        }

        let mut swarms = None;
        if self
            .last_registry
            .is_none_or(|t| t.elapsed() >= Duration::from_secs(3))
        {
            self.last_registry = Some(Instant::now());
            if self.registry.is_none() {
                self.registry = vaimaca_daemon::SwarmRegistry::open_global().ok();
            }
            let list: Vec<_> = self
                .registry
                .as_ref()
                .and_then(|r| r.list().ok())
                .unwrap_or_default()
                .into_iter()
                .filter(|e| !e.holder.starts_with(&me))
                .collect();
            for entry in &list {
                // Los avisos de otro worktree llevan su nombre delante.
                let tag = (entry.repo_root != repo_root).then(|| {
                    entry
                        .repo_root
                        .file_name()
                        .map(|n| n.to_string_lossy().to_string())
                        .unwrap_or_default()
                });
                for (_, mut ev) in self.read_new(&entry.event_log, &me) {
                    if let (
                        Some(tag),
                        vaimaca_protocol::AgentEvent::OrchestratorNotice { message, .. },
                    ) = (&tag, &mut ev)
                    {
                        *message =
                            match message.strip_prefix(vaimaca_daemon::overseer::OVERSEER_PREFIX) {
                                Some(rest) => format!(
                                    "{} [{tag}] {}",
                                    vaimaca_daemon::overseer::OVERSEER_PREFIX,
                                    rest.trim()
                                ),
                                None => format!("[{tag}] {message}"),
                            };
                    }
                    out.push(ev);
                }
            }
            // Tareas de otros worktrees: su log en vivo, su estado y sus permisos pendientes.
            let entries: Vec<_> = self
                .registry
                .as_ref()
                .and_then(|r| r.list_tasks().ok())
                .unwrap_or_default()
                .into_iter()
                .filter(|e| e.repo_root != repo_root)
                .collect();
            let mut tasks = Vec::new();
            let mut repos: Vec<std::path::PathBuf> = Vec::new();
            for entry in entries {
                let worktree = crate::app::worktree_name(&entry.repo_root);
                let key = format!("{worktree}/{}", entry.task_id);
                for (_, mut ev) in self.read_new(&entry.event_log, &me) {
                    retag_task(&mut ev, &key);
                    out.push(ev);
                }
                let run = self
                    .store_for(&entry.repo_root)
                    .and_then(|st| st.load_run(&entry.task_id).ok().flatten());
                if !repos.contains(&entry.repo_root) {
                    repos.push(entry.repo_root.clone());
                }
                tasks.push(crate::app::ExternalTask {
                    key,
                    worktree,
                    entry,
                    run,
                });
            }
            let mut permissions = Vec::new();
            for repo in repos {
                if let Some(st) = self.store_for(&repo) {
                    for req in st.permission_pending().unwrap_or_default() {
                        permissions.push((repo.clone(), req));
                    }
                }
            }
            swarms = Some(ExternalScan {
                swarms: list,
                tasks,
                permissions,
            });
        }
        (out, swarms)
    }

    fn store_for(&mut self, repo: &std::path::Path) -> Option<&vaimaca_daemon::SqliteStore> {
        if !self.stores.contains_key(repo) {
            if !repo.join(".vaimaca/state.sqlite").exists() {
                return None;
            }
            let st = vaimaca_daemon::SqliteStore::open(repo).ok()?;
            self.stores.insert(repo.to_path_buf(), st);
        }
        self.stores.get(repo)
    }

    /// Lo agregado a `path` desde la última lectura, sin los eventos de este proceso.
    fn read_new(
        &mut self,
        path: &std::path::Path,
        me: &str,
    ) -> Vec<(String, vaimaca_protocol::AgentEvent)> {
        let Ok(meta) = std::fs::metadata(path) else {
            return Vec::new();
        };
        let len = meta.len();
        let (start, fresh) = match self.offsets.get(path) {
            Some(o) if *o <= len => (*o, false),
            // El archivo se reinició (superó el tope): desde el principio.
            Some(_) => (0, false),
            None => (len.saturating_sub(Self::BACKLOG_BYTES), true),
        };
        self.offsets.insert(path.to_path_buf(), start);
        if start == len {
            return Vec::new();
        }
        let Ok(mut f) = std::fs::File::open(path) else {
            return Vec::new();
        };
        use std::io::{Read, Seek, SeekFrom};
        if f.seek(SeekFrom::Start(start)).is_err() {
            return Vec::new();
        }
        let mut buf = Vec::new();
        let _ = f.take(len - start).read_to_end(&mut buf);
        // Solo líneas completas; lo que sigue se lee en la próxima vuelta.
        let Some(last_nl) = buf.iter().rposition(|b| *b == b'\n') else {
            return Vec::new();
        };
        let text = String::from_utf8_lossy(&buf[..=last_nl]);
        let mut lines = text.lines();
        if fresh && start > 0 {
            lines.next(); // probablemente cortada a la mitad
        }
        let mut out = Vec::new();
        for line in lines {
            if let Ok(le) = serde_json::from_str::<vaimaca_daemon::LoggedEvent>(line) {
                if !le.holder.starts_with(me) {
                    out.push((le.holder, le.ev));
                }
            }
        }
        self.offsets
            .insert(path.to_path_buf(), start + last_nl as u64 + 1);
        out
    }
}

async fn tui_event_loop(
    terminal: &mut Terminal<CrosstermBackend<io::Stdout>>,
    runtime: &DaemonRuntime,
    events_rx: &mut tokio::sync::broadcast::Receiver<vaimaca_protocol::AgentEvent>,
    app: &mut TuiApp,
) -> Result<()> {
    let mut last_snapshot_at = Instant::now();
    let mut last_anim_at = Instant::now();
    let mut last_diff_key: Option<(String, vaimaca_protocol::TaskStatus)> = app
        .current_run()
        .map(|r| (r.task.spec.id.clone(), r.task.status));

    let mut external = ExternalEventTail::default();
    let mut last_stalled_check = Instant::now();
    loop {
        // Drain any live AgentEvents pushed by background tasks.
        while let Ok(ev) = events_rx.try_recv() {
            app.on_agent_event(&ev);
            app.push_log(format_event_line(&ev));
        }
        // Y los de tareas que corren en otro proceso (otra TUI, `vaimaca run/retry/swarm`).
        let (external_events, swarms) = external.poll(runtime);
        for ev in external_events {
            app.on_agent_event(&ev);
            app.push_log(format_event_line(&ev));
        }
        if let Some(scan) = swarms {
            app.set_external_swarms(scan.swarms, runtime.runner().git().repo_root());
            app.set_external_tasks(scan.tasks, scan.permissions);
        }
        // Planes con tareas por hacer y ningún swarm vivo que las tome (VM-033).
        if last_stalled_check.elapsed() >= Duration::from_secs(30) {
            last_stalled_check = Instant::now();
            let runner = runtime.runner();
            app.set_stalled_plans(
                vaimaca_daemon::stalled_plans(runner.store(), runner.git().repo_root()).await,
            );
        }

        // Un plan de swarm terminó de planificarse: mostrar su vista previa para confirmar.
        if app.input_mode == InputMode::Normal {
            if let Some(preview) = runtime.take_swarm_preview() {
                app.status_message = format!("Plan listo: {} · confirme o cancele", preview.title);
                app.open_swarm_preview(preview, false);
            }
        }

        // Advance sprite animation clock on real wall time (~8 FPS), unaffected by mouse events.
        if last_anim_at.elapsed() >= Duration::from_millis(120) {
            app.anim_frame = app.anim_frame.wrapping_add(1);
            last_anim_at = Instant::now();
        }

        // Refresh SQLite + provider cooldown snapshot every ~500ms of wall time (never per mouse-move).
        if last_snapshot_at.elapsed() >= Duration::from_millis(500) {
            last_snapshot_at = Instant::now();
            // Pedidos de permiso de los agentes (de esta u otra ventana de Vaimaca).
            let sqlite = runtime.runner().store().sqlite().clone();
            if let Ok(Ok(mut queue)) =
                tokio::task::spawn_blocking(move || sqlite.permission_pending()).await
            {
                // Más los de otros worktrees (registro global), con el worktree en el nombre.
                queue.extend(app.external_permissions.iter().cloned());
                if app.set_permission_queue(queue) {
                    // Campana de la terminal: hay alguien esperando.
                    use std::io::Write;
                    let _ = io::stdout().write_all(b"\x07");
                    let _ = io::stdout().flush();
                    if let Some(r) = app.current_permission() {
                        app.status_message = format!(
                            "🔐 {} pide permiso: {} {}",
                            r.task_id,
                            r.tool_name,
                            r.what()
                        );
                    }
                }
            }
            if let Ok(snap) = runtime.snapshot().await {
                app.apply_snapshot(snap);
                let cur_key = app
                    .current_run()
                    .map(|r| (r.task.spec.id.clone(), r.task.status));
                if cur_key != last_diff_key {
                    last_diff_key = cur_key;
                    app.detail_scroll = 0;
                    refresh_selected_diff(runtime, app).await;
                }
            }
        }

        // Tareas que terminaron: archivos que tocaron y popup de resumen (con campana).
        let missing: Vec<String> = app
            .summary_queue
            .iter()
            .filter(|id| !app.summary_files.contains_key(*id))
            .cloned()
            .collect();
        for id in missing {
            let files = summary_files_of(runtime, app, &id).await;
            app.summary_files.insert(id, files);
        }
        if app.maybe_open_summary() {
            use std::io::Write;
            let _ = io::stdout().write_all(b"\x07");
            let _ = io::stdout().flush();
            if app.showing_swarm_summary() {
                app.status_message = "🧭 Swarm terminado · [Enter] cerrar el informe".into();
            } else if let Some(r) = app.summary_task() {
                app.status_message = format!(
                    "✔ `{}` terminó: {:?} · [Enter] cerrar el resumen",
                    r.task.spec.id, r.task.status
                );
            }
        }

        terminal.draw(|frame| render_app(frame, app))?;

        // Wait up to 80ms for the first input event, then drain all queued events (skipping mouse moves)
        // so keypresses like `p`, `z`, `r`, `q` always react instantaneously.
        if event::poll(Duration::from_millis(80))? {
            let mut should_quit = false;
            loop {
                match event::read()? {
                    Event::Mouse(mouse) if app.input_mode == InputMode::SwarmConfirm => {
                        match mouse.kind {
                            MouseEventKind::ScrollDown => app.scroll_swarm(3),
                            MouseEventKind::ScrollUp => app.scroll_swarm(-3),
                            _ => {}
                        }
                    }
                    Event::Mouse(mouse) if app.input_mode == InputMode::TaskSummary => {
                        match mouse.kind {
                            MouseEventKind::ScrollDown => app.scroll_summary(3),
                            MouseEventKind::ScrollUp => app.scroll_summary(-3),
                            _ => {}
                        }
                    }
                    // Pixel HQ: la rueda sobre una estación la elige y mueve su log; el clic la elige.
                    Event::Mouse(mouse)
                        if app.input_mode == InputMode::Normal && app.pixel_view =>
                    {
                        let acts = matches!(
                            mouse.kind,
                            MouseEventKind::ScrollUp
                                | MouseEventKind::ScrollDown
                                | MouseEventKind::Down(MouseButton::Left)
                        );
                        if let Some(idx) = app
                            .pixel_station_at(mouse.column, mouse.row)
                            .filter(|_| acts)
                        {
                            if idx != app.pixel_selected {
                                app.pixel_selected = idx;
                                app.pixel_log_scroll = 0;
                            }
                            match mouse.kind {
                                MouseEventKind::ScrollUp => app.pixel_scroll_log(3),
                                MouseEventKind::ScrollDown => app.pixel_scroll_log(-3),
                                _ => {}
                            }
                        }
                    }
                    Event::Mouse(mouse) if app.input_mode == InputMode::Normal => {
                        let pos = Position::new(mouse.column, mouse.row);
                        match mouse.kind {
                            MouseEventKind::ScrollDown => {
                                if app.diff_fullscreen || app.diff_area.contains(pos) {
                                    app.scroll_detail_down(3);
                                } else if app.tasks_area.contains(pos) {
                                    app.select_next();
                                    app.detail_scroll = 0;
                                    refresh_selected_diff(runtime, app).await;
                                }
                            }
                            MouseEventKind::ScrollUp => {
                                if app.diff_fullscreen || app.diff_area.contains(pos) {
                                    app.scroll_detail_up(3);
                                } else if app.tasks_area.contains(pos) {
                                    app.select_prev();
                                    app.detail_scroll = 0;
                                    refresh_selected_diff(runtime, app).await;
                                }
                            }
                            MouseEventKind::Down(MouseButton::Left) => {
                                app.focus_panel_at(mouse.column, mouse.row);
                            }
                            _ => {}
                        }
                    }
                    Event::Key(key) => {
                        if key.kind != KeyEventKind::Press {
                            if !event::poll(Duration::from_millis(0))? {
                                break;
                            }
                            continue;
                        }
                        if key.modifiers.contains(KeyModifiers::CONTROL)
                            && key.code == KeyCode::Char('c')
                        {
                            should_quit = true;
                            break;
                        }

                        match app.input_mode {
                            InputMode::NewTaskPrompt => match key.code {
                                KeyCode::Esc => app.close_modal(),
                                KeyCode::Backspace => {
                                    app.prompt_buffer.pop();
                                }
                                KeyCode::Enter => {
                                    let goal = app.prompt_buffer.trim().to_string();
                                    let agent = app.current_agent_name().map(String::from);
                                    app.close_modal();
                                    if !goal.is_empty() {
                                        let tid = runtime.spawn_task(
                                            goal,
                                            None,
                                            AgentRole::Implementer,
                                            app.cross_review_enabled,
                                            false,
                                            None,
                                            agent.clone(),
                                        );
                                        app.status_message = match agent {
                                            Some(a) => format!("Lanzada `{tid}` con agente @{a}"),
                                            None => format!("Lanzada tarea `{tid}` en worktree"),
                                        };
                                        app.push_log(format!("▶ lanzada tarea `{tid}` desde TUI"));
                                    }
                                }
                                KeyCode::Char(c) => app.prompt_buffer.push(c),
                                _ => {}
                            },
                            InputMode::SwarmPrompt => match key.code {
                                KeyCode::Esc => app.close_modal(),
                                KeyCode::Backspace => {
                                    app.prompt_buffer.pop();
                                }
                                KeyCode::Enter => {
                                    let target = app.prompt_buffer.trim().to_string();
                                    app.close_modal();
                                    if !target.is_empty() {
                                        runtime.spawn_swarm_plan(target);
                                        app.status_message = "🧭 Planificando el swarm con el flujo del proyecto… la vista previa aparece al terminar".into();
                                    }
                                }
                                KeyCode::Char(c) => app.prompt_buffer.push(c),
                                _ => {}
                            },
                            InputMode::SwarmConfirm => match key.code {
                                KeyCode::Esc => {
                                    let path = app
                                        .swarm_preview
                                        .take()
                                        .map(|p| p.plan_path.display().to_string())
                                        .unwrap_or_default();
                                    app.close_modal();
                                    app.status_message =
                                        format!("Plan guardado sin ejecutar: {path} · [S] para ejecutarlo después");
                                }
                                KeyCode::Char('a' | 'A') => {
                                    app.swarm_auto_merge = !app.swarm_auto_merge;
                                }
                                KeyCode::Down | KeyCode::Char('j') => app.scroll_swarm(1),
                                KeyCode::Up | KeyCode::Char('k') => app.scroll_swarm(-1),
                                KeyCode::PageDown | KeyCode::Char(' ') => {
                                    let page = i32::from(app.swarm_page.get().max(1));
                                    app.scroll_swarm(page);
                                }
                                KeyCode::PageUp => {
                                    let page = i32::from(app.swarm_page.get().max(1));
                                    app.scroll_swarm(-page);
                                }
                                KeyCode::Home => app.swarm_scroll = 0,
                                KeyCode::End => app.swarm_scroll = app.swarm_max_scroll.get(),
                                KeyCode::Enter => {
                                    if let Some(p) = app.swarm_preview.take() {
                                        app.status_message = format!(
                                            "▶ Swarm en marcha: {} (auto-merge {})",
                                            p.title,
                                            if app.swarm_auto_merge {
                                                "sí"
                                            } else {
                                                "no: apruebe con [m]"
                                            }
                                        );
                                        runtime.spawn_swarm_run(
                                            p.plan,
                                            p.plan_path,
                                            app.swarm_auto_merge,
                                            app.cross_review_enabled,
                                            app.swarm_resume,
                                        );
                                    }
                                    app.close_modal();
                                }
                                _ => {}
                            },
                            InputMode::PermissionPrompt
                                if app.current_permission().is_some_and(|r| {
                                    vaimaca_protocol::is_question(&r.tool_name)
                                }) =>
                            {
                                let req = app.current_permission().cloned().expect("pedido");
                                let qs = vaimaca_protocol::questions_of(&req.input);
                                if app.question_form.as_ref().map(|f| f.req_id) != Some(req.id) {
                                    app.question_form = Some(QuestionForm::new(req.id));
                                }
                                let form = app.question_form.as_mut().expect("form");
                                // None: sigue respondiendo; Some(Some(r)): respondió todo;
                                // Some(None): no quiere responder.
                                let mut outcome: Option<Option<serde_json::Value>> = None;
                                if form.typing {
                                    match key.code {
                                        KeyCode::Enter => {
                                            if form.enter(&qs) {
                                                outcome = Some(Some(form.answers.clone().into()));
                                            }
                                        }
                                        KeyCode::Esc => form.stop_typing(),
                                        KeyCode::Backspace => {
                                            form.other.pop();
                                        }
                                        KeyCode::Char(c) => form.other.push(c),
                                        _ => {}
                                    }
                                } else {
                                    match key.code {
                                        KeyCode::Up | KeyCode::Char('k') => form.up(&qs),
                                        KeyCode::Down | KeyCode::Char('j') => form.down(&qs),
                                        KeyCode::Char(' ') => form.toggle(&qs),
                                        KeyCode::Char(c @ '1'..='9') => {
                                            if form.pick(c as usize - '0' as usize, &qs) {
                                                outcome = Some(Some(form.answers.clone().into()));
                                            }
                                        }
                                        KeyCode::Enter => {
                                            if form.enter(&qs) {
                                                outcome = Some(Some(form.answers.clone().into()));
                                            }
                                        }
                                        KeyCode::Char('n' | 'N') => outcome = Some(None),
                                        KeyCode::Esc => {
                                            app.question_form = None;
                                            app.snooze_permission();
                                            app.status_message =
                                                "❓ Pregunta pospuesta: el agente sigue esperando · [w] para responder".into();
                                        }
                                        _ => {}
                                    }
                                }
                                if let Some(answers) = outcome {
                                    app.question_form = None;
                                    let origin = app.permission_origin.get(&req.id).cloned();
                                    let sqlite = runtime.runner().store().sqlite().clone();
                                    let answered = answers.is_some();
                                    let res = tokio::task::spawn_blocking(move || {
                                        let store = match origin {
                                            Some((repo, real_id)) => {
                                                (vaimaca_daemon::SqliteStore::open(&repo)?, real_id)
                                            }
                                            None => (sqlite, req.id),
                                        };
                                        match answers {
                                            Some(a) => store.0.permission_answer(store.1, &a),
                                            None => store.0.permission_decide(
                                                store.1,
                                                PermissionDecision::Deny,
                                            ),
                                        }
                                    })
                                    .await;
                                    app.status_message = match res {
                                        Ok(Ok(true)) if answered => {
                                            format!("❓ Respondido ({})", req.task_id)
                                        }
                                        Ok(Ok(true)) => {
                                            format!("❓ Sin responder: el agente sigue con su criterio ({})", req.task_id)
                                        }
                                        Ok(Ok(false)) => {
                                            "❓ Esa pregunta ya se respondió o el agente dejó de esperar".into()
                                        }
                                        Ok(Err(e)) => format!("❓ No se pudo guardar la respuesta: {e}"),
                                        Err(e) => format!("❓ No se pudo guardar la respuesta: {e}"),
                                    };
                                    app.push_log(app.status_message.clone());
                                    app.resolve_permission(req.id);
                                }
                            }
                            InputMode::PermissionPrompt => {
                                let decision = match key.code {
                                    KeyCode::Char('y' | 'Y') => Some(PermissionDecision::AllowOnce),
                                    KeyCode::Char('s' | 'S') => {
                                        Some(PermissionDecision::AllowAlways)
                                    }
                                    KeyCode::Char('n' | 'N') => Some(PermissionDecision::Deny),
                                    KeyCode::Esc => {
                                        app.snooze_permission();
                                        app.status_message =
                                            "🔐 Pedido pospuesto: el agente sigue esperando · [w] para responder".into();
                                        None
                                    }
                                    _ => None,
                                };
                                if let (Some(d), Some(req)) =
                                    (decision, app.current_permission().cloned())
                                {
                                    // Un pedido de otro worktree se responde en su `state.sqlite`.
                                    let origin = app.permission_origin.get(&req.id).cloned();
                                    let sqlite = runtime.runner().store().sqlite().clone();
                                    let res = tokio::task::spawn_blocking(move || match origin {
                                        Some((repo, real_id)) => {
                                            vaimaca_daemon::SqliteStore::open(&repo)?
                                                .permission_decide(real_id, d)
                                        }
                                        None => sqlite.permission_decide(req.id, d),
                                    })
                                    .await;
                                    let verb = match d {
                                        PermissionDecision::AllowOnce => "permitido una vez",
                                        PermissionDecision::AllowAlways => "permitido siempre",
                                        PermissionDecision::Deny => "denegado",
                                    };
                                    app.status_message = match res {
                                        Ok(Ok(true)) => format!(
                                            "🔐 {verb}: {} {} ({})",
                                            req.tool_name,
                                            req.what(),
                                            req.task_id
                                        ),
                                        Ok(Ok(false)) => {
                                            "🔐 Ese pedido ya se respondió en otra ventana".into()
                                        }
                                        Ok(Err(e)) => {
                                            format!("🔐 No se pudo guardar la respuesta: {e}")
                                        }
                                        Err(e) => {
                                            format!("🔐 No se pudo guardar la respuesta: {e}")
                                        }
                                    };
                                    app.push_log(app.status_message.clone());
                                    app.resolve_permission(req.id);
                                }
                            }
                            InputMode::ResumePending => match key.code {
                                KeyCode::Char(c @ '1'..='9') => {
                                    app.toggle_resume_item(c as usize - '0' as usize);
                                }
                                KeyCode::Enter => {
                                    let items = app.take_resume_choice();
                                    if items.is_empty() {
                                        app.status_message =
                                            "No se continuó nada · [S] reanuda el último plan, [r] relanza una tarea".into();
                                    } else {
                                        let done =
                                            runtime.resume_pending(items, app.cross_review_enabled);
                                        app.status_message = format!("▶ {}", done.join(" · "));
                                        for d in done {
                                            app.push_log(format!("▶ {d}"));
                                        }
                                    }
                                }
                                KeyCode::Char('v' | 'V') => {
                                    let _ = app.take_resume_choice();
                                    if !app.monitor_view {
                                        app.toggle_monitor_view();
                                    }
                                    app.status_message =
                                        "Sin continuar nada · [S] reanuda el último plan, [r] relanza una tarea".into();
                                }
                                KeyCode::Esc => {
                                    let _ = app.take_resume_choice();
                                    app.status_message =
                                        "Sin continuar nada · [S] reanuda el último plan, [r] relanza una tarea".into();
                                }
                                _ => {}
                            },
                            InputMode::HumanOk => match key.code {
                                KeyCode::Esc => {
                                    app.ok_selection = None;
                                    app.close_modal();
                                }
                                KeyCode::Char(c @ '1'..='9') => {
                                    app.toggle_ok_item(c as usize - '0' as usize);
                                }
                                KeyCode::Enter => {
                                    let sel = app.ok_selection.take();
                                    app.close_modal();
                                    let source = sel.as_ref().and_then(|s| {
                                        app.runs
                                            .iter()
                                            .find(|r| r.task.spec.id == s.task_id)
                                            .cloned()
                                    });
                                    if let (Some(sel), Some(source)) = (sel, source) {
                                        let items: Vec<String> = sel
                                            .items
                                            .into_iter()
                                            .filter(|(on, _)| *on)
                                            .map(|(_, i)| i)
                                            .collect();
                                        if items.is_empty() {
                                            app.status_message =
                                                "No marcó ningún ítem: no se lanzó nada".into();
                                        } else {
                                            let n = items.len();
                                            let tid = runtime.spawn_approved(&source, items).await;
                                            app.status_message = format!(
                                                "✓ OK dado a {n} ítem(s) de `{}`: lo ejecuta `{tid}`",
                                                sel.task_id
                                            );
                                            app.push_log(format!(
                                                "▶ `{tid}` ejecuta lo aprobado de `{}`",
                                                sel.task_id
                                            ));
                                        }
                                    }
                                }
                                _ => {}
                            },
                            InputMode::TaskSummary => match key.code {
                                KeyCode::Esc | KeyCode::Enter | KeyCode::Char('q' | 'Q') => {
                                    app.close_summary();
                                }
                                KeyCode::Down | KeyCode::Char('j') => app.scroll_summary(1),
                                KeyCode::Up | KeyCode::Char('k') => app.scroll_summary(-1),
                                KeyCode::Char('a' | 'A') => {
                                    let n = app.summary_queue.len();
                                    app.skip_task_summaries();
                                    app.status_message =
                                        format!("{n} resumen(es) de tareas descartados · los ve en el monitor [o]");
                                }
                                KeyCode::PageDown => app.scroll_summary(10),
                                KeyCode::PageUp => app.scroll_summary(-10),
                                KeyCode::Char('v' | 'V') if !app.showing_swarm_summary() => {
                                    if let Some(id) = app.close_summary() {
                                        app.select_task(&id);
                                        if app.pixel_view {
                                            app.toggle_pixel_view();
                                        }
                                        if app.monitor_view {
                                            app.toggle_monitor_view();
                                        }
                                        app.detail_scroll = 0;
                                        refresh_selected_diff(runtime, app).await;
                                        app.status_message = format!("Tarea `{id}` seleccionada");
                                    }
                                }
                                KeyCode::Char('o' | 'O') => {
                                    app.close_summary();
                                    if !app.monitor_view {
                                        app.toggle_monitor_view();
                                    }
                                }
                                KeyCode::Char('y' | 'Y') => {
                                    if let Some(id) =
                                        app.summary_task().map(|r| r.task.spec.id.clone())
                                    {
                                        app.close_summary();
                                        if !app.open_ok_for(&id) {
                                            app.status_message =
                                                format!("`{id}` no espera ningún OK");
                                        }
                                    }
                                }
                                _ => {}
                            },
                            InputMode::Normal => match key.code {
                                KeyCode::Char('q' | 'Q') => {
                                    should_quit = true;
                                    break;
                                }
                                KeyCode::Esc if app.monitor_view => app.toggle_monitor_view(),
                                KeyCode::Char('o' | 'O') => app.toggle_monitor_view(),
                                KeyCode::Char('w' | 'W') => {
                                    if !app.reopen_permissions() {
                                        app.status_message =
                                            "🔐 Ningún agente espera un permiso".into();
                                    }
                                }
                                KeyCode::Char('y' | 'Y') => app.open_ok(),
                                KeyCode::Esc if app.pixel_view => app.toggle_pixel_view(),
                                KeyCode::Esc if app.diff_fullscreen => app.toggle_diff_fullscreen(),
                                KeyCode::Tab => app.cycle_panel(),
                                KeyCode::Char('p' | 'P') => app.toggle_pixel_view(),
                                KeyCode::Char('d' | 'D') => app.toggle_dag_view(),
                                KeyCode::Char('e' | 'E') => {
                                    if let Some(run) = app.current_run().cloned() {
                                        let dir = runtime
                                            .runner()
                                            .git()
                                            .repo_root()
                                            .join(".vaimaca/reports");
                                        let path = dir.join(format!("{}.md", run.task.spec.id));
                                        let res = tokio::fs::create_dir_all(&dir).await.and(
                                            tokio::fs::write(
                                                &path,
                                                vaimaca_daemon::render_task_report(&run),
                                            )
                                            .await,
                                        );
                                        app.status_message = match res {
                                            Ok(()) => {
                                                format!("✓ Informe exportado: {}", path.display())
                                            }
                                            Err(e) => format!("✗ No se pudo exportar: {e}"),
                                        };
                                    }
                                }
                                KeyCode::Char('z' | 'Z') => app.toggle_diff_fullscreen(),
                                // Vista «Procesos»: todos los worktrees; acciones sobre la fila elegida.
                                KeyCode::Char('v' | 'V') => app.toggle_processes_view(),
                                KeyCode::Esc if app.processes_view => app.toggle_processes_view(),
                                KeyCode::Up | KeyCode::Char('k') if app.processes_view => {
                                    app.processes_selected =
                                        app.processes_selected.saturating_sub(1)
                                }
                                KeyCode::Down | KeyCode::Char('j') if app.processes_view => {
                                    let n = processes::process_rows(app, &app.repo_root).len();
                                    app.processes_selected =
                                        (app.processes_selected + 1).min(n.saturating_sub(1));
                                }
                                KeyCode::Char(c @ ('t' | 'T' | 'l' | 'L' | 'r' | 'R'))
                                    if app.processes_view =>
                                {
                                    let rows = processes::process_rows(app, &app.repo_root);
                                    match rows.get(app.processes_selected).filter(|r| !r.swarm) {
                                        None => {
                                            app.status_message =
                                                "Elija una tarea (los swarms se cortan desde su terminal)".into();
                                        }
                                        Some(row) => {
                                            let kind = match c {
                                                't' | 'T' => {
                                                    vaimaca_daemon::TaskRequestKind::Cancel
                                                }
                                                'l' | 'L' => vaimaca_daemon::TaskRequestKind::Relay,
                                                _ => vaimaca_daemon::TaskRequestKind::Relaunch,
                                            };
                                            let res = tokio::task::spawn_blocking({
                                                let (repo, tid) =
                                                    (row.repo_root.clone(), row.task_id.clone());
                                                move || processes::request_action(&repo, &tid, kind)
                                            })
                                            .await;
                                            app.status_message = match res {
                                                Ok(Ok(msg)) => msg,
                                                Ok(Err(e)) => {
                                                    format!("✗ No se pudo enviar el pedido: {e}")
                                                }
                                                Err(e) => {
                                                    format!("✗ No se pudo enviar el pedido: {e}")
                                                }
                                            };
                                            app.push_log(app.status_message.clone());
                                        }
                                    }
                                }
                                // Pixel HQ: ←/→ elige estación; ↑/↓, PgUp/PgDn, g/G mueven su log.
                                KeyCode::Left if app.pixel_view => app.pixel_select(-1),
                                KeyCode::Right if app.pixel_view => app.pixel_select(1),
                                KeyCode::Up | KeyCode::Char('k') if app.pixel_view => {
                                    app.pixel_scroll_log(1)
                                }
                                KeyCode::Down | KeyCode::Char('j') if app.pixel_view => {
                                    app.pixel_scroll_log(-1)
                                }
                                KeyCode::PageUp | KeyCode::Char('K') if app.pixel_view => {
                                    app.pixel_scroll_log(10)
                                }
                                KeyCode::PageDown | KeyCode::Char('J' | ' ') if app.pixel_view => {
                                    app.pixel_scroll_log(-10)
                                }
                                KeyCode::Home | KeyCode::Char('g') if app.pixel_view => {
                                    app.pixel_scroll_log(isize::MAX)
                                }
                                KeyCode::End | KeyCode::Char('G') if app.pixel_view => {
                                    app.pixel_log_scroll = 0
                                }
                                KeyCode::Down | KeyCode::Char('j') if app.monitor_view => {
                                    app.monitor_scroll = app
                                        .monitor_scroll
                                        .saturating_add(1)
                                        .min(app.monitor_max_scroll.get());
                                }
                                KeyCode::Up | KeyCode::Char('k') if app.monitor_view => {
                                    app.monitor_scroll = app.monitor_scroll.saturating_sub(1);
                                }
                                KeyCode::PageDown | KeyCode::Char('J' | ' ')
                                    if app.monitor_view =>
                                {
                                    app.monitor_scroll = app
                                        .monitor_scroll
                                        .saturating_add(10)
                                        .min(app.monitor_max_scroll.get());
                                }
                                KeyCode::PageUp | KeyCode::Char('K') if app.monitor_view => {
                                    app.monitor_scroll = app.monitor_scroll.saturating_sub(10);
                                }
                                KeyCode::Down | KeyCode::Char('j') => {
                                    if app.active_panel == ActivePanel::Diff || app.diff_fullscreen
                                    {
                                        app.scroll_detail_down(1);
                                    } else {
                                        app.select_next();
                                        app.detail_scroll = 0;
                                        refresh_selected_diff(runtime, app).await;
                                    }
                                }
                                KeyCode::Up | KeyCode::Char('k') => {
                                    if app.active_panel == ActivePanel::Diff || app.diff_fullscreen
                                    {
                                        app.scroll_detail_up(1);
                                    } else {
                                        app.select_prev();
                                        app.detail_scroll = 0;
                                        refresh_selected_diff(runtime, app).await;
                                    }
                                }
                                KeyCode::PageDown | KeyCode::Char('J') | KeyCode::Char(' ') => {
                                    app.scroll_detail_down(app.detail_page_size);
                                }
                                KeyCode::PageUp | KeyCode::Char('K') => {
                                    app.scroll_detail_up(app.detail_page_size);
                                }
                                KeyCode::Home | KeyCode::Char('g') => app.scroll_detail_top(),
                                KeyCode::End | KeyCode::Char('G') => app.scroll_detail_bottom(),
                                KeyCode::Char('n' | 'N') => app.open_new_task_modal(),
                                KeyCode::Char('s') => app.open_swarm_modal(),
                                KeyCode::Char('S') => {
                                    let root = runtime.runner().git().repo_root().to_path_buf();
                                    match vaimaca_daemon::latest_plan(&root) {
                                        None => {
                                            app.status_message =
                                                "No hay planes guardados para reanudar (use [s])"
                                                    .into();
                                        }
                                        Some(path) => {
                                            match vaimaca_daemon::load_plan(&path).await {
                                                Ok(plan) => {
                                                    let agents =
                                                        vaimaca_core::discover_project_agents(
                                                            &root,
                                                        );
                                                    let wf = vaimaca_core::Workflow::load(
                                                        &root, &agents,
                                                    );
                                                    let preview = vaimaca_daemon::SwarmPreview {
                                                    title: plan.goal.clone(),
                                                    plan,
                                                    plan_path: path,
                                                    workflow: wf.describe(),
                                                    gates: vec![
                                                        "Reanudar: se saltean las tareas ya mergeadas y se relanzan las fallidas o pendientes".into(),
                                                    ],
                                                };
                                                    app.open_swarm_preview(preview, true);
                                                }
                                                Err(e) => {
                                                    app.status_message = format!(
                                                        "✗ No se pudo leer {}: {e}",
                                                        path.display()
                                                    );
                                                }
                                            }
                                        }
                                    }
                                }
                                KeyCode::Char('a' | 'A') => app.cycle_agent(),
                                KeyCode::Char('b' | 'B') => app.toggle_blackboard(),
                                KeyCode::Char('c' | 'C') => app.toggle_cross_review(),
                                KeyCode::Char('r' | 'R') => {
                                    if let Some(tid) =
                                        app.current_run().map(|r| r.task.spec.id.clone())
                                    {
                                        match runtime
                                            .retry_task(
                                                &tid,
                                                Some(app.cross_review_enabled),
                                                Some(false),
                                                None,
                                            )
                                            .await
                                        {
                                            Ok((new_id, is_swarm)) => {
                                                app.status_message = if is_swarm {
                                                    format!("↻ Relanzado Swarm desde `{tid}`")
                                                } else {
                                                    format!("↻ Relanzada `{tid}` como `{new_id}`")
                                                };
                                                if let Ok(snap) = runtime.snapshot().await {
                                                    app.apply_snapshot(snap);
                                                    refresh_selected_diff(runtime, app).await;
                                                }
                                            }
                                            Err(e) => {
                                                app.status_message =
                                                    format!("✗ Error al relanzar `{tid}`: {e}");
                                            }
                                        }
                                    }
                                }
                                // Cancelar o relevar la tarea seleccionada, aunque corra en otra
                                // ventana o en `vaimaca retry`: el pedido va por `state.sqlite`.
                                KeyCode::Char(c @ ('t' | 'T' | 'l' | 'L')) => {
                                    if let Some(tid) =
                                        app.current_run().map(|r| r.task.spec.id.clone())
                                    {
                                        let kind = if matches!(c, 't' | 'T') {
                                            vaimaca_daemon::TaskRequestKind::Cancel
                                        } else {
                                            vaimaca_daemon::TaskRequestKind::Relay
                                        };
                                        let sqlite = runtime.runner().store().sqlite().clone();
                                        let t2 = tid.clone();
                                        let res = tokio::task::spawn_blocking(move || match sqlite
                                            .claim_holder(
                                            &t2,
                                        )? {
                                            Some(_) => {
                                                sqlite.request_task_action(&t2, kind).map(|_| true)
                                            }
                                            None => Ok(false),
                                        })
                                        .await;
                                        app.status_message = match res {
                                            Ok(Ok(true)) => {
                                                match kind {
                                                    vaimaca_daemon::TaskRequestKind::Cancel => {
                                                        format!("⏹ Cancelando `{tid}`… (en unos segundos)")
                                                    }
                                                    vaimaca_daemon::TaskRequestKind::Relay => {
                                                        format!("🔁 Relevando `{tid}` a otro proveedor…")
                                                    }
                                                    vaimaca_daemon::TaskRequestKind::Relaunch => {
                                                        unreachable!("[t]/[l] no relanzan")
                                                    }
                                                }
                                            }
                                            Ok(Ok(false)) => {
                                                format!("`{tid}` no está corriendo ahora")
                                            }
                                            Ok(Err(e)) => {
                                                format!("✗ No se pudo enviar el pedido: {e}")
                                            }
                                            Err(e) => format!("✗ No se pudo enviar el pedido: {e}"),
                                        };
                                        app.push_log(app.status_message.clone());
                                    }
                                }
                                KeyCode::F(5) => {
                                    if let Ok(snap) = runtime.snapshot().await {
                                        app.apply_snapshot(snap);
                                        refresh_selected_diff(runtime, app).await;
                                        app.status_message = "Estado actualizado".into();
                                    }
                                }
                                KeyCode::Char('m' | 'M') => {
                                    if let Some(tid) =
                                        app.current_run().map(|r| r.task.spec.id.clone())
                                    {
                                        match runtime.runner().merge_persisted_task(&tid).await {
                                            Ok(_) => {
                                                app.status_message =
                                                    format!("✓ Merge completado: `{tid}`");
                                                app.push_log(format!(
                                                    "✓ merge aprobado para `{tid}`"
                                                ));
                                                if let Ok(snap) = runtime.snapshot().await {
                                                    app.apply_snapshot(snap);
                                                }
                                                refresh_selected_diff(runtime, app).await;
                                            }
                                            Err(e) => {
                                                app.status_message =
                                                    format!("✗ Error en merge: {e}");
                                            }
                                        }
                                    }
                                }
                                KeyCode::Char('x' | 'X') => {
                                    if let Some(tid) =
                                        app.current_run().map(|r| r.task.spec.id.clone())
                                    {
                                        match runtime.runner().discard_persisted_task(&tid).await {
                                            Ok(_) => {
                                                app.status_message =
                                                    format!("○ Descartada: `{tid}`");
                                                app.push_log(format!("○ tarea `{tid}` descartada"));
                                                if let Ok(snap) = runtime.snapshot().await {
                                                    app.apply_snapshot(snap);
                                                }
                                                refresh_selected_diff(runtime, app).await;
                                            }
                                            Err(e) => {
                                                app.status_message =
                                                    format!("✗ Error al descartar: {e}");
                                            }
                                        }
                                    }
                                }
                                _ => {}
                            },
                        }
                    }
                    _ => {}
                }
                if !event::poll(Duration::from_millis(0))? {
                    break;
                }
            }
            if should_quit {
                break;
            }
        }
    }

    Ok(())
}

/// Archivos que tocó una tarea (contra su rama base) y la línea de totales de `git diff
/// --stat`. Vacío si su worktree ya no existe.
async fn summary_files_of(
    runtime: &DaemonRuntime,
    app: &TuiApp,
    task_id: &str,
) -> (Vec<String>, Vec<String>) {
    let Some(run) = app.runs.iter().find(|r| r.task.spec.id == task_id) else {
        return Default::default();
    };
    let Some(wt) = run.task.worktree_path.as_deref().map(PathBuf::from) else {
        return Default::default();
    };
    if !wt.exists() {
        return Default::default();
    }
    match runtime
        .runner()
        .git()
        .diff_summary(&wt, &run.base_branch)
        .await
    {
        Ok(d) => {
            let totals = d
                .stat_output
                .lines()
                .filter(|l| l.contains("changed"))
                .map(String::from)
                .collect();
            (d.files, totals)
        }
        Err(_) => Default::default(),
    }
}

async fn refresh_selected_diff(runtime: &DaemonRuntime, app: &mut TuiApp) {
    let Some(run) = app.current_run().cloned() else {
        app.selected_diff = "(sin tarea seleccionada)".into();
        return;
    };

    let Some(wt_str) = run.task.worktree_path.as_deref() else {
        app.selected_diff = format!("(worktree ya limpiado — estado: {:?})", run.task.status);
        return;
    };

    let wt = PathBuf::from(wt_str);
    if !wt.exists() {
        app.selected_diff = "(worktree no existe en disco)".into();
        return;
    }

    match runtime
        .runner()
        .git()
        .diff_summary(&wt, &run.base_branch)
        .await
    {
        Ok(diff) => {
            if diff.stat_output.trim().is_empty() {
                app.selected_diff = "(sin cambios en el worktree aún)".into();
            } else {
                app.selected_diff = diff.stat_output;
            }
        }
        Err(e) => {
            app.selected_diff = format!("(error leyendo diff: {e})");
        }
    }
}
