# 05 — Copilot SDK, GitHub OAuth, Git/Worktrees, External Providers & OS Helpers

Source files:
- `src/infrastructure/copilot/mod.rs`
- `src/infrastructure/github_oauth.rs`
- `src/infrastructure/git.rs`
- `src/infrastructure/providers/{mod,azure_devops,github,confluence}.rs`
- `src/infrastructure/runtime.rs`
- `src/infrastructure/sleep_guard.rs`
- `src/infrastructure/notifications.rs`
- `src/infrastructure/constants.rs`

---

## 1. `CopilotService` (`github-copilot-sdk` v1)

### 1.1 Client Startup & Packaged Runtime Resolution
- `build_client_options(token)`:
  - Sets `ClientInfo` (`application_name`, `application_version`).
  - If `COPILOT_CLI_PATH` env var is unset/empty, checks `<exe_dir>/copilot-runtime/copilot-runtime[.exe]` + sibling `runtime.node`; if both exist, sets `CliProgram::Path(wrapper)`. Otherwise falls back to `CliProgram::Resolve`.
  - If an OAuth `token` is present, sets `.with_github_token(tok).with_use_logged_in_user(false)`.
- `ensure_client(token)` caches `ManagedClient { token, client }` and restarts the client if `token` changes.

### 1.2 Auth Precedence Chain (`resolve_and_check_auth`)
1. Loads `GitHubOAuthToken` from OS Keychain (`github_oauth_token`).
2. If `needs_refresh(now) && can_refresh(now)`, refreshes proactively via `GitHubAuthService::refresh_stored_token`.
3. Probes Copilot auth (`client.get_auth_status()` + `client.get_status()`). If unauthenticated and not yet refreshed and `can_refresh(now)`, retries refresh once and re-probes.
4. If OAuth fails or is absent, falls back to `probe(None)` (implicit `gh` / `copilot` CLI auth).

### 1.3 Sessions, Streaming & Watchdog (`create_session`, `collect_session_turn`)
- `SessionConfig::default()` with `.with_streaming(opts.streaming)`, `.with_model(...)` (defaults to `"auto"`), `.approve_all_permissions()`, `.with_working_directory(dir).with_trust_working_directory(WorkingDirectoryTrust::Session)`, `.with_tools(...)`, `.with_available_tools(...)`.
- `collect_session_turn`:
  - Timeout: `STITCH_COPILOT_TIMEOUT` ms env var, defaulting to `180_000` ms (180s).
  - Optional prompt logging: appends prompts to `STITCH_PROMPT_LOG` file if set.
  - Subscribes via `session.subscribe()` **before** `session.send(prompt)` so early deltas are not lost.
  - Uses `tokio::select! { biased; ... }`:
    - `cancel_rx.changed()` → calls `session.abort().await` and returns `StreamError::Cancelled`.
    - `watchdog` (`if active_tool_calls.is_empty()`) → calls `session.abort().await` and returns `StreamError::Timeout(timeout_dur)`. **Important**: the inactivity watchdog is paused while any tool call is executing and resets when `assistant.message_delta` arrives or when `active_tool_calls` becomes empty on `tool.execution_complete`.
    - Handles `assistant.message_delta` (feeds `parse_resilient_jsonl`), `assistant.message` (fallback if no deltas received), `assistant.usage`, `tool.execution_start` (`format_tool_start`), `tool.execution_complete` (`format_tool_complete`), `session.idle` (returns), `session.error` (error).
    - `RecvErrorKind::Lagged(_)` is ignored (`continue`); `Closed` returns an error.
