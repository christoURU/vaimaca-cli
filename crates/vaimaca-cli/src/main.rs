use anyhow::{bail, Context, Result};
use chrono::{Duration, Utc};
use clap::{Parser, Subcommand, ValueEnum};
use serde::Serialize;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use vaimaca_adapters::{
    default_tier, describe_provider, free_presets, probe_all_cli_providers, probe_api_env_vars,
    probe_local_endpoints, provider_catalog, AgentAdapter, ApiKeyCheck, LocalEndpointCheck,
    MockAdapter, ProviderCategory, TurnOutcome, TurnRequest,
};
use vaimaca_core::{
    discover_project_agents, find_project_agent, HandoffBuilder, ProjectAgentSummary, QuotaRouter,
};
use vaimaca_daemon::{
    extract_swarm_goal_from_planner_prompt, plan_multi_agent_dag, run_dag, start_daemon_server,
    DagPlanFile, DagRunOptions, RunOptions, RunStore, SqliteStore, TaskRunner,
};
use vaimaca_git::{GitDiagnostics, GitWorktreeManager};
use vaimaca_mcp::{serve_mcp_stdio, start_mcp_http};
use vaimaca_protocol::{
    AdapterCapabilities, AdapterError, AdapterHealth, AgentEvent, AgentRole, ProviderConfig,
    ProviderKind, QuotaScope, RoutingConfig, RoutingStrategy, TaskRecord, TaskSpec, TaskStatus,
    VaimacaConfig, VerificationStatus,
};
use vaimaca_tui::run_tui_with_options;

#[derive(Debug, Parser)]
#[command(
    name = "vaimaca",
    version,
    about = "Vaimaca CLI — Meta-orquestador multi-agente en Rust para múltiples cuentas y suscripciones de IA"
)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum ComplexityArg {
    Low,
    Medium,
    High,
}

