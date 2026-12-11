# 03 — Review Pipeline, Parallel Phase Execution & AI Critic Engine

Source files:
- `src/features/pr_reviewer/service.rs`
- `src/features/pr_reviewer/view/pipeline.rs`
- `src/features/pr_reviewer/view/pipeline_events.rs`
- `src/features/pr_reviewer/view/comment_actions.rs`

---

## 1. End-to-End Execution Pipeline

```mermaid
sequenceDiagram
    participant Caller as Job Runner / Worker
    participant Git as GitService
    participant Prov as CodeReview / Issue / Doc Providers
    participant Pool as Phase Worker Pool (JoinSet)
    participant Copilot as CopilotService
    participant Critic as Critic Pass

    Caller->>Git: verify_repo_path(repo_path)
    Caller->>Git: checkout_pr_with_progress (worktree or local checkout)
    Git-->>Caller: CheckoutResult (commit_sha, effective_repo_path, diff_files)
    Caller->>Prov: resolve_pr_description (if any phase attaches "description")
    Caller->>Prov: resolve_story_context + discover_known_docs (if any phase attaches "story")
    Caller->>Pool: Filter eligible phases & spawn worker_count tasks
    loop Per Eligible Phase
        Pool->>Copilot: create_session(working_dir, tools)
        Pool->>Copilot: send_and_collect_stream(prompt)
        Copilot-->>Caller: PrReviewStreamEvent (PhaseStatus, Comment, PhaseCompleted)
    end
    Pool-->>Caller: PrReviewStreamEvent::Finished(raw_comments, usage)
    opt Critic Enabled
        Caller->>Critic: critique_comments(raw_comments)
        Critic->>Copilot: create_session(get_existing_comments, report_intent)
        Critic->>Copilot: send_and_collect_stream(critic_prompt)
        Critic->>Critic: apply_critic_decisions & re-extract code_lines
        Critic->>Git: cleanup_checkout
        Critic-->>Caller: PrCriticStreamEvent::Finished(critiqued_comments, usage)
    end
```

---

## 2. Repository Verification & PR Checkout

### 2.1 `verify_repo_path(git, selected) -> VerifiedRepoPath`
1. Checks `git.check_git_repo(selected)` (`rev-parse --is-inside-work-tree`).
2. If true, resolves `git.get_repo_root(selected)` (`rev-parse --show-toplevel`).
3. Compares `canonicalize(selected)` vs `canonicalize(root)` (falling back to raw `!=`) to set `was_modified: bool`.

### 2.2 `checkout_pr_with_progress(...) -> Result<CheckoutResult, CheckoutError>`
`CheckoutError` variants:
- `DirtyRepo(String)` — local checkout mode aborted due to uncommitted changes.
- `Cancelled` — `cancel_rx` became `true`.
- `Other(String)` — invalid repo, remote mismatch, or Git failure.

Execution steps:
1. Emits `"Verifying Git repository..."`; fails with `Other` if not a Git repo.
2. Resolves `repo_root`.
3. If `expected_repo_name` is non-empty, emits `"Checking repository remote..."`, parses `remote.origin.url` via `code_provider.parse_remote_url`, and fails with `Other` if `parsed_remote.repo_name` does not match `expected_repo_name` (case-insensitive).
4. Calls `cleanup_checkout(&repo_root)` first to clear any stale worktree or previously checked-out ref.
5. **Worktree Mode** (`settings.git_worktree_enabled && settings.git_worktree_base_dir.is_some()`):
   - Creates `base_dir` if missing.
   - Emits `"Fetching PR #{pr_number} from origin..."` → `git.fetch_pr(&repo_root, pr_number)` → `commit_sha`.
   - Computes `repo_slug` via `GitService::sanitize_name(expected_repo_name, "repo")` or `GitService::sanitize_repo_name(&repo_root)`.
   - Path: `base_dir.join(format!("{repo_slug}_pr_{pr_number}"))` *(Note: for concurrent queued jobs on the same repo, append `_{job_id}` and key `active_worktrees` by `job_id`).*
   - Emits `"Creating temporary Git worktree..."` → `git.add_worktree(&repo_root, &worktree_path, &commit_sha)`.
   - Registers `worktree_path` in `active_worktrees`.
   - Emits `"Computing changed files..."` → `git.get_diff_files(&worktree_path, target_branch)`.
