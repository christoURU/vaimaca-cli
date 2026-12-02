use crate::dag::DagPlanFile;
use crate::runner::{RunOptions, TaskRunner};
use anyhow::{anyhow, bail, Result};
use chrono::Utc;
use serde::Deserialize;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use vaimaca_core::{discover_project_agents, ProjectAgent};
use vaimaca_protocol::{AgentEvent, AgentRole, TaskSpec};

#[derive(Debug, Deserialize)]
struct RawPlannedTask {
    id: String,
    title: String,
    goal: String,
    /// Texto libre: el planificador a veces inventa roles (`researcher`). Se mapea con
    /// [`parse_role_lenient`] en vez de tirar el plan entero por un campo.
    #[serde(default)]
    role: Option<String>,
    #[serde(default)]
    agent_name: Option<String>,
    #[serde(default)]
    depends_on: Vec<String>,
    #[serde(default)]
    owned_paths: Vec<String>,
    #[serde(default)]
    acceptance_criteria: Vec<String>,
    #[serde(default)]
    complexity: Option<vaimaca_protocol::Complexity>,
}

/// Roles válidos para el planificador, en el orden en que se le muestran.
pub const PLANNER_ROLES: &[&str] = &[
    "architect",
    "explorer",
    "implementer",
    "debugger",
    "tester",
    "reviewer",
    "docs",
];

/// Rol de una subtarea tolerando sinónimos. Devuelve el rol y, si hubo que interpretarlo,
/// el texto original (para avisar). Lo desconocido cae en `implementer`.
pub fn parse_role_lenient(raw: Option<&str>) -> (AgentRole, Option<String>) {
    let Some(raw) = raw.map(str::trim).filter(|r| !r.is_empty()) else {
        return (AgentRole::Implementer, None);
    };
    let key = raw.to_ascii_lowercase().replace(['_', ' '], "-");
    let exact = match key.as_str() {
        "architect" => Some(AgentRole::Architect),
        "explorer" => Some(AgentRole::Explorer),
        "implementer" => Some(AgentRole::Implementer),
        "debugger" => Some(AgentRole::Debugger),
        "tester" => Some(AgentRole::Tester),
        "reviewer" => Some(AgentRole::Reviewer),
        "docs" => Some(AgentRole::Docs),
        _ => None,
    };
    if let Some(role) = exact {
        return (role, None);
    }
    let role = match key.as_str() {
        "researcher" | "research" | "investigator" | "analyst" | "analyzer" | "auditor"
        | "explore" | "scout" | "investigador" | "analista" => AgentRole::Explorer,
        "designer" | "design" | "planner" | "lead" | "arquitecto" | "diseno" | "diseño" => {
            AgentRole::Architect
        }
        "developer" | "dev" | "engineer" | "coder" | "programmer" | "builder" | "fixer"
        | "implementador" | "desarrollador" => AgentRole::Implementer,
        "debug" | "troubleshooter" | "depurador" => AgentRole::Debugger,
        "qa" | "test" | "tests" | "verifier" | "validator" | "probador" => AgentRole::Tester,
        "review" | "critic" | "gate" | "judge" | "revisor" | "abogado-del-diablo" => {
            AgentRole::Reviewer
        }
        "doc" | "documentation" | "writer" | "technical-writer" | "documentador" => AgentRole::Docs,
        _ => AgentRole::Implementer,
    };
    (role, Some(raw.to_string()))
}