impl From<ComplexityArg> for vaimaca_protocol::Complexity {
    fn from(c: ComplexityArg) -> Self {
        match c {
            ComplexityArg::Low => Self::Low,
            ComplexityArg::Medium => Self::Medium,
            ComplexityArg::High => Self::High,
        }
    }
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum RoleArg {
    Architect,
    Explorer,
    Implementer,
    Debugger,
    Tester,
    Reviewer,
    Docs,
    HandoffSummarizer,
}

impl From<RoleArg> for AgentRole {
    fn from(r: RoleArg) -> Self {
        match r {
            RoleArg::Architect => AgentRole::Architect,
            RoleArg::Explorer => AgentRole::Explorer,
            RoleArg::Implementer => AgentRole::Implementer,
            RoleArg::Debugger => AgentRole::Debugger,
            RoleArg::Tester => AgentRole::Tester,
            RoleArg::Reviewer => AgentRole::Reviewer,
            RoleArg::Docs => AgentRole::Docs,
            RoleArg::HandoffSummarizer => AgentRole::HandoffSummarizer,
        }
    }
}

#[derive(Debug, Subcommand)]
enum Commands {
    /// Ejecuta una tarea en un git worktree aislado con enrutamiento de cuotas y failover automático
    Run {
        /// Objetivo o prompt de la tarea
        goal: String,
        /// Identificador único de la tarea (opcional; se autogenera si se omite)
        #[arg(long)]
        id: Option<String>,
        /// Rol principal para calcular afinidad en QuotaRouter
        #[arg(long, value_enum, default_value_t = RoleArg::Implementer)]
        role: RoleArg,
        /// Forzar proveedor inicial (si agota cuota, Vaimaca hace failover automático)
        #[arg(long)]
        provider: Option<String>,
        /// Agente personalizado del proyecto (`.claude/agents/`, `.gemini/agents/`, `.vaimaca/agents/`)
        #[arg(long)]
        agent: Option<String>,
        /// Complejidad de la tarea: elige modelo y, con `cheapest-capable`, manda lo simple a cuentas gratis
        #[arg(long, value_enum)]
        complexity: Option<ComplexityArg>,
        /// Comando(s) de verificación a ejecutar tras cada turno (repetible; sobreescribe vaimaca.toml)
        #[arg(long = "verify")]
        verify_commands: Vec<String>,
        /// Rama base para crear el worktree (por defecto la de vaimaca.toml o rama actual)
        #[arg(long)]
        base: Option<String>,
        /// Ejecutar directamente en el directorio actual sin crear git worktree
        #[arg(long)]
        no_worktree: bool,
        /// Hacer merge automático al pasar verificación (solo si require_human_merge_approval = false)
        #[arg(long)]
        auto_merge: bool,
        /// Activar Cross-Review automático por un proveedor distinto tras pasar verificación
        #[arg(long)]
        cross_review: bool,
        /// Ruta a vaimaca.toml
        #[arg(long, default_value = "vaimaca.toml")]
        config: PathBuf,
    },
    /// Descompone un objetivo complejo en un plan DAG multi-agente usando los agentes del proyecto (sin ejecutar aún)
    Plan {
        /// Objetivo de alto nivel a descomponer entre agentes especializados
        goal: String,
        /// Ruta opcional donde guardar una copia del plan TOML generado
        #[arg(long)]
        output: Option<PathBuf>,
        /// Rama base para el plan generado
        #[arg(long)]
        base: Option<String>,
        /// Ruta a vaimaca.toml
        #[arg(long, default_value = "vaimaca.toml")]
        config: PathBuf,
    },
    /// Swarm (orquestador): toma un objetivo o un archivo de plan (p. ej. PLAN.md), aplica el flujo de
    /// trabajo del proyecto (o el más apto), planifica con sus agentes, ejecuta sin solapamientos y sintetiza
    #[command(alias = "orchestrate")]
    Swarm {
        /// Objetivo, o ruta a un documento de plan de desarrollo (.md)
        target: Option<String>,
        /// Solo planificar y mostrar el flujo, las compuertas y el DAG
        #[arg(long)]
        dry_run: bool,
        /// Merge automático de cada tarea al terminar (necesario para que avancen sus dependientes)
        #[arg(long)]
        auto_merge: bool,
        /// Cross-Review automático por otro proveedor en cada subtarea
        #[arg(long)]
        cross_review: bool,
        /// Reanudar un plan ya generado (.vaimaca/plans/*.toml): saltea lo terminado
        #[arg(long)]
        resume: Option<PathBuf>,
        /// Comandos de verificación adicionales (repetible)
        #[arg(long = "verify")]
        verify_commands: Vec<String>,
        /// Rama base para los worktrees
        #[arg(long)]
        base: Option<String>,
        /// Ruta a vaimaca.toml
        #[arg(long, default_value = "vaimaca.toml")]
        config: PathBuf,
    },
    /// Muestra el flujo de trabajo entre agentes que usará el orquestador; `--init` lo fija en .vaimaca/workflow.toml
    Workflow {
        /// Escribir .vaimaca/workflow.toml con lo detectado (para editarlo)
        #[arg(long)]
        init: bool,
    },
    /// Orquesta un plan DAG multi-tarea en paralelo con Blackboard MCP y anti-colisión de rutas
    Dag {
        #[command(subcommand)]
        action: DagAction,
    },
    /// Lee o escribe notas/contratos compartidos en el Blackboard SQLite del repositorio
    Board {
        #[command(subcommand)]
        action: BoardAction,
    },
    /// Inicia el servidor MCP local del Blackboard (stdio o HTTP JSON-RPC)
    Mcp {
        #[command(subcommand)]
        action: McpAction,
    },
    /// Abre la interfaz terminal interactiva (Ratatui: tareas, cuotas, Pixel HQ, logs, blackboard, diffs y merge HITL)
    Tui {
        /// Abrir directamente en la vista animada Vaimaca Pixel HQ
        #[arg(long)]
        pixel: bool,
        /// Ruta a vaimaca.toml
        #[arg(long, default_value = "vaimaca.toml")]
        config: PathBuf,
    },
    /// Inicia el daemon persistente local (JSON-RPC + WebSocket + MCP embebido para CLI, TUI, Tauri o VS Code)
    Daemon {
        #[command(subcommand)]
        action: DaemonAction,
    },
    /// Muestra el estado de las tareas persistidas en SQLite (.vaimaca/state.sqlite)
    Status {
        /// Emite el estado en formato JSON
        #[arg(long)]
        json: bool,
        /// Incluye también las tareas terminadas (Merged) y descartadas (Cancelled)
        #[arg(long)]
        all: bool,
        /// Muestra el objetivo completo y la explicación del ruteo
        #[arg(long)]
        full: bool,
    },
    /// Muestra el resultado completo de una tarea (respuesta, revisión, ruteo); `--out` lo guarda en Markdown
    Show {
        /// ID de la tarea
        task_id: String,
        /// Guardar el informe en este archivo Markdown
        #[arg(long)]
        out: Option<PathBuf>,
    },
    /// Permisos que piden los agentes: sin argumentos lista los pendientes; `si|siempre|no <id>` responde
    Permisos {
        /// `si` (esta tarea), `siempre` (todo el proyecto) o `no`; en Bash se recuerda cada comando base, salvo los peligrosos
        accion: Option<String>,
        /// Id del pedido (el que muestra el listado)
        id: Option<i64>,
        /// `responder <id>`: una respuesta por pregunta, en orden (número de opción o texto libre)
        respuestas: Vec<String>,
    },
    /// Panel de cuotas y ahorro: estado de cada cuenta, reinicio, presupuesto y uso de opciones gratis
    Quota {
        /// Ventana de uso a resumir, en horas
        #[arg(long, default_value_t = 24)]
        hours: u32,
        /// Emite el panel en JSON
        #[arg(long)]
        json: bool,
        /// Ruta a vaimaca.toml
        #[arg(long, default_value = "vaimaca.toml")]
        config: PathBuf,
    },
    /// Muestra los archivos modificados y diff --stat de una tarea en su worktree
    Diff {
        /// ID de la tarea
        task_id: String,
    },
    /// Aprueba y hace merge de la rama `vaimaca/<task_id>` a la rama base y limpia el worktree
    Merge {
        /// ID de la tarea
        task_id: String,
        /// Ruta a vaimaca.toml
        #[arg(long, default_value = "vaimaca.toml")]
        config: PathBuf,
    },
    /// Relanza una tarea previa (o un plan Swarm fallido) usando su objetivo, rol y agente originales
    Retry {
        /// ID de la tarea o plan (`task-...` o `plan-...`) a relanzar
        task_id: String,
        /// Continuar con el mismo id, en su mismo worktree y rama (como el popup de la TUI)
        #[arg(long)]
        mismo_id: bool,
        /// Forzar proveedor inicial opcional
        #[arg(long)]
        provider: Option<String>,
        /// Hacer merge automático al pasar verificación
        #[arg(long)]
        auto_merge: bool,
        /// Activar Cross-Review automático
        #[arg(long)]
        cross_review: bool,
        /// Ruta a vaimaca.toml
        #[arg(long, default_value = "vaimaca.toml")]
        config: PathBuf,
    },
    /// Descarta una tarea, elimina su worktree y borra la rama efímera
    Discard {
        /// ID de la tarea
        task_id: String,
        /// Ruta a vaimaca.toml
        #[arg(long, default_value = "vaimaca.toml")]
        config: PathBuf,
    },
    /// Diagnostica git, CLIs de IA instalados, claves API y servidores locales
    Doctor {
        /// Muestra todos los proveedores del catálogo (incluidos los no instalados)
        #[arg(long)]
        all: bool,
        /// Emite el reporte en formato JSON
        #[arg(long)]
        json: bool,
        /// Ruta opcional a vaimaca.toml para validarlo
        #[arg(long, default_value = "vaimaca.toml")]
        config: PathBuf,
    },
    /// Lista el catálogo completo de proveedores soportados por Vaimaca CLI
    Providers {
        /// Emite el catálogo en formato JSON
        #[arg(long)]
        json: bool,
    },
    /// Lista los agentes personalizados detectados en este proyecto (`.claude/agents/`, `.gemini/agents/`, `.vaimaca/agents/`)
    Agents {
        /// Emite los agentes en formato JSON
        #[arg(long)]
        json: bool,
    },
    /// Genera un archivo `vaimaca.toml` autodetectando los CLIs instalados en tu máquina
    Init {
        /// Ruta de destino del archivo de configuración
        #[arg(long, default_value = "vaimaca.toml")]
        output: PathBuf,
        /// Sobrescribe si el archivo ya existe
        #[arg(long)]
        force: bool,
    },
    /// Gestiona perfiles aislados para usar múltiples cuentas del mismo proveedor
    Profile {
        #[command(subcommand)]
        action: ProfileAction,
    },
    /// Herramientas para inspeccionar y validar `vaimaca.toml`
    Config {
        #[command(subcommand)]
        action: ConfigAction,
    },
    /// Simula de extremo a extremo un failover por cuota agotada usando MockAdapter + HandoffPacket
    SimulateFailover,
    /// Cancela una tarea en curso (en esta u otra terminal/TUI): termina el árbol del agente
    /// sin contarlo como fallo del proveedor
    Cancelar {
        /// Id de la tarea
        task_id: String,
    },
    /// Corta el turno del agente actual de una tarea en curso y se la pasa a otro proveedor con
    /// su HandoffPacket (para un agente colgado, sin matar el proceso a mano)
    Relevar {
        /// Id de la tarea
        task_id: String,
    },
    /// Vuelve a lanzar, en su mismo worktree, una tarea detenida de un swarm en curso (el
    /// orquestador la toma en unos segundos); sin swarm corriendo, use `retry --mismo-id`
    Relanzar {
        /// Id de la tarea
        task_id: String,
    },
}

#[derive(Debug, Subcommand)]
enum DagAction {
    /// Ejecuta un archivo de plan DAG (.toml o .json) en paralelo
    Run {
        /// Ruta al archivo de plan DAG (.toml o .json)
        plan: PathBuf,
        /// Hacer merge automático al completar cada tarea (requerido para desbloquear dependencias automáticamente)
        #[arg(long)]
        auto_merge: bool,
        /// Activar Cross-Review automático entre proveedores distintos en cada subtarea
        #[arg(long)]
        cross_review: bool,
        /// Comandos de verificación adicionales
        #[arg(long = "verify")]
        verify_commands: Vec<String>,
        /// Reanuda el plan: saltea las tareas ya terminadas (Merged) y relanza las fallidas o pendientes
        #[arg(long)]
        resume: bool,
        /// Ruta a vaimaca.toml
        #[arg(long, default_value = "vaimaca.toml")]
        config: PathBuf,
    },
    /// Genera una plantilla de plan DAG de ejemplo (`dag.example.toml`)
    Template {
        #[arg(long, default_value = "dag.example.toml")]
        output: PathBuf,
        #[arg(long)]
        force: bool,
    },
}

#[derive(Debug, Subcommand)]
enum BoardAction {
    /// Lista todas las entradas del Blackboard compartido
    List {
        #[arg(long)]
        json: bool,
    },
    /// Publica o actualiza una entrada en el Blackboard
    Post {
        key: String,
        content: String,
        #[arg(long, default_value = "manual")]
        task: String,
        #[arg(long, default_value = "human")]
        author: String,
    },
    /// Lee una entrada específica del Blackboard
    Read { key: String },
}

#[derive(Debug, Subcommand)]
enum McpAction {
    /// Sirve las herramientas MCP del Blackboard (`vaimaca_board_post`, `vaimaca_board_read`, `vaimaca_report_blocker`)
    Serve {
        /// Usa transporte stdio JSON-RPC (ideal para `--mcp-config` / `agy mcp add`)
        #[arg(long)]
        stdio: bool,
        /// Puerto local HTTP JSON-RPC si no se usa `--stdio`
        #[arg(long, default_value_t = 7788)]
        port: u16,
    },
}

#[derive(Debug, Subcommand)]
enum DaemonAction {
    /// Inicia el servidor del daemon en localhost (`POST /rpc`, `GET /ws`, `POST /mcp`, `GET /health`)
    Start {
        /// Puerto TCP local donde escuchará el daemon
        #[arg(long, default_value_t = 7744)]
        port: u16,
        /// Ruta a vaimaca.toml
        #[arg(long, default_value = "vaimaca.toml")]
        config: PathBuf,
    },
}

#[derive(Debug, Subcommand)]
enum ProfileAction {
    /// Crea un directorio de perfil aislado y lo registra en `vaimaca.toml`
    Add {
        /// Nombre del perfil (ej. claude_cuenta_2, agy_trabajo)
        name: String,
        /// Tipo de proveedor (ej. claude-code-cli, agy-cli, codex-cli, opencode-cli, acp-stdio)
        #[arg(long)]
        kind: String,
        /// Prioridad en QuotaRouter (1..10)
        #[arg(long, default_value_t = 9)]
        priority: u8,
        /// Comando personalizado (opcional; por defecto usa el del catálogo)
        #[arg(long)]
        command: Option<String>,
        /// Archivo vaimaca.toml a actualizar
        #[arg(long, default_value = "vaimaca.toml")]
        config: PathBuf,
    },
    /// Lista perfiles aislados en `~/.config/vaimaca/profiles` y en `vaimaca.toml`
    List {
        #[arg(long, default_value = "vaimaca.toml")]
        config: PathBuf,
    },
}

#[derive(Debug, Subcommand)]
enum ConfigAction {
    /// Valida sintaxis y reglas de `vaimaca.toml`
    Validate {
        #[arg(long, default_value = "vaimaca.toml")]
        file: PathBuf,
    },
}

#[derive(Debug, Serialize)]
struct DoctorReport {
    git: GitDiagnostics,
    config_file: String,
    config_status: String,
    cli_providers: Vec<AdapterHealth>,
    api_keys: Vec<ApiKeyCheck>,
    local_endpoints: Vec<LocalEndpointCheck>,
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "warn".into()),
        )
        .init();

    let cli = Cli::parse();
    if matches!(
        cli.command,
        Commands::Status { .. }
            | Commands::Show { .. }
            | Commands::Permisos { .. }
            | Commands::Quota { .. }
            | Commands::Diff { .. }
            | Commands::Providers { .. }
            | Commands::Agents { .. }
            | Commands::Doctor { .. }
            | Commands::Board { .. }
            | Commands::Workflow { .. }
            | Commands::Config { .. }
            | Commands::Cancelar { .. }
            | Commands::Relevar { .. }
    ) {
        quiet_broken_pipe();
    }
    match cli.command {
        Commands::Run {
            goal,
            id,
            role,
            provider,
            agent,
            complexity,
            verify_commands,
            base,
            no_worktree,
            auto_merge,
            cross_review,
            config,
        } => {
            cmd_run(
                goal,
                id,
                role.into(),
                provider,
                agent,
                complexity.map(Into::into),
                verify_commands,
                Vec::new(),
                base,
                !no_worktree,
                auto_merge,
                cross_review,
                &config,
            )
            .await
        }
        Commands::Plan {
            goal,
            output,
            base,
            config,
        } => cmd_plan(goal, output, base, &config).await,
        Commands::Swarm {
            target,
            dry_run,
            auto_merge,
            cross_review,
            resume,
            verify_commands,
            base,
            config,
        } => {
            cmd_swarm(
                target,
                dry_run,
                auto_merge,
                cross_review,
                resume,
                verify_commands,
                base,
                &config,
            )
            .await
        }
        Commands::Workflow { init } => cmd_workflow(init).await,
        Commands::Dag { action } => match action {
            DagAction::Run {
                plan,
                auto_merge,
                cross_review,
                verify_commands,
                resume,
                config,
            } => {
                cmd_dag_run(
                    &plan,
                    auto_merge,
                    cross_review,
                    verify_commands,
                    resume,
                    &config,
                )
                .await
            }
            DagAction::Template { output, force } => cmd_dag_template(&output, force).await,
        },
        Commands::Board { action } => cmd_board(action).await,
        Commands::Mcp {
            action: McpAction::Serve { stdio, port },
        } => cmd_mcp_serve(stdio, port).await,
        Commands::Tui { pixel, config } => cmd_tui(&config, pixel).await,
        Commands::Daemon {
            action: DaemonAction::Start { port, config },
        } => cmd_daemon_start(port, &config).await,
        Commands::Status { json, all, full } => cmd_status(json, all, full).await,
        Commands::Show { task_id, out } => cmd_show(&task_id, out.as_deref()).await,
        Commands::Permisos {
            accion,
            id,
            respuestas,
        } => cmd_permisos(accion.as_deref(), id, &respuestas).await,
        Commands::Quota {
            hours,
            json,
            config,
        } => cmd_quota(hours, json, &config).await,
        Commands::Diff { task_id } => cmd_diff(&task_id).await,
        Commands::Merge { task_id, config } => cmd_merge(&task_id, &config).await,
        Commands::Retry {
            task_id,
            mismo_id,
            provider,
            auto_merge,
            cross_review,
            config,
        } => {
            cmd_retry(
                &task_id,
                mismo_id,
                provider,
                auto_merge,
                cross_review,
                &config,
            )
            .await
        }
        Commands::Discard { task_id, config } => cmd_discard(&task_id, &config).await,
        Commands::Doctor { all, json, config } => cmd_doctor(all, json, &config).await,
        Commands::Providers { json } => cmd_providers(json),
        Commands::Agents { json } => cmd_agents(json).await,
        Commands::Init { output, force } => cmd_init(&output, force).await,
        Commands::Profile { action } => cmd_profile(action).await,
        Commands::Config {
            action: ConfigAction::Validate { file },
        } => cmd_config_validate(&file),
        Commands::SimulateFailover => cmd_simulate_failover().await,
        Commands::Cancelar { task_id } => {
            cmd_task_request(&task_id, vaimaca_daemon::TaskRequestKind::Cancel).await
        }
        Commands::Relevar { task_id } => {
            cmd_task_request(&task_id, vaimaca_daemon::TaskRequestKind::Relay).await
        }
        Commands::Relanzar { task_id } => cmd_relanzar(&task_id).await,
    }
}

/// Deja el pedido en `state.sqlite`; la ejecución que tiene la tarea lo toma en ~2 s.
async fn cmd_task_request(task_id: &str, kind: vaimaca_daemon::TaskRequestKind) -> Result<()> {
    let repo_root = resolve_repo_root().await?;
    let store = SqliteStore::open(&repo_root)?;
    if store.load_run(task_id)?.is_none() {
        bail!("no se encontró ninguna tarea con id `{task_id}`");
    }
    let Some(holder) = store.claim_holder(task_id)? else {
        bail!("la tarea `{task_id}` no está corriendo ahora (ninguna ejecución viva la tiene)");
    };
    store.request_task_action(task_id, kind)?;
    match kind {
        vaimaca_daemon::TaskRequestKind::Cancel => println!(
            "✓ Pedido de cancelación enviado a `{task_id}` (ejecución {holder}); se aplica en unos segundos."
        ),
        vaimaca_daemon::TaskRequestKind::Relay => println!(
            "✓ Pedido de relevo enviado a `{task_id}` (ejecución {holder}): el turno actual se corta y sigue otro proveedor."
        ),
        vaimaca_daemon::TaskRequestKind::Relaunch => unreachable!("relanzar usa cmd_relanzar"),
    }
    Ok(())
}

/// Deja el pedido de relanzar para el orquestador del swarm, que la vuelve a correr en su
/// worktree. Con la tarea corriendo no aplica (para eso está `relevar`).
async fn cmd_relanzar(task_id: &str) -> Result<()> {
    let repo_root = resolve_repo_root().await?;
    let store = SqliteStore::open(&repo_root)?;
    if store.load_run(task_id)?.is_none() {
        bail!("no se encontró ninguna tarea con id `{task_id}`");
    }
    println!("{}", request_relaunch(&store, task_id)?);
    Ok(())
}

