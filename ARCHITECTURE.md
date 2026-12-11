# ARCHITECTURE.md — Technical Blueprint for `stitch-review-rs`

This document defines the standalone architecture for `stitch-review-rs`. Where exact domain structs, prompts, tool schemas, or provider endpoints are already specified, it links directly to `docs/pr-reviewer-spec/`.

---

## 1. High-Level System Architecture

```mermaid
flowchart TD
    Tray["System Tray (tray-icon + muda)"] --> WM["WindowManager (GPUI UI Thread)"]
    WM --> Popup["Toolbox Tray Popup (~420x640)"]
    WM --> Results["Review Results Windows (Multi-Window per PrKey)"]
    WM --> SettingsWin["Settings Window (Single-Instance)"]

    Popup --> Backend["Arc&lt;dyn ReviewBackend&gt;"]
    Results --> Backend
    SettingsWin --> Backend

    Backend --> Mock["MockBackend (STITCH_REVIEW_MOCK=1)"]
    Backend --> Live["LiveBackend"]

    Live --> Scheduler["ReviewQueueScheduler"]
    Scheduler --> Pool["Global SessionPool (G) + Per-PR Cap (P)"]
    Scheduler --> Sleep["Ref-Counted SleepGuard"]
    Live --> Git["GitService (Per-Job Worktrees / Per-Repo Lock)"]
    Live --> Copilot["CopilotService (github-copilot-sdk v1)"]
    Live --> Providers["Providers (Azure DevOps / GitHub / Confluence)"]
    Live --> Loader["Phase Loader (~/.stitch/pr-reviewer/)"]
    Live --> Store["SettingsStore + Keychain ('stitch-review-rs')"]
    Live --> DB["SQLite (stitch-review.db)"]
```

---

## 2. Recommended `src/` Module Layout

```text
src/
├── main.rs                      # Entry point, Tokio runtime init, tray + gpui_kit bootstrap
├── branding.rs                  # AppAssets (AssetSource delegating to AllAssets) & window icons
├── domain/
│   ├── mod.rs
│   ├── pr.rs                    # PrKey, PrHostType, PrMetadata, PrDiffFile, PrSearchType
│   ├── state.rs                 # PrReviewState (4 states), PrErrorInfo, PersistedPrReview, ReviewJobConfig
│   ├── phase.rs                 # ReviewPhase, PrReviewerDiskConfig, PhaseProgress, PhaseRunStatus
│   ├── comment.rs               # ReviewComment, CodeContextLine, ExistingPrCommentThread, utf16_line_len
│   ├── settings.rs              # AppSettings, ConnectorsConfig, SourcesConfig, ReviewPersona, validate_personas
│   └── copilot.rs               # CopilotModelInfo, CopilotUsage, PhaseUsage, OAuth & Auth types, parallelism fns
├── infrastructure/
│   ├── mod.rs
│   ├── runtime.rs               # Global Tokio runtime ("stitch-review-tokio") + spawn_tokio
│   ├── constants.rs             # Attribution footers, KEYCHAIN_SERVICE = "stitch-review-rs"
│   ├── settings.rs              # SettingsStore (atomic JSON save, trim_settings, keyring, Import from Stitch)
│   ├── database.rs              # SQLite (stitch-review.db): pr_reviews, usage_sessions, llm_usages
│   ├── phase_loader.rs          # ~/.stitch/pr-reviewer/ loader, YAML frontmatter, <%content%> templates, 3-tier sort
│   ├── git.rs                   # GitService (CREATE_NO_WINDOW, per-job worktrees, diff, orphan cleanup)
│   ├── github_oauth.rs          # GitHub OAuth 2.0 Device Flow + single-flight refresh
│   ├── sleep_guard.rs           # Ref-counted SleepGuard (caffeinate / systemd-inhibit / SetThreadExecutionState)
│   ├── notifications.rs         # NotificationService (notify-rust on background thread)
│   ├── providers/
│   │   ├── mod.rs               # CodeReviewProvider, IssueTrackerProvider, DocumentationProvider + factory
│   │   ├── azure_devops.rs
│   │   ├── github.rs
│   │   └── confluence.rs
│   └── copilot/
│       ├── mod.rs               # CopilotService, auth precedence, 180s watchdog, accumulate_usage
│       └── tools.rs             # report_intent, request_documentation, get_existing_comments, parse_resilient_jsonl
├── engine/
│   ├── mod.rs
│   ├── session_pool.rs          # Dynamically resizable Global SessionPool (G) + SessionPermit RAII guard
│   ├── scheduler.rs             # ReviewQueueScheduler (FIFO queue, Per-PR P cap, repo lock, cancel channels)
│   ├── pipeline.rs              # Checkout, context enrichment, parallel phases, Critic pass, SQLite save
│   ├── prompts.rs               # Verbatim build_phase_review_prompt & build_critic_prompt
│   └── critic.rs                # apply_critic_decisions & code_lines re-extraction
├── backend/
│   ├── mod.rs                   # ReviewBackend trait, BackendSnapshot, BackendEvent
│   ├── mock.rs                  # MockBackend for STITCH_REVIEW_MOCK=1
│   └── live.rs                  # LiveBackend wiring scheduler, providers, DB, and settings
└── ui/
    ├── mod.rs
    ├── tray.rs                  # tray-icon + muda menu + tray icon state
    ├── window_manager.rs        # Tray popup handle, HashMap<PrKey, WindowHandle>, single Settings handle
    ├── components/              # MarkdownView, ModelDropdown, CommentCard, PhaseChecklist, Dialogs
    ├── popup/                   # ToolboxPopupView (Tabs, Search/URL, PR Rows, ConfigureSubview, ProgressSubview)
    ├── review_window/           # ReviewResultsWindow (Header, Toggle, Comments, Rejected, ChangedFiles)
    └── settings_window/         # SettingsWindow (5 tabs)
```