/// Tareas enumeradas en el objetivo (`1. …`, `2) …`, `- [ ] …`) que ninguna subtarea del plan
/// parece cubrir. Heurística por palabras: sirve para avisar, no para bloquear (VM-003).
pub fn uncovered_goal_items(goal: &str, tasks: &[TaskSpec]) -> (usize, Vec<String>) {
    let items: Vec<String> = goal
        .lines()
        .map(str::trim)
        .filter_map(|l| {
            let rest = l
                .strip_prefix("- [ ]")
                .or_else(|| l.strip_prefix("- [x]"))
                .map(str::trim)
                .or_else(|| {
                    let digits: String = l.chars().take_while(|c| c.is_ascii_digit()).collect();
                    if digits.is_empty() || digits.len() > 2 {
                        return None;
                    }
                    let after = &l[digits.len()..];
                    after
                        .strip_prefix('.')
                        .or_else(|| after.strip_prefix(')'))
                        .filter(|r| r.starts_with(' '))
                        .map(str::trim)
                })?;
            (rest.chars().count() >= 8).then(|| rest.to_string())
        })
        .collect();
    if items.len() < 3 {
        return (items.len(), Vec::new());
    }
    let corpus: String = tasks
        .iter()
        .map(|t| format!("{} {} {}", t.id.replace('-', " "), t.title, t.goal))
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase();
    let words = |s: &str| -> Vec<String> {
        s.to_lowercase()
            .split(|c: char| !c.is_alphanumeric())
            .filter(|w| w.chars().count() >= 5)
            .map(String::from)
            .take(8)
            .collect()
    };
    let uncovered = items
        .iter()
        .filter(|item| {
            let ws = words(item);
            if ws.is_empty() {
                return false;
            }
            let hits = ws.iter().filter(|w| corpus.contains(w.as_str())).count();
            hits * 2 < ws.len()
        })
        .map(|i| i.chars().take(90).collect())
        .collect();
    (items.len(), uncovered)
}

#[derive(Debug, Deserialize)]
struct RawPlannedDag {
    #[serde(default)]
    goal: Option<String>,
    tasks: Vec<RawPlannedTask>,
}

/// Uses the project's discovered agents (`.claude/agents/`, `.gemini/agents/`, `.vaimaca/agents/`)
/// and an Architect LLM turn to decompose a high-level user goal into a validated multi-agent DAG.
pub async fn plan_multi_agent_dag(
    runner: &TaskRunner,
    goal: &str,
    base_branch: &str,
    events: mpsc::Sender<AgentEvent>,
    cancel: CancellationToken,
) -> Result<(DagPlanFile, PathBuf)> {
    let o = plan_with_workflow(runner, goal, base_branch, events, cancel).await?;
    Ok((o.plan, o.path))
}

/// Plan producido por el orquestador, con el flujo aplicado y las compuertas agregadas.
#[derive(Debug, Clone)]
pub struct OrchestratedPlan {
    pub plan: DagPlanFile,
    pub path: PathBuf,
    /// Descripción del flujo usado (fuente, diseñador, revisor, gate).
    pub workflow: String,
    /// Compuertas que el orquestador agregó por su cuenta.
    pub gates: Vec<String>,
}

