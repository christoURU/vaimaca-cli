use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use vaimaca_protocol::{GuardrailsConfig, TaskRecord};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GuardrailVerdict {
    Allow,
    Stop { reason: String },
}

/// Detects repeated identical compilation/test errors to prevent quota-burning loops.
#[derive(Debug, Default, Clone)]
pub struct LoopDetector {
    last_error_hash: Option<u64>,
    repeat_count: u32,
}

impl LoopDetector {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn hash_error(summary: &str) -> u64 {
        let mut h = DefaultHasher::new();
        summary.trim().to_lowercase().hash(&mut h);
        h.finish()
    }

    /// Records a failure summary and returns `true` if the stall threshold is reached.
    pub fn observe_failure(&mut self, summary: &str, limit: u32) -> bool {
        let hash = Self::hash_error(summary);
        if self.last_error_hash == Some(hash) {
            self.repeat_count += 1;
        } else {
            self.last_error_hash = Some(hash);
            self.repeat_count = 1;
        }
        self.repeat_count >= limit
    }

    pub fn reset(&mut self) {
        self.last_error_hash = None;
        self.repeat_count = 0;
    }
}

pub fn check_task_budget(task: &TaskRecord, cfg: &GuardrailsConfig) -> GuardrailVerdict {
    if task.turns_used >= cfg.max_turns_per_task {
        return GuardrailVerdict::Stop {
            reason: format!(
                "max_turns_per_task ({}) reached for task '{}'",
                cfg.max_turns_per_task, task.spec.id
            ),
        };
    }
    if task.handoffs_used >= cfg.max_handoffs_per_task {
        return GuardrailVerdict::Stop {
            reason: format!(
                "max_handoffs_per_task ({}) reached for task '{}'",
                cfg.max_handoffs_per_task, task.spec.id
            ),
        };
    }
    GuardrailVerdict::Allow
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loop_detector_triggers_on_repeated_error() {
        let mut detector = LoopDetector::new();
        assert!(!detector.observe_failure("error[E0308]: mismatched types", 2));
        assert!(detector.observe_failure("  ERROR[E0308]: mismatched types  ", 2));
        detector.reset();
        assert!(!detector.observe_failure("error[E0308]: mismatched types", 2));
    }
}