6. **Direct Local Checkout Mode** (when worktrees are disabled):
   - Emits `"Checking working tree status..."` → if `git.has_uncommitted_changes(&repo_root)`, returns `CheckoutError::DirtyRepo(...)`.
   - Captures `original_ref = git.get_current_ref(&repo_root)`.
   - Emits `"Fetching & checking out PR #{pr_number}..."` → `git.fetch_and_checkout_pr(&repo_root, pr_number)`.
   - Stores `original_ref` in `active_checkouts`.
   - Emits `"Computing changed files..."` → `git.get_diff_files(&repo_root, target_branch)`.

On error or cancellation after checkout/worktree creation, `cleanup_checkout(&repo_root)` is called automatically.

---

## 3. Request & Stream Types

### 3.1 `PrReviewRequest`
- `repo_path: PathBuf`
- `pr: PrMetadata`
- `enabled_phase_ids: Vec<String>`
- `model_override: String`
- `custom_instructions: String`
- `max_parallelism: Option<usize>`
- `persona_name: String`
- `settings: AppSettings`
- `available_models: Vec<CopilotModelInfo>`
- `skip_cleanup: bool` (set to `true` when Critic will run immediately after, so Critic can still inspect the checked-out files)
- `prefetched_diff_files: Option<Vec<PrDiffFile>>`

### 3.2 `PrReviewStreamEvent`
- `PhaseSkipped { phase_id, phase_title, reason }`
- `PhaseStarted { phase_id, phase_title }`
- `PhaseStatus { phase_id, phase_title, status }`
- `Comment(ReviewComment)`
- `PhaseCompleted { phase_id, phase_title, comment_count }`
- `Finished { comments: Vec<ReviewComment>, usage: CopilotUsage, cleaned_up: bool }`
- `Cancelled { cleaned_up: bool }`
- `Error { message: String, cleaned_up: bool }`

### 3.3 `PrCriticRequest` & `PrCriticStreamEvent`
`PrCriticRequest`:
- `repo_path: PathBuf`, `pr: PrMetadata`, `pr_url_or_id: String`, `comments: Vec<ReviewComment>`, `model_override: String`, `persona_name: String`, `settings: AppSettings`, `available_models: Vec<CopilotModelInfo>`.

`PrCriticStreamEvent`:
- `Status(String)`
- `Finished { comments: Vec<ReviewComment>, usage: CopilotUsage, cleaned_up: bool }`
- `Cancelled { cleaned_up: bool }`
- `Error { message: String, cleaned_up: bool }`

---

## 4. Parallel Phase Execution (`review_pr` / `execute_review_phases`)

1. Acquires `SleepGuard::acquire()`.
2. Validates `enabled_phase_ids` is non-empty, loads phases from disk, filters to `enabled_phase_ids`, and aborts with `Error` if any enabled phase has `template_error.is_some()`.
3. **Persona Resolution**: If `persona_name` is non-empty and not `"none"` (case-insensitive), looks up `guidelines` in `settings.pr_reviewer.personas`.
4. **Diff Files**: Uses `prefetched_diff_files` if provided; otherwise calls `git.get_diff_files(&effective_repo_path, target_branch)` (defaulting empty `target_branch` to `"main"`).
5. **Context Enrichment**:
   - **PR Description**: If any enabled phase has `attach` containing `"description"` (case-insensitive), calls `resolve_pr_description`:
     - Uses `pr_lookup_identifier(provider, pr, explicit)` which prefers `explicit` or `pr.url` **only if** `provider.parse_pr_url(...)` recognizes it (so on-prem/custom URLs fall back to `pr.id` + configured org/project).
     - Fetches `provider.get_pr_details(...)` because PR list endpoints often truncate descriptions. Falls back to `pr.description` on error or empty response.
   - **Linked Stories & Docs**: If any enabled phase has `attach` containing `"story"` (case-insensitive), calls `resolve_story_context`:
     - Calls `code_provider.get_linked_tickets(pr_ref, repo_hint)` (for GitHub passes `pr.url` or `pr.id`; for Azure passes `pr.id` and `pr.repository_id`).
     - Deduplicates ticket IDs and fetches each via `IssueTrackerProvider::fetch_ticket` (falling back to a stub `Work Item {id}` if no issue tracker is configured).
     - Formats each ticket as:
       ```text
       Ticket ID: {id_or_NA}
       Title: {title}
       Description: {description}
       Acceptance Criteria: {ac_or_NA}
       ```
       joined by `"\n\n"`.
     - Scans `ticket.description` and `ticket.acceptance_criteria` with `discover_known_docs(doc_provider, ...)` to build deduplicated `Vec<KnownDoc>`.