- **Usage Accumulation (`accumulate_usage`)**:
  - `input_tokens`, `output_tokens`, `cache_read_tokens` are summed across all `assistant.usage` events in the turn.
  - `cost` / `multiplier` is **not** summed across sub-turns (each sub-turn reports the turn's billing multiplier; preserves first non-zero multiplier or `0.0` for free models).
- `TurnCancelSlot` / `TurnCancelGuard`: generation-tagged `watch::Sender<bool>` for cancelling active turns cleanly.

---

## 2. GitHub OAuth Device Flow (`src/infrastructure/github_oauth.rs`)

Secretless OAuth 2.0 Device Flow:
- Client ID precedence: runtime `STITCH_GITHUB_CLIENT_ID` → compile-time `STITCH_GITHUB_CLIENT_ID` → `GITHUB_OAUTH_CLIENT_ID` (`"Ov23liB4gYo4T05c0JY2"`).
- Endpoints:
  - `POST https://github.com/login/device/code` (`client_id`, optional `scope`; `Accept: application/json`, `Content-Type: application/x-www-form-urlencoded`).
  - `POST https://github.com/login/oauth/access_token`:
    - Poll: `client_id`, `device_code`, `grant_type=urn:ietf:params:oauth:grant-type:device_code`. Handles `authorization_pending`, `slow_down` (bumps interval), `expired_token`, `access_denied`, `device_flow_disabled`.
    - Refresh: `client_id`, `grant_type=refresh_token`, `refresh_token`.
- `GitHubAuthService::refresh_stored_token`: serialized with `tokio::sync::Mutex<()>` (single-flight). If another caller already rotated the token, returns the new token without a duplicate HTTP call. `RefreshError::InvalidGrant` clears the keychain entry; `RefreshError::Transient` preserves it.

---

## 3. `GitService` (`src/infrastructure/git.rs`)

All `git` commands run via `tokio::process::Command` (with `CREATE_NO_WINDOW = 0x0800_0000` on Windows):
- `check_git_repo`: `git rev-parse --is-inside-work-tree`
- `get_repo_root`: `git rev-parse --show-toplevel`
- `get_remote_url`: `git config --get remote.origin.url`
- `has_uncommitted_changes`: `git status --porcelain` (non-empty = dirty)
- `get_current_ref`: `git symbolic-ref --short -q HEAD`, fallback `git rev-parse HEAD`
- `restore_ref`: refuses if dirty, else `git checkout <ref_name>`
- `fetch_pr(repo, pr_number)`: tries `git fetch origin refs/pull/{pr_number}/merge`, falls back to `refs/pull/{pr_number}/head`, returns `git rev-parse FETCH_HEAD`
- `fetch_and_checkout_pr`: `fetch_pr` + `git checkout FETCH_HEAD` + `git rev-parse HEAD`
- `get_diff_target(repo, target_branch)`: runs `git log -1 --format=%P HEAD`; if `> 1` parent (merge commit from `/merge` ref), returns `"HEAD~1"`, else `target_branch`.
- `get_diff_files(repo, target_branch)`: runs `git diff --name-status {target}...HEAD`, falling back to `{target}..HEAD` on shallow clones/orphan branches. `parse_diff_name_status` maps `A`/`D`/`M`/`R` (uses `parts[2]` destination path)/`T` to `PrDiffStatus`.
- `add_worktree(repo_root, worktree_path, commit_or_ref)`: removes any stale worktree at `worktree_path`, then `git worktree add --detach <wt> <commit>`. Tracks active worktrees in `Mutex<HashSet<PathBuf>>`.
- `remove_worktree(repo_root, worktree_path)`: `git worktree remove --force <wt>`, falling back to `std::fs::remove_dir_all` + `git worktree prune`.
- Orphan cleanup (`check_worktrees` / `clean_worktrees`): scans `base_dir` for directories with `.git` file pointing to `.git/worktrees/` or names containing `_pr_`/`_tshirt_`/`_ticket_` not in `active_worktrees`.

---

## 4. External Providers (`src/infrastructure/providers/`)

HTTP client: `reqwest::Client` with 30s timeout.

### 4.1 Traits & Factory
- `CodeReviewProvider`: `parse_pr_url`, `parse_remote_url`, `get_pr_details`, `get_project_prs`, `get_linked_tickets`, `get_pr_comment_threads`, `post_pr_comment`.
- `IssueTrackerProvider`: `fetch_ticket`, `search_tickets`, `create_ticket`, `add_comment`.
- `DocumentationProvider`: `fetch_page`, `search_pages`, `is_doc_page_url`, `extract_page_id`.
- Factory routing: `settings.sources.code` (`"azureDevOps"` | `"github"`), `settings.sources.issues` (`"azureDevOps"` | `"github"`), `settings.sources.docs` (`"atlassian"`).

### 4.2 Attribution Footer (`src/infrastructure/constants.rs`)
Appended to every posted PR comment (`"{body}\n\n{attribution}"`):
- `edited == false`: `> Generated with Stitch<sup>[^](https://github.com/thealternator89/stitch/#readme)</sup> and GitHub Copilot<sup>[^](https://github.com/features/copilot)</sup>.`
- `edited == true`: `> Assisted by ...`

### 4.3 Azure DevOps (`azure_devops.rs`)
- **API Version**: `7.1`; **Auth**: `Basic base64(":{pat}")`.
- **Org normalization**: bare slug `my-org` → `https://dev.azure.com/my-org`.
- **URL/Remote parsing**: supports `dev.azure.com/{org}/{project}/_git/{repo}/pullrequest/{id}`, `{org}.visualstudio.com[/DefaultCollection]/{project}/_git/{repo}/pullrequest/{id}`, and SSH `git@ssh.dev.azure.com:v3/{org}/{project}/{repo}` (with percent-decoding).
- **Listing PRs**: `GET {org}/{project}/_apis/git/pullrequests?searchCriteria.status=active` (+ `reviewerId` or `creatorId` from `GET {org}/_apis/connectionData` `authorizedUser.id`).
- **PR Details**: `GET {org}/{project}/_apis/git/pullrequests/{id}`.
- **Linked Work Items**: `GET {org}/_apis/git/repositories/{repo_id}/pullRequests/{id}/workitems`, then `AzureDevOpsClient::fetch_ticket` (`GET {org}/_apis/wit/workitems/{id}`).
- **Existing Threads**: `GET {org}/{project}/_apis/git/repositories/{repo_id}/pullRequests/{id}/threads`.
  - Status mapping (`1..=6`): `1`/`"active"` → `("active", false)`, `2`/`"fixed"` → `("fixed", true)`, `3`/`"wontFix"` → `("wontFix", true)`, `4`/`"closed"` → `("closed", true)`, `5`/`"byDesign"` → `("byDesign", true)`, `6`/`"pending"` → `("pending", false)`.
  - Filters out `isDeleted` threads/comments and empty comments.
- **Posting Comments**:
  - **New thread**: `POST .../threads` with `status: 1`, `comments: [{ parentCommentId: 0, content, commentType: 1 }]`. For `Line` comments, sets `threadContext` with `filePath` (leading `/`), `rightFileStart: { line, offset: 1 }`, `rightFileEnd`: `(line, line_length + 1)` if `line_length` is known, else `(line + 1, 1)`.
  - **Reply to existing thread**: `POST .../threads/{threadId}/comments` (`parentCommentId: 1, commentType: 1`), followed by `PATCH .../threads/{threadId}` with `{"status": 1}` to reactivate resolved threads.

### 4.4 GitHub (`github.rs`)
- **API Base**: `https://api.github.com`; **Headers**: `Bearer {token}`, `Accept: application/vnd.github+json`, `X-GitHub-Api-Version: 2022-11-28`, `User-Agent: Stitch-App`.
- **URL/Remote parsing**: `https://github.com/{owner}/{repo}/pull/{number}`, `git@github.com:{owner}/{repo}.git`, `ssh://git@github.com/{owner}/{repo}`.
- **Listing PRs**: `GET /search/issues` with `user:{default_owner} is:pr is:open` (+ `author:{login}`, or parallel `review-requested:{login}` + `assignee:{login}` deduplicated).
- **PR Details**: `GET /repos/{owner}/{repo}/pulls/{number}`.
- **Linked Tickets**: parses `#123` and `issues/123` from PR `body` → `{owner}/{repo}/{num}` → `GitHubClient::fetch_ticket` (`GET /repos/{owner}/{repo}/issues/{num}`).
- **Existing Threads**: `tokio::join!` on `GET /repos/{owner}/{repo}/pulls/{number}/comments?per_page=100` (grouped by `in_reply_to_id.unwrap_or(id)`) and `GET /repos/{owner}/{repo}/issues/{number}/comments?per_page=100` (mapped as `General`).
- **Posting Comments**:
  - **Reply to line comment** (`thread_id.is_some() && Line`): `POST /repos/{owner}/{repo}/pulls/{number}/comments/{thread_id}/replies`.
  - **New line comment**: fetches PR `head.sha`, then `POST /repos/{owner}/{repo}/pulls/{number}/comments` with `{ body, commit_id, path, line, side: "RIGHT" }`.
  - **General comment**: `POST /repos/{owner}/{repo}/issues/{number}/comments`.

### 4.5 Atlassian Confluence (`confluence.rs`)
- **Base URL**: `normalize_base_url` ensures `https://` and `/wiki` suffix.
- **Auth**: `Basic base64("{username}:{token}")` if `username` non-empty, else `Bearer {token}`.
- **URL Discovery**: `extract_urls` scans HTML `href="..."` and raw `http(s)://` links; `is_doc_page_url` matches host; `extract_page_id` extracts `?pageId=N` or `/pages/{N}/`.
- **Fetch Page**: `GET /rest/api/content/{id}?expand=body.storage`.

---

## 5. OS & Runtime Helpers

- **Tokio Bridge (`src/infrastructure/runtime.rs`)**: Global `OnceLock<tokio::runtime::Runtime>` multi-threaded runtime (`"stitch-tokio"`). `spawn_tokio(fut)` spawns onto Tokio and awaits via `tokio::sync::oneshot`.
- **Sleep Prevention (`src/infrastructure/sleep_guard.rs`)**: `SleepGuard::acquire()` spawns `caffeinate -i -w <pid>` on macOS or `systemd-inhibit --what=idle ... sleep 86400` on Linux, killing/waiting on `Drop`.
- **Desktop Notifications (`src/infrastructure/notifications.rs`)**: `NotificationService::show(title, body)` dispatches `notify_rust::Notification` on a background `std::thread::spawn`.
