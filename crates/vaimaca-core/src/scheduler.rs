use std::collections::{BTreeMap, BTreeSet};
use vaimaca_protocol::{TaskRecord, TaskSpec, TaskStatus};

/// Topological DAG scheduler with path-ownership collision prevention.
#[derive(Debug, Default)]
pub struct DagScheduler {
    tasks: BTreeMap<String, TaskRecord>,
}

impl DagScheduler {
    pub fn new(specs: Vec<TaskSpec>) -> Self {
        let mut tasks = BTreeMap::new();
        for spec in specs {
            tasks.insert(spec.id.clone(), TaskRecord::new(spec));
        }
        Self { tasks }
    }

    pub fn task(&self, id: &str) -> Option<&TaskRecord> {
        self.tasks.get(id)
    }

    pub fn task_mut(&mut self, id: &str) -> Option<&mut TaskRecord> {
        self.tasks.get_mut(id)
    }

    /// Returns task IDs whose dependencies are Merged and whose `owned_paths`
    /// do not overlap with any currently Running task.
    pub fn schedulable_tasks(&self, max_parallel: usize) -> Vec<String> {
        let running: Vec<&TaskRecord> = self
            .tasks
            .values()
            .filter(|t| t.status == TaskStatus::Running)
            .collect();

        if running.len() >= max_parallel {
            return Vec::new();
        }

        let mut active_paths: BTreeSet<&str> = BTreeSet::new();
        for r in &running {
            for p in &r.spec.owned_paths {
                active_paths.insert(p.as_str());
            }
        }

        let mut ready = Vec::new();
        let remaining_slots = max_parallel - running.len();

        for task in self.tasks.values() {
            if ready.len() >= remaining_slots {
                break;
            }
            if !matches!(task.status, TaskStatus::Pending | TaskStatus::Ready) {
                continue;
            }
            let deps_done = task.spec.depends_on.iter().all(|dep| {
                self.tasks
                    .get(dep)
                    .map(|t| t.status == TaskStatus::Merged)
                    .unwrap_or(false)
            });
            if !deps_done {
                continue;
            }
            let overlaps = task
                .spec
                .owned_paths
                .iter()
                .any(|p| active_paths.iter().any(|ap| paths_overlap(p, ap)));
            if overlaps {
                continue;
            }

            for p in &task.spec.owned_paths {
                active_paths.insert(p.as_str());
            }
            ready.push(task.spec.id.clone());
        }

        ready
    }
}

/// Dos patrones de `owned_paths` se pisan si uno es prefijo del otro (sin el `/**` final).
pub fn paths_overlap(a: &str, b: &str) -> bool {
    let a = a.trim_end_matches("/**").trim_end_matches('*');
    let b = b.trim_end_matches("/**").trim_end_matches('*');
    a == b || a.starts_with(b) || b.starts_with(a)
}

#[cfg(test)]
mod tests {
    use super::*;
    use vaimaca_protocol::AgentRole;

    fn spec(id: &str, deps: Vec<&str>, paths: Vec<&str>) -> TaskSpec {
        TaskSpec {
            id: id.into(),
            title: id.into(),
            goal: id.into(),
            role: AgentRole::Implementer,
            depends_on: deps.into_iter().map(String::from).collect(),
            owned_paths: paths.into_iter().map(String::from).collect(),
            acceptance_criteria: vec![],
            estimated_context_tokens: 10_000,
            agent_name: None,
            agent_instructions: None,
            ..Default::default()
        }
    }

    #[test]
    fn avoids_scheduling_overlapping_owned_paths_in_parallel() {
        let sched = DagScheduler::new(vec![
            spec("t1", vec![], vec!["crates/api/**"]),
            spec("t2", vec![], vec!["crates/api/src/auth.rs"]),
            spec("t3", vec![], vec!["crates/ui/**"]),
            spec("t4", vec!["t1"], vec!["crates/docs/**"]),
        ]);

        let next = sched.schedulable_tasks(3);
        assert_eq!(next, vec!["t1", "t3"]);
    }
}
