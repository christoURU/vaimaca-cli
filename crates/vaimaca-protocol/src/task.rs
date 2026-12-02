use crate::provider::AgentRole;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskStatus {
    Pending,
    Ready,
    Running,
    Verifying,
    CrossReview,
    AwaitingApproval,
    Merged,
    Blocked,
    Failed,
    Cancelled,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskSpec {
    pub id: String,
    pub title: String,
    pub goal: String,
    pub role: AgentRole,
    #[serde(default)]
    pub depends_on: Vec<String>,
    #[serde(default)]
    pub owned_paths: Vec<String>,
    #[serde(default)]
    pub acceptance_criteria: Vec<String>,
    #[serde(default = "default_estimated_tokens")]
    pub estimated_context_tokens: u32,
    #[serde(default)]
    pub agent_name: Option<String>,
    #[serde(default)]
    pub agent_instructions: Option<String>,
    /// Complejidad declarada (low/medium/high): elige modelo y modula el ruteo por costo.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub complexity: Option<crate::Complexity>,
    /// Objetivo del plan al que pertenece la tarea (el "por qué" que muestra el monitor).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plan_goal: Option<String>,
    /// Acciones que el usuario aprobó desde el monitor ("Requiere tu OK"): la tarea corre
    /// con permisos completos y solo debe hacer esto.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub approved_actions: Vec<String>,
    /// Tarea cuyo "Requiere tu OK" originó esta (el monitor deja de pedir ese OK).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub approved_from: Option<String>,
}

impl Default for TaskSpec {
    fn default() -> Self {
        Self {
            id: String::new(),
            title: String::new(),
            goal: String::new(),
            role: AgentRole::Implementer,
            depends_on: Vec::new(),
            owned_paths: Vec::new(),
            acceptance_criteria: Vec::new(),
            estimated_context_tokens: default_estimated_tokens(),
            agent_name: None,
            agent_instructions: None,
            complexity: None,
            plan_goal: None,
            approved_actions: Vec::new(),
            approved_from: None,
        }
    }
}

fn default_estimated_tokens() -> u32 {
    32_000
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskRecord {
    pub spec: TaskSpec,
    pub status: TaskStatus,
    pub branch: String,
    pub worktree_path: Option<String>,
    pub assigned_provider: Option<String>,
    pub last_provider: Option<String>,
    pub turns_used: u32,
    pub handoffs_used: u32,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    /// Por qué el router eligió a cada proveedor, turno a turno.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub routing_log: Vec<String>,
}

impl TaskRecord {
    pub fn new(spec: TaskSpec) -> Self {
        let now = Utc::now();
        let branch = format!("vaimaca/{}", spec.id);
        Self {
            spec,
            status: TaskStatus::Pending,
            branch,
            worktree_path: None,
            assigned_provider: None,
            last_provider: None,
            turns_used: 0,
            handoffs_used: 0,
            created_at: now,
            updated_at: now,
            routing_log: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DagSpec {
    pub run_id: Uuid,
    pub goal: String,
    pub tasks: Vec<TaskSpec>,
}

/// Real-time streaming event emitted by any AgentAdapter during a turn.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum AgentEvent {
    TurnStarted {
        task_id: String,
        provider_id: String,
        timestamp: DateTime<Utc>,
    },
    TextDelta {
        task_id: String,
        provider_id: String,
        text: String,
    },
    ToolCall {
        task_id: String,
        provider_id: String,
        tool_name: String,
        /// Resumen para mostrar (recortado). No sirve para comparar llamadas.
        summary: String,
        /// Huella del input completo (ver [`tool_input_fingerprint`]). El monitor de agentes
        /// atascados la usa para reconocer llamadas idénticas; si falta, cae al `summary`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        input_hash: Option<u64>,
    },
    /// Latido de una herramienta que sigue corriendo (p. ej. `tool_progress` de Claude Code
    /// durante una suite de tests). Es actividad, no una llamada nueva.
    ToolProgress {
        task_id: String,
        provider_id: String,
        tool_name: String,
        elapsed_seconds: u64,
    },
    /// El CLI rechazó la última llamada a herramienta por permisos sin ejecutarla
    /// (p. ej. Claude Code en `-p`: "… requires approval"). El agente suele reintentar con
    /// otra forma del comando; no es un bucle.
    ToolDenied {
        task_id: String,
        provider_id: String,
        reason: String,
    },
    UsageUpdate {
        task_id: String,
        provider_id: String,
        input_tokens: u64,
        output_tokens: u64,
    },
    QuotaWarning {
        provider_id: String,
        message: String,
    },
    TurnFinished {
        task_id: String,
        provider_id: String,
        summary: String,
        timestamp: DateTime<Utc>,
    },
    /// Aviso del orquestador (tarea en espera, gate insertado, plan terminado...).
    OrchestratorNotice { task_id: String, message: String },
}

/// Huella estable (FNV-1a de 64 bits) de una llamada a herramienta: nombre más input completo.
/// A diferencia del `summary`, no se recorta, así que dos comandos que comparten un prefijo
/// largo (p. ej. `cd /ruta/larga/del/worktree && …`) dan huellas distintas.
pub fn tool_input_fingerprint(tool_name: &str, input: &str) -> u64 {
    const OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
    const PRIME: u64 = 0x0000_0100_0000_01b3;
    let mut h = OFFSET;
    for b in tool_name
        .as_bytes()
        .iter()
        .chain(std::iter::once(&0u8))
        .chain(input.trim().as_bytes())
    {
        h ^= u64::from(*b);
        h = h.wrapping_mul(PRIME);
    }
    h
}

/// Reconoce el texto con el que un CLI rechaza una herramienta por permisos sin ejecutarla.
pub fn is_permission_denial(text: &str) -> bool {
    let t = text.to_ascii_lowercase();
    [
        "requires approval",
        "require approval",
        "can't be checked before it runs",
        "approve only if you trust it",
        "haven't granted it yet",
        "permission to use",
        "was denied",
    ]
    .iter()
    .any(|p| t.contains(p))
}

#[cfg(test)]
mod fingerprint_tests {
    use super::*;

    #[test]
    fn comandos_con_prefijo_largo_comun_tienen_huellas_distintas() {
        let base = "{\"command\":\"cd /home/u/Proyecto/.vaimaca/worktrees/verificar-t5/acme/dashboard/frontend && ";
        let a = format!("{base}npx tsc --noEmit\"}}");
        let b = format!("{base}npm run lint\"}}");
        assert_eq!(a[..base.len()], b[..base.len()]);
        assert_ne!(
            tool_input_fingerprint("Bash", &a),
            tool_input_fingerprint("Bash", &b)
        );
        assert_eq!(
            tool_input_fingerprint("Bash", &a),
            tool_input_fingerprint("Bash", &a)
        );
        assert_ne!(
            tool_input_fingerprint("Bash", &a),
            tool_input_fingerprint("Read", &a)
        );
    }

    #[test]
    fn reconoce_rechazos_de_permiso_de_claude() {
        assert!(is_permission_denial("This Bash command contains multiple operations. The following parts require approval: npm run lint"));
        assert!(is_permission_denial(
            "A variable in braces in this command can't be checked before it runs"
        ));
        assert!(is_permission_denial("This command changes directory before running a version-control command ... Approve only if you trust it."));
        assert!(!is_permission_denial(
            "Exit code 1\nsrc/pages/Dashboard.tsx 339:23 error"
        ));
    }
}
