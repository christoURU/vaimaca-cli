use crate::{AcpStdioAdapter, AgentAdapter, GenericCliAdapter, HttpApiAdapter, MockAdapter};
use std::sync::Arc;
use vaimaca_protocol::{ProviderConfig, ProviderKind};

/// Instantiates the concrete `AgentAdapter` matching any `ProviderConfig` from `vaimaca.toml`.
pub fn build_adapter(id: impl Into<String>, config: ProviderConfig) -> Arc<dyn AgentAdapter> {
    let id = id.into();
    match config.kind {
        ProviderKind::OpenaiCompatibleApi
        | ProviderKind::AnthropicApi
        | ProviderKind::GeminiApi => Arc::new(HttpApiAdapter::new(id, config)),
        ProviderKind::AcpStdio => Arc::new(AcpStdioAdapter::new(id, config)),
        ProviderKind::Mock => Arc::new(MockAdapter::new(id, ProviderKind::Mock, vec![])),
        _ => Arc::new(GenericCliAdapter::new(id, config)),
    }
}