fn request_relaunch(store: &SqliteStore, task_id: &str) -> Result<String> {
    if let Some(holder) = store.claim_holder(task_id)? {
        return Ok(format!(
            "`{task_id}` sigue corriendo (ejecución {holder}); para cambiar de agente use `vaimaca relevar {task_id}`."
        ));
    }
    store.request_task_action(task_id, vaimaca_daemon::TaskRequestKind::Relaunch)?;
    Ok(format!(
        "↻ Pedido de relanzar `{task_id}` enviado: el orquestador del swarm la toma en unos segundos. Si no hay un swarm corriendo, use `vaimaca retry {task_id} --mismo-id`."
    ))
}

/// Rama base de una tarea nueva: la pedida (`--base`, plan), si no la de `vaimaca.toml` cuando
/// existe y, solo si no existe, la que tiene checkout el usuario. Antes ganaba siempre el
/// checkout y los worktrees salían de una rama de trabajo vieja (VM-011).
async fn resolve_base_branch(
    explicit: Option<String>,
    cfg: &VaimacaConfig,
    current_branch: Option<&str>,
    repo_root: &Path,
) -> String {
    if let Some(b) = explicit.filter(|b| !b.trim().is_empty()) {
        return b;
    }
    let configured = cfg.project.base_branch.clone();
    let git = GitWorktreeManager::new(repo_root);
    if git.branch_exists(&configured).await {
        if let Some(cur) = current_branch.filter(|b| *b != "HEAD") {
            if cur != configured {
                eprintln!(
                    "ℹ base: `{configured}` (de vaimaca.toml), no la rama actual `{cur}`; use --base para otra"
                );
            }
        }
        return configured;
    }
    current_branch
        .filter(|b| *b != "HEAD")
        .map(String::from)
        .unwrap_or(configured)
}

/// Para comandos de una sola salida (`status | head`): con SIGPIPE por defecto el proceso
/// termina en silencio cuando el lector cierra el pipe, en vez de entrar en pánico con
/// "failed printing to stdout: Broken pipe". No se usa en los de larga vida (TUI, daemon,
/// swarm), que escriben a sockets y a la entrada de los agentes.
fn quiet_broken_pipe() {
    #[cfg(unix)]
    // SAFETY: se llama al inicio, antes de lanzar hilos propios; solo cambia la disposición.
    unsafe {
        libc::signal(libc::SIGPIPE, libc::SIG_DFL);
    }
}

fn spawn_event_printer(mut rx: mpsc::Receiver<AgentEvent>) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        while let Some(ev) = rx.recv().await {
            match ev {
                AgentEvent::TurnStarted {
                    task_id,
                    provider_id,
                    ..
                } => {
                    println!("▶ [{provider_id}] iniciando turno para `{task_id}`...");
                }
                AgentEvent::TextDelta {
                    provider_id, text, ..
                } => {
                    println!("  [{provider_id}] {text}");
                }
                AgentEvent::ToolCall {
                    provider_id,
                    tool_name,
                    summary,
                    ..
                } => {
                    println!("  ⚙ [{provider_id}] tool:{tool_name} {summary}");
                }
                AgentEvent::ToolDenied {
                    provider_id,
                    reason,
                    ..
                } => {
                    println!("  ⛔ [{provider_id}] permiso denegado: {reason}");
                }
                AgentEvent::ToolProgress {
                    provider_id,
                    tool_name,
                    elapsed_seconds,
                    ..
                } => {
                    println!(
                        "  ⏳ [{provider_id}] {tool_name} sigue corriendo ({elapsed_seconds} s)"
                    );
                }
                AgentEvent::UsageUpdate {
                    provider_id,
                    input_tokens,
                    output_tokens,
                    ..
                } => {
                    println!("  📊 [{provider_id}] tokens: in={input_tokens} out={output_tokens}");
                }
                AgentEvent::QuotaWarning {
                    provider_id,
                    message,
                } => {
                    println!("  ⚠ [{provider_id}] cuota/límite: {message}");
                }
                AgentEvent::TurnFinished {
                    provider_id,
                    summary,
                    ..
                } => {
                    println!("✓ [{provider_id}] turno completado: {summary}");
                }
                AgentEvent::OrchestratorNotice { message, .. } => {
                    match message.strip_prefix(vaimaca_daemon::overseer::OVERSEER_PREFIX) {
                        Some(alert) => println!("🧭 [orquestador] ⚠ {}", alert.trim()),
                        None => println!("🧭 [orquestador] {message}"),
                    }
                }
            }
        }
    })
}

#[allow(clippy::too_many_arguments)]
async fn cmd_run(
    goal: String,
    id: Option<String>,
    role: AgentRole,
    preferred_provider: Option<String>,
    agent_name: Option<String>,
    complexity: Option<vaimaca_protocol::Complexity>,
    cli_verify: Vec<String>,
    acceptance: Vec<String>,
    base_override: Option<String>,
    use_worktree: bool,
    auto_merge: bool,
    cross_review: bool,
    config_path: &Path,
) -> Result<()> {
    let cwd = std::env::current_dir().context("no se pudo leer el directorio actual")?;
    let git_diag = GitWorktreeManager::diagnose(&cwd).await;

    let repo_root = if let Some(root) = git_diag.repo_root {
        PathBuf::from(root)
    } else if use_worktree {
        bail!(
            "el directorio actual no es un repositorio Git (usa `git init` o ejecuta con `--no-worktree`)"
        );
    } else {
        cwd.clone()
    };

    let cfg = load_or_autodiscover_config(config_path, &repo_root).await?;
    let base_branch = resolve_base_branch(
        base_override,
        &cfg,
        git_diag.current_branch.as_deref(),
        &repo_root,
    )
    .await;

    let verify_commands = if cli_verify.is_empty() {
        cfg.project.verify_commands.clone()
    } else {
        cli_verify
    };

    let (resolved_agent, agent_instructions) = match agent_name {
        Some(ref name) => {
            let found = find_project_agent(&repo_root, name).ok_or_else(|| {
                anyhow::anyhow!(
                    "agente `{name}` no encontrado en `.claude/agents/`, `.gemini/agents/` o `.vaimaca/agents/`. Ejecuta `vaimaca agents` para listarlos."
                )
            })?;
            (Some(found.name), Some(found.system_prompt))
        }
        None => (None, None),
    };

    let task_id = id.unwrap_or_else(|| format!("task-{}", Utc::now().format("%Y%m%d-%H%M%S")));
    let title: String = goal.chars().take(72).collect();

    let spec = TaskSpec {
        id: task_id.clone(),
        title,
        goal,
        role,
        depends_on: vec![],
        owned_paths: vec![],
        acceptance_criteria: if acceptance.is_empty() {
            verify_commands.clone()
        } else {
            acceptance
        },
        estimated_context_tokens: 32_000,
        agent_name: resolved_agent.clone(),
        agent_instructions,
        complexity,
        plan_goal: None,
        ..Default::default()
    };

    let runner = TaskRunner::from_config(cfg, &repo_root)?;
    // MCP propio: Blackboard y pedidos de permiso (se responden en la TUI de otra ventana o
    // con `vaimaca permisos`).
    let mcp = match start_mcp_http(0, std::sync::Arc::new(runner.store().sqlite().clone())).await {
        Ok(h) => Some(h),
        Err(e) => {
            eprintln!("⚠ sin MCP local ({e}): los permisos no autorizados se rechazarán");
            None
        }
    };
    let mcp_endpoint = mcp.as_ref().map(|h| h.endpoint_url.clone());
    let (tx, rx) = mpsc::channel::<AgentEvent>(128);
    let cancel = CancellationToken::new();
    let printer = spawn_event_printer(rx);

    let started = std::time::Instant::now();
    println!(
        "=== Vaimaca Run: `{}` (rol={}, worktree={}, cross-review={}) ===\n",
        task_id,
        role,
        yes_no(use_worktree),
        yes_no(cross_review)
    );

    let outcome = runner
        .run_task(
            spec,
            RunOptions {
                base_branch,
                use_worktree,
                auto_merge,
                cross_review,
                verify_commands,
                preferred_provider,
                mcp_endpoint,
            },
            tx,
            cancel,
        )
        .await?;

    let _ = printer.await;
    if let Some(h) = mcp {
        h.shutdown();
    }

    println!("\n=== Resumen de `{}` ===", task_id);
    println!("  Estado:      {:?}", outcome.persisted.task.status);
    println!("  Proveedores: {}", outcome.providers_used.join(" -> "));
    println!(
        "  Turnos: {} | Handoffs: {}",
        outcome.persisted.task.turns_used, outcome.persisted.handoff_count
    );
    if let Some(rev) = &outcome.persisted.last_review {
        println!(
            "  CrossReview: {} por `{}` — {}",
            if rev.approved {
                "APROBADO"
            } else {
                "RECHAZADO"
            },
            rev.reviewer_provider,
            rev.summary
        );
    }
    if let Some(reason) = &outcome.persisted.stop_reason {
        println!("  Motivo:      {reason}");
    }
    let secs = started.elapsed().as_secs();
    println!("  Duración:    {} min {} s", secs / 60, secs % 60);
    if let Some(v) = &outcome.persisted.last_verification {
        println!(
            "  Verificación: `{}` {}",
            v.last_command,
            if v.passed { "en verde" } else { "FALLÓ" }
        );
    }
    if use_worktree && outcome.worktree_path.exists() {
        if let Ok(d) = runner
            .git()
            .diff_summary(&outcome.worktree_path, &outcome.persisted.base_branch)
            .await
        {
            if !d.files.is_empty() {
                println!("  Archivos ({}):", d.files.len());
                for f in d.files.iter().take(15) {
                    println!("    • {f}");
                }
                if d.files.len() > 15 {
                    println!(
                        "    … y {} más (`vaimaca diff {task_id}`)",
                        d.files.len() - 15
                    );
                }
            }
        }
    }
    print_closing_report(&outcome.persisted);
    if outcome.persisted.task.status == TaskStatus::AwaitingApproval && use_worktree {
        println!("  Worktree:    {}", outcome.worktree_path.display());
        println!("\nSiguiente paso (HITL):");
        println!("  vaimaca diff {task_id}");
        println!("  vaimaca merge {task_id}");
        println!("  vaimaca discard {task_id}");
    }

    Ok(())
}

/// Imprime las secciones de cierre que escribió el agente (Resultados, Pendientes,
/// Requiere tu OK, Próximos pasos), como el resumen final de Claude Code.
fn print_closing_report(run: &vaimaca_daemon::PersistedRun) {
    let Some(report) = run
        .last_response
        .as_deref()
        .and_then(vaimaca_protocol::parse_closing_report)
    else {
        if let Some(s) = run.last_summary.as_deref().filter(|s| !s.trim().is_empty()) {
            println!("\n  Resumen del agente:");
            for line in s.lines().filter(|l| !l.trim().is_empty()).take(12) {
                println!("    {}", line.trim_end());
            }
        }
        return;
    };
    for (title, items, mark) in [
        ("Resultados", &report.results, "✓"),
        ("Pendientes", &report.pending, "○"),
        ("Requiere tu OK", &report.needs_human, "✋"),
        ("Próximos pasos", &report.next_steps, "→"),
    ] {
        if items.is_empty() && title == "Requiere tu OK" {
            continue;
        }
        println!("\n  {title}:");
        if items.is_empty() {
            println!("    Ninguno");
        }
        for it in items {
            println!("    {mark} {it}");
        }
    }
}

