//! Swarm = el orquestador de Vaimaca. Lógica compartida por `vaimaca swarm` (terminal) y la
//! tecla `s` de la TUI: preparar el plan desde un objetivo o un documento, aplicar el flujo del
//! proyecto, mostrar una vista previa, ejecutar y sintetizar el resultado.

use crate::dag::DagPlanFile;
use crate::planner::plan_with_workflow;
use crate::runner::TaskRunner;
use anyhow::Result;
use chrono::Utc;
use std::path::{Path, PathBuf};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use vaimaca_protocol::{AgentEvent, TaskStatus};

/// Plan listo para confirmar: lo que la TUI muestra antes de ejecutar.
#[derive(Debug, Clone)]
pub struct SwarmPreview {
    pub title: String,
    pub plan: DagPlanFile,
    pub plan_path: PathBuf,
    /// Flujo de trabajo usado (fuente, diseñador, revisor, gate, guía frontend).
    pub workflow: String,
    /// Compuertas y ajustes que agregó el orquestador.
    pub gates: Vec<String>,
}

/// Resultado de la síntesis al terminar (o cortar) un swarm.
#[derive(Debug, Clone, Default)]
pub struct SwarmSynthesis {
    pub report_path: PathBuf,
    pub next_steps: Vec<String>,
    pub complete: bool,
}

/// Convierte el argumento del usuario en (objetivo para el planificador, título corto).
/// Si es la ruta de un archivo, lee el documento de plan (hasta 40.000 caracteres).
pub fn goal_from_target(target: &str) -> Result<(String, String)> {
    let as_path = expand_home(target.trim());
    if as_path.is_file() {
        let content = std::fs::read_to_string(&as_path)?;
        let title = content
            .lines()
            .find_map(|l| l.strip_prefix("# "))
            .map(|t| t.trim().to_string())
            .unwrap_or_else(|| as_path.display().to_string());
        let excerpt: String = content.chars().take(40_000).collect();
        let truncated = if excerpt.len() < content.len() {
            "\n\n(documento truncado a 40.000 caracteres)"
        } else {
            ""
        };
        Ok((
            format!(
                "Plan de desarrollo ({}):\n\n{excerpt}{truncated}\n\nContinúa este plan: identifica según su \
                 estado qué está hecho y qué falta, y planifica SOLO lo pendiente respetando su orden y los agentes que asigna.",
                as_path.display()
            ),
            title,
        ))
    } else {
        Ok((target.to_string(), target.chars().take(120).collect()))
    }
}

fn expand_home(p: &str) -> PathBuf {
    match (p.strip_prefix("~/"), std::env::var_os("HOME")) {
        (Some(rest), Some(home)) => PathBuf::from(home).join(rest),
        _ => PathBuf::from(p),
    }
}

/// Planifica con el flujo del proyecto y deja el plan guardado, sin ejecutarlo.
pub async fn prepare_swarm(
    runner: &TaskRunner,
    target: &str,
    base_branch: &str,
    events: mpsc::Sender<AgentEvent>,
    cancel: CancellationToken,
) -> Result<SwarmPreview> {
    let (goal, title) = goal_from_target(target)?;
    let mut o = plan_with_workflow(runner, &goal, base_branch, events, cancel).await?;
    // El "por qué" de cada tarea es el título del plan, no el documento entero.
    o.plan.goal = title.clone();
    tokio::fs::write(&o.path, toml::to_string_pretty(&o.plan)?).await?;
    Ok(SwarmPreview {
        title,
        plan: o.plan,
        plan_path: o.path,
        workflow: o.workflow,
        gates: o.gates,
    })
}

/// Carga un plan guardado (para reanudar).
pub async fn load_plan(path: &Path) -> Result<DagPlanFile> {
    let raw = tokio::fs::read_to_string(path).await?;
    Ok(toml::from_str(&raw)?)
}

/// El plan guardado más reciente de `.vaimaca/plans/`.
pub fn latest_plan(repo_root: &Path) -> Option<PathBuf> {
    let dir = repo_root.join(".vaimaca").join("plans");
    std::fs::read_dir(dir)
        .ok()?
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().and_then(|e| e.to_str()) == Some("toml"))
        .max_by_key(|p| p.metadata().and_then(|m| m.modified()).ok())
}

