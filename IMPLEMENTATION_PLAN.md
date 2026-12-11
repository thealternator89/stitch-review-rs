# IMPLEMENTATION_PLAN.md — Phased Delivery Roadmap

This roadmap is structured **UI-first** so `stitch-review-rs` becomes a runnable desktop application in Milestone 1 and incrementally wires real persistence, providers, Git, Copilot, and the Global+Per-PR queue in Milestones 2–6.

Each milestone must leave `cargo check`, `cargo test`, `cargo clippy --all-targets`, and `STITCH_REVIEW_MOCK=1 cargo run` green before moving to the next.

---

## Milestone 1 — Runnable UI Shell, Tray Icon & Multi-Window Architecture (Mock Backend)

**Goal**: Get the complete `gpui-kit` UI running ASAP on macOS & Windows with a trait-based `MockBackend` (`STITCH_REVIEW_MOCK=1`).

- **Deliverables**:
  1. Populate `Cargo.toml` (`edition = "2024"`) with core UI, async, serde, and `tray-icon` dependencies (defer `resvg` / `rusty-mermaid` to Milestone 6).
  2. Create `src/domain/` types (`PrKey`, `PrReviewState`, `PrErrorInfo`, `PrMetadata`, `ReviewPhase`, `ReviewComment`, `AppSettings`, `CopilotModelInfo`, `CopilotUsage`).
  3. Define `ReviewBackend` trait + `BackendEvent` broadcast channel in `src/backend/mod.rs` and implement `src/backend/mock.rs` (sample PRs across all 4 tabs and all 4 states, simulated queued -> reviewing -> reviewed streaming phase progress, simulated errors, simulated Post/Edit/Dismiss).
  4. Implement `src/ui/tray.rs` (`tray-icon` + `muda` menu inside `gpui_kit::application().run`, with fallback window if tray fails) and `src/ui/window_manager.rs` (popup toggle, multi-window `HashMap<PrKey, WindowHandle>` deduplication, single-instance Settings window, modal-guarded blur-to-dismiss).
  5. Implement `ToolboxPopupView` (`Assigned` / `Created` / `All` / `Reviewed` tabs, search + PR URL detection, 4-state PR rows, orthogonal error strip, slide-in `Configure Review` and `Review Progress` subviews).
  6. Implement `ReviewResultsWindow` (header, Critiqued/Unvalidated toggle, expanded/collapsed Comment Cards with `code_lines` snippet & `TextView::markdown` revision counter, Edit Comment Dialog, Rejected section, Changed Files panel).
  7. Implement `SettingsWindow` (all 5 tabs wired to `MockBackend`).
- **Verification**:
  - `cargo check` and `cargo test` pass.
  - `STITCH_REVIEW_MOCK=1 cargo run` opens tray icon + Toolbox popup; user can switch all 4 tabs, search, open Configure Review, start a mock review, watch live Progress in the popup, open multiple Reviewed PRs in separate windows, edit/post/dismiss comments, and open Settings.

---

## Milestone 2 — Real Persistence, Settings, Keychain, SQLite & Phase/Template Loader

**Goal**: Replace mock settings, SQLite history, and phase loading with real disk/keychain persistence per [docs/pr-reviewer-spec/01-domain-models-and-config.md](docs/pr-reviewer-spec/01-domain-models-and-config.md) and [docs/pr-reviewer-spec/02-phases-and-templates.md](docs/pr-reviewer-spec/02-phases-and-templates.md).

- **Deliverables**:
  1. `src/infrastructure/settings.rs`: `SettingsStore` at isolated `ProjectDirs("com", "stitch", "StitchReview")` (`settings.json` atomic save, `trim_settings`, `keyring` service `"stitch-review-rs"`, `validate_personas`, author-persona memory, remembered repo paths, read-only `import_from_stitch()`).
  2. `src/infrastructure/database.rs`: `stitch-review.db` via `libsqlite3-sys` (`WAL`, `busy_timeout = 5000`, `foreign_keys = ON`) with `pr_reviews`, `usage_sessions`, `llm_usages`, 30-day pruning, immediate persistence of `posted`/`dismissed` flags, and overwrite-on-re-review semantics.
  3. `src/infrastructure/phase_loader.rs`: `~/.stitch/pr-reviewer/` directory bootstrap & OS open, `config.json` loader, zero-dep YAML frontmatter parser, `<%content%>` template engine with path-traversal guard, 3-tier deterministic sorting, `globset` file filter (`literal_separator(true)`).
  4. Wire `Reviewed` tab, `Configure Review` phase checklist, and `SettingsWindow` (Personas, Concurrency & Git, General, Import from Stitch) to real storage while keeping `STITCH_REVIEW_MOCK=1` functional.
- **Verification**:
  - Unit tests: frontmatter parsing (inline lists with quoted globs), template traversal security, 3-tier sorting, `globset` filtering, persona validation, settings serialization (`#[serde(skip)]` secrets), and SQLite round-trip preserving `ReviewComment::code_lines` and `target_line_length()`.

---

## Milestone 3 — External Providers, GitHub OAuth Device Flow & Live PR Discovery

**Goal**: Fetch live PRs from Azure DevOps and GitHub, support PR URL paste, and enable GitHub OAuth Device Flow per [docs/pr-reviewer-spec/05-infrastructure-and-providers.md](docs/pr-reviewer-spec/05-infrastructure-and-providers.md).