fn print_planned_dag(plan: &DagPlanFile, saved_path: &Path) {
    println!(
        "\n=== Plan Multi-Agente generado ({} subtareas) ===",
        plan.tasks.len()
    );
    println!("  Objetivo: {}", plan.goal);
    println!("  Archivo:  {}\n", saved_path.display());
    for t in &plan.tasks {
        let agent = t.agent_name.as_deref().unwrap_or("general");
        let deps = if t.depends_on.is_empty() {
            "ninguna (paralelo)".to_string()
        } else {
            t.depends_on.join(", ")
        };
        let paths = if t.owned_paths.is_empty() {
            "*".to_string()
        } else {
            t.owned_paths.join(", ")
        };
        println!("  • {:<20} [agente={}, rol={}]", t.id, agent, t.role);
        println!("      título: {}", t.title);
        println!("      deps:   {deps} | rutas: {paths}");
    }
}

async fn cmd_plan(
    goal: String,
    output: Option<PathBuf>,
    base_override: Option<String>,
    config_path: &Path,
) -> Result<()> {
    let cwd = std::env::current_dir()?;
    let git_diag = GitWorktreeManager::diagnose(&cwd).await;
    let Some(root_str) = git_diag.repo_root else {
        bail!("`vaimaca plan` requiere estar dentro de un repositorio Git");
    };
    let repo_root = PathBuf::from(root_str);

    let cfg = load_or_autodiscover_config(config_path, &repo_root).await?;
    let base_branch = resolve_base_branch(
        base_override,
        &cfg,
        git_diag.current_branch.as_deref(),
        &repo_root,
    )
    .await;

    let agents = discover_project_agents(&repo_root);
    println!(
        "=== Vaimaca Plan: detectados {} agentes del proyecto ===\n",
        agents.len()
    );

    let runner = TaskRunner::from_config(cfg, &repo_root)?;
    let (tx, rx) = mpsc::channel::<AgentEvent>(128);
    let printer = spawn_event_printer(rx);
    let (plan, saved_path) =
        plan_multi_agent_dag(&runner, &goal, &base_branch, tx, CancellationToken::new()).await?;
    let _ = printer.await;

    let final_path = if let Some(out) = output {
        let serialized = toml::to_string_pretty(&plan)?;
        tokio::fs::write(&out, serialized).await?;
        out
    } else {
        saved_path
    };

    print_planned_dag(&plan, &final_path);
    println!(
        "\nPara ejecutar este plan:\n  vaimaca dag run {}",
        final_path.display()
    );
    Ok(())
}