/// Orquestador: detecta el flujo de trabajo del proyecto (o usa el por defecto), lo pasa al
/// planificador LLM y después impone sus compuertas de forma determinista.
pub async fn plan_with_workflow(
    runner: &TaskRunner,
    goal: &str,
    base_branch: &str,
    events: mpsc::Sender<AgentEvent>,
    cancel: CancellationToken,
) -> Result<OrchestratedPlan> {
    let repo_root = runner.git().repo_root();
    let project_agents = discover_project_agents(repo_root);
    let workflow = vaimaca_core::Workflow::load(repo_root, &project_agents);
    let prompt = build_planner_prompt_with_rules(goal, &project_agents, &workflow.rules_text);

    let plan_spec = TaskSpec {
        id: format!("plan-{}", Utc::now().format("%Y%m%d-%H%M%S")),
        title: format!(
            "Plan multi-agente: {}",
            goal.chars().take(48).collect::<String>()
        ),
        goal: prompt,
        role: AgentRole::Architect,
        depends_on: vec![],
        owned_paths: vec![],
        acceptance_criteria: vec![],
        estimated_context_tokens: 32_000,
        agent_name: None,
        agent_instructions: None,
        ..Default::default()
    };

    // Run planner read-only without creating a worktree or running Cross-Review.
    let outcome = runner
        .run_task(
            plan_spec,
            RunOptions {
                base_branch: base_branch.to_string(),
                use_worktree: false,
                auto_merge: false,
                cross_review: false,
                verify_commands: vec![],
                preferred_provider: None,
                mcp_endpoint: None,
            },
            events,
            cancel,
        )
        .await?;

    let raw_output = outcome
        .persisted
        .last_response
        .as_deref()
        .or(outcome.persisted.last_summary.as_deref())
        .ok_or_else(|| anyhow!("el planificador no devolvió salida de texto"))?;

    let (mut plan, role_notes) = parse_planned_dag_with_notes(goal, base_branch, raw_output)?;
    // El turno del planificador ya cumplió: su registro no queda "esperando aprobación" ni
    // aparece como trabajo pendiente (VM-009).
    if let Ok(Some(mut rec)) = runner
        .store()
        .load_run(&outcome.persisted.task.spec.id)
        .await
    {
        rec.task.status = vaimaca_protocol::TaskStatus::Merged;
        rec.stop_reason = Some("plan generado".into());
        let _ = runner.store().save_run(&rec).await;
    }
    let plan_goal = plan.goal.clone();
    // Antes de las compuertas, así los textos de revisión citan los ids definitivos.
    let mut renamed = rename_used_task_ids(runner, &mut plan.tasks).await;
    let mut gates = workflow.enforce(&plan_goal, &mut plan.tasks);
    renamed.extend(rename_used_task_ids(runner, &mut plan.tasks).await);
    for (old, new) in renamed {
        gates.push(format!(
            "· id `{old}` ya existía en el repo: se usa `{new}`"
        ));
    }
    gates.extend(role_notes);
    let (listed, uncovered) = uncovered_goal_items(goal, &plan.tasks);
    if !uncovered.is_empty() {
        gates.push(format!(
            "⚠ el objetivo enumera {listed} tareas y {} parecen no tener subtarea en el plan; revíselo antes de ejecutar:",
            uncovered.len()
        ));
        for item in uncovered {
            gates.push(format!("    – {item}"));
        }
    }
    ensure_acyclic(&plan.tasks)?;
    hydrate_agent_instructions(&mut plan, &project_agents);
    let guided = workflow.apply_frontend_guidance(&mut plan.tasks, &project_agents);
    if !guided.is_empty() {
        gates.push(format!(
            "· guía Chrome Modern Web Guidance agregada a: {}",
            guided.join(", ")
        ));
    }

    let saved_path = save_plan_file(repo_root, &plan).await?;
    Ok(OrchestratedPlan {
        plan,
        path: saved_path,
        workflow: workflow.describe(),
        gates,
    })
}

/// Builds the structured prompt teaching the Architect LLM which custom project agents exist.
pub fn build_planner_prompt(goal: &str, project_agents: &[ProjectAgent]) -> String {
    build_planner_prompt_with_rules(goal, project_agents, "")
}

