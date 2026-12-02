use crate::{AgentAdapter, TurnOutcome, TurnRequest};
use async_trait::async_trait;
use chrono::Utc;
use std::collections::VecDeque;
use std::sync::Mutex;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use vaimaca_protocol::{
    AdapterCapabilities, AdapterError, AdapterHealth, AgentEvent, ProviderKind,
};

type TurnAction = Box<dyn FnMut(&TurnRequest) -> Result<TurnOutcome, AdapterError> + Send>;

/// Deterministic scriptable adapter for automated tests and failover simulation
/// without spending real subscription quota or API tokens.
pub struct MockAdapter {
    id: String,
    kind: ProviderKind,
    capabilities: AdapterCapabilities,
    script: Mutex<VecDeque<TurnAction>>,
    observed_handoffs: Mutex<Vec<Option<vaimaca_protocol::HandoffPacket>>>,
}

impl MockAdapter {
    pub fn new(
        id: impl Into<String>,
        kind: ProviderKind,
        script: Vec<Result<TurnOutcome, AdapterError>>,
    ) -> Self {
        let actions: VecDeque<TurnAction> = script
            .into_iter()
            .map(|res| {
                let b: TurnAction = Box::new(move |_| res.clone());
                b
            })
            .collect();
        Self {
            id: id.into(),
            kind,
            capabilities: AdapterCapabilities::default(),
            script: Mutex::new(actions),
            observed_handoffs: Mutex::new(Vec::new()),
        }
    }

    /// Creates a MockAdapter where each turn can execute side effects (e.g. writing files into the worktree).
    pub fn with_actions(
        id: impl Into<String>,
        kind: ProviderKind,
        actions: Vec<TurnAction>,
    ) -> Self {
        Self {
            id: id.into(),
            kind,
            capabilities: AdapterCapabilities::default(),
            script: Mutex::new(actions.into()),
            observed_handoffs: Mutex::new(Vec::new()),
        }
    }

    pub fn observed_handoffs(&self) -> Vec<Option<vaimaca_protocol::HandoffPacket>> {
        self.observed_handoffs.lock().expect("handoff lock").clone()
    }
}

#[async_trait]
impl AgentAdapter for MockAdapter {
    fn id(&self) -> &str {
        &self.id
    }

    fn kind(&self) -> ProviderKind {
        self.kind
    }

    fn capabilities(&self) -> AdapterCapabilities {
        self.capabilities.clone()
    }

    async fn health_check(&self) -> AdapterHealth {
        AdapterHealth {
            provider_id: self.id.clone(),
            kind: self.kind,
            available: true,
            binary_path: Some("mock://in-memory".into()),
            version: Some("mock-0.1".into()),
            auth_hint: "deterministic mock".into(),
            notes: vec![],
        }
    }

    async fn execute_turn(
        &self,
        req: TurnRequest,
        events: mpsc::Sender<AgentEvent>,
        cancel: CancellationToken,
    ) -> Result<TurnOutcome, AdapterError> {
        if cancel.is_cancelled() {
            return Err(AdapterError::Cancelled);
        }

        self.observed_handoffs
            .lock()
            .expect("handoff lock")
            .push(req.handoff.clone());

        let _ = events
            .send(AgentEvent::TurnStarted {
                task_id: req.task_id.clone(),
                provider_id: self.id.clone(),
                timestamp: Utc::now(),
            })
            .await;

        let maybe_action = self.script.lock().expect("mock lock").pop_front();
        let next = match maybe_action {
            Some(mut f) => f(&req),
            None => Ok(TurnOutcome {
                summary: format!("mock completed task {}", req.task_id),
                raw_output: "ok".into(),
                input_tokens: Some(420),
                output_tokens: Some(180),
                completed_task: true,
            }),
        };

        match &next {
            Ok(outcome) => {
                let _ = events
                    .send(AgentEvent::TurnFinished {
                        task_id: req.task_id,
                        provider_id: self.id.clone(),
                        summary: outcome.summary.clone(),
                        timestamp: Utc::now(),
                    })
                    .await;
            }
            Err(AdapterError::QuotaExceeded { message, .. }) => {
                let _ = events
                    .send(AgentEvent::QuotaWarning {
                        provider_id: self.id.clone(),
                        message: message.clone(),
                    })
                    .await;
            }
            Err(_) => {}
        }

        next
    }
}
