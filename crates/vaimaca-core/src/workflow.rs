//! Flujo de trabajo entre agentes que el orquestador impone sobre cada plan.
//!
//! Fuentes, en orden de prioridad:
//! 1. `.vaimaca/workflow.toml` (explícito);
//! 2. los documentos del proyecto (`AGENTS.md`, `CLAUDE.md`, `DEVELOPMENT_WORKFLOW.md`, ...) más
//!    los agentes de `.claude/agents/`: se detectan diseñador, revisor y gate final;
//! 3. un flujo por defecto (orquestador-trabajadores): diseñar si cruza componentes →
//!    implementar en paralelo por rutas disjuntas → revisar con otro proveedor.
//!
//! El planificador LLM recibe las reglas como texto, pero las compuertas (diseño previo,
//! revisión de cada entrega, gate final) se aplican aquí de forma determinista: no dependen de
//! que el modelo las respete.

use crate::agents::ProjectAgent;
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::path::Path;
use vaimaca_protocol::{AgentRole, Complexity, TaskSpec};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "kebab-case")]
pub enum DesignFirst {
    Always,
    #[default]
    CrossComponent,
    Never,
}

/// Contenido de `.vaimaca/workflow.toml`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct WorkflowFile {
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub design_agent: Option<String>,
    #[serde(default)]
    pub review_agent: Option<String>,
    #[serde(default)]
    pub final_gate_agent: Option<String>,
    #[serde(default = "default_true")]
    pub review_every_implementation: bool,
    #[serde(default)]
    pub design_first: DesignFirst,
    /// Reglas en texto libre que se pasan al planificador.
    #[serde(default)]
    pub rules: Option<String>,
    /// Guía obligatoria para tareas de HTML/CSS/JS de cliente (URL). Vacío la desactiva.
    #[serde(default)]
    pub frontend_guidance: Option<String>,
}