/// Igual que `build_planner_prompt`, con las reglas del flujo de trabajo del proyecto.
pub fn build_planner_prompt_with_rules(
    goal: &str,
    project_agents: &[ProjectAgent],
    workflow_rules: &str,
) -> String {
    let agents_section = if project_agents.is_empty() {
        "No hay agentes personalizados configurados en el proyecto. Usa los roles estándar (`architect`, `explorer`, `implementer`, `debugger`, `tester`, `reviewer`, `docs`) y deja `agent_name` en `null`.".to_string()
    } else {
        let mut s = String::from(
            "Agentes especializados disponibles en este proyecto (usa SOLO los relevantes para este objetivo y escribe su `name` exacto en `agent_name`):\n",
        );
        for a in project_agents {
            let desc: String = a.description.chars().take(220).collect();
            s.push_str(&format!("- `{}`: {}\n", a.name, desc));
        }
        s
    };

    let workflow_section = if workflow_rules.trim().is_empty() {
        String::new()
    } else {
        format!(
            "Flujo de trabajo del proyecto (OBLIGATORIO; respeta el orden y qué agente hace cada cosa):\n{}\n\n",
            workflow_rules.trim()
        )
    };
    let roles = PLANNER_ROLES
        .iter()
        .map(|r| format!("`{r}`"))
        .collect::<Vec<_>>()
        .join(", ");
    format!(
        "Eres el Planificador Multi-Agente de Vaimaca CLI.\n\
         NO edites ningún archivo ni ejecutes cambios. Tu ÚNICA tarea es descomponer el objetivo del usuario en un DAG de subtareas independientes y paralelizables asignadas a los agentes adecuados.\n\n\
         Objetivo del usuario:\n{goal}\n\n\
         {agents_section}\n\
         {workflow_section}\
         Reglas estrictas:\n\
         1. Si el objetivo enumera tareas explícitas (lista numerada o con viñetas), cada una debe tener su propia subtarea: no omitas ni fusiones ninguna sin decirlo en su `goal`. Si no enumera nada, divide en entre 2 y 8 subtareas concretas (o 1 si es indivisible). Las tareas independientes deben tener `depends_on: []` y `owned_paths` disjuntos para correr en paralelo sin conflictos de merge.\n\
         2. Usa `depends_on` cuando una subtarea dependa del resultado de otra (ej. migración SQL antes de backend; backend+frontend antes de review/docs).\n\
         3. Cada `id` debe ser corto en kebab-case (ej. `db-roles`, `backend-roles`, `frontend-roles`, `review-final`).\n\
         4. `role` debe ser exactamente uno de: {roles}. No inventes otros (p. ej. `researcher` es `explorer`).\n\
         5. Marca `complexity` en cada subtarea: `low` (docs, tests simples, búsquedas, resúmenes), `medium` (cambios acotados) o `high` (diseño, seguridad, refactors grandes). Vaimaca la usa para mandar lo simple a cuentas gratis y lo complejo a las suscripciones pro.\n\
         6. Responde ÚNICAMENTE con un objeto JSON válido con esta estructura exacta (sin texto adicional):\n\
         {{\n\
           \"goal\": \"{goal}\",\n\
           \"tasks\": [\n\
             {{\n\
               \"id\": \"subtarea-1\",\n\
               \"title\": \"Título corto\",\n\
               \"goal\": \"Instrucción completa y autocontenida para este agente\",\n\
               \"role\": \"implementer\",\n\
               \"agent_name\": \"nombre-del-agente-o-null\",\n\
               \"depends_on\": [],\n\
               \"owned_paths\": [\"ruta/del/modulo/**\"],\n\
               \"acceptance_criteria\": [\"criterio verificable\"],\n\
               \"complexity\": \"medium\"\n\
             }}\n\
           ]\n\
         }}"
    )
}

/// Parses and validates the JSON DAG returned by the planner LLM.
pub fn parse_planned_dag(
    fallback_goal: &str,
    base_branch: &str,
    raw_output: &str,
) -> Result<DagPlanFile> {
    parse_planned_dag_with_notes(fallback_goal, base_branch, raw_output).map(|(p, _)| p)
}

