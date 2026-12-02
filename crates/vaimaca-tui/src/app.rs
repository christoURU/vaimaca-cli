use ratatui::layout::Rect;
use std::collections::BTreeMap;
use vaimaca_core::ProjectAgentSummary;
use vaimaca_daemon::{DaemonSnapshot, PersistedRun, ProviderStatusSnapshot};
use vaimaca_mcp::BoardEntry;
use vaimaca_protocol::AgentEvent;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AgentMood {
    Idle,
    Typing,
    ToolUse,
    Cooldown,
    Offline,
}

/// Último aviso del monitor de agentes atascados (watchdog), para el bulldog de Pixel HQ.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WatchdogAlert {
    pub message: String,
    pub at: chrono::DateTime<chrono::Utc>,
    /// `true` si cortó un turno (agente atascado); `false` si solo avisó inactividad.
    pub severe: bool,
}

/// Una tarea que corre en otro worktree (otro `state.sqlite`), vista por el registro global.
#[derive(Debug, Clone)]
pub struct ExternalTask {
    /// `worktree/tarea`: clave de su log en `task_logs` (dos worktrees pueden repetir ids).
    pub key: String,
    /// Nombre del checkout (p. ej. `mi_repo-permisos-integ`).
    pub worktree: String,
    pub entry: vaimaca_daemon::TaskEntry,
    /// Su estado guardado en el `state.sqlite` de ese worktree.
    pub run: Option<PersistedRun>,
}

/// Nombre corto de un checkout para mostrar.
pub fn worktree_name(root: &std::path::Path) -> String {
    root.file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| root.display().to_string())
}

#[derive(Debug, Clone)]
pub struct ProviderActivity {
    pub mood: AgentMood,
    pub bubble: Option<String>,
    pub tokens_in: u64,
    pub tokens_out: u64,
    /// Últimas líneas de actividad del agente (texto, herramientas, avisos), para Pixel HQ.
    pub log: Vec<String>,
}

/// Líneas de log que se conservan por agente.
pub const AGENT_LOG_CAPACITY: usize = 300;

impl ProviderActivity {
    pub fn push_log(&mut self, line: impl Into<String>) {
        let line = line.into();
        let line = line.trim_end();
        if line.trim().is_empty() {
            return;
        }
        // Evita repetir la misma línea seguida (algunos CLIs reenvían el mensaje final).
        if self.log.last().map(|l| l.as_str()) == Some(line) {
            return;
        }
        self.log.push(line.to_string());
        if self.log.len() > AGENT_LOG_CAPACITY {
            let extra = self.log.len() - AGENT_LOG_CAPACITY;
            self.log.drain(..extra);
        }
    }
}

/// Aplica un evento a un registro de actividad (de proveedor o de tarea).
fn apply_activity(entry: &mut ProviderActivity, ev: &AgentEvent) {
    match ev {
        AgentEvent::TurnStarted { task_id, .. } => {
            entry.mood = AgentMood::Typing;
            entry.bubble = Some("▶ iniciando turno...".into());
            entry.push_log(format!("▶ turno · {task_id}"));
        }
        AgentEvent::TextDelta { text, .. } => {
            entry.mood = AgentMood::Typing;
            let snippet: String = text.trim().chars().take(24).collect();
            if !snippet.is_empty() {
                entry.bubble = Some(format!("✍ {snippet}"));
            }
            for line in text.lines() {
                entry.push_log(line.to_string());
            }
        }
        AgentEvent::ToolCall {
            tool_name, summary, ..
        } => {
            entry.mood = AgentMood::ToolUse;
            entry.bubble = Some(format!("⚙ {tool_name}"));
            let detail: String = summary
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ")
                .chars()
                .take(160)
                .collect();
            entry.push_log(format!("⚙ {tool_name} {detail}"));
        }
        AgentEvent::ToolProgress {
            tool_name,
            elapsed_seconds,
            ..
        } => {
            entry.mood = AgentMood::ToolUse;
            entry.bubble = Some(format!("⏳ {tool_name} {elapsed_seconds} s"));
        }
        AgentEvent::ToolDenied { reason, .. } => {
            let short: String = reason.chars().take(160).collect();
            entry.push_log(format!("⛔ permiso denegado: {short}"));
        }
        AgentEvent::UsageUpdate {
            input_tokens,
            output_tokens,
            ..
        } => {
            entry.tokens_in = *input_tokens;
            entry.tokens_out = *output_tokens;
        }
        AgentEvent::QuotaWarning { message, .. } => {
            entry.mood = AgentMood::Cooldown;
            entry.bubble = Some("⚡ cuota -> failover".into());
            entry.push_log(format!("⚡ {message}"));
        }
        AgentEvent::TurnFinished { .. } => {
            entry.mood = AgentMood::Idle;
            entry.bubble = Some("✓ turno completado".into());
            entry.push_log("✓ turno completado");
        }
        AgentEvent::OrchestratorNotice { .. } => {}
    }
}

