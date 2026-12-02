pub mod dag;
pub mod db;
pub mod ledger;
pub mod overseer;
pub mod pending;
pub mod planner;
pub mod registry;
pub mod review;
pub mod runner;
pub mod server;
pub mod store;
pub mod swarm;

pub use dag::*;
pub use db::*;
pub use pending::*;
pub use planner::*;
pub use registry::*;
pub use review::*;
pub use runner::*;
pub use server::*;
pub use store::*;
pub use swarm::*;

use std::sync::Arc;
use tokio::sync::{broadcast, RwLock};
use vaimaca_core::QuotaRouter;
use vaimaca_mcp::Blackboard;
use vaimaca_protocol::{AgentEvent, VaimacaConfig};

/// Decoupled control-plane state shared across CLI, TUI, and future IPC/WebSocket clients.
pub struct DaemonState {
    pub config: VaimacaConfig,
    pub router: RwLock<QuotaRouter>,
    pub blackboard: Blackboard,
    pub events: broadcast::Sender<AgentEvent>,
}

impl DaemonState {
    pub fn new(config: VaimacaConfig) -> Arc<Self> {
        let (events, _) = broadcast::channel(512);
        let router = QuotaRouter::new(config.routing.clone());
        Arc::new(Self {
            config,
            router: RwLock::new(router),
            blackboard: Blackboard::new(),
            events,
        })
    }

    pub fn subscribe(&self) -> broadcast::Receiver<AgentEvent> {
        self.events.subscribe()
    }
}