/// Como [`parse_planned_dag`], devolviendo además los avisos de roles reinterpretados.
pub fn parse_planned_dag_with_notes(
    fallback_goal: &str,
    base_branch: &str,
    raw_output: &str,
) -> Result<(DagPlanFile, Vec<String>)> {
    let mut notes = Vec::new();
    let json_slice = extract_json_object(raw_output.trim()).ok_or_else(|| {
        anyhow!("no se encontró un objeto JSON válido en la salida del planificador")
    })?;
    let raw: RawPlannedDag = serde_json::from_str(json_slice)
        .map_err(|e| anyhow!("JSON del planificador inválido: {e}"))?;

    if raw.tasks.is_empty() {
        bail!("el planificador devolvió una lista vacía de tareas");
    }

    let mut seen_ids = BTreeSet::new();
    let mut tasks = Vec::with_capacity(raw.tasks.len());

    for t in raw.tasks {
        let clean_id = sanitize_task_id(&t.id);
        if clean_id.is_empty() || !seen_ids.insert(clean_id.clone()) {
            bail!("ID de tarea inválido o duplicado en el plan: '{}'", t.id);
        }
        let (role, reinterpreted) = parse_role_lenient(t.role.as_deref());
        if let Some(orig) = reinterpreted {
            notes.push(format!(
                "· `{clean_id}`: rol `{orig}` no existe; se usa `{role}`"
            ));
        }
        tasks.push(TaskSpec {
            id: clean_id,
            title: t.title,
            goal: t.goal,
            role,
            depends_on: t
                .depends_on
                .into_iter()
                .map(|d| sanitize_task_id(&d))
                .collect(),
            owned_paths: t.owned_paths,
            acceptance_criteria: t.acceptance_criteria,
            estimated_context_tokens: 32_000,
            agent_name: t.agent_name.filter(|s| !s.trim().is_empty()),
            agent_instructions: None,
            complexity: t.complexity,
            plan_goal: None,
            ..Default::default()
        });
    }

    // Validate every dependency points to an existing task and there are no cycles.
    for t in &tasks {
        for dep in &t.depends_on {
            if !seen_ids.contains(dep) {
                bail!(
                    "la tarea '{}' depende de '{}' que no existe en el plan",
                    t.id,
                    dep
                );
            }
        }
    }
    ensure_acyclic(&tasks)?;

    Ok((
        DagPlanFile {
            goal: raw.goal.unwrap_or_else(|| fallback_goal.to_string()),
            base_branch: Some(base_branch.to_string()),
            tasks,
        },
        notes,
    ))
}

/// Injects each matching project agent's Markdown system prompt into its `TaskSpec`.
pub fn hydrate_agent_instructions(plan: &mut DagPlanFile, project_agents: &[ProjectAgent]) {
    let by_name: BTreeMap<String, &ProjectAgent> = project_agents
        .iter()
        .map(|a| (a.name.to_ascii_lowercase(), a))
        .collect();

    for task in &mut plan.tasks {
        if let Some(name) = &task.agent_name {
            if let Some(agent) = by_name.get(&name.to_ascii_lowercase()) {
                task.agent_name = Some(agent.name.clone());
                task.agent_instructions = Some(agent.system_prompt.clone());
            }
        }
    }
}

async fn save_plan_file(repo_root: &Path, plan: &DagPlanFile) -> Result<PathBuf> {
    let dir = repo_root.join(".vaimaca").join("plans");
    tokio::fs::create_dir_all(&dir).await?;
    let path = dir.join(format!("plan-{}.toml", Utc::now().format("%Y%m%d-%H%M%S")));
    let serialized = toml::to_string_pretty(plan)?;
    tokio::fs::write(&path, serialized).await?;
    Ok(path)
}

fn sanitize_task_id(raw: &str) -> String {
    raw.trim()
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .collect::<String>()
        .trim_matches('-')
        .to_string()
}

fn extract_json_object(s: &str) -> Option<&str> {
    let start = s.find('{')?;
    let end = s.rfind('}')?;
    if end >= start {
        Some(&s[start..=end])
    } else {
        None
    }
}