async fn cmd_workflow(init: bool) -> Result<()> {
    let repo_root = resolve_repo_root().await?;
    let agents = discover_project_agents(&repo_root);
    let wf = vaimaca_core::Workflow::load(&repo_root, &agents);
    println!("{}\n", wf.describe());
    println!("Agentes del proyecto: {}", agents.len());
    if init {
        let path = repo_root.join(".vaimaca/workflow.toml");
        if path.exists() {
            bail!("{} ya existe; edítelo directamente", path.display());
        }
        tokio::fs::create_dir_all(repo_root.join(".vaimaca")).await?;
        let body = toml::to_string_pretty(&wf.to_file())?;
        let header = "# Flujo de trabajo entre agentes para `vaimaca orchestrate`, `swarm` y `plan`.\n\
                      # design_first: always | cross-component | never. `rules` es texto libre para el planificador.\n\n";
        tokio::fs::write(&path, format!("{header}{body}")).await?;
        println!("✓ Escrito {}", path.display());
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn cmd_swarm(
    target: Option<String>,
    dry_run: bool,
    auto_merge: bool,
    cross_review: bool,
    resume: Option<PathBuf>,
    cli_verify: Vec<String>,
    base_override: Option<String>,
    config_path: &Path,
) -> Result<()> {
    let cwd = std::env::current_dir()?;
    let git_diag = GitWorktreeManager::diagnose(&cwd).await;
    let Some(root_str) = git_diag.repo_root else {
        bail!("`vaimaca swarm` requiere estar dentro de un repositorio Git");
    };
    let repo_root = PathBuf::from(root_str);
    let cfg = load_or_autodiscover_config(config_path, &repo_root).await?;
    let verify_commands = if cli_verify.is_empty() {
        cfg.project.verify_commands.clone()
    } else {
        cli_verify
    };
    let agents = discover_project_agents(&repo_root);
    let wf = vaimaca_core::Workflow::load(&repo_root, &agents);
    let runner = TaskRunner::from_config(cfg.clone(), &repo_root)?;

    let resuming = resume.is_some();
    let (plan, plan_path, gates) = if let Some(path) = resume {
        let plan = vaimaca_daemon::load_plan(&path)
            .await
            .with_context(|| format!("no se pudo leer {}", path.display()))?;
        println!(
            "=== Swarm: reanudando {} ===\n{}\n",
            path.display(),
            wf.describe()
        );
        (plan, path, Vec::new())
    } else {
        let Some(target) = target else {
            bail!("indique un objetivo o un archivo de plan, o use --resume <plan.toml>");
        };
        let base_branch = resolve_base_branch(
            base_override.clone(),
            &cfg,
            git_diag.current_branch.as_deref(),
            &repo_root,
        )
        .await;
        println!(
            "=== Swarm (orquestador) ===\n{}\nAgentes del proyecto: {}\n",
            wf.describe(),
            agents.len()
        );
        let (tx_plan, rx_plan) = mpsc::channel::<AgentEvent>(128);
        let plan_printer = spawn_event_printer(rx_plan);
        let preview = vaimaca_daemon::prepare_swarm(
            &runner,
            &target,
            &base_branch,
            tx_plan,
            CancellationToken::new(),
        )
        .await?;
        let _ = plan_printer.await;
        println!("Plan: {}", preview.title);
        (preview.plan, preview.plan_path, preview.gates)
    };

    if !gates.is_empty() {
        println!("Agregado por el orquestador:");
        for g in &gates {
            println!("  {g}");
        }
        println!();
    }
    print_planned_dag(&plan, &plan_path);
    if dry_run {
        println!("\n(--dry-run: plan guardado sin ejecutar)");
        println!(
            "Para ejecutarlo: vaimaca swarm --resume {} --auto-merge   (o [S] en la TUI)",
            plan_path.display()
        );
        return Ok(());
    }
    if !auto_merge {
        println!(
            "\nSin --auto-merge cada tarea queda esperando su aprobación y sus dependientes no arrancan en esta ejecución."
        );
    }

    let base_branch = plan
        .base_branch
        .clone()
        .or(base_override)
        .unwrap_or_else(|| cfg.project.base_branch.clone());
    let (tx_dag, rx_dag) = mpsc::channel::<AgentEvent>(256);
    let dag_printer = spawn_event_printer(rx_dag);
    let report = run_dag(
        runner.clone(),
        plan.tasks.clone(),
        plan.goal.clone(),
        DagRunOptions {
            base_branch,
            auto_merge,
            cross_review,
            verify_commands,
            start_mcp_server: true,
            resume: resuming,
            wait_for_approvals: false,
            supervise: true,
        },
        tx_dag,
        CancellationToken::new(),
    )
    .await?;
    let _ = dag_printer.await;

    let syn = vaimaca_daemon::synthesize(&runner, &plan, &plan_path).await?;
    println!("\n=== Síntesis del swarm: {} ===", report.goal);
    // El informe sin el detalle por tarea (ese queda en el archivo).
    match tokio::fs::read_to_string(&syn.report_path).await {
        Ok(md) => {
            let head = md.split("\n## Detalle por tarea").next().unwrap_or(&md);
            println!("{}", head.trim_end());
        }
        Err(_) => {
            for (tid, st) in &report.outcomes {
                println!("  • {tid:<24} -> {st:?}");
            }
        }
    }
    println!(
        "\nInforme completo (qué hizo cada tarea y para qué): {}",
        syn.report_path.display()
    );
    Ok(())
}

async fn cmd_retry(
    task_id: &str,
    same_id: bool,
    preferred_provider: Option<String>,
    auto_merge: bool,
    cross_review: bool,
    config_path: &Path,
) -> Result<()> {
    let repo_root = resolve_repo_root().await?;
    let store = RunStore::open(&repo_root)?;
    let Some(prev) = store.load_run(task_id).await? else {
        bail!("no se encontró ninguna tarea con id `{task_id}` en `.vaimaca/state.sqlite`");
    };

    if prev.task.spec.id.starts_with("plan-") {
        if let Some(orig_goal) = extract_swarm_goal_from_planner_prompt(&prev.task.spec.goal) {
            println!("↻ Relanzando Swarm original desde `{task_id}`...\n");
            return cmd_swarm(
                Some(orig_goal),
                false,
                auto_merge,
                cross_review,
                None,
                vec![],
                Some(prev.base_branch),
                config_path,
            )
            .await;
        }
    }

    println!(
        "↻ Relanzando tarea `{task_id}`{}...\n",
        if same_id { " en su mismo worktree" } else { "" }
    );
    cmd_run(
        prev.task.spec.goal,
        same_id.then(|| task_id.to_string()),
        prev.task.spec.role,
        preferred_provider,
        prev.task.spec.agent_name,
        prev.task.spec.complexity,
        // Los criterios de una tarea de plan son texto para el agente y el revisor, no
        // comandos: antes se ejecutaban con `sh -c` y la tarea terminaba bloqueada (VM-014).
        // En un `vaimaca run --verify …` suelto, en cambio, los criterios son esos comandos.
        if prev.task.spec.plan_goal.is_none() {
            prev.task.spec.acceptance_criteria.clone()
        } else {
            Vec::new()
        },
        prev.task.spec.acceptance_criteria,
        Some(prev.base_branch),
        prev.use_worktree,
        auto_merge,
        cross_review,
        config_path,
    )
    .await
}

async fn cmd_dag_run(
    plan_path: &Path,
    auto_merge: bool,
    cross_review: bool,
    cli_verify: Vec<String>,
    resume: bool,
    config_path: &Path,
) -> Result<()> {
    let raw = tokio::fs::read_to_string(plan_path)
        .await
        .with_context(|| format!("no se pudo leer el plan {}", plan_path.display()))?;
    let plan: DagPlanFile = if plan_path
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.eq_ignore_ascii_case("json"))
        .unwrap_or(false)
    {
        serde_json::from_str(&raw)?
    } else {
        toml::from_str(&raw)?
    };

    let cwd = std::env::current_dir()?;
    let git_diag = GitWorktreeManager::diagnose(&cwd).await;
    let Some(root_str) = git_diag.repo_root else {
        bail!("`vaimaca dag run` requiere estar dentro de un repositorio Git");
    };
    let repo_root = PathBuf::from(root_str);

    let cfg = load_or_autodiscover_config(config_path, &repo_root).await?;
    let base_branch = resolve_base_branch(
        plan.base_branch,
        &cfg,
        git_diag.current_branch.as_deref(),
        &repo_root,
    )
    .await;
    let verify_commands = if cli_verify.is_empty() {
        cfg.project.verify_commands.clone()
    } else {
        cli_verify
    };

    let runner = TaskRunner::from_config(cfg, &repo_root)?;
    let (tx, rx) = mpsc::channel::<AgentEvent>(256);
    let printer = spawn_event_printer(rx);

    println!(
        "=== Vaimaca DAG Run: {} ({} tareas, cross-review={}, auto-merge={}) ===\n",
        plan.goal,
        plan.tasks.len(),
        yes_no(cross_review),
        yes_no(auto_merge)
    );

    let report = run_dag(
        runner,
        plan.tasks,
        plan.goal,
        DagRunOptions {
            base_branch,
            auto_merge,
            cross_review,
            verify_commands,
            start_mcp_server: true,
            resume,
            wait_for_approvals: false,
            supervise: true,
        },
        tx,
        CancellationToken::new(),
    )
    .await?;

    let _ = printer.await;

    println!("\n=== Resumen DAG: {} ===", report.goal);
    if let Some(url) = &report.mcp_endpoint {
        println!("  Blackboard MCP usado: {url}");
    }
    for (tid, st) in &report.outcomes {
        println!("  • {:<20} -> {:?}", tid, st);
    }
    Ok(())
}

async fn cmd_dag_template(output: &Path, force: bool) -> Result<()> {
    if output.exists() && !force {
        bail!(
            "{} ya existe (usa --force para sobrescribir)",
            output.display()
        );
    }
    let sample = r#"# Plan DAG de ejemplo para `vaimaca dag run`
goal = "Implementar módulo de autenticación con API, UI y documentación"
base_branch = "main"

[[tasks]]
id = "auth-api"
title = "Endpoints JWT en backend"
goal = "Implementar login y refresh token en crates/api/src/auth.rs"
role = "implementer"
depends_on = []
owned_paths = ["crates/api/**"]
acceptance_criteria = ["cargo test -p api pasa al 100%"]

[[tasks]]
id = "auth-ui"
title = "Formulario de login en frontend"
goal = "Crear vista de login consumiendo POST /v1/auth/login"
role = "implementer"
depends_on = []
owned_paths = ["web/**"]
acceptance_criteria = ["npm run build pasa sin errores"]

[[tasks]]
id = "auth-docs"
title = "Documentar flujo de autenticación"
goal = "Documentar endpoints y variables de entorno en docs/auth.md"
role = "docs"
depends_on = ["auth-api", "auth-ui"]
owned_paths = ["docs/**"]
acceptance_criteria = ["docs/auth.md describe login y refresh"]
"#;
    tokio::fs::write(output, sample).await?;
    println!("✓ Plantilla DAG escrita en {}", output.display());
    Ok(())
}

async fn cmd_board(action: BoardAction) -> Result<()> {
    let repo_root = resolve_repo_root().await?;
    let store = SqliteStore::open(&repo_root)?;
    match action {
        BoardAction::List { json } => {
            let entries = store.board_list_sync()?;
            if json {
                println!("{}", serde_json::to_string_pretty(&entries)?);
                return Ok(());
            }
            if entries.is_empty() {
                println!("Blackboard vacío en `{}`.", repo_root.display());
                return Ok(());
            }
            println!("=== Vaimaca Blackboard ({}) ===\n", entries.len());
            for e in entries {
                println!(
                    "• {} [por {} | tarea={} | {}]",
                    e.key,
                    e.author_provider,
                    e.task_id,
                    e.updated_at.format("%Y-%m-%d %H:%M")
                );
                println!("    {}", e.content);
            }
        }
        BoardAction::Post {
            key,
            content,
            task,
            author,
        } => {
            let entry = store.board_post_sync(key, author, task, content)?;
            println!("✓ Publicado `{}` en Blackboard SQLite.", entry.key);
        }
        BoardAction::Read { key } => match store.board_read_sync(&key)? {
            Some(e) => println!("{}", serde_json::to_string_pretty(&e)?),
            None => println!("Clave `{key}` no encontrada en el Blackboard."),
        },
    }
    Ok(())
}

async fn cmd_mcp_serve(stdio: bool, port: u16) -> Result<()> {
    let repo_root = if stdio {
        stdio_blackboard_root().await?
    } else {
        resolve_repo_root().await?
    };
    let store = Arc::new(SqliteStore::open(&repo_root)?);
    if stdio {
        serve_mcp_stdio(store).await?;
    } else {
        let server = start_mcp_http(port, store).await?;
        println!(
            "✓ Vaimaca MCP Blackboard escuchando en {} (Ctrl+C para detener)",
            server.endpoint_url
        );
        tokio::signal::ctrl_c().await?;
        server.shutdown();
    }
    Ok(())
}

async fn cmd_tui(config_path: &Path, start_in_pixel: bool) -> Result<()> {
    let cwd = std::env::current_dir()?;
    let git_diag = GitWorktreeManager::diagnose(&cwd).await;
    let repo_root = git_diag.repo_root.map(PathBuf::from).unwrap_or(cwd);
    let cfg = load_or_autodiscover_config(config_path, &repo_root).await?;
    let base_branch =
        resolve_base_branch(None, &cfg, git_diag.current_branch.as_deref(), &repo_root).await;
    let runner = TaskRunner::from_config(cfg, &repo_root)?;
    run_tui_with_options(runner, base_branch, start_in_pixel).await
}

async fn cmd_daemon_start(port: u16, config_path: &Path) -> Result<()> {
    let cwd = std::env::current_dir()?;
    let git_diag = GitWorktreeManager::diagnose(&cwd).await;
    let repo_root = git_diag.repo_root.map(PathBuf::from).unwrap_or(cwd);
    let cfg = load_or_autodiscover_config(config_path, &repo_root).await?;
    let base_branch =
        resolve_base_branch(None, &cfg, git_diag.current_branch.as_deref(), &repo_root).await;
    let runner = TaskRunner::from_config(cfg, &repo_root)?;
    let daemon = start_daemon_server(port, runner, base_branch).await?;

    println!("✓ Vaimaca Daemon iniciado en http://{}", daemon.addr);
    println!("  • Health:    http://{}/health", daemon.addr);
    println!("  • JSON-RPC:  {}", daemon.rpc_url);
    println!("  • WebSocket: {}", daemon.ws_url);
    println!("  • MCP:       {}", daemon.mcp_url);
    println!("\nPulsa Ctrl+C para detener.");

    tokio::signal::ctrl_c().await?;
    daemon.shutdown();
    Ok(())
}

async fn cmd_status(as_json: bool, all: bool, full: bool) -> Result<()> {
    let repo_root = resolve_repo_root().await?;
    let store = RunStore::open(&repo_root)?;
    let runs = store.list_runs().await?;
    let total = runs.len();
    let runs: Vec<_> = runs
        .into_iter()
        .filter(|r| all || !matches!(r.task.status, TaskStatus::Merged | TaskStatus::Cancelled))
        .collect();
    let hidden = total - runs.len();

    if as_json {
        println!("{}", serde_json::to_string_pretty(&runs)?);
        return Ok(());
    }

    if runs.is_empty() {
        if hidden > 0 {
            println!(
                "No hay tareas activas en `{}` ({hidden} terminadas o descartadas; use --all para verlas).",
                repo_root.display()
            );
        } else {
            println!("No hay tareas registradas en `{}`.", repo_root.display());
        }
        return Ok(());
    }

    let width = terminal_width().saturating_sub(16).clamp(40, 200);
    let sqlite = store.sqlite().clone();
    println!("=== Tareas de Vaimaca en {} ===\n", repo_root.display());
    for r in runs {
        let rev_tag = match &r.last_review {
            Some(rev) if rev.approved => format!(" | review=OK({})", rev.reviewer_provider),
            Some(rev) => format!(" | review=REJECT({})", rev.reviewer_provider),
            None => String::new(),
        };
        let cx = r
            .task
            .spec
            .complexity
            .map(|c| format!(" | {c}"))
            .unwrap_or_default();
        // Estado efectivo: `Running` sin ninguna ejecución viva detrás es una tarea huérfana
        // (proceso cortado con Ctrl+C, máquina reiniciada); esperando un permiso no corre.
        let active = matches!(
            r.task.status,
            TaskStatus::Running | TaskStatus::Verifying | TaskStatus::CrossReview
        );
        let status_label = if active && sqlite.claim_holder(&r.task.spec.id)?.is_none() {
            format!("{:?} ⚠ huérfana", r.task.status)
        } else if active && sqlite.permission_pending_for(&r.task.spec.id) {
            "🔐 EsperandoPermiso".to_string()
        } else {
            format!("{:?}", r.task.status)
        };
        println!(
            "• {:<22} | {:<16} | turnos={} handoffs={} | prov={}{}{}",
            r.task.spec.id,
            status_label,
            r.task.turns_used,
            r.handoff_count,
            r.task.last_provider.as_deref().unwrap_or("-"),
            cx,
            rev_tag
        );
        let objetivo = if full {
            r.task.spec.goal.clone()
        } else {
            truncate_chars(&r.task.spec.title, width)
        };
        println!("    objetivo: {objetivo}");
        if let Some(wt) = &r.task.worktree_path {
            println!("    worktree: {wt}");
        }
        if let Some(reason) = &r.stop_reason {
            println!("    nota:     {reason}");
        }
        if status_label.contains("huérfana") {
            println!(
                "    nota:     ninguna ejecución viva la tiene; continúe con `vaimaca retry {} --mismo-id` o descártela",
                r.task.spec.id
            );
        } else if status_label.contains("EsperandoPermiso") {
            println!(
                "    nota:     está detenida esperando que apruebe un permiso: `vaimaca permisos`"
            );
        }
        if full {
            for line in &r.task.routing_log {
                println!("    ruteo:    {line}");
            }
        }
    }
    if hidden > 0 {
        println!("\n({hidden} tareas terminadas o descartadas ocultas; use --all para verlas)");
    }
    print_stalled_plans(&store, &repo_root, None).await;
    Ok(())
}

/// Avisa de planes con tareas por hacer y ningún swarm vivo que las tome (VM-033). Con
/// `only_goal`, solo el plan de ese objetivo.
async fn print_stalled_plans(store: &RunStore, repo_root: &Path, only_goal: Option<&str>) {
    for (path, plan) in vaimaca_daemon::stalled_plans(store, repo_root).await {
        if only_goal.is_some_and(|g| g != plan.goal) {
            continue;
        }
        println!(
            "\n⚠ El plan «{}» tiene tareas por hacer y ningún swarm vivo las va a tomar.\n  Reanudar: {}",
            plan.goal.chars().take(70).collect::<String>(),
            vaimaca_daemon::resume_command(&path, &plan)
        );
    }
}

fn terminal_width() -> usize {
    crossterm_width().unwrap_or(100)
}

fn crossterm_width() -> Option<usize> {
    std::env::var("COLUMNS")
        .ok()
        .and_then(|c| c.parse().ok())
        .or_else(|| {
            let out = std::process::Command::new("tput")
                .arg("cols")
                .output()
                .ok()?;
            String::from_utf8_lossy(&out.stdout).trim().parse().ok()
        })
}

fn truncate_chars(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_string()
    } else {
        let mut out: String = s.chars().take(max.saturating_sub(1)).collect();
        out.push('…');
        out
    }
}