---

## 3. `Cargo.toml` Dependency Plan

Baseline dependencies match [docs/pr-reviewer-spec/README.md](docs/pr-reviewer-spec/README.md) (`edition = "2024"`), adding `tray-icon` (and `muda` if not re-exported) for the system tray:

- **Core**: `anyhow = "1"`, `async-trait = "0.1"`, `chrono = "0.4"`, `serde = { version = "1", features = ["derive"] }`, `serde_json = "1"`, `tokio = { version = "1", features = ["rt-multi-thread", "sync", "time", "macros", "process", "fs"] }`, `url = "2"`, `base64 = "0.22"`, `directories = "6"`, `globset = "0.4"`
- **UI & Tray**: `gpui-kit = "0.7"`, `tray-icon = "0.19"` (or latest 0.19/0.20 compatible with `muda`)
- **Infra**: `github-copilot-sdk = { version = "1", default-features = false, features = ["runtime"] }`, `keyring = { version = "3", features = ["apple-native", "windows-native", "sync-secret-service"] }`, `libsqlite3-sys = { version = "0.40.0", features = ["bundled"] }`, `notify-rust = { version = "4.19", default-features = false }`, `reqwest = { version = "0.13", default-features = false, features = ["rustls", "charset", "http2", "json", "query"] }`
- **macOS (`cfg(target_os = "macos")`)**: `objc2 = "0.6"`, `objc2-app-kit = "0.3.2"`, `objc2-foundation = "0.3.2"`
- **Deferred to Milestone 6**: `resvg = "0.46"`, `rusty-mermaid = { version = "0.2", features = ["svg"] }` (for inline Mermaid diagram rendering in comment cards).

---

## 4. Canonical `PrKey` & 4-State Model

### 4.1 `PrKey`
Unique identifier for a PR across remote tabs, local SQLite history, open results windows, and the review queue:
```rust
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PrKey {
    pub host_type: PrHostType,       // Azure | GitHub
    pub repository_name: String,     // normalized lowercase or canonical repo slug
    pub pr_id: String,               // PR number/ID string
}
```

### 4.2 Strictly 4 Canonical States

```rust
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum PrReviewState {
    Ready,      // Not started
    Pending,    // Waiting in queue (or waiting for repo lock when worktrees are off)
    Reviewing,  // Actively checking out / running phases / running Critic
    Reviewed,   // Completed; stays Reviewed forever in SQLite
}
```

Errors and cancellations are **orthogonal** (`last_error: Option<PrErrorInfo>` containing `message`, `is_dirty_repo`, `occurred_at`).

