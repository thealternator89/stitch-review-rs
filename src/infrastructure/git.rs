use std::collections::{HashMap, HashSet};
use std::path::{Component, Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use crate::domain::{
    AppSettings, CodeContextLine, PrDiffFile, PrDiffStatus, WorktreeCheckResult,
    WorktreeCleanResult, build_code_context_from_lines, lookup_remembered_repo_path,
    utf16_line_len,
};

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

fn git_command(cwd: &Path) -> tokio::process::Command {
    let mut cmd = tokio::process::Command::new("git");
    cmd.current_dir(cwd).stdin(Stdio::null());
    #[cfg(windows)]
    {
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    cmd
}

async fn run_git(cwd: &Path, args: &[&str]) -> anyhow::Result<String> {
    let output = git_command(cwd).args(args).output().await?;
    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        let detail = if !stderr.is_empty() {
            stderr
        } else {
            stdout.trim().to_string()
        };
        let code = output
            .status
            .code()
            .map(|c| c.to_string())
            .unwrap_or_else(|| "signal".to_string());
        anyhow::bail!("git {} failed (exit {code}): {detail}", args.join(" "));
    }
    Ok(stdout)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FetchedPrCommit {
    pub checkout_sha: String,
    pub head_sha: String,
    pub fetched_merge: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
#[allow(dead_code)]
pub struct VerifiedRepoPath {
    pub path: PathBuf,
    pub was_modified: bool,
}

#[derive(Debug, Clone, Default)]
pub struct GitService {
    active_worktrees: Arc<Mutex<HashSet<PathBuf>>>,
    repo_locks: Arc<Mutex<HashMap<PathBuf, Arc<tokio::sync::Mutex<()>>>>>,
    fetch_seq: Arc<AtomicU64>,
}

impl GitService {
    pub fn new() -> Self {
        Self::default()
    }

    fn canonical_or_raw(path: &Path) -> PathBuf {
        std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
    }

    fn repo_lock(&self, repo_root: &Path) -> Arc<tokio::sync::Mutex<()>> {
        let key = Self::canonical_or_raw(repo_root);
        let mut guard = self.repo_locks.lock().expect("repo_locks mutex poisoned");
        guard
            .entry(key)
            .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
            .clone()
    }

    #[allow(dead_code)]
    pub fn register_active_worktree(&self, path: &Path) {
        let mut guard = self
            .active_worktrees
            .lock()
            .expect("active_worktrees mutex poisoned");
        guard.insert(path.to_path_buf());
        guard.insert(Self::canonical_or_raw(path));
    }

    #[allow(dead_code)]
    pub fn unregister_active_worktree(&self, path: &Path) {
        let mut guard = self
            .active_worktrees
            .lock()
            .expect("active_worktrees mutex poisoned");
        guard.remove(path);
        guard.remove(&Self::canonical_or_raw(path));
    }

    pub fn is_active_worktree(&self, path: &Path) -> bool {
        let guard = self
            .active_worktrees
            .lock()
            .expect("active_worktrees mutex poisoned");
        guard.contains(path) || guard.contains(&Self::canonical_or_raw(path))
    }

    #[allow(dead_code)]
    pub async fn check_git_repo(&self, dir: &Path) -> anyhow::Result<bool> {
        if !dir.exists() {
            return Ok(false);
        }
        let output = git_command(dir)
            .args(["rev-parse", "--is-inside-work-tree"])
            .output()
            .await?;
        if !output.status.success() {
            return Ok(false);
        }
        let stdout = String::from_utf8_lossy(&output.stdout);
        Ok(stdout.trim() == "true")
    }

    #[allow(dead_code)]
    pub async fn get_repo_root(&self, dir: &Path) -> anyhow::Result<PathBuf> {
        let out = run_git(dir, &["rev-parse", "--show-toplevel"]).await?;
        let trimmed = out.trim();
        if trimmed.is_empty() {
            anyhow::bail!("git rev-parse --show-toplevel returned empty path");
        }
        Ok(PathBuf::from(trimmed))
    }

    #[allow(dead_code)]
    pub async fn verify_repo_path(&self, selected: &Path) -> anyhow::Result<VerifiedRepoPath> {
        if !self.check_git_repo(selected).await? {
            anyhow::bail!("Selected path is not inside a Git repository.");
        }
        let root = self.get_repo_root(selected).await?;
        let was_modified = match (std::fs::canonicalize(selected), std::fs::canonicalize(&root)) {
            (Ok(a), Ok(b)) => a != b,
            _ => selected != root,
        };
        Ok(VerifiedRepoPath {
            path: root,
            was_modified,
        })
    }

    #[allow(dead_code)]
    pub async fn get_remote_url(&self, repo: &Path) -> anyhow::Result<String> {
        let out = run_git(repo, &["config", "--get", "remote.origin.url"]).await?;
        Ok(out.trim().to_string())
    }

    #[allow(dead_code)]
    pub async fn has_uncommitted_changes(&self, repo: &Path) -> anyhow::Result<bool> {
        let out = run_git(repo, &["status", "--porcelain"]).await?;
        Ok(!out.trim().is_empty())
    }

    #[allow(dead_code)]
    pub async fn get_current_ref(&self, repo: &Path) -> anyhow::Result<String> {
        if let Ok(sym) = run_git(repo, &["symbolic-ref", "--short", "-q", "HEAD"]).await {
            let trimmed = sym.trim();
            if !trimmed.is_empty() {
                return Ok(trimmed.to_string());
            }
        }
        let sha = run_git(repo, &["rev-parse", "HEAD"]).await?;
        Ok(sha.trim().to_string())
    }

    #[allow(dead_code)]
    pub async fn restore_ref(&self, repo: &Path, ref_name: &str) -> anyhow::Result<()> {
        if self.has_uncommitted_changes(repo).await? {
            anyhow::bail!("Refusing to restore ref '{ref_name}': repository has uncommitted changes.");
        }
        run_git(repo, &["checkout", ref_name]).await?;
        Ok(())
    }

    async fn fetch_pr_commit_locked(
        &self,
        repo: &Path,
        pr_number: u64,
    ) -> anyhow::Result<FetchedPrCommit> {
        let seq = self.fetch_seq.fetch_add(1, Ordering::Relaxed) + 1;
        let temp_ref = format!(
            "refs/stitch-review/tmp/pr-{pr_number}-{}-{seq}",
            std::process::id()
        );
        let merge_refspec = format!("+refs/pull/{pr_number}/merge:{temp_ref}");
        let head_refspec = format!("+refs/pull/{pr_number}/head:{temp_ref}");

        let fetched_merge = run_git(
            repo,
            &["fetch", "--no-write-fetch-head", "origin", &merge_refspec],
        )
        .await
        .is_ok();
        if !fetched_merge
            && let Err(err) = run_git(
                repo,
                &["fetch", "--no-write-fetch-head", "origin", &head_refspec],
            )
            .await
        {
            let _ = run_git(repo, &["update-ref", "-d", &temp_ref]).await;
            return Err(err);
        }

        let rev_res = run_git(repo, &["rev-parse", &temp_ref]).await;
        let _ = run_git(repo, &["update-ref", "-d", &temp_ref]).await;
        let checkout_sha = rev_res?.trim().to_string();

        let head_sha = if fetched_merge {
            let parents = run_git(repo, &["log", "-1", "--format=%P", &checkout_sha])
                .await
                .unwrap_or_default();
            parents
                .split_whitespace()
                .nth(1)
                .map(ToString::to_string)
                .unwrap_or_else(|| checkout_sha.clone())
        } else {
            checkout_sha.clone()
        };

        Ok(FetchedPrCommit {
            checkout_sha,
            head_sha,
            fetched_merge,
        })
    }

    #[allow(dead_code)]
    pub async fn fetch_pr_commit(
        &self,
        repo: &Path,
        pr_number: u64,
    ) -> anyhow::Result<FetchedPrCommit> {
        let lock = self.repo_lock(repo);
        let _guard = lock.lock().await;
        self.fetch_pr_commit_locked(repo, pr_number).await
    }

    #[allow(dead_code)]
    pub async fn fetch_and_checkout_pr_commit(
        &self,
        repo: &Path,
        pr_number: u64,
    ) -> anyhow::Result<FetchedPrCommit> {
        let lock = self.repo_lock(repo);
        let _guard = lock.lock().await;
        let fetched = self.fetch_pr_commit_locked(repo, pr_number).await?;
        run_git(repo, &["checkout", &fetched.checkout_sha]).await?;
        Ok(fetched)
    }

    #[allow(dead_code)]
    pub async fn fetch_target_branch(&self, repo_root: &Path, target_branch: &str) {
        let mut branch = target_branch.trim();
        if let Some(stripped) = branch.strip_prefix("refs/heads/") {
            branch = stripped;
        }
        if let Some(stripped) = branch.strip_prefix("origin/") {
            branch = stripped;
        }
        if branch.is_empty() {
            return;
        }
        let refspec = format!("+refs/heads/{branch}:refs/remotes/origin/{branch}");
        let lock = self.repo_lock(repo_root);
        let _guard = lock.lock().await;
        let _ = run_git(
            repo_root,
            &["fetch", "--no-write-fetch-head", "origin", &refspec],
        )
        .await;
    }

    #[allow(dead_code)]
    pub async fn fetch_pr(&self, repo: &Path, pr_number: u64) -> anyhow::Result<String> {
        Ok(self.fetch_pr_commit(repo, pr_number).await?.checkout_sha)
    }

    #[allow(dead_code)]
    pub async fn fetch_and_checkout_pr(
        &self,
        repo: &Path,
        pr_number: u64,
    ) -> anyhow::Result<String> {
        Ok(self
            .fetch_and_checkout_pr_commit(repo, pr_number)
            .await?
            .checkout_sha)
    }

    #[allow(dead_code)]
    pub async fn get_diff_target(
        &self,
        repo: &Path,
        target_branch: &str,
        is_pr_merge_commit: bool,
    ) -> anyhow::Result<String> {
        if is_pr_merge_commit {
            let parents = run_git(repo, &["log", "-1", "--format=%P", "HEAD"]).await?;
            if parents.split_whitespace().count() > 1 {
                return Ok("HEAD~1".to_string());
            }
        }
        let mut trimmed = target_branch.trim();
        if let Some(stripped) = trimmed.strip_prefix("refs/heads/") {
            trimmed = stripped;
        }
        if trimmed.is_empty() {
            Ok("main".to_string())
        } else {
            Ok(trimmed.to_string())
        }
    }

    #[allow(dead_code)]
    pub async fn get_diff_files(
        &self,
        repo: &Path,
        target_branch: &str,
        is_pr_merge_commit: bool,
    ) -> anyhow::Result<Vec<PrDiffFile>> {
        let target = self
            .get_diff_target(repo, target_branch, is_pr_merge_commit)
            .await?;
        let candidates = if target == "HEAD~1" || target.starts_with("origin/") {
            vec![format!("{target}...HEAD"), format!("{target}..HEAD")]
        } else {
            vec![
                format!("origin/{target}...HEAD"),
                format!("origin/{target}..HEAD"),
                format!("{target}...HEAD"),
                format!("{target}..HEAD"),
            ]
        };

        let mut first_err: Option<anyhow::Error> = None;
        for range in candidates {
            match run_git(repo, &["diff", "--name-status", &range]).await {
                Ok(out) => return Ok(parse_diff_name_status(&out)),
                Err(err) => {
                    if first_err.is_none() {
                        first_err = Some(err);
                    }
                }
            }
        }
        Err(first_err.expect("candidates is non-empty"))
    }

    /// Reads the full contents of a repository-relative file at a specific commit
    /// using `git show <commit>:<path>`, without modifying the user's working tree.
    pub async fn read_file_at_commit(
        &self,
        repo_path: &Path,
        commit_sha: &str,
        rel_file_path: &str,
    ) -> anyhow::Result<Vec<String>> {
        let sha = validate_commit_ref(commit_sha)?;
        let safe_path = normalize_safe_rel_path(rel_file_path)
            .ok_or_else(|| anyhow::anyhow!("Invalid repository-relative file path: '{rel_file_path}'"))?;
        let spec = format!("{sha}:{safe_path}");
        let content = run_git(repo_path, &["show", &spec]).await?;
        Ok(content.lines().map(ToString::to_string).collect())
    }

    async fn remove_worktree_locked(
        &self,
        repo_root: &Path,
        worktree_path: &Path,
    ) -> anyhow::Result<()> {
        self.unregister_active_worktree(worktree_path);
        let wt_str = worktree_path.to_string_lossy().into_owned();
        let remove_res = run_git(repo_root, &["worktree", "remove", "--force", &wt_str]).await;
        if remove_res.is_err() || worktree_path.exists() {
            if worktree_path.exists() {
                tokio::fs::remove_dir_all(worktree_path).await?;
            }
            let _ = run_git(repo_root, &["worktree", "prune"]).await;
        }
        Ok(())
    }

    #[allow(dead_code)]
    pub async fn add_worktree(
        &self,
        repo_root: &Path,
        worktree_path: &Path,
        commit_or_ref: &str,
    ) -> anyhow::Result<()> {
        let lock = self.repo_lock(repo_root);
        let _guard = lock.lock().await;
        if let Some(parent) = worktree_path.parent() {
            tokio::fs::create_dir_all(parent).await?;
        }
        if worktree_path.exists() {
            let _ = self.remove_worktree_locked(repo_root, worktree_path).await;
        }
        let wt_str = worktree_path.to_string_lossy().into_owned();
        run_git(
            repo_root,
            &["worktree", "add", "--detach", &wt_str, commit_or_ref],
        )
        .await?;
        self.register_active_worktree(worktree_path);
        Ok(())
    }

    #[allow(dead_code)]
    pub async fn remove_worktree(
        &self,
        repo_root: &Path,
        worktree_path: &Path,
    ) -> anyhow::Result<()> {
        let lock = self.repo_lock(repo_root);
        let _guard = lock.lock().await;
        self.remove_worktree_locked(repo_root, worktree_path).await
    }

    #[allow(dead_code)]
    pub fn sanitize_name(name: &str, fallback: &str) -> String {
        let mut out = String::with_capacity(name.len());
        let mut last_dash = false;
        for ch in name.chars() {
            if ch.is_ascii_alphanumeric() || ch == '_' || ch == '-' {
                out.push(ch);
                last_dash = false;
            } else if !last_dash {
                out.push('-');
                last_dash = true;
            }
        }
        let trimmed = out.trim_matches(|c| c == '-' || c == '_');
        if trimmed.is_empty() {
            fallback.to_string()
        } else {
            trimmed.to_string()
        }
    }

    #[allow(dead_code)]
    pub fn sanitize_repo_name(repo_root: &Path) -> String {
        let raw = repo_root
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        Self::sanitize_name(&raw, "repo")
    }

    #[allow(dead_code)]
    pub fn build_worktree_path(
        base_dir: &Path,
        repo_slug: &str,
        pr_number: u64,
        job_id: &str,
    ) -> PathBuf {
        let safe_slug = Self::sanitize_name(repo_slug, "repo");
        let safe_job = Self::sanitize_name(job_id, "job");
        base_dir.join(format!("{safe_slug}_pr_{pr_number}_{safe_job}"))
    }

    pub fn check_worktrees(&self, base_dir: &Path) -> anyhow::Result<WorktreeCheckResult> {
        if !base_dir.exists() {
            return Ok(WorktreeCheckResult::default());
        }
        let mut directories = Vec::new();
        for entry in std::fs::read_dir(base_dir)? {
            let entry = match entry {
                Ok(e) => e,
                Err(_) => continue,
            };
            let path = entry.path();
            if !path.is_dir() {
                continue;
            }
            if self.is_active_worktree(&path) {
                continue;
            }

            let dot_git = path.join(".git");
            let has_worktree_git_file = dot_git.is_file()
                && std::fs::read_to_string(&dot_git)
                    .map(|content| content.replace('\\', "/").contains(".git/worktrees/"))
                    .unwrap_or(false);

            let name = entry.file_name().to_string_lossy().into_owned();
            let has_stitch_naming =
                name.contains("_pr_") || name.contains("_tshirt_") || name.contains("_ticket_");

            if has_worktree_git_file || has_stitch_naming {
                directories.push(path);
            }
        }
        directories.sort();
        Ok(WorktreeCheckResult { directories })
    }

    pub async fn clean_worktrees(&self, base_dir: &Path) -> anyhow::Result<WorktreeCleanResult> {
        let check = self.check_worktrees(base_dir)?;
        let mut result = WorktreeCleanResult::default();

        for dir in check.directories {
            if self.is_active_worktree(&dir) {
                continue;
            }
            let parent_repo = infer_parent_repo_from_worktree(&dir);
            let repo_lock = parent_repo
                .as_ref()
                .filter(|repo_root| repo_root.is_dir())
                .map(|repo_root| self.repo_lock(repo_root));
            let _repo_guard = match repo_lock {
                Some(ref lock) => Some(lock.lock().await),
                None => None,
            };
            if self.is_active_worktree(&dir) {
                continue;
            }
            let mut removed_via_git = false;

            if let Some(ref repo_root) = parent_repo
                && repo_root.is_dir()
            {
                let dir_str = dir.to_string_lossy().into_owned();
                if run_git(repo_root, &["worktree", "remove", "--force", &dir_str])
                    .await
                    .is_ok()
                    && !dir.exists()
                {
                    removed_via_git = true;
                }
            }

            if removed_via_git {
                if let Some(ref repo_root) = parent_repo
                    && repo_root.is_dir()
                {
                    let _ = run_git(repo_root, &["worktree", "prune"]).await;
                }
                result.removed += 1;
                continue;
            }

            match tokio::fs::remove_dir_all(&dir).await {
                Ok(()) => {
                    if let Some(ref repo_root) = parent_repo
                        && repo_root.is_dir()
                    {
                        let _ = run_git(repo_root, &["worktree", "prune"]).await;
                    }
                    result.removed += 1;
                }
                Err(err) => {
                    result
                        .errors
                        .push(format!("Failed to remove {}: {err}", dir.display()));
                }
            }
        }

        Ok(result)
    }
}

fn infer_parent_repo_from_worktree(worktree_dir: &Path) -> Option<PathBuf> {
    let dot_git = worktree_dir.join(".git");
    if !dot_git.is_file() {
        return None;
    }
    let content = std::fs::read_to_string(&dot_git).ok()?;
    let gitdir_line = content
        .lines()
        .find_map(|line| line.trim().strip_prefix("gitdir:"))?;
    let raw_gitdir = gitdir_line.trim().replace('\\', "/");
    let gitdir_path = if Path::new(&raw_gitdir).is_absolute() {
        PathBuf::from(&raw_gitdir)
    } else {
        worktree_dir.join(&raw_gitdir)
    };
    let worktrees_dir = gitdir_path.parent()?;
    if worktrees_dir.file_name()?.to_str()? != "worktrees" {
        return None;
    }
    let dot_git_dir = worktrees_dir.parent()?;
    if dot_git_dir.file_name()?.to_str()? != ".git" {
        return None;
    }
    dot_git_dir.parent().map(Path::to_path_buf)
}

pub fn parse_diff_name_status(output: &str) -> Vec<PrDiffFile> {
    output
        .lines()
        .filter_map(|line| {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                return None;
            }
            let parts: Vec<&str> = trimmed.split('\t').collect();
            let code = parts.first()?.trim();
            if code.is_empty() {
                return None;
            }
            let (status, raw_path) = if code.starts_with('R') {
                (
                    PrDiffStatus::Renamed,
                    parts.get(2).or_else(|| parts.get(1))?.trim(),
                )
            } else {
                let st = match code.chars().next()? {
                    'A' => PrDiffStatus::Added,
                    'D' => PrDiffStatus::Deleted,
                    'M' => PrDiffStatus::Modified,
                    'T' => PrDiffStatus::TypeChanged,
                    _ => PrDiffStatus::Unknown,
                };
                (st, parts.get(1)?.trim())
            };
            let normalized = raw_path.replace('\\', "/");
            if normalized.is_empty() {
                return None;
            }
            Some(PrDiffFile {
                path: normalized,
                status,
            })
        })
        .collect()
}

pub fn resolve_repo_path(settings: &AppSettings, repo_name: &str) -> Option<PathBuf> {
    if let Some(remembered) = lookup_remembered_repo_path(settings, repo_name) {
        return Some(remembered);
    }

    let root = settings.default_repos_dir.as_deref()?;
    if !root.is_dir() {
        return None;
    }

    let trimmed = repo_name.trim();
    if trimmed.is_empty() {
        return None;
    }

    let normalized = trimmed.replace('\\', "/");
    let leaf_name = normalized
        .rsplit('/')
        .next()
        .unwrap_or(&normalized)
        .trim();

    if normalized.contains('/') {
        let has_unsafe = Path::new(&normalized)
            .components()
            .any(|c| matches!(c, Component::ParentDir | Component::RootDir | Component::Prefix(_)));
        if !has_unsafe {
            let nested = root.join(&normalized);
            if nested.is_dir() {
                return Some(nested);
            }
        }
    }

    let mut exact_match: Option<PathBuf> = None;
    let mut git_ci_match: Option<PathBuf> = None;
    let mut ci_match: Option<PathBuf> = None;
    if let Ok(entries) = std::fs::read_dir(root) {
        for entry in entries.flatten() {
            let path = entry.path();
            if !path.is_dir() {
                continue;
            }
            let dir_name = entry.file_name().to_string_lossy().into_owned();
            if dir_name == trimmed || (!leaf_name.is_empty() && dir_name == leaf_name) {
                if path.join(".git").exists() {
                    return Some(path);
                }
                if exact_match.is_none() {
                    exact_match = Some(path);
                }
            } else if dir_name.eq_ignore_ascii_case(trimmed)
                || (!leaf_name.is_empty() && dir_name.eq_ignore_ascii_case(leaf_name))
            {
                if path.join(".git").exists() {
                    if git_ci_match.is_none() {
                        git_ci_match = Some(path);
                    }
                } else if ci_match.is_none() {
                    ci_match = Some(path);
                }
            }
        }
    }

    exact_match.or(git_ci_match).or(ci_match)
}

fn has_windows_drive_prefix(path: &str) -> bool {
    let bytes = path.as_bytes();
    bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':'
}

/// Validates and normalizes a repository-relative file path (`\` -> `/`, trims,
/// strips leading `./`). Rejects empty paths, absolute paths, Windows drive letters,
/// `..` traversal, and interior NUL bytes.
pub fn normalize_safe_rel_path(rel_file_path: &str) -> Option<String> {
    if rel_file_path.contains('\0') {
        return None;
    }

    let normalized = rel_file_path.trim().replace('\\', "/");
    if normalized.is_empty() || has_windows_drive_prefix(&normalized) || normalized.starts_with('/')
    {
        return None;
    }

    let mut stripped = normalized.as_str();
    while let Some(rest) = stripped.strip_prefix("./") {
        stripped = rest;
    }
    if stripped.is_empty() {
        return None;
    }

    let rel_path = Path::new(stripped);
    for comp in rel_path.components() {
        if matches!(
            comp,
            Component::ParentDir | Component::RootDir | Component::Prefix(_)
        ) {
            return None;
        }
    }

    Some(stripped.to_string())
}

pub fn validate_commit_ref(commit_sha: &str) -> anyhow::Result<String> {
    let sha = commit_sha.trim();
    if sha.is_empty() {
        anyhow::bail!("Commit SHA cannot be empty.");
    }
    if sha.starts_with('-') {
        anyhow::bail!("Invalid commit ref: '{sha}'");
    }
    if sha
        .chars()
        .any(|c| c.is_whitespace() || c == ':' || c == '\0')
    {
        anyhow::bail!("Invalid commit ref: '{sha}'");
    }
    Ok(sha.to_string())
}

pub fn extract_file_context(
    repo_path: &Path,
    rel_file_path: &str,
    target_line: usize,
    context_size: usize,
) -> Option<Vec<CodeContextLine>> {
    if target_line == 0 {
        return None;
    }

    let safe_rel = normalize_safe_rel_path(rel_file_path)?;
    let canon_repo = std::fs::canonicalize(repo_path).ok()?;
    let canon_full = std::fs::canonicalize(canon_repo.join(Path::new(&safe_rel))).ok()?;
    if !canon_full.starts_with(&canon_repo) || !canon_full.is_file() {
        return None;
    }

    let content = std::fs::read_to_string(&canon_full).ok()?;
    let all_lines: Vec<String> = content.lines().map(ToString::to_string).collect();
    build_code_context_from_lines(&all_lines, target_line, context_size)
}

#[allow(dead_code)]
pub fn extract_file_line_length(
    repo_path: &Path,
    rel_file_path: &str,
    target_line: usize,
) -> Option<usize> {
    let lines = extract_file_context(repo_path, rel_file_path, target_line, 0)?;
    lines
        .into_iter()
        .find(|cl| cl.is_target && cl.line == target_line)
        .map(|cl| utf16_line_len(&cl.text))
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Utc;
    use std::process::Command as StdCommand;

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "stitch_review_git_{name}_{}",
            Utc::now().timestamp_nanos_opt().unwrap_or(0)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn run_git_sync(cwd: &Path, args: &[&str]) -> String {
        let out = StdCommand::new("git")
            .current_dir(cwd)
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {} failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    #[test]
    fn parse_diff_name_status_handles_all_statuses_and_renames() {
        let raw = "\
A\tsrc/new_file.rs
M\tsrc\\modified.rs
D\tsrc/removed.rs
R100\tsrc/old_name.rs\tsrc/new_name.rs
T\tsrc/symlink_changed.txt
X\tsrc/other.txt
";
        let files = parse_diff_name_status(raw);
        assert_eq!(files.len(), 6);
        assert_eq!(files[0].status, PrDiffStatus::Added);
        assert_eq!(files[0].path, "src/new_file.rs");
        assert_eq!(files[1].status, PrDiffStatus::Modified);
        assert_eq!(files[1].path, "src/modified.rs");
        assert_eq!(files[2].status, PrDiffStatus::Deleted);
        assert_eq!(files[2].path, "src/removed.rs");
        assert_eq!(files[3].status, PrDiffStatus::Renamed);
        assert_eq!(files[3].path, "src/new_name.rs");
        assert_eq!(files[4].status, PrDiffStatus::TypeChanged);
        assert_eq!(files[4].path, "src/symlink_changed.txt");
        assert_eq!(files[5].status, PrDiffStatus::Unknown);
        assert_eq!(files[5].path, "src/other.txt");
    }

    #[test]
    fn extract_file_context_enforces_path_traversal_safety_and_clamping() {
        let root = temp_dir("context");
        let repo = root.join("repo");
        let outside = root.join("outside.txt");
        std::fs::create_dir_all(repo.join("src/sub")).unwrap();
        std::fs::write(&outside, "secret line\n").unwrap();

        let mut lines = String::new();
        for i in 1..=60 {
            if i == 30 {
                lines.push_str("let rocket = \"🚀\";\n");
            } else {
                lines.push_str(&format!("line {i}\n"));
            }
        }
        std::fs::write(repo.join("src/main.rs"), &lines).unwrap();

        // Normal extraction + context clamping to MAX_CONTEXT_LINES (25)
        let ctx = extract_file_context(&repo, "./src/main.rs", 30, 50).unwrap();
        assert_eq!(ctx.first().unwrap().line, 5);
        assert_eq!(ctx.last().unwrap().line, 55);
        let target = ctx.iter().find(|l| l.is_target).unwrap();
        assert_eq!(target.line, 30);
        assert_eq!(target.text, "let rocket = \"🚀\";");
        assert_eq!(extract_file_line_length(&repo, "src/main.rs", 30), Some(18));

        // Traversal and invalid cases rejected
        assert!(extract_file_context(&repo, "src/main.rs", 0, 2).is_none());
        assert!(extract_file_context(&repo, "src/main.rs", 61, 2).is_none());
        assert!(extract_file_context(&repo, "", 1, 2).is_none());
        assert!(extract_file_context(&repo, "../outside.txt", 1, 2).is_none());
        assert!(extract_file_context(&repo, "src/../../outside.txt", 1, 2).is_none());
        assert!(extract_file_context(&repo, "/etc/passwd", 1, 2).is_none());
        assert!(extract_file_context(&repo, "C:\\Windows\\win.ini", 1, 2).is_none());

        #[cfg(unix)]
        {
            let link = repo.join("src/escape.txt");
            std::os::unix::fs::symlink(&outside, &link).unwrap();
            assert!(extract_file_context(&repo, "src/escape.txt", 1, 2).is_none());
        }

        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn read_file_at_commit_reads_exact_snapshot_and_rejects_traversal() {
        let root = temp_dir("read-at-commit");
        let repo = root.join("repo");
        std::fs::create_dir_all(repo.join("src")).unwrap();

        run_git_sync(&repo, &["init", "-b", "main"]);
        run_git_sync(&repo, &["config", "user.email", "test@example.com"]);
        run_git_sync(&repo, &["config", "user.name", "Test User"]);

        std::fs::write(repo.join("src/app.rs"), "line one\nline two\nline three\n").unwrap();
        run_git_sync(&repo, &["add", "."]);
        run_git_sync(&repo, &["commit", "-m", "initial"]);
        let sha_v1 = run_git_sync(&repo, &["rev-parse", "HEAD"]);

        // Switch branch and dirty the working tree.
        run_git_sync(&repo, &["checkout", "-b", "other"]);
        std::fs::write(repo.join("src/app.rs"), "modified\n").unwrap();
        run_git_sync(&repo, &["add", "."]);
        run_git_sync(&repo, &["commit", "-m", "v2"]);
        std::fs::write(repo.join("src/app.rs"), "dirty working tree\n").unwrap();

        let git = GitService::new();
        let lines = git
            .read_file_at_commit(&repo, &sha_v1, "./src\\app.rs")
            .await
            .unwrap();
        assert_eq!(lines, vec!["line one", "line two", "line three"]);

        // Reject invalid paths and commit refs.
        assert!(
            git.read_file_at_commit(&repo, &sha_v1, "../secret.txt")
                .await
                .is_err()
        );
        assert!(
            git.read_file_at_commit(&repo, &sha_v1, "/etc/passwd")
                .await
                .is_err()
        );
        assert!(
            git.read_file_at_commit(&repo, "-invalid", "src/app.rs")
                .await
                .is_err()
        );
        assert!(
            git.read_file_at_commit(&repo, "abc:def", "src/app.rs")
                .await
                .is_err()
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn resolve_repo_path_prefers_remembered_then_auto_matches_default_root() {
        let root = temp_dir("resolve");
        let repos_root = root.join("repos");
        let remembered_repo = root.join("custom/remembered-api");
        let matched_repo = repos_root.join("My-Service");
        std::fs::create_dir_all(remembered_repo.join(".git")).unwrap();
        std::fs::create_dir_all(matched_repo.join(".git")).unwrap();

        let mut settings = AppSettings {
            default_repos_dir: Some(repos_root),
            ..Default::default()
        };
        settings
            .repo_paths
            .insert("api-core".into(), remembered_repo.clone());

        assert_eq!(
            resolve_repo_path(&settings, "api-core"),
            Some(remembered_repo)
        );
        assert_eq!(
            resolve_repo_path(&settings, "my-service"),
            Some(matched_repo.clone())
        );
        assert_eq!(
            resolve_repo_path(&settings, "octocat/My-Service"),
            Some(matched_repo)
        );
        assert_eq!(resolve_repo_path(&settings, "missing-repo"), None);

        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn git_service_worktree_diff_and_orphan_cleanup_flow() {
        let root = temp_dir("integration");
        let origin = root.join("origin.git");
        let clone_dir = root.join("local-repo");
        let worktree_base = root.join("worktrees");
        std::fs::create_dir_all(&origin).unwrap();
        std::fs::create_dir_all(&worktree_base).unwrap();

        run_git_sync(&origin, &["init", "--bare", "-b", "main"]);
        run_git_sync(
            &root,
            &[
                "clone",
                origin.to_str().unwrap(),
                clone_dir.to_str().unwrap(),
            ],
        );
        run_git_sync(&clone_dir, &["checkout", "-b", "main"]);
        std::fs::create_dir_all(clone_dir.join("src")).unwrap();
        std::fs::write(clone_dir.join("src/lib.rs"), "pub fn base() {}\n").unwrap();
        run_git_sync(&clone_dir, &["add", "."]);
        run_git_sync(
            &clone_dir,
            &[
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.com",
                "-c",
                "commit.gpgsign=false",
                "commit",
                "-m",
                "initial",
            ],
        );
        run_git_sync(&clone_dir, &["push", "-u", "origin", "main"]);

        // Create PR branch and push to refs/pull/42/head on origin
        run_git_sync(&clone_dir, &["checkout", "-b", "feat/pr42"]);
        std::fs::write(
            clone_dir.join("src/lib.rs"),
            "pub fn base() {}\npub fn added() {}\n",
        )
        .unwrap();
        std::fs::write(clone_dir.join("src/extra.rs"), "pub const X: i32 = 1;\n").unwrap();
        run_git_sync(&clone_dir, &["add", "."]);
        run_git_sync(
            &clone_dir,
            &[
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.com",
                "-c",
                "commit.gpgsign=false",
                "commit",
                "-m",
                "pr 42 changes",
            ],
        );
        run_git_sync(&clone_dir, &["push", "origin", "HEAD:refs/pull/42/head"]);
        run_git_sync(&clone_dir, &["checkout", "main"]);
        run_git_sync(&clone_dir, &["branch", "-D", "feat/pr42"]);

        let git = GitService::new();
        let verified = git.verify_repo_path(&clone_dir.join("src")).await.unwrap();
        assert!(verified.was_modified);
        assert_eq!(
            std::fs::canonicalize(&verified.path).unwrap(),
            std::fs::canonicalize(&clone_dir).unwrap()
        );
        assert!(!git.check_git_repo(&root.join("missing")).await.unwrap());
        assert_eq!(git.get_current_ref(&clone_dir).await.unwrap(), "main");
        assert!(!git.has_uncommitted_changes(&clone_dir).await.unwrap());

        let pr_sha = git.fetch_pr(&clone_dir, 42).await.unwrap();
        let wt_active =
            GitService::build_worktree_path(&worktree_base, "local-repo", 42, "job-1");
        git.add_worktree(&clone_dir, &wt_active, &pr_sha)
            .await
            .unwrap();

        let diffs = git.get_diff_files(&wt_active, "main", false).await.unwrap();
        assert!(diffs.iter().any(|d| d.path == "src/lib.rs" && d.status == PrDiffStatus::Modified));
        assert!(diffs.iter().any(|d| d.path == "src/extra.rs" && d.status == PrDiffStatus::Added));

        // Add an orphan worktree and verify active one is skipped while orphan is detected & cleaned
        let wt_orphan =
            GitService::build_worktree_path(&worktree_base, "local-repo", 42, "orphan");
        git.add_worktree(&clone_dir, &wt_orphan, &pr_sha)
            .await
            .unwrap();
        git.unregister_active_worktree(&wt_orphan);

        let check = git.check_worktrees(&worktree_base).unwrap();
        assert_eq!(check.directories.len(), 1);
        assert_eq!(
            std::fs::canonicalize(&check.directories[0]).unwrap(),
            std::fs::canonicalize(&wt_orphan).unwrap()
        );

        let cleaned = git.clean_worktrees(&worktree_base).await.unwrap();
        assert_eq!(cleaned.removed, 1);
        assert!(cleaned.errors.is_empty());
        assert!(!wt_orphan.exists());
        assert!(wt_active.exists());

        git.remove_worktree(&clone_dir, &wt_active).await.unwrap();
        assert!(!wt_active.exists());

        // Dirty repo blocks restore_ref
        std::fs::write(clone_dir.join("dirty.txt"), "dirty").unwrap();
        assert!(git.has_uncommitted_changes(&clone_dir).await.unwrap());
        assert!(git.restore_ref(&clone_dir, "main").await.is_err());

        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn fetch_pr_commit_extracts_source_head_for_merge_ref_and_keeps_head_ref_unchanged() {
        let root = temp_dir("fetch_pr_commit");
        let origin = root.join("origin.git");
        let clone_dir = root.join("local-repo");
        std::fs::create_dir_all(&origin).unwrap();

        run_git_sync(&origin, &["init", "--bare", "-b", "main"]);
        run_git_sync(
            &root,
            &[
                "clone",
                origin.to_str().unwrap(),
                clone_dir.to_str().unwrap(),
            ],
        );
        run_git_sync(&clone_dir, &["checkout", "-b", "main"]);
        std::fs::write(clone_dir.join("base.txt"), "base\n").unwrap();
        run_git_sync(&clone_dir, &["add", "."]);
        run_git_sync(
            &clone_dir,
            &[
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.com",
                "-c",
                "commit.gpgsign=false",
                "commit",
                "-m",
                "base",
            ],
        );
        let main_sha = run_git_sync(&clone_dir, &["rev-parse", "HEAD"]);
        run_git_sync(&clone_dir, &["push", "-u", "origin", "main"]);

        // Create a PR branch whose head commit is itself a merge commit (e.g., author merged main)
        run_git_sync(&clone_dir, &["checkout", "-b", "feat/pr-with-merge"]);
        std::fs::write(clone_dir.join("feat.txt"), "feat\n").unwrap();
        run_git_sync(&clone_dir, &["add", "."]);
        run_git_sync(
            &clone_dir,
            &[
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.com",
                "-c",
                "commit.gpgsign=false",
                "commit",
                "-m",
                "feat",
            ],
        );
        let feat_sha = run_git_sync(&clone_dir, &["rev-parse", "HEAD"]);

        // Advance main and merge it into feat so feat_merge_sha has 2 parents
        run_git_sync(&clone_dir, &["checkout", "main"]);
        std::fs::write(clone_dir.join("main2.txt"), "main2\n").unwrap();
        run_git_sync(&clone_dir, &["add", "."]);
        run_git_sync(
            &clone_dir,
            &[
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.com",
                "-c",
                "commit.gpgsign=false",
                "commit",
                "-m",
                "main2",
            ],
        );
        let main2_sha = run_git_sync(&clone_dir, &["rev-parse", "HEAD"]);
        run_git_sync(&clone_dir, &["push", "origin", "main"]);

        run_git_sync(&clone_dir, &["checkout", "feat/pr-with-merge"]);
        run_git_sync(
            &clone_dir,
            &[
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.com",
                "-c",
                "commit.gpgsign=false",
                "merge",
                "--no-ff",
                "main",
                "-m",
                "merge main into feat",
            ],
        );
        let pr_head_merge_sha = run_git_sync(&clone_dir, &["rev-parse", "HEAD"]);
        assert_ne!(feat_sha, pr_head_merge_sha);
        assert_ne!(main_sha, main2_sha);

        // PR #10: only refs/pull/10/head exists -> head_sha must equal checkout_sha (NOT parent 2!)
        run_git_sync(&clone_dir, &["push", "origin", "HEAD:refs/pull/10/head"]);

        // PR #11: refs/pull/11/merge exists (parent 1 = main2_sha, parent 2 = pr_head_merge_sha)
        run_git_sync(&clone_dir, &["checkout", "main"]);
        run_git_sync(
            &clone_dir,
            &[
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.com",
                "-c",
                "commit.gpgsign=false",
                "merge",
                "--no-ff",
                "feat/pr-with-merge",
                "-m",
                "synthetic PR merge",
            ],
        );
        let synthetic_merge_sha = run_git_sync(&clone_dir, &["rev-parse", "HEAD"]);
        run_git_sync(&clone_dir, &["push", "origin", "HEAD:refs/pull/11/merge"]);
        run_git_sync(&clone_dir, &["checkout", "main"]);

        let git = GitService::new();
        let wt_base = root.join("worktrees");
        let fetched_head = git.fetch_pr_commit(&clone_dir, 10).await.unwrap();
        assert!(!fetched_head.fetched_merge);
        assert_eq!(fetched_head.checkout_sha, pr_head_merge_sha);
        assert_eq!(fetched_head.head_sha, pr_head_merge_sha);

        let wt_head = GitService::build_worktree_path(&wt_base, "local-repo", 10, "job-head");
        git.add_worktree(&clone_dir, &wt_head, &fetched_head.checkout_sha)
            .await
            .unwrap();
        let head_diffs = git
            .get_diff_files(&wt_head, "main", fetched_head.fetched_merge)
            .await
            .unwrap();
        assert_eq!(head_diffs.len(), 1);
        assert_eq!(head_diffs[0].path, "feat.txt");
        git.remove_worktree(&clone_dir, &wt_head).await.unwrap();

        let fetched_merge = git.fetch_pr_commit(&clone_dir, 11).await.unwrap();
        assert!(fetched_merge.fetched_merge);
        assert_eq!(fetched_merge.checkout_sha, synthetic_merge_sha);
        assert_eq!(fetched_merge.head_sha, pr_head_merge_sha);

        let wt_merge = GitService::build_worktree_path(&wt_base, "local-repo", 11, "job-merge");
        git.add_worktree(&clone_dir, &wt_merge, &fetched_merge.checkout_sha)
            .await
            .unwrap();
        let merge_diffs = git
            .get_diff_files(&wt_merge, "main", fetched_merge.fetched_merge)
            .await
            .unwrap();
        assert_eq!(merge_diffs.len(), 1);
        assert_eq!(merge_diffs[0].path, "feat.txt");
        git.remove_worktree(&clone_dir, &wt_merge).await.unwrap();

        let leftover_refs = run_git_sync(&clone_dir, &["for-each-ref", "refs/stitch-review"]);
        assert!(
            leftover_refs.is_empty(),
            "expected no leftover temporary refs, found: {leftover_refs}"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn get_diff_files_prefers_fresh_origin_target_over_stale_local_branch() {
        let root = temp_dir("stale_local_target");
        let origin = root.join("origin.git");
        let clone_dir = root.join("local-repo");
        let second_clone = root.join("second-repo");
        let wt_base = root.join("worktrees");
        std::fs::create_dir_all(&origin).unwrap();
        std::fs::create_dir_all(&wt_base).unwrap();

        run_git_sync(&origin, &["init", "--bare", "-b", "main"]);
        run_git_sync(
            &root,
            &[
                "clone",
                origin.to_str().unwrap(),
                clone_dir.to_str().unwrap(),
            ],
        );
        run_git_sync(&clone_dir, &["checkout", "-b", "main"]);
        std::fs::write(clone_dir.join("base.txt"), "base\n").unwrap();
        run_git_sync(&clone_dir, &["add", "."]);
        run_git_sync(
            &clone_dir,
            &[
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.com",
                "-c",
                "commit.gpgsign=false",
                "commit",
                "-m",
                "base",
            ],
        );
        run_git_sync(&clone_dir, &["push", "-u", "origin", "main"]);

        // Second clone advances origin/main and pushes PR #77 from the new main,
        // leaving clone_dir's local `main` stale.
        run_git_sync(
            &root,
            &[
                "clone",
                origin.to_str().unwrap(),
                second_clone.to_str().unwrap(),
            ],
        );
        run_git_sync(&second_clone, &["checkout", "main"]);
        std::fs::write(second_clone.join("upstream_only.txt"), "upstream\n").unwrap();
        run_git_sync(&second_clone, &["add", "."]);
        run_git_sync(
            &second_clone,
            &[
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.com",
                "-c",
                "commit.gpgsign=false",
                "commit",
                "-m",
                "advance origin/main",
            ],
        );
        run_git_sync(&second_clone, &["push", "origin", "main"]);

        run_git_sync(&second_clone, &["checkout", "-b", "feat/pr77"]);
        std::fs::write(second_clone.join("pr77_only.txt"), "pr77\n").unwrap();
        run_git_sync(&second_clone, &["add", "."]);
        run_git_sync(
            &second_clone,
            &[
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.com",
                "-c",
                "commit.gpgsign=false",
                "commit",
                "-m",
                "pr 77",
            ],
        );
        run_git_sync(&second_clone, &["push", "origin", "HEAD:refs/pull/77/head"]);

        let git = GitService::new();
        let fetched = git.fetch_pr_commit(&clone_dir, 77).await.unwrap();
        assert!(!fetched.fetched_merge);
        git.fetch_target_branch(&clone_dir, "main").await;

        let wt = GitService::build_worktree_path(&wt_base, "local-repo", 77, "job-77");
        git.add_worktree(&clone_dir, &wt, &fetched.checkout_sha)
            .await
            .unwrap();
        let diffs = git
            .get_diff_files(&wt, "main", fetched.fetched_merge)
            .await
            .unwrap();
        assert_eq!(diffs.len(), 1);
        assert_eq!(diffs[0].path, "pr77_only.txt");

        git.remove_worktree(&clone_dir, &wt).await.unwrap();
        let _ = std::fs::remove_dir_all(&root);
    }
}