async fn cmd_permisos(accion: Option<&str>, id: Option<i64>, respuestas: &[String]) -> Result<()> {
    use vaimaca_protocol::PermissionDecision;
    let repo_root = resolve_repo_root().await?;
    let store = RunStore::open(&repo_root)?;
    let db = store.sqlite();
    let Some(accion) = accion else {
        let pending = db.permission_pending()?;
        if pending.is_empty() {
            println!("Ningún agente espera un permiso.");
        }
        for r in &pending {
            let mins = (chrono::Utc::now() - r.created_at).num_minutes();
            println!(
                "#{}  {} · {} · hace {mins} min\n    {}: {}",
                r.id,
                r.task_id,
                r.provider_id,
                r.tool_name,
                r.what()
            );
            for (i, q) in vaimaca_protocol::questions_of(&r.input).iter().enumerate() {
                println!("    {}. {}", i + 1, q.question);
                for (n, (label, _)) in q.options.iter().enumerate() {
                    println!("       {}) {label}", n + 1);
                }
            }
        }
        let rules = db.permission_rules()?;
        if !rules.is_empty() {
            println!("\nPermitidos siempre en este proyecto:");
            for (tool, subject) in rules {
                println!("    {tool}: {subject}");
            }
        }
        if !pending.is_empty() {
            println!("\nResponder: vaimaca permisos si|siempre|no <id>");
            println!("Preguntas: vaimaca permisos responder <id> <respuesta 1> [<respuesta 2>…] (número de opción o texto)");
        }
        return Ok(());
    };
    if accion == "responder" {
        let id = id.ok_or_else(|| anyhow::anyhow!("falta el id del pedido (vaimaca permisos)"))?;
        let req = db
            .permission_pending()?
            .into_iter()
            .find(|r| r.id == id && vaimaca_protocol::is_question(&r.tool_name))
            .ok_or_else(|| anyhow::anyhow!("el pedido #{id} no es una pregunta pendiente"))?;
        let qs = vaimaca_protocol::questions_of(&req.input);
        if respuestas.len() != qs.len() {
            anyhow::bail!(
                "son {} pregunta(s) y llegaron {} respuesta(s)",
                qs.len(),
                respuestas.len()
            );
        }
        let mut answers = serde_json::Map::new();
        for (q, r) in qs.iter().zip(respuestas) {
            // «1» o «1,3» elige opciones por número; cualquier otra cosa es texto libre.
            let picked: Option<Vec<String>> = r
                .split(',')
                .map(|n| {
                    n.trim()
                        .parse::<usize>()
                        .ok()
                        .and_then(|n| q.options.get(n.wrapping_sub(1)))
                        .map(|o| o.0.clone())
                })
                .collect();
            let value = picked
                .map(|p| p.join(", "))
                .unwrap_or_else(|| r.trim().to_string());
            answers.insert(q.question.clone(), serde_json::Value::String(value));
        }
        if db.permission_answer(id, &answers.into())? {
            println!("✓ Pregunta #{id} respondida");
        } else {
            println!("La pregunta #{id} ya estaba respondida o el agente dejó de esperar");
        }
        return Ok(());
    }
    let decision = match accion {
        "si" | "sí" | "y" | "yes" => PermissionDecision::AllowOnce,
        "siempre" | "always" => PermissionDecision::AllowAlways,
        "no" | "n" | "deny" => PermissionDecision::Deny,
        other => anyhow::bail!("acción desconocida `{other}`: use si, siempre o no"),
    };
    let id = id.ok_or_else(|| anyhow::anyhow!("falta el id del pedido (vaimaca permisos)"))?;
    // Un permiso que venció: el agente siguió sin él; aprobarlo ahora relanza la tarea.
    let expired_task = db
        .permission_expired()?
        .into_iter()
        .find(|r| r.id == id)
        .map(|r| r.task_id);
    if db.permission_decide(id, decision)? {
        println!("✓ Pedido #{id} respondido");
        if let Some(task_id) = expired_task.filter(|_| decision.allows()) {
            println!("{}", request_relaunch(db, &task_id)?);
        }
    } else {
        println!("El pedido #{id} no existe o ya estaba respondido");
    }
    Ok(())
}

async fn cmd_show(task_id: &str, out: Option<&Path>) -> Result<()> {
    let repo_root = resolve_repo_root().await?;
    let store = RunStore::open(&repo_root)?;
    let run = store
        .load_run(task_id)
        .await?
        .ok_or_else(|| anyhow::anyhow!("no se encontró la tarea '{task_id}'"))?;
    let report = vaimaca_daemon::render_task_report(&run);
    match out {
        Some(path) => {
            tokio::fs::write(path, &report).await?;
            println!("✓ Informe de `{task_id}` guardado en {}", path.display());
        }
        None => println!("{report}"),
    }
    Ok(())
}

async fn cmd_quota(hours: u32, as_json: bool, config_path: &Path) -> Result<()> {
    let repo_root = resolve_repo_root().await?;
    let cfg = load_or_autodiscover_config(config_path, &repo_root).await?;
    let runner = TaskRunner::from_config(cfg.clone(), &repo_root)?;
    let now = Utc::now();
    runner.sync_router_with_ledger(now);
    let since = now - chrono::Duration::hours(hours as i64);
    let usage = runner
        .ledger()
        .map(|l| l.usage_since(since))
        .transpose()?
        .unwrap_or_default();

    let mut rows = Vec::new();
    {
        let router = runner.router().lock().expect("router mutex");
        for slot in router.slots() {
            let pcfg = &slot.config;
            let key = pcfg.account_key();
            let (estado, reinicio) = match &slot.state {
                vaimaca_protocol::ProviderState::Ready => ("ready".to_string(), None),
                vaimaca_protocol::ProviderState::Busy { .. } => ("busy".to_string(), None),
                vaimaca_protocol::ProviderState::Cooldown { until, reason, .. } => {
                    (format!("cooldown: {reason}"), Some(*until))
                }
                vaimaca_protocol::ProviderState::Degraded { .. } => ("degraded".to_string(), None),
                vaimaca_protocol::ProviderState::Disabled { reason } => {
                    (format!("disabled: {reason}"), None)
                }
            };
            let u = usage.iter().find(|u| u.account_key == key);
            let budget = pcfg.budget.map(|b| {
                let used = runner
                    .ledger()
                    .and_then(|l| {
                        l.turns_since(&key, now - chrono::Duration::hours(b.window_hours as i64))
                            .ok()
                    })
                    .map(|(n, _)| n)
                    .unwrap_or(0);
                (used, b.max_turns, b.window_hours)
            });
            rows.push(serde_json::json!({
                "provider": slot.id,
                "account": key,
                "tier": pcfg.tier().as_str(),
                "state": estado,
                "resets_at": reinicio.map(|t| t.to_rfc3339()),
                "turns": u.map(|u| u.turns).unwrap_or(0),
                "input_tokens": u.map(|u| u.input_tokens).unwrap_or(0),
                "output_tokens": u.map(|u| u.output_tokens).unwrap_or(0),
                "budget": budget.map(|(used, max, w)| serde_json::json!({"used": used, "max": max, "window_hours": w})),
            }));
        }
    }
    let total: u64 = usage.iter().map(|u| u.turns).sum();
    let free: u64 = usage
        .iter()
        .filter(|u| u.tier == "free" || u.tier == "local")
        .map(|u| u.turns)
        .sum();

    if as_json {
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "window_hours": hours,
                "total_turns": total,
                "free_turns": free,
                "providers": rows,
                "ledger": runner.ledger().map(|l| l.path().display().to_string()),
            }))?
        );
        return Ok(());
    }

    println!("=== Cuotas y ahorro (últimas {hours} h) ===\n");
    for r in &rows {
        let reinicio = r["resets_at"]
            .as_str()
            .and_then(|t| chrono::DateTime::parse_from_rfc3339(t).ok())
            .map(|t| {
                let mins = (t.with_timezone(&Utc) - now).num_minutes().max(0);
                format!(
                    " · vuelve {} (en {}h{:02}m)",
                    t.with_timezone(&chrono::Local).format("%H:%M"),
                    mins / 60,
                    mins % 60
                )
            })
            .unwrap_or_default();
        let budget = r["budget"]
            .as_object()
            .map(|b| {
                format!(
                    " · presupuesto {}/{} en {} h",
                    b["used"], b["max"], b["window_hours"]
                )
            })
            .unwrap_or_default();
        println!(
            "  • {:<20} [{:<11}] {:<10} turnos={:<4} tokens={}/{}{}{}",
            r["provider"].as_str().unwrap_or("-"),
            r["tier"].as_str().unwrap_or("-"),
            truncate_chars(r["state"].as_str().unwrap_or("-"), 60),
            r["turns"],
            r["input_tokens"],
            r["output_tokens"],
            budget,
            reinicio
        );
    }
    let pct = (free * 100).checked_div(total).unwrap_or(0);
    println!(
        "\n  Turnos: {total} · en cuentas gratis/locales: {free} ({pct}%) · estrategia: {:?}",
        cfg.routing.strategy
    );
    if let Some(l) = runner.ledger() {
        println!("  Registro de cuentas: {}", l.path().display());
    }
    Ok(())
}

async fn cmd_diff(task_id: &str) -> Result<()> {
    let repo_root = resolve_repo_root().await?;
    let store = RunStore::open(&repo_root)?;
    let run = store
        .load_run(task_id)
        .await?
        .ok_or_else(|| anyhow::anyhow!("no se encontró la tarea '{task_id}'"))?;

    let wt = run
        .task
        .worktree_path
        .as_deref()
        .map(PathBuf::from)
        .unwrap_or_else(|| repo_root.clone());

    if !wt.exists() {
        bail!("el worktree '{}' ya no existe en disco", wt.display());
    }

    let git = GitWorktreeManager::new(&repo_root);
    let diff = git.diff_summary(&wt, &run.base_branch).await?;

    println!(
        "=== Diff de `{}` vs `{}` ({} archivos) ===\n",
        task_id,
        run.base_branch,
        diff.files.len()
    );
    if diff.stat_output.trim().is_empty() {
        println!("(sin cambios detectados)");
    } else {
        println!("{}", diff.stat_output);
    }
    Ok(())
}

async fn cmd_merge(task_id: &str, config_path: &Path) -> Result<()> {
    let repo_root = resolve_repo_root().await?;
    let cfg = load_or_autodiscover_config(config_path, &repo_root).await?;
    let runner = TaskRunner::from_config(cfg, &repo_root)?;
    let merged = runner.merge_persisted_task(task_id).await?;
    println!(
        "✓ Tarea `{}` integrada en `{}` y worktree limpiado.",
        merged.task.spec.id, merged.base_branch
    );
    if let Some(goal) = &merged.task.spec.plan_goal {
        print_stalled_plans(runner.store(), &repo_root, Some(goal)).await;
    }
    Ok(())
}

async fn cmd_discard(task_id: &str, config_path: &Path) -> Result<()> {
    let repo_root = resolve_repo_root().await?;
    let cfg = load_or_autodiscover_config(config_path, &repo_root).await?;
    let runner = TaskRunner::from_config(cfg, &repo_root)?;
    let discarded = runner.discard_persisted_task(task_id).await?;
    println!(
        "✓ Tarea `{}` descartada y worktree eliminado.",
        discarded.task.spec.id
    );
    Ok(())
}

/// Repo cuyo Blackboard sirve `mcp serve --stdio`. Lo lanza un agente (p. ej. agy, que lo
/// tiene registrado globalmente) dentro del worktree de una tarea
/// (`<repo>/.vaimaca/worktrees/<id>`): desde `VAIMACA_WORKDIR` (o el cwd) se sube hasta la
/// primera carpeta con `.vaimaca/state.sqlite`. Así funciona aunque el repo sea a su vez un
/// worktree de git, y nunca crea `.vaimaca/` en proyectos que no usan Vaimaca.
async fn stdio_blackboard_root() -> Result<PathBuf> {
    let dir = match std::env::var_os(vaimaca_adapters::AGY_BLACKBOARD_ENV) {
        Some(d) => PathBuf::from(d),
        None => std::env::current_dir()?,
    };
    dir.ancestors()
        .find(|a| a.join(".vaimaca").join("state.sqlite").is_file())
        .map(Path::to_path_buf)
        .ok_or_else(|| {
            anyhow::anyhow!(
                "{} no está dentro de un proyecto Vaimaca (no hay .vaimaca/state.sqlite): el Blackboard no se sirve aquí",
                dir.display()
            )
        })
}

async fn resolve_repo_root() -> Result<PathBuf> {
    let cwd = std::env::current_dir().context("no se pudo leer el directorio actual")?;
    let git = GitWorktreeManager::diagnose(&cwd).await;
    Ok(git.repo_root.map(PathBuf::from).unwrap_or(cwd))
}

