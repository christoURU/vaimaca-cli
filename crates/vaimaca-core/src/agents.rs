use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// Custom project agent discovered from `.claude/agents/*.md`, `.gemini/agents/*.md`, or `.vaimaca/agents/*.md`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectAgent {
    pub name: String,
    pub description: String,
    pub model_hint: Option<String>,
    pub tools: Vec<String>,
    pub source_path: String,
    pub system_prompt: String,
}

/// Lightweight metadata summary for CLI/TUI/RPC display.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectAgentSummary {
    pub name: String,
    pub description: String,
    pub model_hint: Option<String>,
    pub source_path: String,
}

impl From<&ProjectAgent> for ProjectAgentSummary {
    fn from(a: &ProjectAgent) -> Self {
        Self {
            name: a.name.clone(),
            description: a.description.clone(),
            model_hint: a.model_hint.clone(),
            source_path: a.source_path.clone(),
        }
    }
}

/// Discovers Markdown-defined project agents across standard agent directories.
pub fn discover_project_agents(repo_root: &Path) -> Vec<ProjectAgent> {
    let search_dirs = [
        repo_root.join(".vaimaca").join("agents"),
        repo_root.join(".claude").join("agents"),
        repo_root.join(".gemini").join("agents"),
    ];

    let mut by_name: BTreeMap<String, ProjectAgent> = BTreeMap::new();

    for dir in search_dirs {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("md") {
                continue;
            }
            if let Ok(raw) = std::fs::read_to_string(&path) {
                if let Some(agent) = parse_agent_markdown(&path, &raw) {
                    by_name.entry(agent.name.clone()).or_insert(agent);
                }
            }
        }
    }

    by_name.into_values().collect()
}

pub fn find_project_agent(repo_root: &Path, name: &str) -> Option<ProjectAgent> {
    discover_project_agents(repo_root)
        .into_iter()
        .find(|a| a.name.eq_ignore_ascii_case(name))
}

/// Parses an agent `.md` file with optional YAML frontmatter (`--- ... ---`).
pub fn parse_agent_markdown(path: &Path, raw: &str) -> Option<ProjectAgent> {
    let fallback_name = path
        .file_stem()
        .and_then(|s| s.to_str())
        .map(String::from)?;

    let mut name = fallback_name;
    let mut description = String::new();
    let mut model_hint = None;
    let mut tools = Vec::new();
    let body: &str;

    let trimmed = raw.trim_start();
    if let Some(after_first) = trimmed.strip_prefix("---") {
        if let Some(end_idx) = after_first.find("\n---") {
            let frontmatter = &after_first[..end_idx];
            let rest = &after_first[end_idx + 4..];
            body = rest.trim();

            for line in frontmatter.lines() {
                let l = line.trim();
                if let Some(v) = l.strip_prefix("name:") {
                    let v = v.trim().trim_matches('"').trim_matches('\'');
                    if !v.is_empty() {
                        name = v.to_string();
                    }
                } else if let Some(v) = l.strip_prefix("description:") {
                    description = v.trim().trim_matches('"').trim_matches('\'').to_string();
                } else if let Some(v) = l.strip_prefix("model:") {
                    let v = v.trim().trim_matches('"').trim_matches('\'');
                    if !v.is_empty() {
                        model_hint = Some(v.to_string());
                    }
                } else if let Some(v) = l.strip_prefix("tools:") {
                    tools = v
                        .split(',')
                        .map(|t| t.trim().to_string())
                        .filter(|t| !t.is_empty())
                        .collect();
                }
            }
        } else {
            body = trimmed;
        }
    } else {
        body = trimmed;
    }

    if body.is_empty() {
        return None;
    }

    Some(ProjectAgent {
        name,
        description,
        model_hint,
        tools,
        source_path: PathBuf::from(path).display().to_string(),
        system_prompt: body.to_string(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_claude_agent_frontmatter_and_body() {
        let sample = "---\nname: acme-architect\ndescription: Arquitecto del sistema.\ntools: Read, Grep, Bash\nmodel: opus\n---\n\nSos el arquitecto del sistema.\nNo edites código.\n";
        let agent = parse_agent_markdown(Path::new(".claude/agents/acme-architect.md"), sample)
            .expect("should parse");
        assert_eq!(agent.name, "acme-architect");
        assert_eq!(agent.description, "Arquitecto del sistema.");
        assert_eq!(agent.model_hint.as_deref(), Some("opus"));
        assert_eq!(agent.tools, vec!["Read", "Grep", "Bash"]);
        assert!(agent.system_prompt.contains("Sos el arquitecto"));
    }
}
