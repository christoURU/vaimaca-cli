pub mod acp;
pub mod api;
pub mod catalog;
pub mod cli;
pub mod error_parser;
pub mod factory;
pub mod mock;
pub mod probe;
pub mod proctree;
pub mod stream_parser;
pub mod thinking;

pub use acp::*;
pub use api::*;
pub use catalog::*;
pub use cli::*;
pub use error_parser::*;
pub use factory::*;
pub use mock::*;
pub use probe::*;
pub use stream_parser::*;
pub use thinking::*;

use async_trait::async_trait;
use std::path::PathBuf;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use vaimaca_protocol::{
    AdapterCapabilities, AdapterError, AdapterHealth, AgentEvent, HandoffPacket, ProviderKind,
};

/// Input for a single agent execution turn inside an isolated worktree.
#[derive(Debug, Clone, Default)]
pub struct TurnRequest {
    pub task_id: String,
    pub worktree_path: PathBuf,
    pub prompt: String,
    pub handoff: Option<HandoffPacket>,
    pub mcp_endpoint: Option<String>,
    pub max_steps: Option<u32>,
    /// Complejidad de la tarea: el adaptador elige el modelo con `ProviderConfig::model_for`.
    pub complexity: Option<vaimaca_protocol::Complexity>,
    /// Perfil de permisos efectivo del turno (proveedor o rol de la tarea).
    pub permission: Option<vaimaca_protocol::PermissionProfile>,
    /// Comandos de verificación que el perfil `edit-test` debe poder ejecutar.
    pub verify_commands: Vec<String>,
    /// Entorno del proyecto y de la tarea (`[project.env]`, `VAIMACA_ARTIFACTS`...). Se aplica
    /// antes que el `env` del proveedor, que tiene prioridad.
    pub env: Vec<(String, String)>,
}

/// Normalized output of a completed turn.
#[derive(Debug, Clone)]
pub struct TurnOutcome {
    pub summary: String,
    pub raw_output: String,
    pub input_tokens: Option<u64>,
    pub output_tokens: Option<u64>,
    pub completed_task: bool,
}

/// Unified asynchronous contract implemented by every CLI, ACP, API, and Mock adapter.
#[async_trait]
pub trait AgentAdapter: Send + Sync {
    fn id(&self) -> &str;
    fn kind(&self) -> ProviderKind;
    fn capabilities(&self) -> AdapterCapabilities;
    async fn health_check(&self) -> AdapterHealth;
    async fn execute_turn(
        &self,
        req: TurnRequest,
        events: mpsc::Sender<AgentEvent>,
        cancel: CancellationToken,
    ) -> Result<TurnOutcome, AdapterError>;
}