6. **Phase Eligibility Filtering**:
   - Calls `filter_phase_files(&diff_files, &phase.include, &phase.exclude)`. If empty → emits `PhaseSkipped { reason: "No matching files found" }`.
   - If `phase_attaches(&phase, "story")` and `linked_stories_content.trim().is_empty()` → emits `PhaseSkipped { reason: "No linked stories found for this Pull Request" }`.
   - If no active tasks remain, returns empty outcome (`Finished` with 0 comments).
7. **Worker Pool (`JoinSet`)**:
   - `worker_count = resolve_effective_parallelism(req.max_parallelism, req.settings.max_parallelism, system_cpu_count()).min(active_tasks.len()).max(1)`.
   - Workers pull `(phase, eligible_files)` via `AtomicUsize::fetch_add(1, Ordering::Relaxed)`.
   - Stops pulling if `*cancel_rx.borrow()` or `first_error` is `Some`.
   - Per phase:
     - Registers `create_report_intent_tool()`, plus `create_request_documentation_tool(...)` if `attach` includes `"story"`.
     - Resolves model: `phase.model` (if non-empty) → `resolve_model_override(&req.model_override, &req.settings.copilot_model)` → `"auto"`.
     - Builds prompt via `build_phase_review_prompt(...)`.
     - Creates Copilot session with `working_directory: Some(effective_repo)`, `streaming: true`, `available_tools: None`.
     - Streams via `CopilotService::send_and_collect_stream`:
       - `StreamEvent::Status(s)` → `PrReviewStreamEvent::PhaseStatus`.
       - `StreamEvent::JsonLine(line)` → `parse_review_jsonl_line(...)` with `comment_id = "raw-{seq}-{phase.id}"`.
         - Parses `{"type": "status", "status"|"text": "..."}` → `PhaseStatus`.
         - Parses `{"type": "general", "comment": "..."}` → `ReviewComment` (`General`).
         - Parses `{"type": "line", "file": "...", "line": N, "context": C, "comment": "..."}` → `ReviewComment` (`Line`), enriching `code_lines` via `extract_file_context(effective_repo, file, line, context.unwrap_or(0))`.
     - Disconnects session (`session.disconnect().await`).
     - Records `PhaseUsage` with `resolve_model_display_name` and `resolve_billing_multiplier`.
     - Emits `PhaseCompleted { phase_id, phase_title, comment_count }`.
8. **Cleanup**: Runs `cleanup_checkout(&req.repo_path)` if `!req.skip_cleanup || is_error || was_cancelled`.