async fn load_or_autodiscover_config(
    config_path: &Path,
    repo_root: &Path,
) -> Result<VaimacaConfig> {
    if config_path.exists() {
        return Ok(VaimacaConfig::from_file(config_path)?);
    }
    let root_cfg = repo_root.join("vaimaca.toml");
    if root_cfg.exists() {
        return Ok(VaimacaConfig::from_file(&root_cfg)?);
    }

    let probed = probe_all_cli_providers().await;
    let catalog = provider_catalog();
    let has_agy = probed
        .iter()
        .any(|p| p.kind == ProviderKind::AgyCli && p.available);

    let mut providers = BTreeMap::new();
    for h in &probed {
        if !h.available {
            continue;
        }
        let enabled = !(h.kind == ProviderKind::GeminiCli && has_agy);
        if let Some(desc) = catalog.iter().find(|d| d.kind == h.kind) {
            providers.insert(
                h.kind.as_str().replace('-', "_"),
                ProviderConfig {
                    kind: h.kind,
                    enabled,
                    command: desc.default_binary.map(String::from),
                    base_url: None,
                    api_key_env: None,
                    model: None,
                    effort: None,
                    roles: desc.recommended_roles.to_vec(),
                    priority: desc.default_priority,
                    default_cooldown_minutes: desc.default_cooldown_minutes,
                    profile_dir: None,
                    extra_args: vec![],
                    env: BTreeMap::new(),
                    ..Default::default()
                },
            );
        }
    }

    Ok(VaimacaConfig {
        project: Default::default(),
        guardrails: Default::default(),
        routing: RoutingConfig::default(),
        providers,
        worktree: Default::default(),
    })
}

async fn cmd_doctor(show_all: bool, as_json: bool, config_path: &Path) -> Result<()> {
    let cwd = std::env::current_dir().context("no se pudo leer el directorio actual")?;
    let (git, cli_providers, local_endpoints) = tokio::join!(
        GitWorktreeManager::diagnose(&cwd),
        probe_all_cli_providers(),
        probe_local_endpoints()
    );
    let api_keys = probe_api_env_vars();

    let config_status = if config_path.exists() {
        match VaimacaConfig::from_file(config_path) {
            Ok(cfg) => {
                let enabled = cfg.providers.values().filter(|p| p.enabled).count();
                format!(
                    "OK ({} proveedores totales, {} habilitados)",
                    cfg.providers.len(),
                    enabled
                )
            }
            Err(e) => format!("ERROR: {e}"),
        }
    } else {
        "no encontrado (ejecuta `vaimaca init` para generarlo)".to_string()
    };

    let report = DoctorReport {
        git,
        config_file: config_path.display().to_string(),
        config_status,
        cli_providers,
        api_keys,
        local_endpoints,
    };

    if as_json {
        println!("{}", serde_json::to_string_pretty(&report)?);
        return Ok(());
    }

    println!("=== Vaimaca CLI Doctor ===\n");

    println!("[1/4] Git y Repositorio");
    if report.git.available {
        println!(
            "  ✓ {} | repo={} | rama={}",
            report.git.version.as_deref().unwrap_or("git"),
            if report.git.is_git_repo { "sí" } else { "no" },
            report.git.current_branch.as_deref().unwrap_or("-")
        );
    } else {
        println!("  ✗ git no encontrado en PATH (requerido para worktrees)");
    }
    println!(
        "  • Config ({}): {}\n",
        report.config_file, report.config_status
    );

    let ready_count = report.cli_providers.iter().filter(|p| p.available).count();
    println!(
        "[2/4] CLIs Agénticos ({} disponibles de {} soportados)",
        ready_count,
        report.cli_providers.len()
    );
    for p in &report.cli_providers {
        if !show_all && !p.available && p.binary_path.is_none() {
            continue;
        }
        let icon = if p.available {
            "✓"
        } else if p.binary_path.is_some() {
            "!"
        } else {
            "·"
        };
        let ver = p.version.as_deref().unwrap_or("-");
        println!(
            "  {} {:<18} | {:<28} | {}",
            icon, p.provider_id, ver, p.auth_hint
        );
        for note in &p.notes {
            println!("      ↳ {note}");
        }
    }
    if !show_all {
        let missing = report
            .cli_providers
            .iter()
            .filter(|p| !p.available && p.binary_path.is_none())
            .count();
        if missing > 0 {
            println!(
                "  … y {missing} CLIs más soportados (usa `vaimaca doctor --all` para verlos)"
            );
        }
    }
    println!();

    let active_keys: Vec<&ApiKeyCheck> = report.api_keys.iter().filter(|k| k.present).collect();
    println!(
        "[3/4] Variables de Entorno API ({} configuradas de {})",
        active_keys.len(),
        report.api_keys.len()
    );
    if active_keys.is_empty() {
        println!("  · Ninguna API key detectada en el entorno actual (opcional si usas suscripciones CLI)");
    } else {
        for k in active_keys {
            println!("  ✓ {} -> {}", k.env_var, k.providers.join(", "));
        }
    }
    println!();

    println!("[4/4] Servidores de Inferencia Local");
    for ep in &report.local_endpoints {
        let icon = if ep.reachable { "✓" } else { "·" };
        let status = if ep.reachable {
            "activo"
        } else {
            "no escuchando"
        };
        println!("  {} {:<20} ({}) — {}", icon, ep.name, ep.address, status);
    }

    Ok(())
}

fn cmd_providers(as_json: bool) -> Result<()> {
    let catalog = provider_catalog();
    if as_json {
        println!("{}", serde_json::to_string_pretty(&catalog)?);
        return Ok(());
    }

    println!(
        "=== Catálogo de Proveedores Soportados por Vaimaca CLI ({}) ===\n",
        catalog.len()
    );

    for (title, cat) in [
        ("CLIs Oficiales y Agénticos", ProviderCategory::OfficialCli),
        (
            "Protocolos Genéricos (ACP / Custom)",
            ProviderCategory::GenericProtocol,
        ),
        ("APIs HTTP y Modelos Locales", ProviderCategory::HttpApi),
    ] {
        println!("## {title}");
        for d in catalog.iter().filter(|d| d.category == cat) {
            let flags = format!(
                "JSON:{} ACP:{} MCP:{} SUB:{}",
                yes_no(d.capabilities.supports_stream_json),
                yes_no(d.capabilities.supports_acp),
                yes_no(d.capabilities.supports_mcp),
                yes_no(vaimaca_adapters::subagent_tool(d.kind).is_some())
            );
            println!(
                "  • {:<22} {:<26} [{}] [{}] — {}",
                d.kind.as_str(),
                d.display_name,
                flags,
                default_tier(d.kind).as_str(),
                d.vendor
            );
            println!("      cmd: {}", d.headless_invocation);
        }
        println!();
    }

    println!("## Opciones gratuitas o locales (preajustes de `vaimaca init`)");
    for p in free_presets() {
        let estado = match p.api_key_env {
            Some(var) if std::env::var(var).map(|v| !v.is_empty()).unwrap_or(false) => {
                format!("{var} presente")
            }
            Some(var) => format!("falta {var}"),
            None => "servidor local".to_string(),
        };
        println!(
            "  • {:<18} [{}] modelo={} — {} ({})",
            p.slot,
            p.tier.as_str(),
            p.model,
            p.note,
            estado
        );
    }
    println!("    Las APIs devuelven solo texto: se usan como `handoff-summarizer` (no editan archivos).");
    println!("    Los modelos gratuitos cambian seguido: verifique el nombre en el sitio de cada proveedor.");

    Ok(())
}

async fn cmd_agents(as_json: bool) -> Result<()> {
    let repo_root = resolve_repo_root().await?;
    let agents = discover_project_agents(&repo_root);
    let summaries: Vec<ProjectAgentSummary> =
        agents.iter().map(ProjectAgentSummary::from).collect();

    if as_json {
        println!("{}", serde_json::to_string_pretty(&summaries)?);
        return Ok(());
    }

    if summaries.is_empty() {
        println!(
            "No se detectaron agentes personalizados en `{}` (.claude/agents/, .gemini/agents/, .vaimaca/agents/).",
            repo_root.display()
        );
        return Ok(());
    }

    println!(
        "=== Agentes del Proyecto en {} ({}) ===\n",
        repo_root.display(),
        summaries.len()
    );
    for a in &summaries {
        let model = a.model_hint.as_deref().unwrap_or("-");
        println!("  • {:<28} [model={model}]", a.name);
        if !a.description.is_empty() {
            let short: String = a.description.chars().take(120).collect();
            println!("      {short}");
        }
        println!("      fuente: {}", a.source_path);
    }
    println!("\nUso: vaimaca run \"<objetivo>\" --agent <nombre>   (o tecla `a` dentro de `vaimaca tui`)");
    Ok(())
}

async fn cmd_init(output: &Path, force: bool) -> Result<()> {
    if output.exists() && !force {
        bail!(
            "{} ya existe (usa --force para sobrescribir)",
            output.display()
        );
    }

    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let project_name = cwd
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("mi-proyecto")
        .to_string();

    let git = GitWorktreeManager::diagnose(&cwd).await;
    let base_branch = git
        .current_branch
        .filter(|b| b != "HEAD")
        .unwrap_or_else(|| "main".to_string());

    let probed = probe_all_cli_providers().await;
    let catalog = provider_catalog();
    let has_agy = probed
        .iter()
        .any(|p| p.kind == ProviderKind::AgyCli && p.available);

    let mut providers = BTreeMap::new();
    for h in &probed {
        if !h.available {
            continue;
        }
        let enabled = !(h.kind == ProviderKind::GeminiCli && has_agy);

        if let Some(desc) = catalog.iter().find(|d| d.kind == h.kind) {
            let slot_name = h.kind.as_str().replace('-', "_");
            providers.insert(
                slot_name,
                ProviderConfig {
                    kind: h.kind,
                    enabled,
                    command: desc.default_binary.map(String::from),
                    base_url: None,
                    api_key_env: None,
                    model: None,
                    effort: None,
                    roles: desc.recommended_roles.to_vec(),
                    priority: desc.default_priority,
                    default_cooldown_minutes: desc.default_cooldown_minutes,
                    profile_dir: None,
                    extra_args: vec![],
                    env: BTreeMap::new(),
                    tier: Some(default_tier(h.kind)),
                    ..Default::default()
                },
            );
        }
    }

    // Opciones gratuitas o locales: se agregan si hay clave en el entorno o el servidor local
    // responde. Quedan como `handoff-summarizer` (las APIs no editan el repositorio).
    let ollama_up = probe_local_endpoints()
        .await
        .iter()
        .any(|e| e.name == "Ollama" && e.reachable);
    let mut free_added = Vec::new();
    for preset in free_presets() {
        let available = match preset.api_key_env {
            Some(var) => std::env::var(var).map(|v| !v.is_empty()).unwrap_or(false),
            None => ollama_up,
        };
        if !available || providers.contains_key(preset.slot) {
            continue;
        }
        free_added.push(format!("{} ({})", preset.slot, preset.note));
        providers.insert(
            preset.slot.to_string(),
            ProviderConfig {
                kind: preset.kind,
                enabled: true,
                base_url: preset.base_url.map(String::from),
                api_key_env: preset.api_key_env.map(String::from),
                model: Some(preset.model.to_string()),
                roles: preset.roles.to_vec(),
                priority: 4,
                default_cooldown_minutes: 5,
                tier: Some(preset.tier),
                ..Default::default()
            },
        );
    }

    let cfg = VaimacaConfig {
        project: vaimaca_protocol::ProjectConfig {
            name: project_name,
            base_branch,
            verify_commands: vec![],
            require_human_merge_approval: true,
            env: Default::default(),
        },
        guardrails: Default::default(),
        // `balanced` (el valor por defecto documentado) reparte las tareas en paralelo entre
        // las cuentas; con `priority` casi todo iba a Claude y agy quedaba ocioso (VM-018).
        // Claude sigue primero en prioridad para desempatar y para los relevos.
        routing: RoutingConfig {
            strategy: RoutingStrategy::Balanced,
            ..RoutingConfig::default()
        },
        providers,
        worktree: Default::default(),
    };

    let serialized = toml::to_string_pretty(&cfg)?;
    let header = "# Generado automáticamente por `vaimaca init`\n\
                  # Consulta `vaimaca.example.toml` o `vaimaca providers` para añadir más CLIs, perfiles o APIs.\n\n";
    tokio::fs::write(output, format!("{header}{serialized}")).await?;

    // Estado local de Vaimaca fuera de `git status` (solo en .git/info/exclude, no se commitea).
    if git.is_git_repo {
        if let Some(root) = git.repo_root.as_deref() {
            let mut patterns = vec!["/.vaimaca/"];
            let rel = output.canonicalize().ok().and_then(|abs| {
                abs.strip_prefix(Path::new(root).canonicalize().ok()?)
                    .ok()
                    .map(|p| format!("/{}", p.display()))
            });
            if let Some(r) = rel.as_deref() {
                patterns.push(r);
            }
            if let Ok(added) = vaimaca_git::ensure_local_excludes(Path::new(root), &patterns) {
                if !added.is_empty() {
                    println!("✓ Agregado a .git/info/exclude: {}", added.join(", "));
                }
            }
        }
    }

    let enabled_count = cfg.providers.values().filter(|p| p.enabled).count();
    println!(
        "✓ Generado {} con {} proveedores detectados ({} habilitados).",
        output.display(),
        cfg.providers.len(),
        enabled_count
    );
    if free_added.is_empty() {
        println!(
            "  · Sin opciones gratuitas detectadas. `vaimaca providers` lista las disponibles \
             (Ollama, Gemini API, Groq, Cerebras, OpenRouter :free, GitHub Models)."
        );
    } else {
        for f in &free_added {
            println!("  + gratis: {f}");
        }
    }
    println!(
        "  · Estrategia: priority. Para preferir lo gratis en tareas simples use \
         `strategy = \"cheapest-capable\"` en [routing] y marque `complexity` en las tareas."
    );
    Ok(())
}