```mermaid
stateDiagram-v2
    [*] --> Ready: Remote PR discovered
    Ready --> Pending: User clicks Review / Start Review
    Pending --> Reviewing: Scheduler dispatches job
    Pending --> Ready: Cancel (first review)
    Pending --> Reviewed: Cancel (re-review, prior review preserved)
    Reviewing --> Reviewed: Pipeline + Critic succeed (saves/overwrites SQLite)
    Reviewing --> Ready: Error or Cancel (first review, sets last_error)
    Reviewing --> Reviewed: Error or Cancel (re-review, preserves prior review, sets last_error)
    Reviewed --> Pending: User requests Re-review
```

---

## 5. Global (`G`) + Per-PR (`P`) Concurrency & Scheduler

### 5.1 Dynamically Resizable `SessionPool`
- `global_parallelism` (`G`): configured in Settings, clamped to `1..=max_parallelism_limit(cpu_count)` (default `default_parallelism(cpu_count)` per [docs/pr-reviewer-spec/01-domain-models-and-config.md](docs/pr-reviewer-spec/01-domain-models-and-config.md)).
- `SessionPool` holds `Mutex<PoolState { capacity: usize, in_use: usize }>` + `Arc<tokio::sync::Notify>`.
- `acquire(cancel_rx) -> Result<SessionPermit, Cancelled>`: waits until `in_use < capacity` (or `cancel_rx` triggers), increments `in_use`, and returns an RAII `SessionPermit` whose `Drop` decrements `in_use` and calls `notify.notify_one()`.
- `set_capacity(new_g)`: updates `capacity` under the mutex and calls `notify.notify_waiters()`, allowing live slider changes in Settings to take effect immediately.

### 5.2 `ReviewQueueScheduler` & Per-PR Cap (`P`)
- `per_pr_parallelism` (`P`): default configured in Settings (`1..=G`), optionally overridden per review in `Configure Review`.
- Outer dispatch loop pops the next `Pending` job from the FIFO queue whenever:
  1. The job's target repository is eligible:
     - **Worktree mode enabled (default)**: always eligible; creates isolated worktree `{repo_slug}_pr_{pr_number}_{job_id}` keyed by `job_id`.
     - **Worktree mode disabled**: eligible only if no other `Reviewing` job currently holds the per-`repo_root` lock.
  2. At least 1 global slot is free (or job slots are bounded so active jobs do not starve).
- Inside each `Reviewing` job:
  - Phase worker pool spawns `min(effective_P, eligible_phases.len())` worker tasks.
  - Before creating each Copilot session (both phase workers and the final Critic pass), the worker acquires a global `SessionPermit` from `SessionPool`.
  - When a phase finishes and drops its `SessionPermit`, another phase in the same PR or another `Reviewing` PR immediately acquires it.
  - **Example (`G=4, P=2`)**: PR 1 takes up to 2 permits, PR 2 takes up to 2 permits concurrently. If PR 1 only has 1 phase left, PR 2 (or PR 3) can immediately use the remaining 3rd/4th permit.
- **Ref-counted `SleepGuard`**: acquired when `active_reviewing_jobs` transitions `0 -> 1`, released when it transitions `1 -> 0`.

---

## 6. Persistence, Paths & Keychain Isolation

| Artifact | Location | Notes |
| :--- | :--- | :--- |
| Phases, Templates, `config.json` | `~/.stitch/pr-reviewer/` | **Shared** with `stitch-rs` for out-of-the-box compatibility. |
| `settings.json` | `ProjectDirs("com", "stitch", "StitchReview").data_local_dir()` (fallback `~/.stitch-review/`) | **Isolated**. Atomic write via `.tmp` rename. Secrets `#[serde(skip)]`. |
| SQLite Database | `<isolated_data_local_dir>/stitch-review.db` | **Isolated**. `WAL` mode, `busy_timeout = 5000`, `foreign_keys = ON`. |
| OS Keychain | Service `"stitch-review-rs"` | **Isolated**. Keys: `github_oauth_token`, `azure_pat`, `github_token`, `confluence_token`. |

### 6.1 Extended `AppSettings` Fields
In addition to the fields in [docs/pr-reviewer-spec/01-domain-models-and-config.md](docs/pr-reviewer-spec/01-domain-models-and-config.md), `AppSettings` includes:
- `global_parallelism: Option<usize>` (defaults to `default_parallelism(cpu_count)`)
- `per_pr_parallelism: Option<usize>` (defaults to `2.min(G)` or `1`)
- `default_repos_dir: Option<PathBuf>` (optional root folder for auto-matching `repo_name` to local clones)
- `auto_poll_interval_secs: Option<u64>` (e.g. `None` = Off, `120`, `300`, `600`, `900`)
- `git_worktree_enabled: bool` (defaults to `true` in `stitch-review-rs`)

