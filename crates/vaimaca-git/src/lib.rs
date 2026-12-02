use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use thiserror::Error;
use tokio::process::Command;

#[derive(Debug, Error)]
pub enum GitError {
    #[error("Failed to invoke git binary: {0}")]
    Spawn(#[from] std::io::Error),
    #[error("Git command failed: {0}")]
    CommandFailed(String),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GitDiagnostics {
    pub available: bool,
    pub version: Option<String>,
    pub is_git_repo: bool,
    pub current_branch: Option<String>,
    pub repo_root: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiffSummary {
    pub files: Vec<String>,
    pub stat_output: String,
    pub has_uncommitted: bool,
}

#[derive(Debug, Clone)]
pub struct GitWorktreeManager {
    repo_root: PathBuf,
}

impl GitWorktreeManager {
    pub fn new(repo_root: impl Into<PathBuf>) -> Self {
        Self {
            repo_root: repo_root.into(),
        }
    }

    pub fn repo_root(&self) -> &Path {
        &self.repo_root
    }

    pub fn worktree_path(&self, task_id: &str) -> PathBuf {
        self.repo_root
            .join(".vaimaca")
            .join("worktrees")
            .join(task_id)
    }

    pub async fn diagnose(cwd: &Path) -> GitDiagnostics {
        let version = match Command::new("git").arg("--version").output().await {
            Ok(out) if out.status.success() => {
                Some(String::from_utf8_lossy(&out.stdout).trim().to_string())
            }
            _ => {
                return GitDiagnostics {
                    available: false,
                    version: None,
                    is_git_repo: false,
                    current_branch: None,
                    repo_root: None,
                };
            }
        };

        let root = Command::new("git")
            .args(["rev-parse", "--show-toplevel"])
            .current_dir(cwd)
            .output()
            .await
            .ok()
            .filter(|o| o.status.success())
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string());

        let is_git_repo = root.is_some();

        let current_branch = if is_git_repo {
            Command::new("git")
                .args(["rev-parse", "--abbrev-ref", "HEAD"])
                .current_dir(cwd)
                .output()
                .await
                .ok()
                .filter(|o| o.status.success())
                .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        } else {
            None
        };

        GitDiagnostics {
            available: true,
            version,
            is_git_repo,
            current_branch,
            repo_root: root,
        }
    }

    /// Creates an isolated worktree at `.vaimaca/worktrees/<task_id>` on branch `vaimaca/<task_id>`.
    /// If the worktree already exists on disk, reuses it safely.
    /// Ruta del worktree (de este u otro checkout del mismo repo) que tiene `branch` abierta.
    pub async fn worktree_holding_branch(&self, branch: &str) -> Option<PathBuf> {
        let out = Command::new("git")
            .args(["worktree", "list", "--porcelain"])
            .current_dir(&self.repo_root)
            .output()
            .await
            .ok()?;
        let text = String::from_utf8_lossy(&out.stdout);
        let target = format!("branch refs/heads/{branch}");
        let mut current: Option<PathBuf> = None;
        for line in text.lines() {
            if let Some(p) = line.strip_prefix("worktree ") {
                current = Some(PathBuf::from(p));
            } else if line.trim() == target {
                return current;
            }
        }
        None
    }

    /// Primer id libre con sufijo `-2`, `-3`, ... (sin rama `vaimaca/<id>`).
    pub async fn suggest_free_task_id(&self, task_id: &str) -> String {
        for n in 2..100 {
            let candidate = format!("{task_id}-{n}");
            let exists = Command::new("git")
                .args([
                    "show-ref",
                    "--verify",
                    "--quiet",
                    &format!("refs/heads/vaimaca/{candidate}"),
                ])
                .current_dir(&self.repo_root)
                .status()
                .await
                .map(|s| s.success())
                .unwrap_or(false);
            if !exists {
                return candidate;
            }
        }
        format!("{task_id}-{}", std::process::id())
    }

    pub async fn create_worktree(
        &self,
        task_id: &str,
        base_branch: &str,
    ) -> Result<PathBuf, GitError> {
        let path = self.worktree_path(task_id);
        if path.exists() {
            return Ok(path);
        }
        if let Some(parent) = path.parent() {
            tokio::fs::create_dir_all(parent).await?;
        }
        let branch = format!("vaimaca/{task_id}");

        let branch_exists = Command::new("git")
            .args([
                "show-ref",
                "--verify",
                "--quiet",
                &format!("refs/heads/{branch}"),
            ])
            .current_dir(&self.repo_root)
            .status()
            .await
            .map(|s| s.success())
            .unwrap_or(false);

        if branch_exists {
            if let Some(other) = self.worktree_holding_branch(&branch).await {
                if other != path {
                    let suggestion = self.suggest_free_task_id(task_id).await;
                    return Err(GitError::CommandFailed(format!(
                        "el id `{task_id}` ya está en uso: la rama `{branch}` está abierta en otro worktree ({}), \
                         probablemente de otro checkout del mismo repositorio. Use otro id, por ejemplo `--id {suggestion}`, \
                         o descarte la tarea anterior desde ese checkout.",
                        other.display()
                    )));
                }
            }
        }

        let output = if branch_exists {
            Command::new("git")
                .args(["worktree", "add"])
                .arg(&path)
                .arg(&branch)
                .current_dir(&self.repo_root)
                .output()
                .await?
        } else {
            Command::new("git")
                .args(["worktree", "add", "-b", &branch])
                .arg(&path)
                .arg(base_branch)
                .current_dir(&self.repo_root)
                .output()
                .await?
        };

        if !output.status.success() {
            return Err(GitError::CommandFailed(
                String::from_utf8_lossy(&output.stderr).trim().to_string(),
            ));
        }
        Ok(path)
    }

    /// Removes the task worktree and optionally deletes its ephemeral branch.
    pub async fn remove_worktree(
        &self,
        task_id: &str,
        delete_branch: bool,
    ) -> Result<(), GitError> {
        let path = self.worktree_path(task_id);
        if path.exists() {
            let output = Command::new("git")
                .args(["worktree", "remove", "--force"])
                .arg(&path)
                .current_dir(&self.repo_root)
                .output()
                .await?;

            if !output.status.success() {
                return Err(GitError::CommandFailed(
                    String::from_utf8_lossy(&output.stderr).trim().to_string(),
                ));
            }
        }

        if delete_branch {
            let branch = format!("vaimaca/{task_id}");
            let _ = Command::new("git")
                .args(["branch", "-D", &branch])
                .current_dir(&self.repo_root)
                .output()
                .await;
        }
        Ok(())
    }

    /// Lists modified, staged, or untracked files inside a worktree.
    pub async fn status_files(&self, worktree_path: &Path) -> Result<Vec<String>, GitError> {
        let output = Command::new("git")
            .args(["status", "--porcelain"])
            .current_dir(worktree_path)
            .output()
            .await?;

        if !output.status.success() {
            return Err(GitError::CommandFailed(
                String::from_utf8_lossy(&output.stderr).trim().to_string(),
            ));
        }

        let files = String::from_utf8_lossy(&output.stdout)
            .lines()
            .filter_map(|line| {
                let trimmed = line.trim_end();
                if trimmed.len() <= 3 {
                    return None;
                }
                let path_part = trimmed[3..].trim();
                // Handle renames: `old -> new`
                let final_path = path_part
                    .rsplit(" -> ")
                    .next()
                    .unwrap_or(path_part)
                    .trim_matches('"');
                Some(final_path.to_string())
            })
            .collect();

        Ok(files)
    }

    /// Returns all files changed vs `base_branch` (both committed and uncommitted in worktree).
    pub async fn changed_files(
        &self,
        worktree_path: &Path,
        base_branch: &str,
    ) -> Result<Vec<String>, GitError> {
        let mut set = BTreeSet::new();

        if let Ok(committed) = self.diff_files_in(worktree_path, base_branch, "HEAD").await {
            for f in committed {
                set.insert(f);
            }
        }

        for f in self.status_files(worktree_path).await? {
            set.insert(f);
        }

        Ok(set.into_iter().collect())
    }

    pub async fn diff_files_in(
        &self,
        dir: &Path,
        base_ref: &str,
        head_ref: &str,
    ) -> Result<Vec<String>, GitError> {
        // Tres puntos: desde el merge-base, para no contar lo que la base avanzó después de
        // crear la rama (VM-025/028/032).
        let range = format!("{base_ref}...{head_ref}");
        let output = Command::new("git")
            .args(["diff", "--name-only", &range])
            .current_dir(dir)
            .output()
            .await?;

        if !output.status.success() {
            return Err(GitError::CommandFailed(
                String::from_utf8_lossy(&output.stderr).trim().to_string(),
            ));
        }
        Ok(String::from_utf8_lossy(&output.stdout)
            .lines()
            .filter(|l| !l.trim().is_empty())
            .map(String::from)
            .collect())
    }

    /// Produces a human-readable diff summary for HITL review (`vaimaca diff`).
    pub async fn diff_summary(
        &self,
        worktree_path: &Path,
        base_branch: &str,
    ) -> Result<DiffSummary, GitError> {
        let files = self.changed_files(worktree_path, base_branch).await?;
        let uncommitted = self.status_files(worktree_path).await?;

        let committed_stat = Command::new("git")
            .args(["diff", "--stat", &format!("{base_branch}...HEAD")])
            .current_dir(worktree_path)
            .output()
            .await?;

        let working_stat = Command::new("git")
            .args(["diff", "--stat"])
            .current_dir(worktree_path)
            .output()
            .await?;

        let mut stat = String::new();
        let c_str = String::from_utf8_lossy(&committed_stat.stdout);
        let w_str = String::from_utf8_lossy(&working_stat.stdout);
        if !c_str.trim().is_empty() {
            stat.push_str("=== Commits en rama ===\n");
            stat.push_str(c_str.trim_end());
            stat.push('\n');
        }
        if !w_str.trim().is_empty() {
            stat.push_str("=== Cambios sin commit ===\n");
            stat.push_str(w_str.trim_end());
            stat.push('\n');
        }
        if stat.is_empty() && !uncommitted.is_empty() {
            stat.push_str("=== Archivos nuevos sin commit ===\n");
            for f in &uncommitted {
                stat.push_str(&format!("  + {f}\n"));
            }
        }

        Ok(DiffSummary {
            files,
            stat_output: stat,
            has_uncommitted: !uncommitted.is_empty(),
        })
    }

    /// Returns a bounded unified diff of committed + working-tree changes for Cross-Review.
    pub async fn full_diff(
        &self,
        worktree_path: &Path,
        base_branch: &str,
        max_chars: usize,
    ) -> Result<String, GitError> {
        let mut combined = String::new();

        let committed = Command::new("git")
            .args(["diff", &format!("{base_branch}...HEAD")])
            .current_dir(worktree_path)
            .output()
            .await?;
        let c_str = String::from_utf8_lossy(&committed.stdout);
        if !c_str.trim().is_empty() {
            combined.push_str(&c_str);
            combined.push('\n');
        }

        let working = Command::new("git")
            .args(["diff"])
            .current_dir(worktree_path)
            .output()
            .await?;
        let w_str = String::from_utf8_lossy(&working.stdout);
        if !w_str.trim().is_empty() {
            combined.push_str(&w_str);
            combined.push('\n');
        }

        // Include untracked files preview so reviewers see brand-new files too.
        let untracked = Command::new("git")
            .args(["ls-files", "--others", "--exclude-standard"])
            .current_dir(worktree_path)
            .output()
            .await?;
        for rel in String::from_utf8_lossy(&untracked.stdout)
            .lines()
            .filter(|l| !l.trim().is_empty())
        {
            if let Ok(content) = tokio::fs::read_to_string(worktree_path.join(rel)).await {
                combined.push_str(&format!("+++ new file: {rel}\n{content}\n"));
            }
        }

        if combined.len() > max_chars {
            let truncated: String = combined.chars().take(max_chars).collect();
            Ok(format!(
                "{truncated}\n... [diff truncated at {max_chars} chars]"
            ))
        } else {
            Ok(combined)
        }
    }

    /// Stages and commits all pending changes in a worktree. Returns `Ok(true)` if a commit was created.
    pub async fn commit_all(&self, worktree_path: &Path, message: &str) -> Result<bool, GitError> {
        let pending = self.status_files(worktree_path).await?;
        if pending.is_empty() {
            return Ok(false);
        }

        let add = Command::new("git")
            .args(["add", "-A"])
            .current_dir(worktree_path)
            .output()
            .await?;
        if !add.status.success() {
            return Err(GitError::CommandFailed(
                String::from_utf8_lossy(&add.stderr).trim().to_string(),
            ));
        }

        let commit = Command::new("git")
            .args(["commit", "-m", message])
            .current_dir(worktree_path)
            .output()
            .await?;
        if !commit.status.success() {
            return Err(GitError::CommandFailed(
                String::from_utf8_lossy(&commit.stderr).trim().to_string(),
            ));
        }

        Ok(true)
    }

    /// Commits any remaining changes in the task worktree, merges `vaimaca/<task_id>`
    /// into `base_branch`, and cleans up the worktree and branch.
    ///
    /// Nunca hace `git checkout` en el árbol del usuario:
    /// - si la rama base está abierta en algún worktree (por ejemplo el principal), el merge se
    ///   hace ahí mismo, sin cambiar de rama (git aborta si pisaría cambios locales);
    /// - si no está abierta en ninguno, se mueve la referencia sin tocar archivos: fast-forward
    ///   con `update-ref` cuando se puede y, si no, `merge-tree` + `commit-tree`.
    ///
    /// El commit de merge lleva un mensaje propio (`Merge vaimaca/<id>: …`) para no confundirse
    /// con el commit de la tarea; si la base no avanzó, es un fast-forward sin commit de merge.
    pub async fn merge_task(
        &self,
        task_id: &str,
        base_branch: &str,
        commit_message: &str,
    ) -> Result<(), GitError> {
        let wt = self.worktree_path(task_id);
        if wt.exists() {
            let _ = self.commit_all(&wt, commit_message).await?;
        }

        let branch = format!("vaimaca/{task_id}");
        let merge_message = format!("Merge {branch}: {commit_message}");
        let base_ref = format!("refs/heads/{base_branch}");
        let base_sha = self.rev_parse(&base_ref).await?;
        let branch_sha = self.rev_parse(&format!("refs/heads/{branch}")).await?;

        // Nada nuevo en la rama de la tarea: solo se limpia.
        if self.is_ancestor(&branch_sha, &base_sha).await? {
            self.remove_worktree(task_id, true).await?;
            return Ok(());
        }
        let fast_forward = self.is_ancestor(&base_sha, &branch_sha).await?;

        if let Some(holder) = self.worktree_holding_branch(base_branch).await {
            let args: Vec<&str> = if fast_forward {
                vec!["merge", "--ff-only", &branch]
            } else {
                vec!["merge", "--no-ff", &branch, "-m", &merge_message]
            };
            let merge = Command::new("git")
                .args(&args)
                .current_dir(&holder)
                .output()
                .await?;
            if !merge.status.success() {
                let msg = git_output_text(&merge);
                // Si quedó un merge a medias por conflicto, se deshace para no dejar el árbol
                // del usuario en estado de merge.
                let _ = Command::new("git")
                    .args(["merge", "--abort"])
                    .current_dir(&holder)
                    .output()
                    .await;
                return Err(GitError::CommandFailed(format!(
                    "merge de `{branch}` en `{base_branch}` (abierta en {}) falló: {msg}",
                    holder.display()
                )));
            }
        } else {
            let new_sha = if fast_forward {
                branch_sha.clone()
            } else {
                let tree = Command::new("git")
                    .args(["merge-tree", "--write-tree", &base_sha, &branch_sha])
                    .current_dir(&self.repo_root)
                    .output()
                    .await?;
                if !tree.status.success() {
                    return Err(GitError::CommandFailed(format!(
                        "`{branch}` tiene conflictos con `{base_branch}`; resuélvalos en el worktree de la tarea: {}",
                        git_output_text(&tree)
                    )));
                }
                let tree_id = String::from_utf8_lossy(&tree.stdout)
                    .lines()
                    .next()
                    .unwrap_or("")
                    .trim()
                    .to_string();
                let commit = Command::new("git")
                    .args([
                        "commit-tree",
                        &tree_id,
                        "-p",
                        &base_sha,
                        "-p",
                        &branch_sha,
                        "-m",
                        &merge_message,
                    ])
                    .current_dir(&self.repo_root)
                    .output()
                    .await?;
                if !commit.status.success() {
                    return Err(GitError::CommandFailed(git_output_text(&commit)));
                }
                String::from_utf8_lossy(&commit.stdout).trim().to_string()
            };
            let update = Command::new("git")
                .args([
                    "update-ref",
                    "-m",
                    &merge_message,
                    &base_ref,
                    &new_sha,
                    &base_sha,
                ])
                .current_dir(&self.repo_root)
                .output()
                .await?;
            if !update.status.success() {
                return Err(GitError::CommandFailed(git_output_text(&update)));
            }
        }

        self.remove_worktree(task_id, true).await?;
        Ok(())
    }

    async fn rev_parse(&self, rev: &str) -> Result<String, GitError> {
        let out = Command::new("git")
            .args(["rev-parse", "--verify", "--quiet", rev])
            .current_dir(&self.repo_root)
            .output()
            .await?;
        if !out.status.success() {
            return Err(GitError::CommandFailed(format!("no existe `{rev}`")));
        }
        Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
    }

    async fn is_ancestor(&self, ancestor: &str, descendant: &str) -> Result<bool, GitError> {
        let st = Command::new("git")
            .args(["merge-base", "--is-ancestor", ancestor, descendant])
            .current_dir(&self.repo_root)
            .status()
            .await?;
        Ok(st.success())
    }

    /// ¿Existe la rama local `branch`?
    pub async fn branch_exists(&self, branch: &str) -> bool {
        self.rev_parse(&format!("refs/heads/{branch}"))
            .await
            .is_ok()
    }

    /// Cuántos commits le faltan a `branch` respecto de su upstream (`None` si no tiene).
    pub async fn behind_upstream(&self, branch: &str) -> Option<u32> {
        let out = Command::new("git")
            .args([
                "rev-list",
                "--count",
                &format!("{branch}..{branch}@{{upstream}}"),
            ])
            .current_dir(&self.repo_root)
            .output()
            .await
            .ok()?;
        if !out.status.success() {
            return None;
        }
        String::from_utf8_lossy(&out.stdout).trim().parse().ok()
    }

    /// Archivos ignorados o sin seguimiento del worktree de una tarea que no son dependencias
    /// ni salidas de build (reportes, notas...). Sirve para rescatarlos antes de limpiarlo.
    pub async fn loose_files(&self, worktree_path: &Path) -> Vec<String> {
        let Ok(out) = Command::new("git")
            .args([
                "ls-files",
                "--others",
                "--exclude-standard",
                "--ignored",
                "--directory",
                "--no-empty-directory",
            ])
            .current_dir(worktree_path)
            .output()
            .await
        else {
            return Vec::new();
        };
        const SKIP: &[&str] = &[
            "node_modules",
            "target",
            "dist",
            "build",
            ".gradle",
            ".mvn",
            ".venv",
            "venv",
            "__pycache__",
            ".next",
            ".cache",
            ".vaimaca",
            ".idea",
            ".vscode",
            "coverage",
        ];
        let ignored: Vec<String> = String::from_utf8_lossy(&out.stdout)
            .lines()
            .map(|l| l.trim().to_string())
            .filter(|l| !l.is_empty())
            .collect();
        let untracked = self.status_files(worktree_path).await.unwrap_or_default();
        let mut all: BTreeSet<String> = BTreeSet::new();
        for f in ignored.into_iter().chain(untracked) {
            let first = f.trim_end_matches('/').split('/').next().unwrap_or("");
            let skip = f.split('/').any(|seg| SKIP.contains(&seg))
                || SKIP.contains(&first)
                || f.ends_with(".class")
                || f.ends_with(".o")
                || f.ends_with(".log");
            if !skip {
                all.insert(f);
            }
        }
        all.into_iter().collect()
    }
}

fn git_output_text(out: &std::process::Output) -> String {
    let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
    if err.is_empty() {
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    } else {
        err
    }
}

/// Agrega patrones a `.git/info/exclude` (el directorio común, compartido por todos los
/// worktrees) si todavía no están. Es local: no modifica `.gitignore` ni se commitea.
/// Devuelve los patrones agregados.
pub fn ensure_local_excludes(repo_root: &Path, patterns: &[&str]) -> std::io::Result<Vec<String>> {
    let out = std::process::Command::new("git")
        .args(["rev-parse", "--git-common-dir"])
        .current_dir(repo_root)
        .output()?;
    if !out.status.success() {
        return Ok(Vec::new());
    }
    let raw = String::from_utf8_lossy(&out.stdout).trim().to_string();
    let common = {
        let p = PathBuf::from(&raw);
        if p.is_absolute() {
            p
        } else {
            repo_root.join(p)
        }
    };
    let info = common.join("info");
    std::fs::create_dir_all(&info)?;
    let file = info.join("exclude");
    let current = std::fs::read_to_string(&file).unwrap_or_default();
    let existing: BTreeSet<&str> = current.lines().map(|l| l.trim()).collect();
    let missing: Vec<String> = patterns
        .iter()
        .filter(|p| !existing.contains(**p))
        .map(|p| p.to_string())
        .collect();
    if missing.is_empty() {
        return Ok(missing);
    }
    let mut text = current;
    if !text.is_empty() && !text.ends_with('\n') {
        text.push('\n');
    }
    text.push_str("# vaimaca (estado local)\n");
    for p in &missing {
        text.push_str(p);
        text.push('\n');
    }
    std::fs::write(&file, text)?;
    Ok(missing)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn unique_temp_dir(prefix: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        std::env::temp_dir().join(format!("{prefix}-{nanos}"))
    }

    #[tokio::test]
    async fn worktree_lifecycle_create_edit_diff_merge_and_cleanup() {
        let repo = unique_temp_dir("vaimaca-git-test");
        tokio::fs::create_dir_all(&repo).await.unwrap();

        let run_git = |args: &[&str]| {
            let repo = repo.clone();
            let args: Vec<String> = args.iter().map(|s| s.to_string()).collect();
            async move {
                let out = Command::new("git")
                    .args(&args)
                    .current_dir(&repo)
                    .output()
                    .await
                    .unwrap();
                assert!(
                    out.status.success(),
                    "git {:?} failed: {}",
                    args,
                    String::from_utf8_lossy(&out.stderr)
                );
            }
        };

        run_git(&["init", "-b", "main"]).await;
        run_git(&["config", "user.email", "test@vaimaca.dev"]).await;
        run_git(&["config", "user.name", "Vaimaca Test"]).await;
        tokio::fs::write(repo.join("README.md"), "# init\n")
            .await
            .unwrap();
        run_git(&["add", "."]).await;
        run_git(&["commit", "-m", "initial commit"]).await;

        let mgr = GitWorktreeManager::new(&repo);
        let wt = mgr.create_worktree("feat-demo", "main").await.unwrap();
        assert!(wt.exists());

        // Agent edits a new file inside isolated worktree (main stays untouched).
        tokio::fs::write(wt.join("hello.txt"), "hello from worktree\n")
            .await
            .unwrap();
        assert!(!repo.join("hello.txt").exists());

        let changed = mgr.changed_files(&wt, "main").await.unwrap();
        assert_eq!(changed, vec!["hello.txt".to_string()]);

        mgr.merge_task("feat-demo", "main", "feat: merge demo")
            .await
            .unwrap();

        assert!(repo.join("hello.txt").exists());
        assert!(!wt.exists());

        let _ = tokio::fs::remove_dir_all(&repo).await;
    }

    /// VM-025/028/032: si la base avanza (merge de una tarea hermana) después de crear la
    /// rama, los archivos de esa hermana no cuentan como tocados por esta tarea.
    #[tokio::test]
    async fn changed_files_ignores_base_advanced_after_branching() {
        let repo = unique_temp_dir("vaimaca-git-mergebase");
        tokio::fs::create_dir_all(&repo).await.unwrap();
        let git = |args: &[&str]| {
            let out = std::process::Command::new("git")
                .args(args)
                .current_dir(&repo)
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "git {args:?}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
        };
        git(&["init", "-b", "main"]);
        git(&["config", "user.email", "test@vaimaca.dev"]);
        git(&["config", "user.name", "Vaimaca Test"]);
        std::fs::write(repo.join("README.md"), "# init\n").unwrap();
        git(&["add", "."]);
        git(&["commit", "-m", "initial"]);

        let mgr = GitWorktreeManager::new(&repo);
        let wt = mgr.create_worktree("t1", "main").await.unwrap();
        std::fs::write(wt.join("mine.txt"), "t1\n").unwrap();
        for args in [
            &["add", "mine.txt"][..],
            &[
                "-c",
                "user.email=t@v",
                "-c",
                "user.name=T",
                "commit",
                "-qm",
                "t1",
            ][..],
        ] {
            let ok = std::process::Command::new("git")
                .args(args)
                .current_dir(&wt)
                .status();
            assert!(ok.unwrap().success());
        }

        // La base avanza con el trabajo de otra tarea.
        std::fs::write(repo.join("sibling.txt"), "t2\n").unwrap();
        git(&["add", "sibling.txt"]);
        git(&["commit", "-m", "merge sibling"]);

        let changed = mgr.changed_files(&wt, "main").await.unwrap();
        assert_eq!(changed, vec!["mine.txt".to_string()]);
        let summary = mgr.diff_summary(&wt, "main").await.unwrap();
        assert!(
            !summary.stat_output.contains("sibling.txt"),
            "{}",
            summary.stat_output
        );

        let _ = mgr.remove_worktree("t1", true).await;
        let _ = std::fs::remove_dir_all(&repo);
    }

    #[tokio::test]
    async fn rejects_task_id_whose_branch_is_open_in_another_worktree() {
        let repo = unique_temp_dir("vaimaca-git-collision");
        std::fs::create_dir_all(&repo).unwrap();
        for args in [
            vec!["init", "-b", "main"],
            vec!["config", "user.email", "t@t"],
            vec!["config", "user.name", "t"],
            vec!["commit", "--allow-empty", "-m", "init"],
            vec!["branch", "vaimaca/dup"],
        ] {
            assert!(std::process::Command::new("git")
                .args(&args)
                .current_dir(&repo)
                .status()
                .unwrap()
                .success());
        }
        let other = repo.with_extension("other");
        assert!(std::process::Command::new("git")
            .args(["worktree", "add"])
            .arg(&other)
            .arg("vaimaca/dup")
            .current_dir(&repo)
            .status()
            .unwrap()
            .success());

        let mgr = GitWorktreeManager::new(&repo);
        let err = mgr.create_worktree("dup", "main").await.unwrap_err();
        assert!(err.to_string().contains("--id dup-2"), "{err}");

        let added = ensure_local_excludes(&repo, &["/.vaimaca/"]).unwrap();
        assert_eq!(added, vec!["/.vaimaca/".to_string()]);
        assert!(ensure_local_excludes(&repo, &["/.vaimaca/"])
            .unwrap()
            .is_empty());

        let _ = std::fs::remove_dir_all(&other);
        let _ = std::fs::remove_dir_all(&repo);
    }

    #[tokio::test]
    async fn merge_never_checks_out_in_the_user_tree() {
        let repo = unique_temp_dir("vaimaca-git-nocheckout");
        std::fs::create_dir_all(&repo).unwrap();
        let git = |args: &[&str]| {
            let out = std::process::Command::new("git")
                .args(args)
                .current_dir(&repo)
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "git {args:?}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            String::from_utf8_lossy(&out.stdout).trim().to_string()
        };
        git(&["init", "-b", "main"]);
        git(&["config", "user.email", "t@t"]);
        git(&["config", "user.name", "t"]);
        std::fs::write(repo.join("a.txt"), "a\n").unwrap();
        git(&["add", "."]);
        git(&["commit", "-m", "init"]);
        // El usuario trabaja en otra rama con cambios sin commitear.
        git(&["checkout", "-b", "usuario"]);
        std::fs::write(repo.join("a.txt"), "cambio del usuario\n").unwrap();

        let mgr = GitWorktreeManager::new(&repo);
        // Base que avanzó después de crear la tarea: obliga a un merge de verdad.
        let wt = mgr.create_worktree("t1", "main").await.unwrap();
        std::fs::write(wt.join("b.txt"), "b\n").unwrap();
        git(&["branch", "-f", "otra", "main"]);
        let wt2 = mgr.create_worktree("t2", "main").await.unwrap();
        std::fs::write(wt2.join("c.txt"), "c\n").unwrap();
        mgr.merge_task("t2", "main", "feat: c").await.unwrap();
        mgr.merge_task("t1", "main", "feat: b").await.unwrap();

        assert_eq!(git(&["branch", "--show-current"]), "usuario");
        assert_eq!(
            std::fs::read_to_string(repo.join("a.txt")).unwrap(),
            "cambio del usuario\n"
        );
        let files = git(&["ls-tree", "--name-only", "main"]);
        assert!(
            files.contains("b.txt") && files.contains("c.txt"),
            "{files}"
        );
        // t2 fue fast-forward (un solo commit); t1 lleva commit de merge con mensaje propio.
        let log = git(&["log", "--format=%s", "main"]);
        assert_eq!(log.matches("feat: b").count(), 2, "{log}");
        assert!(log.contains("Merge vaimaca/t1: feat: b"), "{log}");
        assert!(!log.contains("Merge vaimaca/t2"), "{log}");
        let _ = std::fs::remove_dir_all(&repo);
    }
}