fn cmd_config_validate(file: &Path) -> Result<()> {
    let cfg = VaimacaConfig::from_file(file)?;
    let enabled = cfg.providers.values().filter(|p| p.enabled).count();
    println!(
        "✓ {} es válido — proyecto='{}', rama_base='{}', proveedores={} ({} habilitados).",
        file.display(),
        cfg.project.name,
        cfg.project.base_branch,
        cfg.providers.len(),
        enabled
    );
    Ok(())
}

async fn cmd_profile(action: ProfileAction) -> Result<()> {
    let profiles_root = dirs::config_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join("vaimaca")
        .join("profiles");

    match action {
        ProfileAction::Add {
            name,
            kind,
            priority,
            command,
            config,
        } => {
            let parsed_kind: ProviderKind = serde_json::from_value(serde_json::Value::String(kind.clone()))
                .with_context(|| {
                    format!(
                        "tipo de proveedor desconocido `{kind}`. Ejecuta `vaimaca providers` para ver los valores válidos"
                    )
                })?;

            let profile_dir = profiles_root.join(&name);
            tokio::fs::create_dir_all(&profile_dir).await?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ =
                    std::fs::set_permissions(&profile_dir, std::fs::Permissions::from_mode(0o700));
            }

            let desc = describe_provider(parsed_kind);
            let default_cmd = command.or_else(|| {
                desc.as_ref()
                    .and_then(|d| d.default_binary)
                    .map(String::from)
            });
            let iso_env = desc.as_ref().and_then(|d| d.profile_isolation_env);
            let roles = desc
                .as_ref()
                .map(|d| d.recommended_roles.to_vec())
                .unwrap_or_else(|| vec![AgentRole::Implementer]);
            let cooldown = desc
                .as_ref()
                .map(|d| d.default_cooldown_minutes)
                .unwrap_or(15);

            let mut env_map = BTreeMap::new();
            if let Some(env_var) = iso_env {
                env_map.insert(env_var.to_string(), profile_dir.display().to_string());
            }

            let mut cfg = if config.exists() {
                VaimacaConfig::from_file(&config)?
            } else {
                VaimacaConfig {
                    project: Default::default(),
                    guardrails: Default::default(),
                    routing: RoutingConfig::default(),
                    providers: BTreeMap::new(),
                    worktree: Default::default(),
                }
            };

            cfg.providers.insert(
                name.clone(),
                ProviderConfig {
                    kind: parsed_kind,
                    enabled: true,
                    command: default_cmd.clone(),
                    base_url: None,
                    api_key_env: None,
                    model: None,
                    effort: None,
                    roles,
                    priority,
                    default_cooldown_minutes: cooldown,
                    profile_dir: Some(profile_dir.display().to_string()),
                    extra_args: vec![],
                    env: env_map,
                    ..Default::default()
                },
            );

            tokio::fs::write(&config, toml::to_string_pretty(&cfg)?).await?;

            println!(
                "✓ Perfil aislado `{name}` ({parsed_kind}) creado en {}",
                profile_dir.display()
            );
            println!("✓ Registrado en {}", config.display());
            if let (Some(env_var), Some(bin)) = (iso_env, default_cmd) {
                println!(
                    "\nPara iniciar sesión en esta cuenta separada ejecuta:\n  {env_var}=\"{}\" {bin}",
                    profile_dir.display()
                );
            }
        }
        ProfileAction::List { config } => {
            println!("=== Perfiles Aislados de Vaimaca ===\n");
            println!("Directorio base: {}", profiles_root.display());
            if profiles_root.exists() {
                let mut entries = tokio::fs::read_dir(&profiles_root).await?;
                let mut count = 0usize;
                while let Some(e) = entries.next_entry().await? {
                    if e.file_type().await?.is_dir() {
                        count += 1;
                        println!("  • {}", e.path().display());
                    }
                }
                if count == 0 {
                    println!("  (sin perfiles creados aún — usa `vaimaca profile add <nombre> --kind <tipo>`)");
                }
            } else {
                println!("  (sin perfiles creados aún — usa `vaimaca profile add <nombre> --kind <tipo>`)");
            }

            if config.exists() {
                if let Ok(cfg) = VaimacaConfig::from_file(&config) {
                    let with_profiles: Vec<_> = cfg
                        .providers
                        .iter()
                        .filter(|(_, p)| p.profile_dir.is_some())
                        .collect();
                    if !with_profiles.is_empty() {
                        println!("\nEn {}:", config.display());
                        for (id, p) in with_profiles {
                            println!(
                                "  • {:<18} ({}) -> {}",
                                id,
                                p.kind,
                                p.profile_dir.as_deref().unwrap_or("-")
                            );
                        }
                    }
                }
            }
        }
    }

    Ok(())
}

async fn cmd_simulate_failover() -> Result<()> {
    println!("=== Simulación End-to-End de Failover por Cuota (Vaimaca Core) ===\n");

    let mut router = QuotaRouter::new(RoutingConfig::default());
    router.register(
        "claude_pro",
        ProviderConfig {
            kind: ProviderKind::ClaudeCodeCli,
            enabled: true,
            command: Some("claude".into()),
            base_url: None,
            api_key_env: None,
            model: None,
            effort: None,
            roles: vec![AgentRole::Architect, AgentRole::Implementer],
            priority: 10,
            default_cooldown_minutes: 30,
            profile_dir: None,
            extra_args: vec![],
            env: BTreeMap::new(),
            ..Default::default()
        },
        AdapterCapabilities::default(),
    );
    router.register(
        "agy_pro",
        ProviderConfig {
            kind: ProviderKind::AgyCli,
            enabled: true,
            command: Some("agy".into()),
            base_url: None,
            api_key_env: None,
            model: None,
            effort: None,
            roles: vec![
                AgentRole::Explorer,
                AgentRole::Implementer,
                AgentRole::Tester,
            ],
            priority: 9,
            default_cooldown_minutes: 15,
            profile_dir: None,
            extra_args: vec![],
            env: BTreeMap::new(),
            ..Default::default()
        },
        AdapterCapabilities::default(),
    );

    let claude = MockAdapter::new(
        "claude_pro",
        ProviderKind::ClaudeCodeCli,
        vec![Err(AdapterError::QuotaExceeded {
            retry_after: Some(Utc::now() + Duration::minutes(30)),
            scope: QuotaScope::Window,
            message: "5-hour usage limit reached on Claude Pro".into(),
        })],
    );
    let agy = MockAdapter::new(
        "agy_pro",
        ProviderKind::AgyCli,
        vec![Ok(TurnOutcome {
            summary: "JWT middleware completado y tests verdes (4/4)".into(),
            raw_output: "all tests passed".into(),
            input_tokens: Some(1_150),
            output_tokens: Some(410),
            completed_task: true,
        })],
    );

    let mut task = TaskRecord::new(TaskSpec {
        id: "feat-auth-jwt".into(),
        title: "Middleware JWT".into(),
        goal: "Implementar middleware de validación JWT y refresh tokens".into(),
        role: AgentRole::Implementer,
        depends_on: vec![],
        owned_paths: vec!["crates/api/src/auth.rs".into()],
        acceptance_criteria: vec![
            "cargo test pasa al 100%".into(),
            "Devolver 401 en refresh token expirado".into(),
        ],
        estimated_context_tokens: 24_000,
        agent_name: None,
        agent_instructions: None,
        ..Default::default()
    });

    let (tx, mut rx) = mpsc::channel::<AgentEvent>(32);
    let cancel = CancellationToken::new();
    let now = Utc::now();

    let decision1 = router
        .select_for_task(&task, now, None)
        .expect("provider available");
    println!(
        "1) QuotaRouter asigna '{}' (score={:.2}, {})",
        decision1.provider_id, decision1.score, decision1.rationale
    );
    router.mark_busy(&decision1.provider_id, &task.spec.id, now);
    task.last_provider = Some(decision1.provider_id.clone());

    let req1 = TurnRequest {
        task_id: task.spec.id.clone(),
        worktree_path: PathBuf::from(".vaimaca/worktrees/feat-auth-jwt"),
        prompt: task.spec.goal.clone(),
        handoff: None,
        mcp_endpoint: None,
        max_steps: Some(8),
        ..Default::default()
    };

    if let Err(err) = claude.execute_turn(req1, tx.clone(), cancel.clone()).await {
        println!("2) '{}' responde error normalizado -> {}", claude.id(), err);
        router.record_error(claude.id(), &err, now);

        let packet = HandoffBuilder::build(
            &task,
            "implementation",
            claude.id(),
            err.to_string(),
            vec!["crates/api/src/auth.rs".into()],
            vec!["Usar RS256 con jsonwebtoken v9".into()],
            Some(VerificationStatus {
                last_command: "cargo test -p api".into(),
                passed: false,
                error_summary: Some(
                    "test_expired_refresh_token devolvió 500 en lugar de 401".into(),
                ),
                error_hash: Some("e91a3f".into()),
                ran_at: now,
            }),
            "Mapear AuthError::Expired a HTTP 401 en crates/api/src/auth.rs",
        );
        task.handoffs_used += 1;

        println!(
            "\n3) HandoffPacket generado:\n{}",
            packet.to_prompt_markdown()
        );

        let decision2 = router
            .select_for_task(&task, now, None)
            .expect("fallback provider available");
        println!(
            "4) Failover automático -> '{}' (score={:.2}, is_handoff={}, {})",
            decision2.provider_id, decision2.score, decision2.is_handoff, decision2.rationale
        );

        let req2 = TurnRequest {
            task_id: task.spec.id.clone(),
            worktree_path: PathBuf::from(".vaimaca/worktrees/feat-auth-jwt"),
            prompt: "Continúa desde el HandoffPacket y deja los tests en verde.".into(),
            handoff: Some(packet),
            mcp_endpoint: None,
            max_steps: Some(8),
            ..Default::default()
        };
        let outcome = agy.execute_turn(req2, tx.clone(), cancel).await?;
        router.mark_turn_success(agy.id());
        println!("5) '{}' completó la tarea: {}", agy.id(), outcome.summary);
    }

    drop(tx);
    let mut ev_count = 0usize;
    while rx.recv().await.is_some() {
        ev_count += 1;
    }
    println!("\n✓ Simulación exitosa ({ev_count} eventos emitidos por el bus).");
    Ok(())
}

fn yes_no(b: bool) -> &'static str {
    if b {
        "sí"
    } else {
        "no"
    }
}
