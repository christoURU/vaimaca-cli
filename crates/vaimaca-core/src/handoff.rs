use chrono::Utc;
use vaimaca_protocol::{HandoffPacket, TaskRecord, VerificationStatus};

/// Builds compact, deterministic HandoffPackets so incoming providers can resume
/// without paying the token cost of re-reading raw transcripts.
pub struct HandoffBuilder;

impl HandoffBuilder {
    #[allow(clippy::too_many_arguments)]
    pub fn build(
        task: &TaskRecord,
        phase: impl Into<String>,
        from_provider: impl Into<String>,
        handoff_reason: impl Into<String>,
        files_touched: Vec<String>,
        decisions_log: Vec<String>,
        verification_status: Option<VerificationStatus>,
        next_concrete_step: impl Into<String>,
    ) -> HandoffPacket {
        HandoffPacket {
            task_id: task.spec.id.clone(),
            phase: phase.into(),
            from_provider: from_provider.into(),
            handoff_reason: handoff_reason.into(),
            goal: task.spec.goal.clone(),
            acceptance_criteria: task.spec.acceptance_criteria.clone(),
            branch: task.branch.clone(),
            files_touched,
            decisions_log,
            verification_status,
            next_concrete_step: next_concrete_step.into(),
            created_at: Utc::now(),
            summary: None,
        }
    }
}