### 4.1 Safe Code Context Extraction (`extract_file_context`)
- Rejects `target_line == 0`, empty paths, `..` (`ParentDir`), `RootDir`, or `Prefix(_)`.
- Normalizes `\` to `/`, strips leading `./` and `/`.
- Canonicalizes `repo_path` and `repo_path.join(rel)` and verifies `canon_full.starts_with(&canon_repo)`.
- Clamps `context_size` to `MAX_CONTEXT_LINES = 25`.
- Returns `[target_line - clamped ..= target_line + clamped]` (1-based, clamped to `1..=all_lines.len()`) as `Vec<CodeContextLine>` with `is_target: ln == target_line`.

---

## 5. AI Critic Engine (`critique_comments` / `execute_critic_pass`)

1. Acquires `SleepGuard::acquire()`.
2. Always runs `cleanup_checkout(&req.repo_path)` in `critique_comments` after `execute_critic_pass` completes (whether finished, cancelled, or errored).
3. Fast-path: if `req.comments.is_empty()`, returns `Finished` immediately with empty comments and zero usage.
4. Fetches full PR description (`resolve_pr_description`).
5. Registers tools: `create_report_intent_tool()` and (if `pr_url_or_id` is non-empty and provider is configured) `create_view_existing_comments_tool(...)`.
6. Loads `criticInstruction` from `config.json` (`load_config_from_dir(&pr_reviewer_root_dir())`).
7. Builds prompt via `build_critic_prompt(&req.comments, &pr_description, &persona_guidelines, &critic_instruction)`.
8. Resolves model via `resolve_model_override(&req.model_override, &req.settings.copilot_model)`.
9. Collects all `StreamEvent::JsonLine` outputs into `decision_lines: Vec<String>`, forwarding `StreamEvent::Status` as `PrCriticStreamEvent::Status`.
10. Applies decisions via `apply_critic_decisions(&req.comments, &decision_lines, Some(&effective_repo_path))` and records `PhaseUsage { phase_title: "Critic", .. }`.

### 5.1 `apply_critic_decisions` Semantics
Iterates over `decision_lines` (ignoring blank lines, ```` ``` ```` fences, and invalid JSON), assigning sequential IDs `"critic-1"`, `"critic-2"`, ... and tracking `handled_original_indices: HashSet<usize>` (1-based JSON `commentIndex` / `commentIndices` converted to 0-based):

- **`"approve"`**: Clones original comment, sets `status = Some(Approved)`.
- **`"edit"`**: Requires non-empty `comment`. Allows changing `type` (`"general"` | `"line"`), `file`, and `line`. If converted to `"general"`, clears `file`, `line`, `context`, `code_lines`. If `"line"` and `file` or `line` changed, re-extracts `code_lines` from `effective_repo_path` using `original.context.unwrap_or(5)`. Sets `status = Some(Edited)`.
- **`"reject"`**: Sets `status = Some(Rejected)` and `reason` (defaults to `"Rejected by Critic"`).
- **`"merge"`**: Requires `commentIndices` array and non-empty `comment`. Uses `original_comments[indices[0]]` as the base for `phase`, `phase_id`, `context`, and default `file`/`line`. Supports `type` override (`"general"` | `"line"`, or infers `Line` if `file` is explicitly provided). Re-extracts `code_lines` if relocated. Sets `status = Some(Merged)` and `merged_from_indices = Some(indices)`.
- **`"reply"`**: Requires `threadId` (parsed as `u64` or numeric string) and either `commentIndex` or `commentIndices`. Overrides `comment` text if provided and non-empty. Sets `status = Some(Reply)`, `thread_id = Some(thread_id)`, and `merged_from_indices` (when `commentIndices` is used).
- **Unhandled Fallback**: Any original comment index not in `handled_original_indices` is appended at the end with `status = Some(Approved)` so no draft comment is silently lost.

---

## 6. Posting Comments (`post_pr_comment`)

1. Builds `PostPrCommentRequest`:
   - `line_length`: populated from `comment.target_line_length()` (UTF-16 length of target line in `code_lines`).
   - In `PrReviewerService::post_pr_comment`, if `comment_type == Line && thread_id.is_none() && line_length.is_none()`, falls back to reading `extract_file_line_length(&effective_repo, file, line)` from disk.
   - `edited`: `true` if the user modified the comment text in the Edit dialog (`final_text != comment.comment`), which changes the attribution footer from `"Generated with ..."` to `"Assisted by ..."`.
   - `thread_id`: `Some(id)` for Critic `Reply` comments.
2. Calls `provider.post_pr_comment(pr_url_or_id, &effective_request, remote_url.as_deref())`.
3. On success in the UI: marks matching comments (by `id`, or matching `(comment, file, line)` across both raw and critiqued lists) as `posted = true`, collapses the card, and increments `usage_sessions.pushed` via `increment_pr_comment_push_for_session`.