fn ensure_acyclic(tasks: &[TaskSpec]) -> Result<()> {
    let mut indegree: BTreeMap<&str, usize> = BTreeMap::new();
    let mut dependents: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    for t in tasks {
        indegree.insert(t.id.as_str(), t.depends_on.len());
        for d in &t.depends_on {
            dependents
                .entry(d.as_str())
                .or_default()
                .push(t.id.as_str());
        }
    }

    let mut queue: Vec<&str> = indegree
        .iter()
        .filter(|(_, &deg)| deg == 0)
        .map(|(&id, _)| id)
        .collect();
    let mut visited = 0usize;

    while let Some(node) = queue.pop() {
        visited += 1;
        if let Some(children) = dependents.get(node) {
            for &ch in children {
                if let Some(deg) = indegree.get_mut(ch) {
                    *deg -= 1;
                    if *deg == 0 {
                        queue.push(ch);
                    }
                }
            }
        }
    }

    if visited != tasks.len() {
        bail!("el plan DAG contiene un ciclo de dependencias");
    }
    Ok(())
}

/// Extracts the original user goal from a persisted `plan-*` task's planner prompt
/// so retrying a failed Swarm plan relaunches the Swarm cleanly instead of running the raw prompt.
pub fn extract_swarm_goal_from_planner_prompt(prompt: &str) -> Option<String> {
    const START: &str = "Objetivo del usuario:\n";
    let rest = prompt.split_once(START)?.1;
    let end = rest
        .find("\n\nAgentes especializados")
        .or_else(|| rest.find("\n\nNo hay agentes personalizados"))
        .unwrap_or(rest.len());
    let goal = rest[..end].trim();
    if goal.is_empty() {
        None
    } else {
        Some(goal.to_string())
    }
}

