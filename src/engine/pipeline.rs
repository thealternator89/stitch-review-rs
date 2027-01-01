use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use async_trait::async_trait;
use chrono::Utc;
use serde_json::Value;
use tokio::sync::{Mutex, mpsc, watch};
use tokio::task::JoinSet;

use crate::domain::{
    AppSettings, CopilotModelInfo, CopilotUsage, KnownDoc, ManualDraftComment,
    PersistedPrReview, PhaseProgress, PhaseRunStatus, PhaseUsage, PrDiffFile, PrErrorInfo, PrFlag,
    PrMetadata, PrWorkspaceState, ReviewComment, ReviewCommentStatus, ReviewCommentType,
    ReviewPhase, TicketData, resolve_billing_multiplier,
};
use crate::engine::critic::apply_critic_decisions;
use crate::engine::prompts::{
    PromptContextComment, PromptFlag, ReviewerAgentInput, build_critic_prompt,
    build_phase_review_prompt,
};
use crate::engine::scheduler::{
    JobExecutionContext, JobExecutionOutcome, JobProgressUpdate, ReviewJobExecutor,
};
use crate::infrastructure::copilot::tools::{
    create_report_intent_tool, create_request_documentation_tool,
    create_view_existing_comments_tool,
};
use crate::infrastructure::copilot::{
    CopilotService, SessionOptions, StreamError, StreamEvent, resolve_model_display_name,
    resolve_model_override, send_and_collect_stream,
};
use crate::infrastructure::database::Database;
use crate::infrastructure::git::{GitService, extract_file_context};
use crate::infrastructure::phase_loader::{
    filter_phase_files, load_critic_instruction_from_dir, load_phases_from_dir,
};
use crate::infrastructure::providers::confluence::extract_urls;
use crate::infrastructure::providers::{
    CodeReviewProvider, DocumentationProvider, create_code_review_provider_for_host,
    create_documentation_provider, create_issue_tracker_provider,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CheckoutError {
    Cancelled,
    Other(String),
}

#[derive(Debug, Clone)]
pub enum CheckoutCleanup {
    Worktree {
        repo_root: PathBuf,
        worktree_path: PathBuf,
    },
}

#[derive(Debug, Clone)]
pub struct CheckoutResult {
    pub effective_repo_path: PathBuf,
    pub remote_url: Option<String>,
    pub commit_sha: String,
    pub diff_files: Vec<PrDiffFile>,
    pub cleanup: CheckoutCleanup,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ParsedReviewLine {
    Status(String),
    Comment(Box<ReviewComment>),
}

pub fn pr_lookup_identifier(provider: &dyn CodeReviewProvider, pr: &PrMetadata) -> String {
    if let Some(url) = pr.url.as_deref().map(str::trim).filter(|s| !s.is_empty())
        && provider.parse_pr_url(url).is_some()
    {
        return url.to_string();
    }
    pr.id.clone()
}

pub fn phase_attaches(phase: &ReviewPhase, kind: &str) -> bool {
    phase
        .attach
        .iter()
        .any(|a| a.trim().eq_ignore_ascii_case(kind))
}

fn normalize_rel_path(path: &str) -> String {
    let mut s = path.trim().replace('\\', "/");
    while let Some(rest) = s.strip_prefix("./") {
        s = rest.to_string();
    }
    s.trim_start_matches('/').to_string()
}

fn matches_phase_target(target_phase_id: Option<&str>, phase_id: &str) -> bool {
    match target_phase_id.map(str::trim).filter(|s| !s.is_empty()) {
        None => true,
        Some(target) => target.eq_ignore_ascii_case(phase_id.trim()),
    }
}

pub fn build_phase_agent_input(
    phase: &ReviewPhase,
    eligible_files: &[PrDiffFile],
    flags: &[PrFlag],
    context_comments: &[ManualDraftComment],
) -> ReviewerAgentInput {
    let eligible_set: HashSet<String> = eligible_files
        .iter()
        .map(|f| normalize_rel_path(&f.path))
        .collect();

    let prompt_flags = flags
        .iter()
        .filter(|f| {
            matches_phase_target(f.target_phase_id.as_deref(), &phase.id)
                && eligible_set.contains(&normalize_rel_path(&f.file_path))
        })
        .map(|f| PromptFlag {
            file_path: normalize_rel_path(&f.file_path),
            side: f.side,
            line: f.line,
            target_phase_label: f
                .target_phase_id
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(|_| phase.title.clone()),
        })
        .collect();

    let prompt_context = context_comments
        .iter()
        .filter(|d| {
            d.is_agent_context()
                && !d.body.trim().is_empty()
                && matches_phase_target(d.target_phase_id.as_deref(), &phase.id)
                && (d.comment_type == ReviewCommentType::General
                    || d.file.is_none()
                    || d.file
                        .as_deref()
                        .is_some_and(|fp| eligible_set.contains(&normalize_rel_path(fp))))
        })
        .map(|d| PromptContextComment {
            comment_type: d.comment_type,
            file: d.file.as_deref().map(normalize_rel_path),
            side: d.side,
            start_line: d.start_line,
            end_line: d.end_line,
            body: d.body.trim().to_string(),
            target_phase_label: d
                .target_phase_id
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(|_| phase.title.clone()),
        })
        .collect();

    ReviewerAgentInput {
        flags: prompt_flags,
        context_comments: prompt_context,
    }
}

pub fn build_critic_agent_input(
    active_tasks: &[(ReviewPhase, Vec<PrDiffFile>)],
    flags: &[PrFlag],
    context_comments: &[ManualDraftComment],
) -> ReviewerAgentInput {
    let phase_titles: HashMap<String, String> = active_tasks
        .iter()
        .map(|(p, _)| (p.id.trim().to_ascii_lowercase(), p.title.clone()))
        .collect();
    let eligible_sets: Vec<(&ReviewPhase, HashSet<String>)> = active_tasks
        .iter()
        .map(|(p, files)| {
            let set = files
                .iter()
                .map(|f| normalize_rel_path(&f.path))
                .collect::<HashSet<_>>();
            (p, set)
        })
        .collect();

    let resolve_label = |target: Option<&str>| -> Option<String> {
        let trimmed = target.map(str::trim).filter(|s| !s.is_empty())?;
        Some(
            phase_titles
                .get(&trimmed.to_ascii_lowercase())
                .cloned()
                .unwrap_or_else(|| trimmed.to_string()),
        )
    };

    let mut seen_flags = HashSet::new();
    let mut prompt_flags = Vec::new();
    for f in flags {
        let norm_file = normalize_rel_path(&f.file_path);
        let matched = eligible_sets.iter().any(|(phase, set)| {
            matches_phase_target(f.target_phase_id.as_deref(), &phase.id)
                && set.contains(&norm_file)
        });
        if matched && seen_flags.insert(f.id.clone()) {
            prompt_flags.push(PromptFlag {
                file_path: norm_file,
                side: f.side,
                line: f.line,
                target_phase_label: resolve_label(f.target_phase_id.as_deref()),
            });
        }
    }

    let mut seen_ctx = HashSet::new();
    let mut prompt_context = Vec::new();
    for d in context_comments {
        if !d.is_agent_context() || d.body.trim().is_empty() {
            continue;
        }
        let is_general = d.comment_type == ReviewCommentType::General || d.file.is_none();
        let norm_file = d.file.as_deref().map(normalize_rel_path);
        let matched = eligible_sets.iter().any(|(phase, set)| {
            matches_phase_target(d.target_phase_id.as_deref(), &phase.id)
                && (is_general
                    || norm_file
                        .as_deref()
                        .is_some_and(|fp| set.contains(fp)))
        });
        if matched && seen_ctx.insert(d.id.clone()) {
            prompt_context.push(PromptContextComment {
                comment_type: d.comment_type,
                file: norm_file,
                side: d.side,
                start_line: d.start_line,
                end_line: d.end_line,
                body: d.body.trim().to_string(),
                target_phase_label: resolve_label(d.target_phase_id.as_deref()),
            });
        }
    }

    ReviewerAgentInput {
        flags: prompt_flags,
        context_comments: prompt_context,
    }
}

fn parse_optional_usize(val: Option<&Value>) -> Option<usize> {
    let val = val?;
    if let Some(u) = val.as_u64() {
        return usize::try_from(u).ok();
    }
    if let Some(i) = val.as_i64()
        && i >= 0
    {
        return usize::try_from(i as u64).ok();
    }
    val.as_str()?.trim().parse::<usize>().ok()
}

pub fn parse_review_jsonl_line(
    raw_line: &str,
    phase: &ReviewPhase,
    effective_repo_path: &Path,
    comment_seq: &AtomicUsize,
) -> Option<ParsedReviewLine> {
    let Ok(Value::Object(obj)) = serde_json::from_str::<Value>(raw_line.trim()) else {
        return None;
    };
    let line_type = obj.get("type").and_then(Value::as_str)?.trim();

    if line_type.eq_ignore_ascii_case("status") {
        let text = obj
            .get("status")
            .or_else(|| obj.get("text"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())?;
        return Some(ParsedReviewLine::Status(text.to_string()));
    }

    let comment_text = obj
        .get("comment")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())?
        .to_string();

    if line_type.eq_ignore_ascii_case("general") {
        let seq = comment_seq.fetch_add(1, Ordering::Relaxed) + 1;
        return Some(ParsedReviewLine::Comment(Box::new(ReviewComment {
            id: format!("raw-{seq}-{}", phase.id),
            comment_type: ReviewCommentType::General,
            file: None,
            line: None,
            context: None,
            comment: comment_text,
            phase: Some(phase.title.clone()),
            phase_id: Some(phase.id.clone()),
            code_lines: None,
            posted: false,
            status: None,
            reason: None,
            thread_id: None,
            merged_from_indices: None,
        })));
    }

    if line_type.eq_ignore_ascii_case("line") {
        let file = obj
            .get("file")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string);
        let line = parse_optional_usize(obj.get("line")).filter(|&l| l > 0);
        let seq = comment_seq.fetch_add(1, Ordering::Relaxed) + 1;

        if let (Some(file_path), Some(line_num)) = (file, line) {
            let context = parse_optional_usize(obj.get("context")).unwrap_or(0);
            let code_lines =
                extract_file_context(effective_repo_path, &file_path, line_num, context);
            return Some(ParsedReviewLine::Comment(Box::new(ReviewComment {
                id: format!("raw-{seq}-{}", phase.id),
                comment_type: ReviewCommentType::Line,
                file: Some(file_path),
                line: Some(line_num),
                context: Some(context),
                comment: comment_text,
                phase: Some(phase.title.clone()),
                phase_id: Some(phase.id.clone()),
                code_lines,
                posted: false,
                status: None,
                reason: None,
                thread_id: None,
                merged_from_indices: None,
            })));
        }

        // Fallback to General if file/line was missing or invalid so the finding is not lost.
        return Some(ParsedReviewLine::Comment(Box::new(ReviewComment {
            id: format!("raw-{seq}-{}", phase.id),
            comment_type: ReviewCommentType::General,
            file: None,
            line: None,
            context: None,
            comment: comment_text,
            phase: Some(phase.title.clone()),
            phase_id: Some(phase.id.clone()),
            code_lines: None,
            posted: false,
            status: None,
            reason: None,
            thread_id: None,
            merged_from_indices: None,
        })));
    }

    None
}

pub fn format_linked_stories(tickets: &[TicketData]) -> String {
    tickets
        .iter()
        .map(|t| {
            let id_or_na = t
                .id
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or("N/A");
            let ac_or_na = t
                .acceptance_criteria
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or("N/A");
            format!(
                "Ticket ID: {id_or_na}\nTitle: {}\nDescription: {}\nAcceptance Criteria: {ac_or_na}",
                t.title.trim(),
                t.description.trim()
            )
        })
        .collect::<Vec<_>>()
        .join("\n\n")
}

pub async fn discover_known_docs(
    doc_provider: Option<&dyn DocumentationProvider>,
    tickets: &[TicketData],
) -> Vec<KnownDoc> {
    let Some(provider) = doc_provider else {
        return Vec::new();
    };

    let mut seen_ids = HashSet::new();
    let mut doc_ids = Vec::new();
    for ticket in tickets {
        for text in [
            Some(ticket.description.as_str()),
            ticket.acceptance_criteria.as_deref(),
        ]
        .into_iter()
        .flatten()
        {
            for url in extract_urls(text) {
                if provider.is_doc_page_url(&url)
                    && let Some(page_id) = provider.extract_page_id(&url)
                    && seen_ids.insert(page_id.clone())
                {
                    doc_ids.push(page_id);
                }
            }
        }
    }

    let mut known_docs = Vec::with_capacity(doc_ids.len());
    for id in doc_ids {
        let title = match provider.fetch_page(&id).await {
            Ok(page) if !page.title.trim().is_empty() => page.title.trim().to_string(),
            _ => format!("Document {id}"),
        };
        known_docs.push(KnownDoc { id, title });
    }
    known_docs
}

fn emit_snippet(tx: &mpsc::UnboundedSender<JobProgressUpdate>, msg: impl Into<String>) {
    let _ = tx.send(JobProgressUpdate::StatusSnippet(msg.into()));
}

fn check_cancelled(cancel_rx: &watch::Receiver<bool>) -> Result<(), CheckoutError> {
    if *cancel_rx.borrow() {
        Err(CheckoutError::Cancelled)
    } else {
        Ok(())
    }
}

fn remote_repo_matches(parsed_name: &str, expected_name: &str) -> bool {
    let expected_trimmed = expected_name.trim();
    if expected_trimmed.is_empty() {
        return true;
    }
    let expected_leaf = expected_trimmed
        .replace('\\', "/")
        .rsplit('/')
        .next()
        .unwrap_or(expected_trimmed)
        .to_string();
    parsed_name.eq_ignore_ascii_case(expected_trimmed)
        || parsed_name.eq_ignore_ascii_case(&expected_leaf)
}

pub async fn cleanup_checkout(git: &GitService, cleanup: &CheckoutCleanup) {
    match cleanup {
        CheckoutCleanup::Worktree {
            repo_root,
            worktree_path,
        } => {
            if let Err(err) = git.remove_worktree(repo_root, worktree_path).await {
                eprintln!(
                    "Warning: failed to remove temporary worktree {}: {err}",
                    worktree_path.display()
                );
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub async fn checkout_pr_with_progress(
    git: &GitService,
    repo_path: &Path,
    pr: &PrMetadata,
    job_id: &str,
    settings: &AppSettings,
    code_provider: Option<&dyn CodeReviewProvider>,
    cancel_rx: &watch::Receiver<bool>,
    progress_tx: &mpsc::UnboundedSender<JobProgressUpdate>,
) -> Result<CheckoutResult, CheckoutError> {
    check_cancelled(cancel_rx)?;
    emit_snippet(progress_tx, "Verifying Git repository...");

    let verified = git
        .verify_repo_path(repo_path)
        .await
        .map_err(|e| CheckoutError::Other(e.to_string()))?;
    let repo_root = verified.path;

    let pr_number = pr
        .id
        .trim()
        .parse::<u64>()
        .map_err(|_| CheckoutError::Other(format!("Invalid PR number '{}'.", pr.id)))?;

    check_cancelled(cancel_rx)?;
    let remote_url = git.get_remote_url(&repo_root).await.ok();
    if let (Some(provider), Some(r_url)) = (code_provider, remote_url.as_deref())
        && !pr.repository_name.trim().is_empty()
    {
        emit_snippet(progress_tx, "Checking repository remote...");
        if let Some(parsed) = provider.parse_remote_url(r_url)
            && !remote_repo_matches(&parsed.repo_name, &pr.repository_name)
        {
            return Err(CheckoutError::Other(format!(
                "Selected repository '{}' does not match PR repository '{}'.",
                parsed.repo_name, pr.repository_name
            )));
        }
    }

    let target_branch = if pr.target_branch.trim().is_empty() {
        "main"
    } else {
        pr.target_branch.trim()
    };

    let Some(ref base_dir) = settings.git_worktree_base_dir else {
        return Err(CheckoutError::Other(
            "Git Worktree Base Directory is required. Configure it in Settings -> Concurrency & Git."
                .to_string(),
        ));
    };

    tokio::fs::create_dir_all(base_dir)
        .await
        .map_err(|e| CheckoutError::Other(format!("Failed to create worktree dir: {e}")))?;

    check_cancelled(cancel_rx)?;
    emit_snippet(progress_tx, format!("Fetching PR #{pr_number} from origin..."));
    let fetched = git
        .fetch_pr_commit(&repo_root, pr_number)
        .await
        .map_err(|e| CheckoutError::Other(e.to_string()))?;

    if !fetched.fetched_merge {
        git.fetch_target_branch(&repo_root, target_branch).await;
    }

    check_cancelled(cancel_rx)?;
    let repo_slug = if !pr.repository_name.trim().is_empty() {
        GitService::sanitize_name(&pr.repository_name, "repo")
    } else {
        GitService::sanitize_repo_name(&repo_root)
    };
    let worktree_path =
        GitService::build_worktree_path(base_dir, &repo_slug, pr_number, job_id);

    emit_snippet(progress_tx, "Creating temporary Git worktree...");
    git.add_worktree(&repo_root, &worktree_path, &fetched.checkout_sha)
        .await
        .map_err(|e| CheckoutError::Other(e.to_string()))?;

    let commit_sha = fetched.head_sha;

    let cleanup = CheckoutCleanup::Worktree {
        repo_root: repo_root.clone(),
        worktree_path: worktree_path.clone(),
    };

    if *cancel_rx.borrow() {
        cleanup_checkout(git, &cleanup).await;
        return Err(CheckoutError::Cancelled);
    }

    emit_snippet(progress_tx, "Computing changed files...");
    let diff_files = match git
        .get_diff_files(&worktree_path, target_branch, fetched.fetched_merge)
        .await
    {
        Ok(files) => files,
        Err(err) => {
            cleanup_checkout(git, &cleanup).await;
            return Err(CheckoutError::Other(err.to_string()));
        }
    };

    if *cancel_rx.borrow() {
        cleanup_checkout(git, &cleanup).await;
        return Err(CheckoutError::Cancelled);
    }

    Ok(CheckoutResult {
        effective_repo_path: worktree_path,
        remote_url,
        commit_sha,
        diff_files,
        cleanup,
    })
}

pub struct PipelineExecutor {
    db: Arc<Database>,
    phases_dir: PathBuf,
    git: Arc<GitService>,
    copilot: Arc<CopilotService>,
}

impl PipelineExecutor {
    pub fn new(
        db: Arc<Database>,
        phases_dir: PathBuf,
        git: Arc<GitService>,
        copilot: Arc<CopilotService>,
    ) -> Self {
        Self {
            db,
            phases_dir,
            git,
            copilot,
        }
    }

    fn failed(message: impl Into<String>, is_dirty_repo: bool) -> JobExecutionOutcome {
        JobExecutionOutcome::Failed {
            error: PrErrorInfo {
                message: message.into(),
                is_dirty_repo,
                occurred_at: Utc::now(),
            },
        }
    }
}

#[async_trait]
impl ReviewJobExecutor for PipelineExecutor {
    async fn execute(&self, ctx: JobExecutionContext) -> JobExecutionOutcome {
        if *ctx.cancel_rx.borrow() {
            return JobExecutionOutcome::Cancelled {
                message: "Review cancelled by user.".to_string(),
            };
        }

        // 1. Load and validate enabled phases
        let phases_dir = self.phases_dir.clone();
        let all_phases =
            match tokio::task::spawn_blocking(move || load_phases_from_dir(&phases_dir)).await {
                Ok(Ok(p)) => p,
                Ok(Err(err)) => return Self::failed(format!("Failed to load phases: {err}"), false),
                Err(err) => return Self::failed(format!("Phase loader panicked: {err}"), false),
            };

        let enabled_set: HashSet<&str> = ctx
            .config
            .enabled_phase_ids
            .iter()
            .map(String::as_str)
            .collect();
        let selected_phases: Vec<ReviewPhase> = all_phases
            .into_iter()
            .filter(|p| enabled_set.contains(p.id.as_str()))
            .collect();

        if selected_phases.is_empty() {
            return Self::failed("No valid review phases selected.", false);
        }
        if let Some(bad) = selected_phases.iter().find(|p| p.template_error.is_some()) {
            return Self::failed(
                format!(
                    "Phase '{}' has a template error: {}",
                    bad.title,
                    bad.template_error.as_deref().unwrap_or("unknown")
                ),
                false,
            );
        }

        // 2. Resolve providers and models
        let code_provider = create_code_review_provider_for_host(&ctx.settings, ctx.pr.host_type)
            .ok()
            .flatten();
        let issue_provider = create_issue_tracker_provider(&ctx.settings).ok().flatten();
        let doc_provider = create_documentation_provider(&ctx.settings).ok().flatten();
        let available_models: Vec<CopilotModelInfo> = self
            .copilot
            .list_models()
            .await
            .unwrap_or_else(|_| CopilotService::fallback_models());

        // 3. Resolve persona guidelines
        let persona_guidelines = if !ctx.config.persona_name.trim().is_empty()
            && !ctx.config.persona_name.eq_ignore_ascii_case("none")
        {
            ctx.settings
                .pr_reviewer
                .personas
                .iter()
                .find(|p| p.name.eq_ignore_ascii_case(ctx.config.persona_name.trim()))
                .map(|p| p.guidelines.clone())
                .unwrap_or_default()
        } else {
            String::new()
        };

        // 4. Checkout PR in an isolated Git worktree
        let checkout = match checkout_pr_with_progress(
            &self.git,
            &ctx.config.repo_path,
            &ctx.pr,
            &ctx.job_id,
            &ctx.settings,
            code_provider.as_deref(),
            &ctx.cancel_rx,
            &ctx.progress_tx,
        )
        .await
        {
            Ok(c) => c,
            Err(CheckoutError::Cancelled) => {
                return JobExecutionOutcome::Cancelled {
                    message: "Review cancelled by user.".to_string(),
                };
            }
            Err(CheckoutError::Other(msg)) => return Self::failed(msg, false),
        };

        let _ = ctx.progress_tx.send(JobProgressUpdate::CheckoutReady {
            commit_sha: checkout.commit_sha.clone(),
            diff_files: checkout.diff_files.clone(),
        });

        // 5. Context enrichment (PR description, linked stories, Confluence docs)
        let needs_description = ctx.config.critic_enabled
            || selected_phases
                .iter()
                .any(|p| phase_attaches(p, "description"));
        let needs_story = selected_phases.iter().any(|p| phase_attaches(p, "story"));

        let pr_lookup_ref = code_provider
            .as_deref()
            .map(|p| pr_lookup_identifier(p, &ctx.pr))
            .unwrap_or_else(|| ctx.pr.id.clone());

        let pr_description = if needs_description {
            if let Some(ref provider) = code_provider {
                match provider
                    .get_pr_details(&pr_lookup_ref, checkout.remote_url.as_deref())
                    .await
                {
                    Ok(details) if !details.description.trim().is_empty() => details.description,
                    _ => ctx.pr.description.clone(),
                }
            } else {
                ctx.pr.description.clone()
            }
        } else {
            String::new()
        };

        if *ctx.cancel_rx.borrow() {
            cleanup_checkout(&self.git, &checkout.cleanup).await;
            return JobExecutionOutcome::Cancelled {
                message: "Review cancelled by user.".to_string(),
            };
        }

        let (linked_stories_content, known_docs) = if needs_story {
            let repo_hint = ctx
                .pr
                .repository_id
                .as_deref()
                .or(checkout.remote_url.as_deref());
            let mut ticket_ids = if let Some(ref provider) = code_provider {
                provider
                    .get_linked_tickets(&pr_lookup_ref, repo_hint)
                    .await
                    .unwrap_or_default()
            } else {
                Vec::new()
            };
            let mut seen_t = HashSet::new();
            ticket_ids.retain(|id| seen_t.insert(id.clone()));

            let mut tickets = Vec::with_capacity(ticket_ids.len());
            for tid in ticket_ids {
                let ticket = if let Some(ref issue_prov) = issue_provider {
                    issue_prov.fetch_ticket(&tid).await.unwrap_or(TicketData {
                        id: Some(tid.clone()),
                        title: format!("Work Item {tid}"),
                        description: String::new(),
                        acceptance_criteria: None,
                    })
                } else {
                    TicketData {
                        id: Some(tid.clone()),
                        title: format!("Work Item {tid}"),
                        description: String::new(),
                        acceptance_criteria: None,
                    }
                };
                tickets.push(ticket);
            }

            let formatted = format_linked_stories(&tickets);
            let docs = discover_known_docs(doc_provider.as_deref(), &tickets).await;
            (formatted, docs)
        } else {
            (String::new(), Vec::new())
        };

        if *ctx.cancel_rx.borrow() {
            cleanup_checkout(&self.git, &checkout.cleanup).await;
            return JobExecutionOutcome::Cancelled {
                message: "Review cancelled by user.".to_string(),
            };
        }

        // 6. Phase eligibility filtering
        let mut phase_progress_map: HashMap<String, PhaseProgress> = selected_phases
            .iter()
            .map(|p| {
                (
                    p.id.clone(),
                    PhaseProgress {
                        id: p.id.clone(),
                        title: p.title.clone(),
                        group: p.group.clone(),
                        status: PhaseRunStatus::Pending,
                        status_text: None,
                        reason: None,
                        comment_count: 0,
                    },
                )
            })
            .collect();

        let mut active_tasks: Vec<(ReviewPhase, Vec<PrDiffFile>)> = Vec::new();
        for phase in &selected_phases {
            let eligible = filter_phase_files(phase, &checkout.diff_files);
            if eligible.is_empty() {
                let reason = "No matching files found".to_string();
                if let Some(pp) = phase_progress_map.get_mut(&phase.id) {
                    pp.status = PhaseRunStatus::Skipped;
                    pp.reason = Some(reason.clone());
                }
                let _ = ctx.progress_tx.send(JobProgressUpdate::PhaseSkipped {
                    phase_id: phase.id.clone(),
                    reason,
                });
                continue;
            }
            if phase_attaches(phase, "story") && linked_stories_content.trim().is_empty() {
                let reason = "No linked stories found for this Pull Request".to_string();
                if let Some(pp) = phase_progress_map.get_mut(&phase.id) {
                    pp.status = PhaseRunStatus::Skipped;
                    pp.reason = Some(reason.clone());
                }
                let _ = ctx.progress_tx.send(JobProgressUpdate::PhaseSkipped {
                    phase_id: phase.id.clone(),
                    reason,
                });
                continue;
            }
            active_tasks.push((phase.clone(), eligible));
        }

        // 6.5. Snapshot reviewer flags & agent context comments from SQLite
        let workspace_snapshot: PrWorkspaceState = {
            let db_ws = self.db.clone();
            let pr_key_ws = ctx.pr_key.clone();
            tokio::task::spawn_blocking(move || db_ws.get_pr_workspace(&pr_key_ws))
                .await
                .ok()
                .and_then(Result::ok)
                .unwrap_or_default()
        };
        let captured_flags: Vec<PrFlag> = workspace_snapshot.flags;
        let captured_context_all: Vec<ManualDraftComment> = workspace_snapshot
            .drafts
            .into_iter()
            .filter(|d| d.is_agent_context())
            .collect();
        let captured_flag_ids: Vec<String> = captured_flags.iter().map(|f| f.id.clone()).collect();
        let captured_context_ids: Vec<String> =
            captured_context_all.iter().map(|d| d.id.clone()).collect();
        let captured_context_comments: Vec<ManualDraftComment> = captured_context_all
            .into_iter()
            .filter(|d| !d.body.trim().is_empty())
            .collect();
        let critic_agent_input = build_critic_agent_input(
            &active_tasks,
            &captured_flags,
            &captured_context_comments,
        );

        // 7. Parallel Phase Worker Pool (bounded by P and Global SessionPool G)
        let mut raw_comments: Vec<ReviewComment> = Vec::new();
        let mut phase_usages: Vec<PhaseUsage> = Vec::new();
        let comment_seq = Arc::new(AtomicUsize::new(0));

        if !active_tasks.is_empty() {
            let tasks_arc = Arc::new(active_tasks);
            let flags_arc = Arc::new(captured_flags);
            let context_arc = Arc::new(captured_context_comments);
            let next_task_idx = Arc::new(AtomicUsize::new(0));
            let first_error: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
            let collected_comments: Arc<Mutex<Vec<ReviewComment>>> =
                Arc::new(Mutex::new(Vec::new()));
            let collected_usages: Arc<Mutex<Vec<PhaseUsage>>> = Arc::new(Mutex::new(Vec::new()));
            let progress_map_arc = Arc::new(Mutex::new(phase_progress_map));

            let worker_count = ctx
                .effective_per_pr_parallelism
                .min(tasks_arc.len())
                .max(1);
            let mut join_set = JoinSet::new();

            for _ in 0..worker_count {
                let tasks_arc = tasks_arc.clone();
                let flags_arc = flags_arc.clone();
                let context_arc = context_arc.clone();
                let next_task_idx = next_task_idx.clone();
                let first_error = first_error.clone();
                let collected_comments = collected_comments.clone();
                let collected_usages = collected_usages.clone();
                let progress_map_arc = progress_map_arc.clone();
                let pool = ctx.session_pool.clone();
                let mut cancel_rx = ctx.cancel_rx.clone();
                let copilot = self.copilot.clone();
                let effective_repo = checkout.effective_repo_path.clone();
                let progress_tx = ctx.progress_tx.clone();
                let comment_seq = comment_seq.clone();
                let pr_desc = pr_description.clone();
                let stories = linked_stories_content.clone();
                let docs = known_docs.clone();
                let doc_prov = doc_provider.clone();
                let model_override = ctx.config.model_override.clone();
                let default_model = ctx.settings.copilot_model.clone();
                let custom_instructions = ctx.config.custom_instructions.clone();
                let persona_guidelines = persona_guidelines.clone();
                let available_models = available_models.clone();

                join_set.spawn(async move {
                    loop {
                        if *cancel_rx.borrow() || first_error.lock().await.is_some() {
                            return;
                        }
                        let idx = next_task_idx.fetch_add(1, Ordering::Relaxed);
                        if idx >= tasks_arc.len() {
                            return;
                        }
                        let (phase, eligible_files) = &tasks_arc[idx];

                        let Ok(permit) = pool.acquire(&mut cancel_rx).await else {
                            return;
                        };
                        if *cancel_rx.borrow() || first_error.lock().await.is_some() {
                            drop(permit);
                            return;
                        }

                        let _ = progress_tx.send(JobProgressUpdate::PhaseStarted {
                            phase_id: phase.id.clone(),
                        });

                        let mut tools = vec![create_report_intent_tool()];
                        if phase_attaches(phase, "story") {
                            let p_tx = progress_tx.clone();
                            let pid = phase.id.clone();
                            tools.push(create_request_documentation_tool(
                                doc_prov.clone(),
                                Some(Arc::new(move |status| {
                                    let _ = p_tx.send(JobProgressUpdate::PhaseStatus {
                                        phase_id: pid.clone(),
                                        status,
                                    });
                                })),
                            ));
                        }

                        let model_id = phase
                            .model
                            .as_deref()
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .map(ToString::to_string)
                            .unwrap_or_else(|| resolve_model_override(&model_override, &default_model));

                        let phase_pr_desc = if phase_attaches(phase, "description") {
                            pr_desc.as_str()
                        } else {
                            ""
                        };
                        let phase_story = if phase_attaches(phase, "story") {
                            stories.as_str()
                        } else {
                            ""
                        };
                        let phase_docs: &[KnownDoc] = if phase_attaches(phase, "story") {
                            &docs
                        } else {
                            &[]
                        };

                        let phase_reviewer_focus = build_phase_agent_input(
                            phase,
                            eligible_files,
                            &flags_arc,
                            &context_arc,
                        );
                        let prompt = build_phase_review_prompt(
                            &phase.title,
                            &phase.body,
                            eligible_files,
                            phase_pr_desc,
                            phase_story,
                            phase_docs,
                            &custom_instructions,
                            &persona_guidelines,
                            &phase_reviewer_focus,
                        );

                        let session = match copilot
                            .create_session(SessionOptions {
                                model: Some(model_id.clone()),
                                streaming: true,
                                working_directory: Some(effective_repo.clone()),
                                tools,
                                available_tools: None,
                            })
                            .await
                        {
                            Ok(s) => s,
                            Err(err) => {
                                let mut fe = first_error.lock().await;
                                if fe.is_none() {
                                    *fe = Some(format!(
                                        "Phase '{}' failed to start Copilot session: {err}",
                                        phase.title
                                    ));
                                }
                                drop(permit);
                                return;
                            }
                        };

                        let mut phase_comments = Vec::new();
                        let turn_res = send_and_collect_stream(
                            &session,
                            &prompt,
                            cancel_rx.clone(),
                            |ev| match ev {
                                StreamEvent::Status(status) => {
                                    let _ = progress_tx.send(JobProgressUpdate::PhaseStatus {
                                        phase_id: phase.id.clone(),
                                        status,
                                    });
                                }
                                StreamEvent::JsonLine(line) => {
                                    if let Some(parsed) = parse_review_jsonl_line(
                                        &line,
                                        phase,
                                        &effective_repo,
                                        &comment_seq,
                                    ) {
                                        match parsed {
                                            ParsedReviewLine::Status(status) => {
                                                let _ = progress_tx.send(
                                                    JobProgressUpdate::PhaseStatus {
                                                        phase_id: phase.id.clone(),
                                                        status,
                                                    },
                                                );
                                            }
                                            ParsedReviewLine::Comment(c) => {
                                                phase_comments.push(*c);
                                                let _ = progress_tx.send(
                                                    JobProgressUpdate::PhaseCommentAdded {
                                                        phase_id: phase.id.clone(),
                                                    },
                                                );
                                            }
                                        }
                                    }
                                }
                            },
                        )
                        .await;

                        session.close().await;
                        drop(permit);

                        match turn_res {
                            Ok(res) => {
                                let count = phase_comments.len();
                                {
                                    let mut map = progress_map_arc.lock().await;
                                    if let Some(pp) = map.get_mut(&phase.id) {
                                        pp.status = PhaseRunStatus::Completed;
                                        pp.status_text = None;
                                        pp.comment_count = count;
                                    }
                                }
                                collected_comments.lock().await.extend(phase_comments);

                                let used_model = res
                                    .usage
                                    .model
                                    .as_deref()
                                    .unwrap_or(&model_id);
                                let display_model =
                                    resolve_model_display_name(&available_models, used_model);
                                let multiplier = resolve_billing_multiplier(
                                    &available_models,
                                    used_model,
                                    res.usage.multiplier,
                                );
                                collected_usages.lock().await.push(PhaseUsage {
                                    phase_title: phase.title.clone(),
                                    model: display_model,
                                    input_tokens: res.usage.input_tokens,
                                    output_tokens: res.usage.output_tokens,
                                    cache_read_tokens: res.usage.cache_read_tokens,
                                    cost: res.usage.cost,
                                    multiplier,
                                });

                                let _ = progress_tx.send(JobProgressUpdate::PhaseCompleted {
                                    phase_id: phase.id.clone(),
                                    comment_count: count,
                                });
                            }
                            Err(StreamError::Cancelled) => return,
                            Err(err) => {
                                let mut fe = first_error.lock().await;
                                if fe.is_none() {
                                    *fe = Some(format!("Phase '{}' failed: {err}", phase.title));
                                }
                                return;
                            }
                        }
                    }
                });
            }

            while join_set.join_next().await.is_some() {}

            phase_progress_map = Arc::try_unwrap(progress_map_arc)
                .map(|m| m.into_inner())
                .unwrap_or_default();

            if *ctx.cancel_rx.borrow() {
                cleanup_checkout(&self.git, &checkout.cleanup).await;
                return JobExecutionOutcome::Cancelled {
                    message: "Review cancelled by user.".to_string(),
                };
            }
            if let Some(err_msg) = first_error.lock().await.take() {
                cleanup_checkout(&self.git, &checkout.cleanup).await;
                return Self::failed(err_msg, false);
            }

            raw_comments = Arc::try_unwrap(collected_comments)
                .map(|m| m.into_inner())
                .unwrap_or_default();
            phase_usages = Arc::try_unwrap(collected_usages)
                .map(|m| m.into_inner())
                .unwrap_or_default();
        }

        // 8. AI Critic Pass (while worktree/checkout is still on disk for relocation code_lines)
        let mut critiqued_comments = Vec::new();
        let mut critic_ran = false;

        if ctx.config.critic_enabled {
            if raw_comments.is_empty() {
                critic_ran = true;
                let _ = ctx.progress_tx.send(JobProgressUpdate::CriticCompleted {
                    status_text: Some("No draft comments to critique".to_string()),
                });
            } else {
                let mut cancel_rx = ctx.cancel_rx.clone();
                let Ok(permit) = ctx.session_pool.acquire(&mut cancel_rx).await else {
                    cleanup_checkout(&self.git, &checkout.cleanup).await;
                    return JobExecutionOutcome::Cancelled {
                        message: "Review cancelled by user.".to_string(),
                    };
                };

                let _ = ctx.progress_tx.send(JobProgressUpdate::CriticStarted);

                let critic_instruction = load_critic_instruction_from_dir(&self.phases_dir);

                let mut tools = vec![create_report_intent_tool()];
                if let Some(ref provider) = code_provider
                    && !pr_lookup_ref.trim().is_empty()
                {
                    tools.push(create_view_existing_comments_tool(
                        provider.clone(),
                        pr_lookup_ref.clone(),
                        checkout.remote_url.clone(),
                    ));
                }

                let critic_model = resolve_model_override(
                    &ctx.config.model_override,
                    &ctx.settings.copilot_model,
                );
                let critic_prompt = build_critic_prompt(
                    &raw_comments,
                    &pr_description,
                    &persona_guidelines,
                    &critic_instruction,
                    &critic_agent_input,
                );

                let session = match self
                    .copilot
                    .create_session(SessionOptions {
                        model: Some(critic_model.clone()),
                        streaming: true,
                        working_directory: Some(checkout.effective_repo_path.clone()),
                        tools,
                        available_tools: None,
                    })
                    .await
                {
                    Ok(s) => s,
                    Err(err) => {
                        drop(permit);
                        cleanup_checkout(&self.git, &checkout.cleanup).await;
                        return Self::failed(
                            format!("AI Critic failed to start Copilot session: {err}"),
                            false,
                        );
                    }
                };

                let mut decision_lines = Vec::new();
                let critic_res = send_and_collect_stream(
                    &session,
                    &critic_prompt,
                    cancel_rx.clone(),
                    |ev| match ev {
                        StreamEvent::Status(s) => {
                            let _ = ctx.progress_tx.send(JobProgressUpdate::CriticStatus(s));
                        }
                        StreamEvent::JsonLine(line) => {
                            decision_lines.push(line);
                        }
                    },
                )
                .await;

                session.close().await;
                drop(permit);

                match critic_res {
                    Ok(res) => {
                        critiqued_comments = apply_critic_decisions(
                            &raw_comments,
                            &decision_lines,
                            Some(&checkout.effective_repo_path),
                        );
                        critic_ran = true;

                        let used_model = res
                            .usage
                            .model
                            .as_deref()
                            .unwrap_or(&critic_model);
                        let display_model =
                            resolve_model_display_name(&available_models, used_model);
                        let multiplier = resolve_billing_multiplier(
                            &available_models,
                            used_model,
                            res.usage.multiplier,
                        );
                        phase_usages.push(PhaseUsage {
                            phase_title: "Critic".to_string(),
                            model: display_model,
                            input_tokens: res.usage.input_tokens,
                            output_tokens: res.usage.output_tokens,
                            cache_read_tokens: res.usage.cache_read_tokens,
                            cost: res.usage.cost,
                            multiplier,
                        });

                        let _ = ctx.progress_tx.send(JobProgressUpdate::CriticCompleted {
                            status_text: Some(format!(
                                "Reviewed {} draft comment(s)",
                                raw_comments.len()
                            )),
                        });
                    }
                    Err(StreamError::Cancelled) => {
                        cleanup_checkout(&self.git, &checkout.cleanup).await;
                        return JobExecutionOutcome::Cancelled {
                            message: "Review cancelled by user.".to_string(),
                        };
                    }
                    Err(err) => {
                        cleanup_checkout(&self.git, &checkout.cleanup).await;
                        return Self::failed(format!("AI Critic failed: {err}"), false);
                    }
                }
            }
        }

        // 9. Always clean up worktree / restore local checkout before saving
        cleanup_checkout(&self.git, &checkout.cleanup).await;

        // 10. Aggregate usage & persist to SQLite
        let mut total_usage = CopilotUsage::default();
        for pu in &phase_usages {
            total_usage.input_tokens = total_usage.input_tokens.saturating_add(pu.input_tokens);
            total_usage.output_tokens = total_usage.output_tokens.saturating_add(pu.output_tokens);
            total_usage.cache_read_tokens = total_usage
                .cache_read_tokens
                .saturating_add(pu.cache_read_tokens);
            total_usage.cost += pu.cost;
        }
        if !phase_usages.is_empty() {
            total_usage.model = Some(phase_usages[0].model.clone());
            total_usage.phases = Some(phase_usages);
        }

        let ordered_phase_progress: Vec<PhaseProgress> = selected_phases
            .iter()
            .filter_map(|p| phase_progress_map.remove(&p.id))
            .collect();

        let active_comment_count = if critic_ran {
            critiqued_comments
                .iter()
                .filter(|c| c.status != Some(ReviewCommentStatus::Rejected))
                .count()
        } else {
            raw_comments.len()
        };

        let reviewed_at = Utc::now();
        let db = self.db.clone();
        let pr_id_for_usage = ctx.pr.id.clone();
        let usage_for_db = total_usage.clone();
        let ts_ms = reviewed_at.timestamp_millis();
        let usage_session_id = tokio::task::spawn_blocking(move || {
            db.log_review_usage(&pr_id_for_usage, active_comment_count, &usage_for_db, ts_ms)
        })
        .await
        .ok()
        .and_then(|r| r.ok());

        let mut metadata = ctx.pr;
        metadata.head_commit_sha = Some(checkout.commit_sha.clone());

        let db_save = self.db.clone();
        let pr_key_for_save = ctx.pr_key.clone();

        let save_res = tokio::task::spawn_blocking(move || -> anyhow::Result<PersistedPrReview> {
            // Carry forward previously posted AI comments so re-review never loses posted history.
            if let Some(prev) = db_save.get_pr_review(&pr_key_for_save)? {
                let mut seen_raw: HashSet<String> =
                    raw_comments.iter().map(|c| c.id.clone()).collect();
                for prev_c in prev.raw_comments.into_iter().filter(|c| c.posted) {
                    if seen_raw.insert(prev_c.id.clone()) {
                        raw_comments.push(prev_c);
                    }
                }
                let mut seen_crit: HashSet<String> =
                    critiqued_comments.iter().map(|c| c.id.clone()).collect();
                for prev_c in prev.critiqued_comments.into_iter().filter(|c| c.posted) {
                    if seen_crit.insert(prev_c.id.clone()) {
                        critiqued_comments.push(prev_c);
                    }
                }
            }

            let review = PersistedPrReview {
                key: pr_key_for_save.clone(),
                metadata,
                commit_sha: checkout.commit_sha,
                diff_files: checkout.diff_files,
                phase_progress: ordered_phase_progress,
                raw_comments,
                critiqued_comments,
                dismissed_ids: HashSet::new(),
                usage: total_usage,
                usage_session_id,
                critic_ran,
                reviewed_at,
                viewed_at: None,
                finished_at: None,
            };
            db_save.save_pr_review(&review)?;
            let _ = db_save.clear_pr_manual_finished(&pr_key_for_save);
            if !captured_flag_ids.is_empty() || !captured_context_ids.is_empty() {
                let _ = db_save.clear_pr_agent_inputs(
                    &pr_key_for_save,
                    &captured_flag_ids,
                    &captured_context_ids,
                );
            }
            Ok(review)
        })
        .await;

        match save_res {
            Ok(Ok(_)) => {}
            Ok(Err(err)) => return Self::failed(format!("Failed to save review: {err}"), false),
            Err(err) => return Self::failed(format!("Database save panicked: {err}"), false),
        }

        JobExecutionOutcome::Completed {
            active_comment_count,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::{ParsedPrUrl, ParsedRemoteUrl, PostPrCommentRequest, PrHostType, PrSearchType};
    use crate::domain::{DocPageData, ExistingPrCommentThread};
    use std::process::Command as StdCommand;

    struct StubCodeProvider;

    #[async_trait]
    impl CodeReviewProvider for StubCodeProvider {
        fn parse_pr_url(&self, url: &str) -> Option<ParsedPrUrl> {
            url.contains("github.com").then(|| ParsedPrUrl {
                org: "octocat".into(),
                project: String::new(),
                repo_name: "demo".into(),
                pr_number: 42,
            })
        }
        fn parse_remote_url(&self, remote_url: &str) -> Option<ParsedRemoteUrl> {
            remote_url.contains("demo").then(|| ParsedRemoteUrl {
                org: "octocat".into(),
                project: String::new(),
                repo_name: "demo".into(),
            })
        }
        async fn get_pr_details(&self, _: &str, _: Option<&str>) -> anyhow::Result<PrMetadata> {
            unreachable!()
        }
        async fn get_project_prs(&self, _: PrSearchType) -> anyhow::Result<Vec<PrMetadata>> {
            unreachable!()
        }
        async fn get_linked_tickets(&self, _: &str, _: Option<&str>) -> anyhow::Result<Vec<String>> {
            unreachable!()
        }
        async fn get_pr_comment_threads(&self, _: &str, _: Option<&str>) -> anyhow::Result<Vec<ExistingPrCommentThread>> {
            unreachable!()
        }
        async fn post_pr_comment(&self, _: &str, _: &PostPrCommentRequest, _: Option<&str>) -> anyhow::Result<()> {
            unreachable!()
        }
    }

    struct StubDocProvider;

    #[async_trait]
    impl DocumentationProvider for StubDocProvider {
        async fn fetch_page(&self, page_id: &str) -> anyhow::Result<DocPageData> {
            Ok(DocPageData {
                id: page_id.into(),
                title: format!("Spec {page_id}"),
                body: "Body".into(),
            })
        }
        async fn search_pages(&self, _: &str) -> anyhow::Result<Vec<DocPageData>> {
            Ok(Vec::new())
        }
        fn is_doc_page_url(&self, url: &str) -> bool {
            url.contains("example.atlassian.net")
        }
        fn extract_page_id(&self, url: &str) -> Option<String> {
            url.rsplit('/').next().map(ToString::to_string)
        }
    }

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "stitch_review_pipe_{name}_{}",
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
    fn pr_lookup_identifier_prefers_recognized_url_else_falls_back_to_id() {
        let provider = StubCodeProvider;
        let recognized = PrMetadata {
            id: "42".into(),
            url: Some("https://github.com/octocat/demo/pull/42".into()),
            ..Default::default()
        };
        assert_eq!(
            pr_lookup_identifier(&provider, &recognized),
            "https://github.com/octocat/demo/pull/42"
        );

        let custom_onprem = PrMetadata {
            id: "42".into(),
            url: Some("https://git.internal.corp/pull/42".into()),
            ..Default::default()
        };
        assert_eq!(pr_lookup_identifier(&provider, &custom_onprem), "42");
    }

    #[tokio::test]
    async fn format_linked_stories_and_discover_known_docs() {
        let tickets = vec![TicketData {
            id: Some("101".into()),
            title: "Harden login".into(),
            description: "See https://example.atlassian.net/wiki/pages/555 and https://other.site/x".into(),
            acceptance_criteria: Some(
                "<a href=\"https://example.atlassian.net/wiki/pages/555\">dup</a> and https://example.atlassian.net/wiki/pages/777".into(),
            ),
        }];
        let formatted = format_linked_stories(&tickets);
        assert!(formatted.contains("Ticket ID: 101\nTitle: Harden login"));

        let docs = discover_known_docs(Some(&StubDocProvider), &tickets).await;
        assert_eq!(docs.len(), 2);
        assert_eq!(docs[0].id, "555");
        assert_eq!(docs[0].title, "Spec 555");
        assert_eq!(docs[1].id, "777");
    }

    #[test]
    fn parse_review_jsonl_line_extracts_code_lines_and_statuses() {
        let repo = temp_dir("jsonl");
        std::fs::create_dir_all(repo.join("src")).unwrap();
        std::fs::write(repo.join("src/app.rs"), "line1\nline2\nline3\n").unwrap();

        let phase = ReviewPhase {
            id: "010-sec.md".into(),
            title: "Security".into(),
            ..Default::default()
        };
        let seq = AtomicUsize::new(0);

        let st = parse_review_jsonl_line(
            r#"{"type":"status","status":"Scanning..."}"#,
            &phase,
            &repo,
            &seq,
        );
        assert_eq!(st, Some(ParsedReviewLine::Status("Scanning...".into())));

        let line = parse_review_jsonl_line(
            r#"{"type":"line","file":"src/app.rs","line":2,"context":1,"comment":"Check line 2"}"#,
            &phase,
            &repo,
            &seq,
        );
        let Some(ParsedReviewLine::Comment(c)) = line else {
            panic!("expected line comment");
        };
        assert_eq!(c.id, "raw-1-010-sec.md");
        assert_eq!(c.target_line_length(), Some(5));

        let _ = std::fs::remove_dir_all(&repo);
    }

    #[tokio::test]
    async fn checkout_pr_with_progress_supports_worktree_and_dirty_repo_guard() {
        let root = temp_dir("checkout");
        let origin = root.join("origin.git");
        let clone_dir = root.join("demo");
        let wt_base = root.join("worktrees");
        std::fs::create_dir_all(&origin).unwrap();
        std::fs::create_dir_all(&wt_base).unwrap();

        run_git_sync(&origin, &["init", "--bare", "-b", "main"]);
        run_git_sync(&root, &["clone", origin.to_str().unwrap(), clone_dir.to_str().unwrap()]);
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
                "init",
            ],
        );
        run_git_sync(&clone_dir, &["push", "-u", "origin", "main"]);

        // Create PR ref refs/pull/42/head in origin
        run_git_sync(&clone_dir, &["checkout", "-b", "feat/pr42"]);
        std::fs::write(clone_dir.join("src/lib.rs"), "pub fn pr42() {}\n").unwrap();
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
                "pr42",
            ],
        );
        run_git_sync(&clone_dir, &["push", "origin", "HEAD:refs/pull/42/head"]);
        run_git_sync(&clone_dir, &["checkout", "main"]);

        let git = GitService::new();
        let pr = PrMetadata {
            id: "42".into(),
            title: "PR 42".into(),
            target_branch: "main".into(),
            repository_name: "demo".into(),
            host_type: PrHostType::GitHub,
            ..Default::default()
        };
        let settings_wt = AppSettings {
            git_worktree_base_dir: Some(wt_base.clone()),
            ..Default::default()
        };
        let (_cancel_tx, cancel_rx) = watch::channel(false);
        let (prog_tx, _prog_rx) = mpsc::unbounded_channel();

        let res = checkout_pr_with_progress(
            &git,
            &clone_dir,
            &pr,
            "job-7",
            &settings_wt,
            None,
            &cancel_rx,
            &prog_tx,
        )
        .await
        .unwrap();
        assert!(res.effective_repo_path.ends_with("demo_pr_42_job-7"));
        assert_eq!(res.diff_files.len(), 1);
        assert_eq!(res.diff_files[0].path, "src/lib.rs");
        cleanup_checkout(&git, &res.cleanup).await;
        assert!(!res.effective_repo_path.exists());

        // Missing worktree base directory is rejected
        let settings_missing = AppSettings {
            git_worktree_base_dir: None,
            ..Default::default()
        };
        let missing_err = checkout_pr_with_progress(
            &git,
            &clone_dir,
            &pr,
            "job-8",
            &settings_missing,
            None,
            &cancel_rx,
            &prog_tx,
        )
        .await
        .unwrap_err();
        match missing_err {
            CheckoutError::Other(msg) => {
                assert!(msg.contains("Git Worktree Base Directory is required"));
            }
            other => panic!("expected CheckoutError::Other, got {other:?}"),
        }

        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn concurrent_checkouts_on_same_repo_isolate_commits_and_worktrees() {
        use std::sync::Arc;
        use tokio::task::JoinSet;

        let root = temp_dir("concurrent_checkouts");
        let origin = root.join("origin.git");
        let clone_dir = root.join("demo");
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
                "init",
            ],
        );
        run_git_sync(&clone_dir, &["push", "-u", "origin", "main"]);
        let base_main_sha = run_git_sync(&clone_dir, &["rev-parse", "main"]);

        // Create 6 PRs on the same repo (alternating merge refs and head refs).
        let mut expected_shas: HashMap<u64, String> = HashMap::new();
        for pr_num in 101u64..=106 {
            run_git_sync(&clone_dir, &["checkout", "--detach", &base_main_sha]);
            let branch = format!("feat/pr-{pr_num}");
            run_git_sync(&clone_dir, &["checkout", "-b", &branch]);
            std::fs::write(
                clone_dir.join(format!("src/pr_{pr_num}.rs")),
                format!("pub const PR: u64 = {pr_num};\n"),
            )
            .unwrap();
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
                    &format!("pr {pr_num}"),
                ],
            );
            let head_sha = run_git_sync(&clone_dir, &["rev-parse", "HEAD"]);
            expected_shas.insert(pr_num, head_sha);

            if pr_num % 2 == 0 {
                run_git_sync(&clone_dir, &["checkout", "--detach", &base_main_sha]);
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
                        &branch,
                        "-m",
                        &format!("merge pr {pr_num}"),
                    ],
                );
                run_git_sync(
                    &clone_dir,
                    &["push", "origin", &format!("HEAD:refs/pull/{pr_num}/merge")],
                );
            } else {
                run_git_sync(
                    &clone_dir,
                    &["push", "origin", &format!("HEAD:refs/pull/{pr_num}/head")],
                );
            }
        }
        run_git_sync(&clone_dir, &["checkout", "main"]);

        let git = Arc::new(GitService::new());
        let settings = AppSettings {
            git_worktree_base_dir: Some(wt_base.clone()),
            ..Default::default()
        };

        for round in 0..2 {
            let mut join_set = JoinSet::new();

            // Simulate an external `git fetch origin main` clobbering .git/FETCH_HEAD concurrently.
            let fetch_repo = clone_dir.clone();
            join_set.spawn(async move {
                let _ = tokio::process::Command::new("git")
                    .current_dir(&fetch_repo)
                    .args(["fetch", "origin", "main"])
                    .output()
                    .await;
                None::<(u64, CheckoutResult)>
            });

            for pr_num in 101u64..=106 {
                let git = git.clone();
                let clone_dir = clone_dir.clone();
                let settings = settings.clone();
                join_set.spawn(async move {
                    let pr = PrMetadata {
                        id: pr_num.to_string(),
                        title: format!("PR {pr_num}"),
                        target_branch: "main".into(),
                        repository_name: "demo".into(),
                        host_type: PrHostType::GitHub,
                        ..Default::default()
                    };
                    let (_cancel_tx, cancel_rx) = watch::channel(false);
                    let (prog_tx, _prog_rx) = mpsc::unbounded_channel();
                    let job_id = format!("job-r{round}-{pr_num}");
                    let res = checkout_pr_with_progress(
                        &git,
                        &clone_dir,
                        &pr,
                        &job_id,
                        &settings,
                        None,
                        &cancel_rx,
                        &prog_tx,
                    )
                    .await
                    .unwrap();
                    Some((pr_num, res))
                });
            }

            let mut results = Vec::new();
            while let Some(joined) = join_set.join_next().await {
                if let Some(pair) = joined.unwrap() {
                    results.push(pair);
                }
            }
            assert_eq!(results.len(), 6);

            let mut cleanups = Vec::new();
            for (pr_num, checkout) in results {
                assert_eq!(
                    checkout.commit_sha, expected_shas[&pr_num],
                    "commit_sha mismatch for PR #{pr_num}"
                );
                assert_eq!(
                    checkout.diff_files.len(),
                    1,
                    "expected 1 diff file for PR #{pr_num}, got {:?}",
                    checkout.diff_files
                );
                let expected_rel = format!("src/pr_{pr_num}.rs");
                assert_eq!(checkout.diff_files[0].path, expected_rel);

                let content = std::fs::read_to_string(
                    checkout.effective_repo_path.join(&expected_rel),
                )
                .unwrap();
                assert_eq!(content, format!("pub const PR: u64 = {pr_num};\n"));

                for other in 101u64..=106 {
                    if other != pr_num {
                        assert!(
                            !checkout
                                .effective_repo_path
                                .join(format!("src/pr_{other}.rs"))
                                .exists(),
                            "worktree for PR #{pr_num} unexpectedly contained PR #{other}'s file"
                        );
                    }
                }
                cleanups.push(checkout);
            }

            let mut cleanup_set = JoinSet::new();
            for checkout in cleanups {
                let git = git.clone();
                cleanup_set.spawn(async move {
                    cleanup_checkout(&git, &checkout.cleanup).await;
                    checkout.effective_repo_path
                });
            }
            while let Some(joined) = cleanup_set.join_next().await {
                let wt_path = joined.unwrap();
                assert!(!wt_path.exists(), "worktree {} still exists", wt_path.display());
            }
        }

        let leftover_refs = run_git_sync(&clone_dir, &["for-each-ref", "refs/stitch-review"]);
        assert!(
            leftover_refs.is_empty(),
            "expected no leftover temporary refs, found: {leftover_refs}"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn phase_and_critic_agent_input_routing_enforces_target_and_strict_globs() {
        use crate::domain::{DiffLineSide, ManualCommentKind, PrDiffStatus};
        let now = Utc::now();

        let sec_phase = ReviewPhase {
            id: "020-security.md".into(),
            title: "Security Audit".into(),
            ..Default::default()
        };
        let ui_phase = ReviewPhase {
            id: "030-ui.md".into(),
            title: "UI Review".into(),
            ..Default::default()
        };

        let sec_files = vec![PrDiffFile {
            path: "src/auth/token.rs".into(),
            status: PrDiffStatus::Modified,
        }];
        let ui_files = vec![PrDiffFile {
            path: "src/ui/button.rs".into(),
            status: PrDiffStatus::Modified,
        }];

        let flags = vec![
            // Targeted to security, matches security eligible files (with Windows backslash)
            PrFlag {
                id: "f-sec".into(),
                file_path: r"src\auth\token.rs".into(),
                side: Some(DiffLineSide::Modified),
                line: Some(15),
                commit_sha: None,
                target_phase_id: Some("020-security.md".into()),
                created_at: now,
            },
            // All phases, matches UI only
            PrFlag {
                id: "f-all-ui".into(),
                file_path: "src/ui/button.rs".into(),
                side: None,
                line: None,
                commit_sha: None,
                target_phase_id: None,
                created_at: now,
            },
            // Targeted to security, but file NOT in security's eligible files (strict glob filtering)
            PrFlag {
                id: "f-sec-excluded".into(),
                file_path: "src/ui/button.rs".into(),
                side: None,
                line: None,
                commit_sha: None,
                target_phase_id: Some("020-security.md".into()),
                created_at: now,
            },
            // Targeted to a phase that did not run
            PrFlag {
                id: "f-skipped".into(),
                file_path: "src/auth/token.rs".into(),
                side: None,
                line: None,
                commit_sha: None,
                target_phase_id: Some("099-skipped.md".into()),
                created_at: now,
            },
        ];

        let context_comments = vec![
            // General note for all phases
            ManualDraftComment {
                id: "c-gen-all".into(),
                comment_type: ReviewCommentType::General,
                file: None,
                side: DiffLineSide::Modified,
                start_line: None,
                end_line: None,
                body: "Check backwards compat.".into(),
                posted: false,
                kind: ManualCommentKind::AgentContext,
                target_phase_id: None,
                created_at: now,
                updated_at: now,
            },
            // General note targeted to UI only
            ManualDraftComment {
                id: "c-gen-ui".into(),
                comment_type: ReviewCommentType::General,
                file: None,
                side: DiffLineSide::Modified,
                start_line: None,
                end_line: None,
                body: "Check keyboard navigation.".into(),
                posted: false,
                kind: ManualCommentKind::AgentContext,
                target_phase_id: Some("030-ui.md".into()),
                created_at: now,
                updated_at: now,
            },
            // Regular PR comment draft — must NEVER be included
            ManualDraftComment {
                id: "c-pr-draft".into(),
                comment_type: ReviewCommentType::General,
                file: None,
                side: DiffLineSide::Modified,
                start_line: None,
                end_line: None,
                body: "Draft for PR.".into(),
                posted: false,
                kind: ManualCommentKind::PrComment,
                target_phase_id: None,
                created_at: now,
                updated_at: now,
            },
            // File note for security matching security's file
            ManualDraftComment {
                id: "c-sec-file".into(),
                comment_type: ReviewCommentType::File,
                file: Some("src/auth/token.rs".into()),
                side: DiffLineSide::Modified,
                start_line: None,
                end_line: None,
                body: "Audit rotation logic.".into(),
                posted: false,
                kind: ManualCommentKind::AgentContext,
                target_phase_id: Some("020-security.md".into()),
                created_at: now,
                updated_at: now,
            },
        ];

        let sec_in = build_phase_agent_input(&sec_phase, &sec_files, &flags, &context_comments);
        assert_eq!(sec_in.flags.len(), 1);
        assert_eq!(sec_in.flags[0].file_path, "src/auth/token.rs");
        assert_eq!(sec_in.context_comments.len(), 2);
        assert!(sec_in.context_comments.iter().any(|c| c.body == "Check backwards compat."));
        assert!(sec_in.context_comments.iter().any(|c| c.body == "Audit rotation logic."));

        let ui_in = build_phase_agent_input(&ui_phase, &ui_files, &flags, &context_comments);
        assert_eq!(ui_in.flags.len(), 1);
        assert_eq!(ui_in.flags[0].file_path, "src/ui/button.rs");
        assert_eq!(ui_in.context_comments.len(), 2);
        assert!(ui_in.context_comments.iter().any(|c| c.body == "Check backwards compat."));
        assert!(ui_in.context_comments.iter().any(|c| c.body == "Check keyboard navigation."));

        // Critic receives deduplicated union of items matched by ran phases with resolved titles
        let active_tasks = vec![(sec_phase, sec_files), (ui_phase, ui_files)];
        let critic_in = build_critic_agent_input(&active_tasks, &flags, &context_comments);
        assert_eq!(critic_in.flags.len(), 2);
        assert_eq!(
            critic_in.flags[0].target_phase_label.as_deref(),
            Some("Security Audit")
        );
        assert_eq!(critic_in.flags[1].target_phase_label, None);
        assert_eq!(critic_in.context_comments.len(), 3);
        assert_eq!(critic_in.context_comments[0].target_phase_label, None);
        assert_eq!(
            critic_in.context_comments[1].target_phase_label.as_deref(),
            Some("UI Review")
        );
        assert_eq!(
            critic_in.context_comments[2].target_phase_label.as_deref(),
            Some("Security Audit")
        );
    }
}