impl Default for ProviderActivity {
    fn default() -> Self {
        Self {
            mood: AgentMood::Idle,
            bubble: None,
            tokens_in: 0,
            tokens_out: 0,
            log: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ActivePanel {
    Tasks,
    Providers,
    Logs,
    Diff,
}

impl ActivePanel {
    pub fn next(self) -> Self {
        match self {
            Self::Tasks => Self::Providers,
            Self::Providers => Self::Logs,
            Self::Logs => Self::Diff,
            Self::Diff => Self::Tasks,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InputMode {
    Normal,
    NewTaskPrompt,
    SwarmPrompt,
    /// Vista previa del plan del swarm: confirmar, activar auto-merge o cancelar.
    SwarmConfirm,
    /// Elegir qué ítems de "Requiere tu OK" se aprueban (tecla `y`).
    HumanOk,
    /// Al abrir: hay trabajo sin terminar; elegir qué continuar.
    ResumePending,
    /// Un agente pide permiso para una herramienta: aprobar una vez, siempre o denegar.
    PermissionPrompt,
    /// Una tarea terminó: resumen de lo que hizo (se abre solo).
    TaskSummary,
}

/// Respuesta en curso a un `AskUserQuestion`: una pregunta por vez, como en Claude Code.
/// La última fila de cada pregunta es «Otro», que se responde escribiendo.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct QuestionForm {
    pub req_id: i64,
    /// Pregunta que se está respondiendo.
    pub step: usize,
    /// Fila resaltada; `options.len()` es «Otro».
    pub cursor: usize,
    /// Selección múltiple: filas marcadas (la última es «Otro»).
    pub checked: Vec<bool>,
    /// Texto de «Otro».
    pub other: String,
    /// Se está escribiendo el texto de «Otro».
    pub typing: bool,
    /// {texto de la pregunta: respuesta} de las ya respondidas.
    pub answers: serde_json::Map<String, serde_json::Value>,
}

impl QuestionForm {
    pub fn new(req_id: i64) -> Self {
        Self {
            req_id,
            ..Self::default()
        }
    }

    fn rows(q: &vaimaca_protocol::Question) -> usize {
        q.options.len() + 1
    }

    pub fn up(&mut self, qs: &[vaimaca_protocol::Question]) {
        if let Some(q) = qs.get(self.step) {
            self.cursor = (self.cursor + Self::rows(q) - 1) % Self::rows(q);
        }
    }

    pub fn down(&mut self, qs: &[vaimaca_protocol::Question]) {
        if let Some(q) = qs.get(self.step) {
            self.cursor = (self.cursor + 1) % Self::rows(q);
        }
    }

    /// Tecla `1`–`9`: resalta esa fila y la elige (o la marca, si es selección múltiple).
    /// Devuelve true si con eso quedaron respondidas todas las preguntas.
    pub fn pick(&mut self, n: usize, qs: &[vaimaca_protocol::Question]) -> bool {
        let Some(q) = qs.get(self.step) else {
            return true;
        };
        if n == 0 || n > Self::rows(q) {
            return false;
        }
        self.cursor = n - 1;
        if q.multi_select {
            self.toggle(qs);
            false
        } else {
            self.enter(qs)
        }
    }

    /// Espacio en selección múltiple: marca o desmarca la fila (en «Otro», además, se escribe).
    pub fn toggle(&mut self, qs: &[vaimaca_protocol::Question]) {
        let Some(q) = qs.get(self.step).filter(|q| q.multi_select) else {
            return;
        };
        self.checked.resize(Self::rows(q), false);
        let on = !self.checked[self.cursor];
        self.checked[self.cursor] = on;
        if self.cursor == q.options.len() {
            self.typing = on;
        }
    }

    /// Enter. Devuelve true si quedaron respondidas todas las preguntas.
    pub fn enter(&mut self, qs: &[vaimaca_protocol::Question]) -> bool {
        let Some(q) = qs.get(self.step) else {
            return true;
        };
        let other = self.other.trim().to_string();
        let answer = if q.multi_select {
            if self.typing && other.is_empty() {
                return false;
            }
            self.checked.resize(Self::rows(q), false);
            let mut picked: Vec<String> = q
                .options
                .iter()
                .zip(&self.checked)
                .filter(|(_, on)| **on)
                .map(|((label, _), _)| label.clone())
                .collect();
            if self.checked[q.options.len()] && !other.is_empty() {
                picked.push(other);
            }
            if picked.is_empty() {
                return false;
            }
            picked.join(", ")
        } else if self.cursor < q.options.len() {
            q.options[self.cursor].0.clone()
        } else if !self.typing {
            self.typing = true;
            return false;
        } else if other.is_empty() {
            return false;
        } else {
            other
        };
        self.answers
            .insert(q.question.clone(), serde_json::Value::String(answer));
        *self = Self {
            req_id: self.req_id,
            step: self.step + 1,
            answers: std::mem::take(&mut self.answers),
            ..Self::default()
        };
        self.step >= qs.len()
    }

    /// Esc mientras se escribe: deja de escribir sin perder lo escrito.
    pub fn stop_typing(&mut self) {
        self.typing = false;
    }
}

/// Trabajo sin terminar ofrecido al abrir, con qué ítems están marcados para continuar.
#[derive(Debug, Clone)]
pub struct ResumeSelection {
    pub work: vaimaca_daemon::PendingWork,
    pub selected: Vec<bool>,
}

/// Ítems de "Requiere tu OK" de una tarea, con cuáles están marcados para aprobar.
#[derive(Debug, Clone)]
pub struct OkSelection {
    pub task_id: String,
    pub items: Vec<(bool, String)>,
}

/// Interactive state for the Ratatui dashboard.
#[derive(Debug, Clone)]
pub struct TuiApp {
    pub project_name: String,
    pub base_branch: String,
    /// Directorio del proyecto y `state.sqlite` que mira esta TUI (VM-012).
    pub workdir: String,
    /// Checkout de esta TUI (dueño de su `state.sqlite`).
    pub repo_root: std::path::PathBuf,
    /// Estrategia de ruteo vigente (`balanced`, `priority`...).
    pub routing_strategy: String,
    /// Otros worktrees del mismo repo con tareas corriendo ahora (no se ven desde aquí).
    pub other_active: Vec<String>,
    pub daemon_url: Option<String>,
    pub active_panel: ActivePanel,
    pub input_mode: InputMode,
    pub prompt_buffer: String,
    pub ok_selection: Option<OkSelection>,
    pub resume_selection: Option<ResumeSelection>,
    /// Pedidos de permiso sin responder (de todas las ventanas de Vaimaca del proyecto).
    pub permission_queue: Vec<vaimaca_protocol::PermissionRequest>,
    /// Pedidos que el usuario dejó para después con [Esc]; [w] los vuelve a mostrar.
    pub permission_snoozed: std::collections::HashSet<i64>,
    /// Pedidos ya anunciados (para sonar una sola vez por pedido).
    pub permission_seen: std::collections::HashSet<i64>,
    /// Respuesta en curso al `AskUserQuestion` del popup.
    pub question_form: Option<QuestionForm>,
    pub cross_review_enabled: bool,
    pub show_blackboard: bool,
    pub selected_task: usize,
    pub selected_agent: Option<usize>,
    pub agents: Vec<ProjectAgentSummary>,
    pub runs: Vec<PersistedRun>,
    pub providers: Vec<ProviderStatusSnapshot>,
    pub board: Vec<BoardEntry>,
    pub logs: Vec<String>,
    pub selected_diff: String,
    pub detail_scroll: u16,
    pub detail_max_scroll: u16,
    pub detail_page_size: u16,
    pub diff_fullscreen: bool,
    pub pixel_view: bool,
    /// Vista de dependencias del DAG en el panel de tareas (tecla `d`).
    pub dag_view: bool,
    /// Monitor de estado a pantalla completa (tecla `o`).
    pub monitor_view: bool,
    /// Plan del swarm esperando confirmación (vista previa).
    pub swarm_preview: Option<vaimaca_daemon::SwarmPreview>,
    /// La vista previa corresponde a reanudar un plan guardado.
    pub swarm_resume: bool,
    /// Merge automático elegido en la vista previa (por defecto no).
    pub swarm_auto_merge: bool,
    /// Desplazamiento del cuerpo de la vista previa del swarm (las acciones quedan fijas abajo).
    pub swarm_scroll: u16,
    /// Máximo desplazamiento de la vista previa, calculado al dibujarla.
    pub swarm_max_scroll: std::cell::Cell<u16>,
    /// Alto visible del cuerpo de la vista previa (para PgUp/PgDn).
    pub swarm_page: std::cell::Cell<u16>,
    pub swarm_running: Option<String>,
    pub swarm_report: Option<String>,
    pub swarm_next_steps: Vec<String>,
    pub anim_frame: u64,
    pub provider_activity: BTreeMap<String, ProviderActivity>,
    /// Actividad y log de cada agente lanzado (por tarea): Pixel HQ le da a cada uno su
    /// estación y el monitor toma de acá el "Qué hace".
    pub task_logs: BTreeMap<String, ProviderActivity>,
    /// Último aviso del watchdog recibido en esta sesión.
    pub watchdog_alert: Option<WatchdogAlert>,
    /// Desplazamiento vertical del monitor a pantalla completa.
    pub monitor_scroll: u16,
    /// Máximo desplazamiento del monitor, calculado al dibujarlo.
    pub monitor_max_scroll: std::cell::Cell<u16>,
    /// Log del orquestador del swarm (avisos 🧭 y «qué sigue»): su estación en Pixel HQ.
    pub orchestrator: ProviderActivity,
    /// Swarms de otros procesos (cualquier worktree o rama) según el registro global; los
    /// `lost` se cortaron sin terminar.
    pub external_swarms: Vec<vaimaca_daemon::SwarmEntry>,
    /// Planes parados (tareas por hacer, ningún swarm vivo) ya avisados (VM-033).
    pub stalled_plans: std::collections::BTreeSet<std::path::PathBuf>,
    /// Tareas de otros worktrees (registro global) y sus pedidos de permiso pendientes. Los
    /// pedidos llevan un id propio de la TUI (negativo) que `permission_origin` traduce al
    /// worktree y al id real.
    pub external_tasks: Vec<ExternalTask>,
    pub external_permissions: Vec<vaimaca_protocol::PermissionRequest>,
    pub permission_origin: std::collections::HashMap<i64, (std::path::PathBuf, i64)>,
    external_repos: Vec<std::path::PathBuf>,
    /// Vista «Procesos» ([v]): todos los swarms y tareas de Vaimaca, de cualquier worktree.
    pub processes_view: bool,
    pub processes_selected: usize,
    /// Estación elegida en Pixel HQ (←/→ o clic) y cuántas líneas de su log se subió (↑/↓,
    /// rueda; 0 = lo más reciente).
    pub pixel_selected: usize,
    pub pixel_log_scroll: usize,
    /// Calculados al dibujar: estaciones que hay, máximo desplazamiento del log elegido y
    /// dónde quedó cada estación visible (para el mouse).
    pub pixel_station_count: std::cell::Cell<usize>,
    pub pixel_log_max: std::cell::Cell<usize>,
    pub pixel_station_areas: std::cell::RefCell<Vec<(usize, Rect)>>,
    pub tasks_area: Rect,
    pub providers_area: Rect,
    pub logs_area: Rect,
    pub diff_area: Rect,
    pub status_message: String,
    /// Tareas que terminaron en esta sesión y cuyo resumen falta mostrar (la primera es
    /// la del popup abierto).
    pub summary_queue: std::collections::VecDeque<String>,
    /// Desplazamiento del popup de resumen.
    pub summary_scroll: u16,
    /// Máximo desplazamiento del popup de resumen, calculado al dibujarlo.
    pub summary_max_scroll: std::cell::Cell<u16>,
    /// Archivos tocados por cada tarea terminada (para el resumen), con la línea de totales
    /// de `git diff --stat`.
    pub summary_files: BTreeMap<String, (Vec<String>, Vec<String>)>,
    /// Cuándo se vio empezar cada tarea en esta sesión (para el "trabajó N min").
    pub started_at: BTreeMap<String, chrono::DateTime<chrono::Utc>>,
    /// Ya se aplicó al menos un snapshot (el primero no dispara resúmenes).
    seen_snapshot: bool,
    /// Informe del swarm que acaba de terminar (título, Markdown), para su popup.
    pub swarm_summary: Option<(String, String)>,
}

/// La tarea está en manos de un agente (o verificándose).
pub fn is_active_status(s: vaimaca_protocol::TaskStatus) -> bool {
    use vaimaca_protocol::TaskStatus::*;
    matches!(s, Running | Verifying | CrossReview)
}

/// La tarea terminó su ejecución (espere o no un merge).
pub fn is_finished_status(s: vaimaca_protocol::TaskStatus) -> bool {
    use vaimaca_protocol::TaskStatus::*;
    matches!(s, AwaitingApproval | Merged | Blocked | Failed | Cancelled)
}

impl TuiApp {
    pub fn new(project_name: impl Into<String>, base_branch: impl Into<String>) -> Self {
        Self {
            project_name: project_name.into(),
            base_branch: base_branch.into(),
            workdir: String::new(),
            repo_root: std::path::PathBuf::new(),
            routing_strategy: String::new(),
            other_active: Vec::new(),
            daemon_url: None,
            active_panel: ActivePanel::Tasks,
            input_mode: InputMode::Normal,
            prompt_buffer: String::new(),
            cross_review_enabled: false,
            show_blackboard: false,
            selected_task: 0,
            selected_agent: None,
            agents: Vec::new(),
            runs: Vec::new(),
            providers: Vec::new(),
            board: Vec::new(),
            logs: vec![
                "Vaimaca TUI iniciada — [n] nueva tarea, [s] Swarm, [d] DAG, [e] exportar, [p] Pixel HQ, [r] relanzar, [z] ampliar, [q] salir.".into(),
            ],
            selected_diff: "(selecciona una tarea para ver su respuesta o diff)".into(),
            detail_scroll: 0,
            detail_max_scroll: 0,
            detail_page_size: 10,
            diff_fullscreen: false,
            pixel_view: false,
            dag_view: false,
            monitor_view: false,
            ok_selection: None,
            resume_selection: None,
            permission_queue: Vec::new(),
            permission_snoozed: Default::default(),
            permission_seen: Default::default(),
            question_form: None,
            swarm_preview: None,
            swarm_resume: false,
            swarm_auto_merge: false,
            swarm_scroll: 0,
            swarm_max_scroll: std::cell::Cell::new(0),
            swarm_page: std::cell::Cell::new(10),
            swarm_running: None,
            swarm_report: None,
            swarm_next_steps: Vec::new(),
            anim_frame: 0,
            provider_activity: BTreeMap::new(),
            task_logs: BTreeMap::new(),
            watchdog_alert: None,
            monitor_scroll: 0,
            monitor_max_scroll: std::cell::Cell::new(0),
            orchestrator: ProviderActivity::default(),
            external_swarms: Vec::new(),
            stalled_plans: Default::default(),
            external_tasks: Vec::new(),
            external_permissions: Vec::new(),
            permission_origin: Default::default(),
            external_repos: Vec::new(),
            processes_view: false,
            processes_selected: 0,
            pixel_selected: 0,
            pixel_log_scroll: 0,
            pixel_station_count: std::cell::Cell::new(0),
            pixel_log_max: std::cell::Cell::new(0),
            pixel_station_areas: Default::default(),
            tasks_area: Rect::default(),
            providers_area: Rect::default(),
            logs_area: Rect::default(),
            diff_area: Rect::default(),
            status_message: "Listo".into(),
            summary_queue: Default::default(),
            summary_scroll: 0,
            summary_max_scroll: std::cell::Cell::new(0),
            summary_files: BTreeMap::new(),
            started_at: BTreeMap::new(),
            seen_snapshot: false,
            swarm_summary: None,
        }
    }

    pub fn apply_snapshot(&mut self, snap: DaemonSnapshot) {
        self.project_name = snap.project_name;
        self.base_branch = snap.base_branch;
        self.providers = snap.providers;
        self.agents = snap.agents;
        let selected_id = self.current_run().map(|r| r.task.spec.id.clone());
        self.track_finished(&snap.runs);
        self.runs = snap.runs;
        self.reorder_runs(selected_id);
        self.board = snap.board;
        // El swarm terminó: su informe se muestra en un popup.
        if let (Some(goal), None, Some(path)) = (
            self.swarm_running.as_ref(),
            snap.swarm_running.as_ref(),
            snap.swarm_report.as_ref(),
        ) {
            let md = std::fs::read_to_string(path)
                .unwrap_or_else(|e| format!("(no se pudo leer el informe {path}: {e})"));
            self.swarm_summary = Some((goal.clone(), md));
        }
        self.swarm_running = snap.swarm_running;
        self.swarm_report = snap.swarm_report;
        self.swarm_next_steps = snap.swarm_next_steps;
        if !snap.recent_logs.is_empty() {
            self.logs = snap.recent_logs;
        }
        if self.runs.is_empty() {
            self.selected_task = 0;
        } else if self.selected_task >= self.runs.len() {
            self.selected_task = self.runs.len() - 1;
        }
        if let Some(idx) = self.selected_agent {
            if idx >= self.agents.len() {
                self.selected_agent = None;
            }
        }
    }

    /// Compara el estado anterior con el nuevo: anota cuándo empieza cada tarea y encola el
    /// resumen de las que pasaron de "en curso" a terminadas.
    fn track_finished(&mut self, new_runs: &[PersistedRun]) {
        let now = chrono::Utc::now();
        let prev: BTreeMap<&str, vaimaca_protocol::TaskStatus> = self
            .runs
            .iter()
            .map(|r| (r.task.spec.id.as_str(), r.task.status))
            .collect();
        let mut finished = Vec::new();
        for r in new_runs {
            let id = &r.task.spec.id;
            let status = r.task.status;
            match prev.get(id.as_str()) {
                // Tarea nueva después del primer snapshot: empezó en esta sesión.
                None if self.seen_snapshot && !is_finished_status(status) => {
                    self.started_at.insert(id.clone(), now);
                }
                Some(&old) if !is_active_status(old) && is_active_status(status) => {
                    self.started_at.insert(id.clone(), now);
                }
                Some(&old) if is_active_status(old) && is_finished_status(status) => {
                    finished.push(id.clone());
                }
                _ => {}
            }
        }
        for id in finished {
            if !self.summary_queue.contains(&id) {
                self.summary_queue.push_back(id);
            }
        }
        self.seen_snapshot = true;
    }

    /// Abre el resumen de la próxima tarea terminada si no hay otro popup abierto.
    /// Devuelve true si lo abrió.
    pub fn maybe_open_summary(&mut self) -> bool {
        if self.input_mode != InputMode::Normal
            || (self.summary_queue.is_empty() && self.swarm_summary.is_none())
        {
            return false;
        }
        self.summary_scroll = 0;
        self.input_mode = InputMode::TaskSummary;
        true
    }

    /// Tarea del popup de resumen abierto.
    pub fn summary_task(&self) -> Option<&PersistedRun> {
        let id = self.summary_queue.front()?;
        self.runs.iter().find(|r| &r.task.spec.id == id)
    }

    /// El popup abierto es el informe del swarm (va después de los resúmenes de tareas).
    pub fn showing_swarm_summary(&self) -> bool {
        self.summary_queue.is_empty() && self.swarm_summary.is_some()
    }

    /// [a]: descarta los resúmenes de tareas en cola (el del swarm, si hay, queda).
    pub fn skip_task_summaries(&mut self) {
        self.summary_queue.clear();
        self.summary_scroll = 0;
        if self.swarm_summary.is_none() && self.input_mode == InputMode::TaskSummary {
            self.input_mode = InputMode::Normal;
        }
    }

    /// Cierra el resumen actual; el siguiente de la cola se abre en el próximo ciclo.
    pub fn close_summary(&mut self) -> Option<String> {
        if self.showing_swarm_summary() {
            self.swarm_summary = None;
        }
        let id = self.summary_queue.pop_front();
        if self.input_mode == InputMode::TaskSummary {
            self.input_mode = InputMode::Normal;
        }
        id
    }

    /// Desplaza el resumen; `delta` negativo sube.
    pub fn scroll_summary(&mut self, delta: i32) {
        let max = i32::from(self.summary_max_scroll.get());
        self.summary_scroll = (i32::from(self.summary_scroll) + delta).clamp(0, max) as u16;
    }

    /// Selecciona la tarea `id` en la lista.
    pub fn select_task(&mut self, id: &str) {
        if let Some(i) = self.runs.iter().position(|r| r.task.spec.id == id) {
            self.selected_task = i;
        }
    }

    /// Abre el selector de OK para una tarea concreta (desde su resumen).
    pub fn open_ok_for(&mut self, task_id: &str) -> bool {
        let Some(run) = self.runs.iter().find(|r| r.task.spec.id == task_id) else {
            return false;
        };
        let f = crate::monitor::finished_item(run, &self.runs, chrono::Utc::now());
        if f.needs_human.is_empty() || f.ok_task.is_some() {
            return false;
        }
        self.ok_selection = Some(OkSelection {
            task_id: f.id.clone(),
            items: f.needs_human.iter().map(|i| (true, i.clone())).collect(),
        });
        self.input_mode = InputMode::HumanOk;
        true
    }

    pub fn push_log(&mut self, line: String) {
        if self.logs.len() >= 200 {
            self.logs.remove(0);
        }
        self.logs.push(line);
    }

    pub fn select_next(&mut self) {
        if !self.runs.is_empty() {
            self.selected_task = (self.selected_task + 1) % self.runs.len();
        }
    }

    pub fn select_prev(&mut self) {
        if !self.runs.is_empty() {
            if self.selected_task == 0 {
                self.selected_task = self.runs.len() - 1;
            } else {
                self.selected_task -= 1;
            }
        }
    }

    pub fn current_run(&self) -> Option<&PersistedRun> {
        self.runs.get(self.selected_task)
    }

    pub fn current_agent_name(&self) -> Option<&str> {
        self.selected_agent
            .and_then(|i| self.agents.get(i))
            .map(|a| a.name.as_str())
    }

    pub fn cycle_agent(&mut self) {
        if self.agents.is_empty() {
            self.selected_agent = None;
            self.status_message = "Sin agentes en .claude/agents/ o .gemini/agents/".into();
            return;
        }
        self.selected_agent = match self.selected_agent {
            None => Some(0),
            Some(i) if i + 1 < self.agents.len() => Some(i + 1),
            Some(_) => None,
        };
        let label = self.current_agent_name().unwrap_or("ninguno (general)");
        self.status_message = format!("Agente seleccionado: {label}");
    }

    pub fn cycle_panel(&mut self) {
        self.active_panel = self.active_panel.next();
    }

    pub fn toggle_blackboard(&mut self) {
        self.show_blackboard = !self.show_blackboard;
    }

    pub fn toggle_cross_review(&mut self) {
        self.cross_review_enabled = !self.cross_review_enabled;
        self.status_message = format!(
            "Cross-Review automático: {}",
            if self.cross_review_enabled {
                "ON"
            } else {
                "OFF"
            }
        );
    }

    pub fn open_new_task_modal(&mut self) {
        self.prompt_buffer.clear();
        self.input_mode = InputMode::NewTaskPrompt;
    }

    pub fn open_swarm_modal(&mut self) {
        self.prompt_buffer.clear();
        self.input_mode = InputMode::SwarmPrompt;
    }

    pub fn close_modal(&mut self) {
        self.input_mode = InputMode::Normal;
    }

    /// Actualiza los pedidos de permiso pendientes y abre el popup si hay uno sin posponer
    /// y no se está escribiendo en otro modal. Devuelve true si llegó un pedido nuevo.
    pub fn set_permission_queue(
        &mut self,
        queue: Vec<vaimaca_protocol::PermissionRequest>,
    ) -> bool {
        let ids: std::collections::HashSet<i64> = queue.iter().map(|r| r.id).collect();
        self.permission_snoozed.retain(|id| ids.contains(id));
        let fresh = queue.iter().any(|r| !self.permission_seen.contains(&r.id));
        self.permission_seen.extend(ids.iter().copied());
        self.permission_queue = queue;
        match self.input_mode {
            InputMode::Normal if self.current_permission().is_some() => {
                self.input_mode = InputMode::PermissionPrompt;
            }
            InputMode::PermissionPrompt if self.current_permission().is_none() => {
                self.input_mode = InputMode::Normal;
            }
            _ => {}
        }
        fresh
    }

    /// El pedido que muestra el popup: el más viejo sin posponer.
    pub fn current_permission(&self) -> Option<&vaimaca_protocol::PermissionRequest> {
        self.permission_queue
            .iter()
            .find(|r| !self.permission_snoozed.contains(&r.id))
    }

    /// Saca un pedido ya respondido y cierra el popup si no queda otro.
    pub fn resolve_permission(&mut self, id: i64) {
        self.permission_queue.retain(|r| r.id != id);
        self.external_permissions.retain(|r| r.id != id);
        if self.current_permission().is_none() && self.input_mode == InputMode::PermissionPrompt {
            self.input_mode = InputMode::Normal;
        }
    }

    /// [Esc]: deja el pedido para después (el agente sigue esperando).
    pub fn snooze_permission(&mut self) {
        if let Some(id) = self.current_permission().map(|r| r.id) {
            self.permission_snoozed.insert(id);
        }
        if self.current_permission().is_none() {
            self.input_mode = InputMode::Normal;
        }
    }

    /// [w]: vuelve a mostrar los pedidos pospuestos.
    pub fn reopen_permissions(&mut self) -> bool {
        self.permission_snoozed.clear();
        if self.current_permission().is_some() {
            self.input_mode = InputMode::PermissionPrompt;
            true
        } else {
            false
        }
    }

    /// Abre el selector de OK para la tarea terminada más reciente que espera uno.
    pub fn open_ok(&mut self) {
        let m = crate::monitor::MonitorModel::build(self, chrono::Utc::now());
        match m.ok_candidate() {
            Some(f) => {
                self.ok_selection = Some(OkSelection {
                    task_id: f.id.clone(),
                    items: f.needs_human.iter().map(|i| (true, i.clone())).collect(),
                });
                self.input_mode = InputMode::HumanOk;
            }
            None => {
                self.status_message = "Ninguna tarea espera su OK".into();
            }
        }
    }

    /// Abre el popup de inicio si hay trabajo sin terminar.
    pub fn offer_pending_work(&mut self, work: vaimaca_daemon::PendingWork) {
        if work.is_empty() {
            return;
        }
        let selected = work.items.iter().map(|i| i.suggested).collect();
        self.resume_selection = Some(ResumeSelection { work, selected });
        self.input_mode = InputMode::ResumePending;
    }

    /// Marca o desmarca el ítem `n` (desde 1) del popup de inicio.
    pub fn toggle_resume_item(&mut self, n: usize) {
        if let Some(sel) = &mut self.resume_selection {
            if let Some(on) = n.checked_sub(1).and_then(|i| sel.selected.get_mut(i)) {
                *on = !*on;
            }
        }
    }

    /// Cierra el popup y devuelve los ítems marcados.
    pub fn take_resume_choice(&mut self) -> Vec<vaimaca_daemon::PendingItem> {
        self.input_mode = InputMode::Normal;
        match self.resume_selection.take() {
            Some(sel) => sel
                .work
                .items
                .into_iter()
                .zip(sel.selected)
                .filter(|(_, on)| *on)
                .map(|(i, _)| i)
                .collect(),
            None => Vec::new(),
        }
    }

    /// Marca o desmarca el ítem `n` (desde 1) del selector de OK.
    pub fn toggle_ok_item(&mut self, n: usize) {
        if let Some(sel) = &mut self.ok_selection {
            if let Some(item) = n.checked_sub(1).and_then(|i| sel.items.get_mut(i)) {
                item.0 = !item.0;
            }
        }
    }

    /// Abre la vista previa de un plan (nuevo o para reanudar). Auto-merge empieza apagado.
    pub fn open_swarm_preview(&mut self, preview: vaimaca_daemon::SwarmPreview, resume: bool) {
        self.swarm_preview = Some(preview);
        self.swarm_resume = resume;
        self.swarm_auto_merge = false;
        self.swarm_scroll = 0;
        self.input_mode = InputMode::SwarmConfirm;
        self.monitor_view = false;
    }

    /// Desplaza la vista previa del swarm; `delta` negativo sube.
    pub fn scroll_swarm(&mut self, delta: i32) {
        let max = i32::from(self.swarm_max_scroll.get());
        self.swarm_scroll = (i32::from(self.swarm_scroll) + delta).clamp(0, max) as u16;
    }

    pub fn scroll_detail_down(&mut self, lines: u16) {
        self.detail_scroll = self
            .detail_scroll
            .saturating_add(lines)
            .min(self.detail_max_scroll);
    }

    pub fn scroll_detail_up(&mut self, lines: u16) {
        self.detail_scroll = self.detail_scroll.saturating_sub(lines);
    }

    pub fn scroll_detail_top(&mut self) {
        self.detail_scroll = 0;
    }

    pub fn scroll_detail_bottom(&mut self) {
        self.detail_scroll = self.detail_max_scroll;
    }

    /// En vista DAG ordena por profundidad (y luego id) conservando la tarea seleccionada.
    fn reorder_runs(&mut self, keep_selected: Option<String>) {
        if self.dag_view {
            let depths = self.dag_depths();
            self.runs.sort_by(|a, b| {
                let da = depths.get(&a.task.spec.id).copied().unwrap_or(0);
                let db = depths.get(&b.task.spec.id).copied().unwrap_or(0);
                da.cmp(&db)
                    .then_with(|| a.task.spec.id.cmp(&b.task.spec.id))
            });
        }
        if let Some(id) = keep_selected {
            if let Some(idx) = self.runs.iter().position(|r| r.task.spec.id == id) {
                self.selected_task = idx;
            }
        }
    }

    pub fn toggle_dag_view(&mut self) {
        let selected_id = self.current_run().map(|r| r.task.spec.id.clone());
        self.dag_view = !self.dag_view;
        self.reorder_runs(selected_id);
        self.status_message = if self.dag_view {
            "Vista DAG: tareas ordenadas por dependencias".into()
        } else {
            "Vista de lista".into()
        };
    }

    /// Profundidad de cada tarea en el DAG (0 = sin dependencias entre las tareas visibles).
    pub fn dag_depths(&self) -> BTreeMap<String, usize> {
        let ids: std::collections::BTreeSet<&str> =
            self.runs.iter().map(|r| r.task.spec.id.as_str()).collect();
        let mut depth: BTreeMap<String, usize> = BTreeMap::new();
        // Relajación acotada (sin recursión): suficiente para DAGs de decenas de tareas.
        for _ in 0..self.runs.len().max(1) {
            let mut changed = false;
            for r in &self.runs {
                let d = r
                    .task
                    .spec
                    .depends_on
                    .iter()
                    .filter(|dep| ids.contains(dep.as_str()))
                    .map(|dep| depth.get(dep).copied().unwrap_or(0) + 1)
                    .max()
                    .unwrap_or(0);
                if depth.get(&r.task.spec.id) != Some(&d) {
                    depth.insert(r.task.spec.id.clone(), d);
                    changed = true;
                }
            }
            if !changed {
                break;
            }
        }
        depth
    }

    pub fn toggle_diff_fullscreen(&mut self) {
        self.diff_fullscreen = !self.diff_fullscreen;
        if self.diff_fullscreen {
            self.pixel_view = false;
            self.active_panel = ActivePanel::Diff;
            self.status_message =
                "Vista ampliada de Respuesta/Diff (↑↓/rueda/PgUp/PgDn, `z` o `Esc` para volver)"
                    .into();
        } else {
            self.status_message = "Vista dashboard restaurada".into();
        }
    }

    pub fn toggle_monitor_view(&mut self) {
        self.monitor_view = !self.monitor_view;
        self.monitor_scroll = 0;
        self.status_message = if self.monitor_view {
            "Monitor de estado (`o` o `Esc` para volver)".into()
        } else {
            "Vista anterior restaurada".into()
        };
    }

    /// Actualiza las tareas de otros worktrees y sus pedidos de permiso (con el worktree en
    /// el nombre de la tarea y un id propio, para no chocar con los de este `state.sqlite`).
    pub fn set_external_tasks(
        &mut self,
        tasks: Vec<ExternalTask>,
        permissions: Vec<(std::path::PathBuf, vaimaca_protocol::PermissionRequest)>,
    ) {
        self.external_tasks = tasks;
        self.external_permissions.clear();
        self.permission_origin.clear();
        for (repo, mut req) in permissions {
            let idx = match self.external_repos.iter().position(|r| *r == repo) {
                Some(i) => i,
                None => {
                    self.external_repos.push(repo.clone());
                    self.external_repos.len() - 1
                }
            };
            let local = -((idx as i64 + 1) * 1_000_000_000 + req.id);
            self.permission_origin.insert(local, (repo.clone(), req.id));
            req.id = local;
            req.task_id = format!("{}/{}", worktree_name(&repo), req.task_id);
            self.external_permissions.push(req);
        }
    }

    pub fn toggle_processes_view(&mut self) {
        self.processes_view = !self.processes_view;
        self.status_message = if self.processes_view {
            "Procesos de Vaimaca en todos los worktrees ([v] o [Esc] para volver)".into()
        } else {
            "Vista anterior restaurada".into()
        };
    }

    /// Actualiza los swarms de otros procesos. Un swarm que se corta (su proceso murió sin
    /// terminarlo) se avisa una vez en la estación del orquestador.
    pub fn set_external_swarms(
        &mut self,
        list: Vec<vaimaca_daemon::SwarmEntry>,
        own_root: &std::path::Path,
    ) {
        for e in list.iter().filter(|e| e.lost) {
            let was_lost = self
                .external_swarms
                .iter()
                .any(|o| o.holder == e.holder && o.lost);
            if was_lost {
                continue;
            }
            let place = if e.repo_root == own_root {
                String::new()
            } else {
                format!(" en {}", e.repo_root.display())
            };
            let msg = format!(
                "el swarm «{}»{place} se cortó sin terminar (su proceso ya no está). Continuar: `vaimaca swarm --resume`",
                e.title
            );
            self.orchestrator.mood = AgentMood::Cooldown;
            self.orchestrator.bubble = Some("⚠ swarm cortado".into());
            self.orchestrator.push_log(format!("⚡ {msg}"));
            self.status_message = format!("🧭 ⚠ {msg}");
            self.push_log(format!("🧭 {msg}"));
        }
        self.external_swarms = list;
    }

    /// Avisa una vez de cada plan que quedó parado: tiene tareas por hacer y ningún swarm vivo
    /// las va a tomar (p. ej. tras un merge manual). Si se reanuda y vuelve a parar, se avisa de nuevo.
    pub fn set_stalled_plans(
        &mut self,
        list: Vec<(std::path::PathBuf, vaimaca_daemon::DagPlanFile)>,
    ) {
        for (path, plan) in &list {
            if self.stalled_plans.contains(path) {
                continue;
            }
            let msg = format!(
                "el plan «{}» tiene tareas por hacer y ningún swarm vivo las va a tomar. Reanudar: `{}`",
                plan.goal.chars().take(70).collect::<String>(),
                vaimaca_daemon::resume_command(path, plan)
            );
            self.orchestrator.mood = AgentMood::Cooldown;
            self.orchestrator.bubble = Some("⚠ plan parado".into());
            self.orchestrator.push_log(format!("⚡ {msg}"));
            self.status_message = format!("🧭 ⚠ {msg}");
            self.push_log(format!("🧭 {msg}"));
        }
        self.stalled_plans = list.into_iter().map(|(p, _)| p).collect();
    }

    /// Elegir otra estación de Pixel HQ; su log arranca en lo más reciente.
    pub fn pixel_select(&mut self, delta: isize) {
        let count = self.pixel_station_count.get();
        if count == 0 {
            return;
        }
        let next = (self.pixel_selected.min(count - 1) as isize + delta).rem_euclid(count as isize);
        self.pixel_selected = next as usize;
        self.pixel_log_scroll = 0;
    }

    /// Subir (`delta` > 0, hacia lo más viejo) o bajar el log de la estación elegida.
    pub fn pixel_scroll_log(&mut self, delta: isize) {
        let max = self.pixel_log_max.get();
        self.pixel_log_scroll = self.pixel_log_scroll.saturating_add_signed(delta).min(max);
    }

    /// Estación visible bajo el mouse, si hay una.
    pub fn pixel_station_at(&self, col: u16, row: u16) -> Option<usize> {
        let pos = ratatui::layout::Position::new(col, row);
        self.pixel_station_areas
            .borrow()
            .iter()
            .find(|(_, r)| r.contains(pos))
            .map(|(i, _)| *i)
    }

    pub fn toggle_pixel_view(&mut self) {
        self.pixel_view = !self.pixel_view;
        if self.pixel_view {
            self.diff_fullscreen = false;
            self.status_message =
                "Modo Vaimaca Pixel HQ (`p` o `Esc` para volver al dashboard)".into();
        } else {
            self.status_message = "Vista dashboard restaurada".into();
        }
    }

    /// Updates live per-provider sprite mood, speech bubble, and token counters from AgentEvents.
    pub fn on_agent_event(&mut self, ev: &AgentEvent) {
        let (provider_id, task_id) = match ev {
            AgentEvent::TurnStarted {
                provider_id,
                task_id,
                ..
            }
            | AgentEvent::TextDelta {
                provider_id,
                task_id,
                ..
            }
            | AgentEvent::ToolCall {
                provider_id,
                task_id,
                ..
            }
            | AgentEvent::ToolDenied {
                provider_id,
                task_id,
                ..
            }
            | AgentEvent::ToolProgress {
                provider_id,
                task_id,
                ..
            }
            | AgentEvent::UsageUpdate {
                provider_id,
                task_id,
                ..
            }
            | AgentEvent::TurnFinished {
                provider_id,
                task_id,
                ..
            } => (provider_id, Some(task_id)),
            AgentEvent::QuotaWarning { provider_id, .. } => (provider_id, None),
            AgentEvent::OrchestratorNotice { message, .. } => {
                if let Some(rest) = message.strip_prefix("monitor:") {
                    self.watchdog_alert = Some(WatchdogAlert {
                        message: rest.trim().to_string(),
                        at: chrono::Utc::now(),
                        severe: rest.contains("atascado"),
                    });
                    self.push_log(format!("🐶 {message}"));
                } else if let Some(rest) =
                    message.strip_prefix(vaimaca_daemon::overseer::OVERSEER_PREFIX)
                {
                    // Alertas del orquestador del swarm (permiso trabado o vencido, tarea
                    // detenida): en su estación de Pixel HQ y en la barra de estado.
                    self.status_message = format!("🧭 ⚠ {}", rest.trim());
                    self.orchestrator.mood = AgentMood::Cooldown;
                    self.orchestrator.bubble = Some("⚠ te necesita".into());
                    self.orchestrator.push_log(format!("⚡ {}", rest.trim()));
                    self.push_log(format!("🧭 {}", rest.trim()));
                } else {
                    self.orchestrator.mood = AgentMood::Typing;
                    let bubble: String = message.chars().take(40).collect();
                    self.orchestrator.bubble = Some(bubble);
                    self.orchestrator.push_log(message.clone());
                    self.push_log(format!("🧭 {message}"));
                }
                return;
            }
        };
        apply_activity(
            self.provider_activity
                .entry(provider_id.clone())
                .or_default(),
            ev,
        );
        // Cada agente lanzado (tarea) lleva su propia actividad: un proveedor puede correr
        // varias tareas en paralelo y su registro las mezcla.
        if let Some(task_id) = task_id {
            apply_activity(self.task_logs.entry(task_id.clone()).or_default(), ev);
        }
    }

    pub fn focus_panel_at(&mut self, col: u16, row: u16) {
        let pos = ratatui::layout::Position::new(col, row);
        if self.diff_fullscreen || self.diff_area.contains(pos) {
            self.active_panel = ActivePanel::Diff;
        } else if self.tasks_area.contains(pos) {
            self.active_panel = ActivePanel::Tasks;
        } else if self.providers_area.contains(pos) {
            self.active_panel = ActivePanel::Providers;
        } else if self.logs_area.contains(pos) {
            self.active_panel = ActivePanel::Logs;
        }
    }
}