fn branch_exists(repo: &Path, task_id: &str) -> bool {
    std::process::Command::new("git")
        .args([
            "show-ref",
            "--verify",
            "--quiet",
            &format!("refs/heads/vaimaca/{task_id}"),
        ])
        .current_dir(repo)
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

/// Renombra los ids del plan que ya existen en este repo (registro o rama `vaimaca/<id>`) para no
/// reutilizar la rama ni el estado de otra tarea. Actualiza las dependencias.
pub async fn rename_used_task_ids(
    runner: &TaskRunner,
    tasks: &mut [TaskSpec],
) -> Vec<(String, String)> {
    let repo = runner.git().repo_root().to_path_buf();
    let mut taken: std::collections::BTreeSet<String> =
        tasks.iter().map(|t| t.id.clone()).collect();
    let mut renamed = Vec::new();
    for t in tasks.iter() {
        let prev = runner.store().load_run(&t.id).await.ok().flatten();
        // Un id descartado (sin rama ni worktree) queda libre: se borra su registro viejo y se
        // reusa, en vez de terminar en `gate-final-2` (VM-010).
        if let Some(p) = &prev {
            if p.task.status == vaimaca_protocol::TaskStatus::Cancelled
                && !branch_exists(&repo, &t.id)
                && runner
                    .store()
                    .sqlite()
                    .claim_holder(&t.id)
                    .ok()
                    .flatten()
                    .is_none()
            {
                let _ = runner.store().sqlite().delete_run(&t.id);
                continue;
            }
        }
        let used = prev.is_some() || branch_exists(&repo, &t.id);
        if !used {
            continue;
        }
        let mut n = 2;
        let candidate = loop {
            let c = format!("{}-{n}", t.id);
            let busy = taken.contains(&c)
                || runner.store().load_run(&c).await.ok().flatten().is_some()
                || branch_exists(&repo, &c);
            if !busy {
                break c;
            }
            n += 1;
        };
        taken.insert(candidate.clone());
        renamed.push((t.id.clone(), candidate));
    }
    for (old, new) in &renamed {
        for t in tasks.iter_mut() {
            if &t.id == old {
                t.id = new.clone();
            }
            for d in t.depends_on.iter_mut() {
                if d == old {
                    *d = new.clone();
                }
            }
        }
    }
    renamed
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_fenced_plan_and_hydrates_project_agents() {
        let raw = "Aquí tienes el plan:\n```json\n{\n  \"goal\": \"Roles y permisos\",\n  \"tasks\": [\n    {\"id\": \"db-roles\", \"title\": \"SQL\", \"goal\": \"Crear tabla roles\", \"role\": \"implementer\", \"agent_name\": \"acme-db-migration\", \"depends_on\": [], \"owned_paths\": [\"sql/**\"]},\n    {\"id\": \"api-roles\", \"title\": \"API\", \"goal\": \"Endpoints\", \"role\": \"implementer\", \"agent_name\": \"acme-backend\", \"depends_on\": [\"db-roles\"], \"owned_paths\": [\"backend/**\"]}\n  ]\n}\n```";
        let mut plan = parse_planned_dag("fallback", "main", raw).unwrap();
        let agents = vec![
            ProjectAgent {
                name: "acme-db-migration".into(),
                description: "SQL".into(),
                model_hint: None,
                tools: vec![],
                source_path: ".claude/agents/acme-db-migration.md".into(),
                system_prompt: "Eres especialista en SQL MySQL.".into(),
            },
            ProjectAgent {
                name: "acme-backend".into(),
                description: "Backend".into(),
                model_hint: None,
                tools: vec![],
                source_path: ".claude/agents/acme-backend.md".into(),
                system_prompt: "Eres especialista en Spring Boot.".into(),
            },
        ];

        hydrate_agent_instructions(&mut plan, &agents);
        assert_eq!(plan.tasks.len(), 2);
        assert_eq!(
            plan.tasks[0].agent_instructions.as_deref(),
            Some("Eres especialista en SQL MySQL.")
        );
        assert_eq!(plan.tasks[1].depends_on, vec!["db-roles"]);
    }

    #[test]
    fn invented_roles_are_mapped_instead_of_aborting_the_plan() {
        let raw = r#"{"tasks":[{"id":"a","title":"Investigar","goal":"x","role":"researcher"},{"id":"b","title":"B","goal":"y","role":"reviewer"}]}"#;
        let (plan, notes) = parse_planned_dag_with_notes("g", "main", raw).unwrap();
        assert_eq!(plan.tasks[0].role, AgentRole::Explorer);
        assert_eq!(plan.tasks[1].role, AgentRole::Reviewer);
        assert_eq!(notes.len(), 1, "{notes:?}");
        assert!(notes[0].contains("researcher"));
    }

    #[test]
    fn warns_when_enumerated_goal_items_are_missing_from_the_plan() {
        let goal = "Convergencia fase 1:\n1. Higiene de logs sensibles\n2. Configuración SMTP saliente\n3. Límite de intentos de login\n4. URLs firmadas para adjuntos";
        let mk = |id: &str, title: &str| TaskSpec {
            id: id.into(),
            title: title.into(),
            goal: title.into(),
            ..Default::default()
        };
        let tasks = vec![
            mk("logs", "Higiene de logs sensibles"),
            mk("smtp", "Configuración SMTP saliente"),
        ];
        let (n, missing) = uncovered_goal_items(goal, &tasks);
        assert_eq!(n, 4);
        assert_eq!(missing.len(), 2, "{missing:?}");
        assert!(missing[0].contains("login") && missing[1].contains("URLs"));
    }

    #[test]
    fn rejects_cyclic_dag_plan() {
        let raw = r#"{"tasks":[{"id":"a","title":"A","goal":"A","depends_on":["b"]},{"id":"b","title":"B","goal":"B","depends_on":["a"]}]}"#;
        assert!(parse_planned_dag("g", "main", raw).is_err());
    }

    #[test]
    fn extracts_original_goal_from_planner_prompt() {
        let prompt = build_planner_prompt("Implementar permisos multi-rol", &[]);
        assert_eq!(
            extract_swarm_goal_from_planner_prompt(&prompt).as_deref(),
            Some("Implementar permisos multi-rol")
        );
    }
}