- **Deliverables**:
  1. `src/infrastructure/providers/`: `CodeReviewProvider`, `IssueTrackerProvider`, `DocumentationProvider` traits + factory; `AzureDevOpsClient`, `GitHubClient`, `ConfluenceClient`, attribution footer constants.
  2. `src/infrastructure/github_oauth.rs`: GitHub OAuth 2.0 Device Flow + single-flight `refresh_stored_token`.
  3. Wire `LiveBackend` PR discovery (`Assigned`, `Created`, `All`), search-bar PR URL resolution, manual refresh, and configurable background auto-poll timer.
  4. Wire Settings `Connectors & Auth` (`Test Connection`, Keychain save) and `Copilot & Models` (Device Flow login UI).
- **Verification**:
  - Unit tests: Azure/GitHub/Confluence URL & remote parsers, Azure thread status mapping (`1..=6`), GitHub linked issue `#123` parsing, and attribution footer formatting (`edited` true/false).

---

## Milestone 4 — `GitService`, Repo Auto-Discovery & `CopilotService` Integration

**Goal**: Implement Git worktree/checkout operations and `github-copilot-sdk` v1 streaming + custom tools per [docs/pr-reviewer-spec/04-prompts-and-tools.md](docs/pr-reviewer-spec/04-prompts-and-tools.md) and [docs/pr-reviewer-spec/05-infrastructure-and-providers.md](docs/pr-reviewer-spec/05-infrastructure-and-providers.md).

- **Deliverables**:
  1. `src/infrastructure/git.rs`: `GitService` (`CREATE_NO_WINDOW` on Windows, `verify_repo_path`, `fetch_pr`, `add_worktree`, `remove_worktree`, `get_diff_files`, `parse_diff_name_status`, orphan worktree check/clean) + Default Repos Root auto-matching helper.
  2. `src/infrastructure/copilot/mod.rs`: `CopilotService` (packaged runtime resolution, auth precedence chain, 180s inactivity watchdog paused while `active_tool_calls` is non-empty, `accumulate_usage`).
  3. `src/infrastructure/copilot/tools.rs`: `report_intent`, `request_documentation`, `get_existing_comments` (`filter_existing_comment_threads`), `parse_resilient_jsonl`, `format_tool_start`/`complete`.
  4. Wire live Copilot auth status and model list (with billing multiplier badges) into Settings & Configure Review.
- **Verification**:
  - Unit tests: `parse_resilient_jsonl` (fragmented chunks, noisy prose), `format_tool_start`, `accumulate_usage`, `filter_existing_comment_threads`, `parse_diff_name_status`, and `extract_file_context` path traversal safety.

---

## Milestone 5 — Global (`G`) + Per-PR (`P`) Queue Scheduler, Review Pipeline, AI Critic & Comment Posting

**Goal**: Implement the full concurrent review engine, Critic pass, SQLite persistence, notifications, and live comment posting per [docs/pr-reviewer-spec/03-review-pipeline-and-critic.md](docs/pr-reviewer-spec/03-review-pipeline-and-critic.md) and [ARCHITECTURE.md](ARCHITECTURE.md).

- **Deliverables**:
  1. `src/engine/session_pool.rs` & `src/engine/scheduler.rs`: Dynamically resizable `SessionPool` (`G`), `ReviewQueueScheduler` (FIFO queue, `P` per-PR cap, per-job worktree isolation keyed by `job_id`, per-`repo_root` lock when worktrees disabled, per-job `watch::channel(false)` cancel, ref-counted `SleepGuard`).
  2. `src/engine/prompts.rs` & `src/engine/critic.rs`: Verbatim `build_phase_review_prompt`, `build_critic_prompt`, `apply_critic_decisions` (approve/edit/reject/merge/reply + unhandled fallback + `code_lines` re-extraction).
  3. `src/engine/pipeline.rs`: End-to-end `LiveBackend` review execution (checkout -> description/story/docs enrichment -> parallel phases acquiring `SessionPermit` -> Critic -> cleanup -> SQLite overwrite -> telemetry -> `NotificationService`).
  4. Real `post_pr_comment` (UTF-16 `target_line_length()` from persisted `code_lines`, Edit dialog `edited` flag, Reply reactivation, `usage_sessions.pushed` increment).
- **Verification**:
  - Unit & async integration tests: `SessionPool` + `ReviewQueueScheduler` (`G=4, P=2` sharing, dynamic resize of `G`, cancellation, same-repo lock without worktrees, re-review failure rollback preserving prior review), and `apply_critic_decisions`.

---

## Milestone 6 — Windows-First & macOS Polish + Optional Inline Mermaid

**Goal**: Finalize platform ergonomics and optional Mermaid diagram rendering in comment cards.

- **Deliverables**:
  1. Windows tray/taskbar anchoring, hide-from-taskbar popup behavior, `TitleBar` button `.occlude()`, Dirty Repository Dialog, and blur-to-dismiss polish on Windows & macOS.
  2. Add `resvg = "0.46"` and `rusty-mermaid = { version = "0.2", features = ["svg"] }` to render fenced ```` ```mermaid ```` blocks inside `MarkdownView`.
  3. End-to-end manual verification on Windows and macOS against real Azure DevOps / GitHub PRs and `STITCH_REVIEW_MOCK=1`.
- **Verification**:
  - `cargo check`, `cargo test`, `cargo clippy --all-targets`, and full manual smoke test across Windows and macOS.