### 6.2 `stitch-review.db` Schema
Includes `usage_sessions` and `llm_usages` verbatim from [docs/pr-reviewer-spec/01-domain-models-and-config.md](docs/pr-reviewer-spec/01-domain-models-and-config.md), plus `pr_reviews` for persistent `Reviewed` state:

```sql
CREATE TABLE IF NOT EXISTS pr_reviews (
  host_type TEXT NOT NULL,
  repository_name TEXT NOT NULL,
  pr_id TEXT NOT NULL,
  pr_metadata_json TEXT NOT NULL,
  commit_sha TEXT NOT NULL,
  diff_files_json TEXT NOT NULL,
  phase_progress_json TEXT NOT NULL,
  raw_comments_json TEXT NOT NULL,        -- includes code_lines!
  critiqued_comments_json TEXT NOT NULL,  -- includes code_lines, status, posted!
  dismissed_ids_json TEXT NOT NULL,       -- HashSet<String> of dismissed comment IDs
  usage_json TEXT NOT NULL,
  usage_session_id INTEGER,
  critic_ran INTEGER NOT NULL,
  reviewed_at INTEGER NOT NULL,           -- Unix ms
  PRIMARY KEY (host_type, repository_name, pr_id)
);

CREATE INDEX IF NOT EXISTS idx_pr_reviews_reviewed_at ON pr_reviews(reviewed_at DESC);
```

Re-review completion executes `INSERT OR REPLACE INTO pr_reviews ...` (overwriting the previous record for that `PrKey`). Posting or dismissing a comment updates `critiqued_comments_json` / `raw_comments_json` / `dismissed_ids_json` immediately.

---

## 7. `ReviewBackend` Trait & Mock Mode

All UI views talk exclusively to `Arc<dyn ReviewBackend>` and subscribe to `broadcast::Sender<BackendEvent>`:

- **Commands**: `list_prs(tab)`, `refresh_prs()`, `resolve_pr_url(url)`, `enqueue_review(pr, config)`, `cancel_review(pr_key)`, `dismiss_error(pr_key)`, `get_review_result(pr_key)`, `post_comment(pr_key, comment_id, edited_text)`, `set_comment_dismissed(pr_key, comment_id, dismissed)`, `load_phases()`, `list_models()`, `get_settings()`, `save_settings(settings, secrets)`, `import_from_stitch()`, `start_github_oauth()`, `test_connection(connector)`.
- **Implementations**:
  - `MockBackend` (enabled when `STITCH_REVIEW_MOCK=1`): deterministic sample PRs across all 4 tabs and all 4 states, simulated phase-by-phase streaming progress + Critic transition, simulated errors, and in-memory comment editing/posting/dismissing.
  - `LiveBackend`: full production implementation backed by `ReviewQueueScheduler`, `GitService`, `CopilotService`, external providers, `SettingsStore`, and `stitch-review.db`.

---

## 8. Tray & Multi-Window Lifecycle (`WindowManager`)

- `WindowManager` (owned on the GPUI main thread) tracks:
  - `tray_popup: Option<WindowHandle<ToolboxPopupView>>`
  - `review_windows: HashMap<PrKey, WindowHandle<ReviewResultsWindow>>`
  - `settings_window: Option<WindowHandle<SettingsWindow>>`
- **Deduplication**: Opening an already-open `PrKey` or `SettingsWindow` focuses/activates the existing window instead of spawning a duplicate.
- **Tray Popup Dismissal**: Closing or blurring the tray popup hides/closes only the popup window; the app stays alive in the system tray. Blur-to-dismiss is suppressed while `active_modal_count > 0` (e.g., OS directory picker or Edit dialog open).
- **Windows vs. macOS**:
  - **Windows**: Popup positioned near the tray icon / bottom-right work area; popup configured as a tool/utility window hidden from the Windows taskbar.
  - **macOS**: `TrayIconBuilder::build()` runs inside `gpui_kit::application().run(...)` on the main thread; fallback opens the popup window directly if tray registration is unavailable.
