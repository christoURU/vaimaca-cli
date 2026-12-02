use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

/// Result of running the project's configured verification pipeline.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VerificationStatus {
    pub last_command: String,
    pub passed: bool,
    pub error_summary: Option<String>,
    pub error_hash: Option<String>,
    pub ran_at: DateTime<Utc>,
}

/// Result of an automatic Cross-Review executed by a different provider.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReviewOutcome {
    pub reviewer_provider: String,
    pub approved: bool,
    pub summary: String,
    #[serde(default)]
    pub issues: Vec<String>,
    pub reviewed_at: DateTime<Utc>,
}

/// Compact, deterministic state packet passed from Provider A to Provider B
/// on quota failover or phase transition (avoids re-sending raw chat transcripts).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HandoffPacket {
    pub task_id: String,
    pub phase: String,
    pub from_provider: String,
    pub handoff_reason: String,
    pub goal: String,
    pub acceptance_criteria: Vec<String>,
    pub branch: String,
    pub files_touched: Vec<String>,
    pub decisions_log: Vec<String>,
    pub verification_status: Option<VerificationStatus>,
    pub next_concrete_step: String,
    pub created_at: DateTime<Utc>,
    /// Resumen comprimido por un proveedor barato con rol `handoff-summarizer` (opcional).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
}

impl HandoffPacket {
    /// Renders a token-efficient Markdown prompt block for the incoming agent.
    pub fn to_prompt_markdown(&self) -> String {
        let mut out = String::new();
        out.push_str(&format!(
            "## Vaimaca Handoff Packet — Task `{}`\n",
            self.task_id
        ));
        out.push_str(&format!(
            "- **Phase:** {}\n- **Branch:** `{}`\n- **Previous Provider:** {} ({})\n",
            self.phase, self.branch, self.from_provider, self.handoff_reason
        ));
        out.push_str(&format!("\n### Goal\n{}\n", self.goal));

        if !self.acceptance_criteria.is_empty() {
            out.push_str("\n### Acceptance Criteria\n");
            for item in &self.acceptance_criteria {
                out.push_str(&format!("- [ ] {}\n", item));
            }
        }

        if !self.files_touched.is_empty() {
            out.push_str("\n### Files Touched So Far\n");
            for file in &self.files_touched {
                out.push_str(&format!("- `{}`\n", file));
            }
        }

        if let Some(summary) = &self.summary {
            out.push_str("\n### Handoff Summary\n");
            out.push_str(summary.trim());
            out.push('\n');
        }

        if !self.decisions_log.is_empty() {
            out.push_str("\n### Decisions & Constraints\n");
            for d in &self.decisions_log {
                out.push_str(&format!("- {}\n", d));
            }
        }

        if let Some(v) = &self.verification_status {
            out.push_str("\n### Last Verification\n");
            out.push_str(&format!(
                "- Command: `{}`\n- Passed: `{}`\n",
                v.last_command, v.passed
            ));
            if let Some(err) = &v.error_summary {
                out.push_str(&format!("- Summary: {}\n", err));
            }
        }

        out.push_str(&format!(
            "\n### Immediate Next Step\n{}\n",
            self.next_concrete_step
        ));
        out
    }
}