/// Informe en `.vaimaca/reports/` con el estado de cada tarea y los siguientes pasos.
pub async fn synthesize(
    runner: &TaskRunner,
    plan: &DagPlanFile,
    plan_path: &Path,
) -> Result<SwarmSynthesis> {
    let one_line = |s: &str, max: usize| -> String {
        let flat = s.split_whitespace().collect::<Vec<_>>().join(" ");
        let flat = flat.replace('|', "/");
        if flat.chars().count() <= max {
            flat
        } else {
            let mut out: String = flat.chars().take(max.saturating_sub(1)).collect();
            out.push('…');
            out
        }
    };
    let status_es = |s: TaskStatus| match s {
        TaskStatus::Merged => "mergeada",
        TaskStatus::AwaitingApproval => "espera tu merge",
        TaskStatus::Failed => "falló",
        TaskStatus::Blocked => "bloqueada",
        TaskStatus::Cancelled => "cancelada",
        TaskStatus::Running | TaskStatus::Verifying | TaskStatus::CrossReview => "en curso",
        TaskStatus::Pending | TaskStatus::Ready => "sin correr",
    };

    let (mut merges, mut failed, mut pending) = (Vec::new(), Vec::new(), Vec::new());
    let mut merged = 0usize;
    let mut without_changes = 0usize;
    let mut table =
        String::from("| Tarea | Para qué | Agente | Estado | Qué hizo |\n|---|---|---|---|---|\n");
    let mut detail = String::new();
    let mut needs_ok: Vec<(String, String)> = Vec::new();
    for t in &plan.tasks {
        let run = runner.store().load_run(&t.id).await.ok().flatten();
        let status = run
            .as_ref()
            .map(|r| r.task.status)
            .unwrap_or(TaskStatus::Pending);
        let closing = run
            .as_ref()
            .and_then(|r| r.last_response.as_deref())
            .and_then(vaimaca_protocol::parse_closing_report);
        let fallback = run
            .as_ref()
            .and_then(|r| r.last_summary.clone().or(r.stop_reason.clone()))
            .unwrap_or_default();
        let did = closing
            .as_ref()
            .and_then(|c| c.results.first().cloned())
            .unwrap_or_else(|| fallback.clone());
        let agent = t.agent_name.clone().unwrap_or_else(|| t.role.to_string());
        // "Mergeada" sin cambios no es lo mismo que haber integrado código: se dice (P7).
        let no_changes = status == TaskStatus::Merged
            && run
                .as_ref()
                .and_then(|r| r.stop_reason.as_deref())
                .is_some_and(|r| r.starts_with("sin cambios"));
        let status_label = if no_changes {
            "sin cambios (nada que mergear)"
        } else {
            status_es(status)
        };
        table.push_str(&format!(
            "| `{}` | {} | {} | {} | {} |\n",
            t.id,
            one_line(&t.title, 60),
            agent,
            status_label,
            if did.trim().is_empty() {
                "—".to_string()
            } else {
                one_line(&did, 160)
            }
        ));

        let provider = run
            .as_ref()
            .and_then(|r| r.task.last_provider.clone())
            .unwrap_or_else(|| "-".into());
        detail.push_str(&format!(
            "\n### `{}` — {}\n\n{} · {} · {}\n\n**Para qué:** {}\n",
            t.id,
            t.title,
            status_label,
            agent,
            provider,
            one_line(&t.goal, 400)
        ));
        match &closing {
            Some(c) => {
                for (title, items) in [
                    ("Qué hizo", &c.results),
                    ("Pendientes", &c.pending),
                    ("Requiere tu OK", &c.needs_human),
                ] {
                    if items.is_empty() {
                        continue;
                    }
                    detail.push_str(&format!("\n**{title}:**\n"));
                    for it in items {
                        detail.push_str(&format!("- {}\n", it.trim()));
                    }
                }
                for it in &c.needs_human {
                    needs_ok.push((t.id.clone(), it.trim().to_string()));
                }
            }
            None if !fallback.trim().is_empty() => {
                detail.push_str(&format!(
                    "\n**Qué hizo** (sin cierre del agente): {}\n",
                    one_line(&fallback, 600)
                ));
            }
            None => {}
        }
        if let Some(reason) = run.as_ref().and_then(|r| r.stop_reason.as_deref()) {
            detail.push_str(&format!(
                "\n**Nota de Vaimaca:** {}\n",
                one_line(reason, 300)
            ));
        }

        match status {
            TaskStatus::Merged if no_changes => without_changes += 1,
            TaskStatus::Merged => merged += 1,
            TaskStatus::AwaitingApproval => merges.push(t.id.clone()),
            TaskStatus::Failed | TaskStatus::Blocked | TaskStatus::Cancelled => {
                failed.push(t.id.clone())
            }
            TaskStatus::Pending
            | TaskStatus::Ready
            | TaskStatus::Running
            | TaskStatus::Verifying
            | TaskStatus::CrossReview => pending.push(t.id.clone()),
        }
    }

    let mut md = format!(
        "# Swarm: {}\n\nPlan: `{}` · {}\n\n## En resumen\n\n- {} tareas: {merged} mergeadas, {without_changes} terminaron sin cambios, {} esperan tu merge, {} fallaron o se bloquearon, {} sin terminar.\n",
        plan.goal,
        plan_path.display(),
        chrono::Local::now().format("%Y-%m-%d %H:%M"),
        plan.tasks.len(),
        merges.len(),
        failed.len(),
        pending.len(),
    );
    if !needs_ok.is_empty() {
        md.push_str(&format!(
            "- {} pedido(s) esperan tu decisión (abajo, «Requiere tu OK»).\n",
            needs_ok.len()
        ));
    }
    md.push_str("\n## Tareas\n\n");
    md.push_str(&table);
    if !needs_ok.is_empty() {
        md.push_str("\n## Requiere tu OK\n\n");
        for (id, it) in &needs_ok {
            md.push_str(&format!("- `{id}`: {it}\n"));
        }
    }
    let mut next = Vec::new();
    for m in &merges {
        next.push(format!(
            "revisar y aprobar `{m}` (TUI: [m] · terminal: vaimaca diff {m} && vaimaca merge {m})"
        ));
    }
    if !failed.is_empty() || !pending.is_empty() || !merges.is_empty() {
        next.push(format!(
            "continuar el plan (TUI: [S] · terminal: vaimaca swarm --resume {} --auto-merge)",
            plan_path.display()
        ));
    }
    if !failed.is_empty() {
        next.push(format!(
            "ver por qué se detuvieron: vaimaca show <id> ({})",
            failed.join(", ")
        ));
    }
    md.push_str("\n## Siguientes pasos\n\n");
    if next.is_empty() {
        md.push_str("- Plan completo.\n");
    }
    for n in &next {
        md.push_str(&format!("- {n}\n"));
    }
    md.push_str("\n## Detalle por tarea\n");
    md.push_str(&detail);
    let dir = runner.git().repo_root().join(".vaimaca").join("reports");
    tokio::fs::create_dir_all(&dir).await?;
    let report_path = dir.join(format!("swarm-{}.md", Utc::now().format("%Y%m%d-%H%M%S")));
    tokio::fs::write(&report_path, &md).await?;
    Ok(SwarmSynthesis {
        report_path,
        complete: next.is_empty(),
        next_steps: next,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_plan_documents_and_keeps_plain_goals() {
        let dir = std::env::temp_dir().join(format!("vaimaca-swarm-goal-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let f = dir.join("PLAN.md");
        std::fs::write(&f, "# Permisos por rol\n\nT4 pendiente.").unwrap();
        let (goal, title) = goal_from_target(f.to_str().unwrap()).unwrap();
        assert_eq!(title, "Permisos por rol");
        assert!(goal.contains("T4 pendiente") && goal.contains("SOLO lo pendiente"));
        let (goal, title) = goal_from_target("Agregar endpoint /health").unwrap();
        assert_eq!(
            (goal.as_str(), title.as_str()),
            ("Agregar endpoint /health", "Agregar endpoint /health")
        );
        std::fs::create_dir_all(dir.join(".vaimaca/plans")).unwrap();
        std::fs::write(dir.join(".vaimaca/plans/plan-1.toml"), "x").unwrap();
        assert!(latest_plan(&dir).unwrap().ends_with("plan-1.toml"));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