/// Guía web moderna de Chrome: referencia por defecto para toda tarea de frontend.
pub const DEFAULT_FRONTEND_GUIDANCE: &str =
    "https://developer.chrome.com/docs/modern-web-guidance?hl=es-419";

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WorkflowSource {
    File(String),
    ProjectDocs(Vec<String>),
    Default,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Workflow {
    pub source: WorkflowSource,
    pub design_agent: Option<String>,
    pub review_agent: Option<String>,
    pub final_gate_agent: Option<String>,
    pub review_every_implementation: bool,
    pub design_first: DesignFirst,
    /// Reglas para el prompt del planificador.
    pub rules_text: String,
    /// URL de la guía de frontend que se inyecta en las tareas web (None = desactivada).
    pub frontend_guidance: Option<String>,
}

const DOC_FILES: &[&str] = &[
    "AGENTS.md",
    "CLAUDE.md",
    ".claude/CLAUDE.md",
    "DEVELOPMENT_WORKFLOW.md",
    "CONTRIBUTING.md",
];
const MAX_DOC_CHARS: usize = 6_000;

const DEFAULT_RULES: &str = "Flujo por defecto de Vaimaca (orquestador-trabajadores):\n\
1. Si el objetivo cruza componentes o no está claro, primero una tarea de diseño/exploración (rol architect o explorer) que deje el contrato en el Blackboard.\n\
2. Implementación en paralelo: una subtarea por componente, con `owned_paths` disjuntos.\n\
3. Pruebas (rol tester) de lo implementado cuando haya comandos de verificación.\n\
4. Revisión (rol reviewer) por un proveedor distinto antes de integrar.\n\
5. Documentación al final solo si el objetivo la pide.";

impl Workflow {
    pub fn load(repo_root: &Path, agents: &[ProjectAgent]) -> Self {
        let explicit = repo_root.join(".vaimaca").join("workflow.toml");
        if let Ok(raw) = std::fs::read_to_string(&explicit) {
            if let Ok(file) = toml::from_str::<WorkflowFile>(&raw) {
                let mut rules = String::new();
                if let Some(n) = &file.name {
                    rules.push_str(&format!(
                        "Flujo `{n}` definido en .vaimaca/workflow.toml.\n"
                    ));
                }
                if let Some(r) = &file.rules {
                    rules.push_str(r.trim());
                    rules.push('\n');
                }
                return Self {
                    source: WorkflowSource::File(explicit.display().to_string()),
                    design_agent: file.design_agent.or_else(|| find_design(agents)),
                    review_agent: file.review_agent.or_else(|| find_review(agents)),
                    final_gate_agent: file.final_gate_agent,
                    review_every_implementation: file.review_every_implementation,
                    design_first: file.design_first,
                    rules_text: rules,
                    frontend_guidance: match file.frontend_guidance {
                        Some(u) if u.trim().is_empty() => None,
                        Some(u) => Some(u),
                        None => Some(DEFAULT_FRONTEND_GUIDANCE.to_string()),
                    },
                }
                .with_agent_summary();
            }
        }

        let mut docs = Vec::new();
        let mut rules = String::new();
        for f in DOC_FILES {
            let p = repo_root.join(f);
            if let Ok(text) = std::fs::read_to_string(&p) {
                let excerpt: String = text.chars().take(MAX_DOC_CHARS).collect();
                rules.push_str(&format!("### {f}\n{}\n\n", excerpt.trim()));
                docs.push(f.to_string());
            }
        }

        let design_agent = find_design(agents);
        let review_agent = find_review(agents);
        let final_gate_agent = find_final_gate(agents);
        if docs.is_empty() && agents.is_empty() {
            return Self {
                source: WorkflowSource::Default,
                design_agent: None,
                review_agent: None,
                final_gate_agent: None,
                review_every_implementation: false,
                design_first: DesignFirst::CrossComponent,
                rules_text: DEFAULT_RULES.to_string(),
                frontend_guidance: Some(DEFAULT_FRONTEND_GUIDANCE.to_string()),
            };
        }
        if docs.is_empty() {
            rules.push_str(DEFAULT_RULES);
        }
        Self {
            source: if docs.is_empty() {
                WorkflowSource::Default
            } else {
                WorkflowSource::ProjectDocs(docs)
            },
            design_agent,
            // Con un revisor propio en el proyecto, cada entrega pasa por él.
            review_every_implementation: review_agent.is_some(),
            review_agent,
            final_gate_agent,
            design_first: DesignFirst::CrossComponent,
            rules_text: rules,
            frontend_guidance: Some(DEFAULT_FRONTEND_GUIDANCE.to_string()),
        }
        .with_agent_summary()
    }

    fn with_agent_summary(mut self) -> Self {
        let mut s = String::from("Compuertas que Vaimaca aplicará siempre:\n");
        match (&self.design_agent, self.design_first) {
            (_, DesignFirst::Never) => {}
            (Some(a), d) => s.push_str(&format!(
                "- Diseño previo con `{a}` ({}).\n",
                if d == DesignFirst::Always {
                    "siempre"
                } else {
                    "si cruza componentes"
                }
            )),
            (None, _) => s.push_str("- Diseño previo (rol architect) si cruza componentes.\n"),
        }
        match (&self.review_agent, self.review_every_implementation) {
            (Some(a), true) => s.push_str(&format!(
                "- Cada entrega de implementación pasa por `{a}` antes de integrarse.\n"
            )),
            _ => s.push_str("- Revisión final (rol reviewer) de lo implementado.\n"),
        }
        if let Some(g) = &self.final_gate_agent {
            s.push_str(&format!(
                "- Gate final con `{g}` antes de dar el plan por terminado.\n"
            ));
        }
        if let Some(u) = &self.frontend_guidance {
            s.push_str(&format!(
                "- Toda tarea de HTML/CSS/JS de cliente sigue Chrome Modern Web Guidance ({u}).\n"
            ));
        }
        self.rules_text = format!("{}\n{}", s, self.rules_text);
        self
    }

    pub fn describe(&self) -> String {
        let src = match &self.source {
            WorkflowSource::File(p) => format!("archivo {p}"),
            WorkflowSource::ProjectDocs(d) => format!("documentos del proyecto ({})", d.join(", ")),
            WorkflowSource::Default => "flujo por defecto de Vaimaca".to_string(),
        };
        format!(
            "Flujo: {src}\n  diseño: {} ({:?})\n  revisión: {}{}\n  gate final: {}\n  guía frontend: {}",
            self.design_agent.as_deref().unwrap_or("rol architect"),
            self.design_first,
            self.review_agent.as_deref().unwrap_or("rol reviewer"),
            if self.review_every_implementation {
                " · cada entrega"
            } else {
                " · al final"
            },
            self.final_gate_agent.as_deref().unwrap_or("-"),
            self.frontend_guidance.as_deref().unwrap_or("desactivada")
        )
    }

    /// Impone las compuertas sobre el plan. Devuelve qué agregó, para mostrarlo al usuario.
    pub fn enforce(&self, goal: &str, tasks: &mut Vec<TaskSpec>) -> Vec<String> {
        let mut notes = Vec::new();
        if tasks.is_empty() {
            return notes;
        }
        let mut used_ids: BTreeSet<String> = tasks.iter().map(|t| t.id.clone()).collect();
        let fresh = |base: &str, used: &mut BTreeSet<String>| {
            let mut id = base.to_string();
            let mut n = 2;
            while used.contains(&id) {
                id = format!("{base}-{n}");
                n += 1;
            }
            used.insert(id.clone());
            id
        };

        // 1. Diseño previo.
        let has_design = tasks.iter().any(|t| {
            t.role == AgentRole::Architect
                || (self.design_agent.is_some() && t.agent_name == self.design_agent)
        });
        let impl_count = tasks.iter().filter(|t| is_implementation(t, self)).count();
        let need_design = match self.design_first {
            DesignFirst::Never => false,
            DesignFirst::Always => true,
            DesignFirst::CrossComponent => impl_count >= 2 && touches_multiple_components(tasks),
        };
        if need_design && !has_design {
            let id = fresh("diseno", &mut used_ids);
            for t in tasks.iter_mut().filter(|t| t.depends_on.is_empty()) {
                t.depends_on.push(id.clone());
            }
            tasks.insert(
                0,
                TaskSpec {
                    id: id.clone(),
                    title: "Diseño y contrato entre componentes".into(),
                    goal: format!(
                        "Antes de implementar, diseña la solución para el objetivo: {goal}\n\
                         Define el contrato entre componentes (APIs, datos, eventos), los riesgos y el orden. \
                         Publica el contrato en el Blackboard (`vaimaca_board_post`) para los demás agentes. \
                         No implementes código de producción."
                    ),
                    role: AgentRole::Architect,
                    agent_name: self.design_agent.clone(),
                    complexity: Some(Complexity::High),
                    acceptance_criteria: vec!["Contrato publicado en el Blackboard".into()],
                    ..Default::default()
                },
            );
            notes.push(format!(
                "+ `{id}`: diseño previo ({}) porque el plan cruza componentes",
                self.design_agent.as_deref().unwrap_or("rol architect")
            ));
        }

        // 2. Revisión de cada entrega (o una revisión final).
        let is_review = |t: &TaskSpec| {
            t.role == AgentRole::Reviewer
                || (self.review_agent.is_some() && t.agent_name == self.review_agent)
                || (self.final_gate_agent.is_some() && t.agent_name == self.final_gate_agent)
        };
        let impl_ids: Vec<String> = tasks
            .iter()
            .filter(|t| is_implementation(t, self))
            .map(|t| t.id.clone())
            .collect();
        if self.review_every_implementation && self.review_agent.is_some() {
            for iid in &impl_ids {
                let reviewed = tasks
                    .iter()
                    .any(|t| is_review(t) && t.depends_on.len() == 1 && &t.depends_on[0] == iid);
                if reviewed {
                    continue;
                }
                let (title, criteria) = tasks
                    .iter()
                    .find(|t| &t.id == iid)
                    .map(|t| (t.title.clone(), t.acceptance_criteria.clone()))
                    .unwrap_or_default();
                let rid = fresh(&format!("{iid}-revision"), &mut used_ids);
                // Lo que dependía de la entrega pasa a depender de su revisión.
                for t in tasks.iter_mut() {
                    if t.depends_on.contains(iid) {
                        t.depends_on.push(rid.clone());
                    }
                }
                tasks.push(TaskSpec {
                    id: rid.clone(),
                    title: format!("Revisión de {iid}"),
                    goal: format!(
                        "Revisión adversarial de solo lectura de la entrega `{iid}` ({title}), ya integrada \
                         en la rama base (merge de `vaimaca/{iid}`; use `git log` y `git show`). Contraste con \
                         el objetivo del plan ({goal}) y con estos criterios: {}. Emita hallazgos \
                         BLOQUEANTE/ALTO/MEDIO/BAJO con evidencia `archivo:línea` y un veredicto.",
                        if criteria.is_empty() { "(sin criterios declarados)".to_string() } else { criteria.join("; ") }
                    ),
                    role: AgentRole::Reviewer,
                    depends_on: vec![iid.clone()],
                    agent_name: self.review_agent.clone(),
                    complexity: Some(Complexity::Medium),
                    ..Default::default()
                });
                notes.push(format!(
                    "+ `{rid}`: revisión de `{iid}` con {}",
                    self.review_agent.as_deref().unwrap_or("rol reviewer")
                ));
            }
        } else if !impl_ids.is_empty() && !tasks.iter().any(is_review) {
            let rid = fresh("revision-final", &mut used_ids);
            tasks.push(TaskSpec {
                id: rid.clone(),
                title: "Revisión final de lo implementado".into(),
                goal: format!(
                    "Revise de solo lectura todo lo implementado en este plan ({}), ya integrado en la rama \
                     base, contra el objetivo: {goal}. Emita hallazgos priorizados y un veredicto.",
                    impl_ids.join(", ")
                ),
                role: AgentRole::Reviewer,
                depends_on: impl_ids.clone(),
                complexity: Some(Complexity::Medium),
                ..Default::default()
            });
            notes.push(format!(
                "+ `{rid}`: revisión final (rol reviewer, otro proveedor)"
            ));
        }

        // 3. Gate final.
        if let Some(gate) = &self.final_gate_agent {
            let has_gate = tasks
                .iter()
                .any(|t| t.agent_name.as_deref() == Some(gate.as_str()));
            if !has_gate {
                let leaves: Vec<String> = tasks
                    .iter()
                    .filter(|t| !tasks.iter().any(|o| o.depends_on.contains(&t.id)))
                    .map(|t| t.id.clone())
                    .collect();
                let gid = fresh("gate-final", &mut used_ids);
                tasks.push(TaskSpec {
                    id: gid.clone(),
                    title: "Gate final antes de integrar".into(),
                    goal: format!(
                        "Gate final del plan ({goal}): verifique de solo lectura que todo lo integrado cumple \
                         las reglas del proyecto y los criterios del plan. Responda APROBADO o lista de bloqueos."
                    ),
                    role: AgentRole::Reviewer,
                    depends_on: leaves,
                    agent_name: Some(gate.clone()),
                    complexity: Some(Complexity::Medium),
                    ..Default::default()
                });
                notes.push(format!("+ `{gid}`: gate final con `{gate}`"));
            }
        }
        notes
    }

    /// Inyecta la guía de frontend en las tareas que tocan HTML/CSS/JS de cliente, salvo que el
    /// agente ya la traiga. Se llama después de cargar las instrucciones de los agentes.
    /// Devuelve los ids a los que se agregó.
    pub fn apply_frontend_guidance(
        &self,
        tasks: &mut [TaskSpec],
        agents: &[ProjectAgent],
    ) -> Vec<String> {
        let Some(url) = &self.frontend_guidance else {
            return Vec::new();
        };
        let mut applied = Vec::new();
        for t in tasks.iter_mut() {
            if !is_frontend_task(t, agents) {
                continue;
            }
            let already = t
                .agent_instructions
                .as_deref()
                .is_some_and(|i| i.contains("modern-web-guidance"))
                || t.goal.contains("modern-web-guidance");
            if already {
                continue;
            }
            t.goal.push_str(&format!(
                "\n\nReferencia obligatoria para HTML/CSS/JS de cliente: Chrome Modern Web Guidance ({url}). \
                 Si tiene el skill `modern-web-guidance`, úselo (search del caso de uso → retrieve de la guía); \
                 si no, consulte esa página. Objetivo de compatibilidad: Baseline \"Widely available\", adaptado \
                 al framework del proyecto. Al final del informe, una sección \"Modern Web Guidance\" con las guías \
                 aplicadas; si no pudo consultarla, dígalo y no invente guías."
            ));
            applied.push(t.id.clone());
        }
        applied
    }

    /// Plantilla de `.vaimaca/workflow.toml` a partir de lo detectado.
    pub fn to_file(&self) -> WorkflowFile {
        WorkflowFile {
            name: Some("flujo del proyecto".into()),
            design_agent: self.design_agent.clone(),
            review_agent: self.review_agent.clone(),
            final_gate_agent: self.final_gate_agent.clone(),
            review_every_implementation: self.review_every_implementation,
            design_first: self.design_first,
            rules: None,
            frontend_guidance: self.frontend_guidance.clone(),
        }
    }
}

fn is_implementation(t: &TaskSpec, wf: &Workflow) -> bool {
    let gate_like = t.agent_name.is_some()
        && (t.agent_name == wf.review_agent || t.agent_name == wf.final_gate_agent);
    matches!(t.role, AgentRole::Implementer | AgentRole::Debugger) && !gate_like
}

/// Tarea de frontend: rutas web/UI, extensiones de cliente o un agente de frontend.
fn is_frontend_task(t: &TaskSpec, agents: &[ProjectAgent]) -> bool {
    if matches!(t.role, AgentRole::Reviewer | AgentRole::HandoffSummarizer) {
        return false;
    }
    const PATH_HINTS: &[&str] = &[
        "frontend",
        "/web",
        "web/",
        "/ui",
        "ui/",
        "client",
        "components",
        "pages",
        "/app/",
        "tienda",
        ".tsx",
        ".jsx",
        ".css",
        ".scss",
        ".html",
        ".vue",
        ".svelte",
    ];
    let by_path = t.owned_paths.iter().any(|p| {
        let p = p.to_lowercase();
        PATH_HINTS.iter().any(|h| p.contains(h))
    });
    let by_agent = t.agent_name.as_deref().is_some_and(|name| {
        let n = name.to_lowercase();
        n.contains("frontend")
            || n.contains("web")
            || n.contains("-ui")
            || agents.iter().any(|a| {
                a.name == name && {
                    let d = a.description.to_lowercase();
                    d.contains("frontend")
                        || d.contains("react")
                        || d.contains("next.js")
                        || d.contains("css")
                        || d.contains("html")
                }
            })
    });
    by_path || by_agent
}

fn top_component(path: &str) -> String {
    let p = path.trim_start_matches("./");
    let parts: Vec<&str> = p
        .split('/')
        .filter(|s| !s.is_empty() && *s != "**")
        .collect();
    // Dos niveles distinguen p. ej. `acme/dashboard/backend` de `acme/dashboard/frontend`.
    parts.iter().take(3).cloned().collect::<Vec<_>>().join("/")
}

fn touches_multiple_components(tasks: &[TaskSpec]) -> bool {
    let comps: BTreeSet<String> = tasks
        .iter()
        .flat_map(|t| t.owned_paths.iter().map(|p| top_component(p)))
        .filter(|c| !c.is_empty())
        .collect();
    comps.len() >= 2
}

fn name_or_desc(a: &ProjectAgent) -> String {
    format!("{} {}", a.name, a.description).to_lowercase()
}

fn find_design(agents: &[ProjectAgent]) -> Option<String> {
    agents
        .iter()
        .find(|a| {
            let n = a.name.to_lowercase();
            n.contains("architect") || n.contains("arquitect")
        })
        .map(|a| a.name.clone())
}

fn find_review(agents: &[ProjectAgent]) -> Option<String> {
    let adversarial = agents.iter().find(|a| {
        let s = name_or_desc(a);
        a.name.to_lowercase().contains("abogado")
            || a.name.to_lowercase().contains("devil")
            || s.contains("adversarial")
    });
    adversarial
        .or_else(|| {
            agents.iter().find(|a| {
                let n = a.name.to_lowercase();
                (n.contains("review") || n.contains("revis")) && !n.contains("release")
            })
        })
        .map(|a| a.name.clone())
}

fn find_final_gate(agents: &[ProjectAgent]) -> Option<String> {
    agents
        .iter()
        .find(|a| {
            let n = a.name.to_lowercase();
            n.contains("release") && (n.contains("review") || n.contains("gate"))
        })
        .map(|a| a.name.clone())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn agent(name: &str, desc: &str) -> ProjectAgent {
        ProjectAgent {
            name: name.into(),
            description: desc.into(),
            model_hint: None,
            tools: vec![],
            source_path: String::new(),
            system_prompt: String::new(),
        }
    }

    fn task(id: &str, role: AgentRole, deps: &[&str], paths: &[&str]) -> TaskSpec {
        TaskSpec {
            id: id.into(),
            title: id.into(),
            goal: id.into(),
            role,
            depends_on: deps.iter().map(|d| d.to_string()).collect(),
            owned_paths: paths.iter().map(|p| p.to_string()).collect(),
            ..Default::default()
        }
    }

    fn acme_agents() -> Vec<ProjectAgent> {
        vec![
            agent("acme-architect", "Arquitecto"),
            agent("acme-backend", "Spring Boot"),
            agent("acme-frontend", "React"),
            agent(
                "acme-abogado-del-diablo",
                "Revisor adversarial de solo lectura",
            ),
            agent("acme-release-reviewer", "Gate antes de merge"),
        ]
    }

    #[test]
    fn detects_project_workflow_and_enforces_gates() {
        let dir = std::env::temp_dir().join(format!(
            "vaimaca-wf-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("AGENTS.md"),
            "Todo entregable pasa por acme-abogado-del-diablo.",
        )
        .unwrap();
        let wf = Workflow::load(&dir, &acme_agents());
        assert_eq!(
            wf.source,
            WorkflowSource::ProjectDocs(vec!["AGENTS.md".into()])
        );
        assert_eq!(wf.review_agent.as_deref(), Some("acme-abogado-del-diablo"));
        assert_eq!(wf.design_agent.as_deref(), Some("acme-architect"));
        assert_eq!(
            wf.final_gate_agent.as_deref(),
            Some("acme-release-reviewer")
        );
        assert!(wf.rules_text.contains("abogado"));

        let mut tasks = vec![
            task(
                "back",
                AgentRole::Implementer,
                &[],
                &["acme/dashboard/backend/**"],
            ),
            task(
                "front",
                AgentRole::Implementer,
                &[],
                &["acme/dashboard/frontend/**"],
            ),
            task("docs", AgentRole::Docs, &["back", "front"], &["docs/**"]),
        ];
        let notes = wf.enforce("roles", &mut tasks);
        let ids: Vec<&str> = tasks.iter().map(|t| t.id.as_str()).collect();
        assert!(ids.contains(&"diseno"));
        assert!(ids.contains(&"back-revision") && ids.contains(&"front-revision"));
        assert!(ids.contains(&"gate-final"));
        let back = tasks.iter().find(|t| t.id == "back").unwrap();
        assert_eq!(back.depends_on, vec!["diseno"]);
        let docs = tasks.iter().find(|t| t.id == "docs").unwrap();
        assert!(docs.depends_on.contains(&"back-revision".to_string()));
        let gate = tasks.iter().find(|t| t.id == "gate-final").unwrap();
        assert_eq!(gate.depends_on, vec!["docs"]);
        assert_eq!(notes.len(), 4);
        // Aplicarlo de nuevo no duplica compuertas.
        assert!(wf.enforce("roles", &mut tasks).is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn default_workflow_adds_single_final_review() {
        let dir = std::env::temp_dir().join("vaimaca-wf-empty-does-not-exist");
        let wf = Workflow::load(&dir, &[]);
        assert_eq!(wf.source, WorkflowSource::Default);
        let mut tasks = vec![task("api", AgentRole::Implementer, &[], &["api/**"])];
        let notes = wf.enforce("api", &mut tasks);
        assert_eq!(notes.len(), 1);
        assert_eq!(tasks.last().unwrap().id, "revision-final");
        assert_eq!(tasks.last().unwrap().depends_on, vec!["api"]);
    }

    #[test]
    fn explicit_workflow_file_wins() {
        let dir = std::env::temp_dir().join(format!(
            "vaimaca-wf-file-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(dir.join(".vaimaca")).unwrap();
        std::fs::write(
            dir.join(".vaimaca/workflow.toml"),
            "name = \"x\"\nreview_agent = \"mi-revisor\"\ndesign_first = \"never\"\n",
        )
        .unwrap();
        let wf = Workflow::load(&dir, &acme_agents());
        assert!(matches!(wf.source, WorkflowSource::File(_)));
        assert_eq!(wf.review_agent.as_deref(), Some("mi-revisor"));
        assert_eq!(wf.design_first, DesignFirst::Never);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn frontend_tasks_get_chrome_guidance_unless_agent_has_it() {
        let wf = Workflow::load(&std::env::temp_dir().join("vaimaca-wf-none"), &[]);
        let mut tasks = vec![
            task(
                "ui",
                AgentRole::Implementer,
                &[],
                &["acme/dashboard/frontend/**"],
            ),
            task(
                "api",
                AgentRole::Implementer,
                &[],
                &["acme/dashboard/backend/**"],
            ),
            task("front-agent", AgentRole::Implementer, &[], &[]),
        ];
        tasks[2].agent_name = Some("acme-frontend".into());
        tasks[2].agent_instructions =
            Some("skills: modern-web-guidance:modern-web-guidance".into());
        let applied = wf.apply_frontend_guidance(&mut tasks, &[]);
        assert_eq!(applied, vec!["ui"]);
        assert!(tasks[0]
            .goal
            .contains("developer.chrome.com/docs/modern-web-guidance"));
        assert!(!tasks[1].goal.contains("modern-web-guidance"));
        // Desactivable desde workflow.toml con frontend_guidance = "".
        let dir = std::env::temp_dir().join(format!("vaimaca-wf-off-{}", std::process::id()));
        std::fs::create_dir_all(dir.join(".vaimaca")).unwrap();
        std::fs::write(
            dir.join(".vaimaca/workflow.toml"),
            "frontend_guidance = \"\"\n",
        )
        .unwrap();
        assert!(Workflow::load(&dir, &[]).frontend_guidance.is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
