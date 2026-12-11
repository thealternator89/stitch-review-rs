# AGENTS.md — Coding Agent Guide for `stitch-review-rs`

`stitch-review-rs` is a standalone Rust (`edition = "2024"`) + `gpui-kit` v0.7 desktop application that runs in the system tray (JetBrains Toolbox–style popup) and manages a queued, multi-PR AI code review pipeline powered by GitHub Copilot SDK, Azure DevOps / GitHub, and Atlassian Confluence.

- **Primary target**: Windows-first (taskbar/tray anchoring, `CREATE_NO_WINDOW` on child processes, Windows titlebar behavior).
- **Development target**: Functional on macOS so UI, layout, and review workflows can be developed and tested locally.
- **Delivery strategy**: UI-first. Build the runnable `gpui-kit` UI immediately in Milestone 1 behind a `ReviewBackend` trait (`MockBackend` via `STITCH_REVIEW_MOCK=1`), then swap in real persistence, providers, Git, Copilot, and the queued scheduler in Milestones 2–6.

---

## Mandatory Reading Order

Before writing or modifying code, read these documents in order:

1. [AGENTS.md](AGENTS.md) *(this file — invariants, build commands, and pitfalls)*
2. [ARCHITECTURE.md](ARCHITECTURE.md) *(module layout, 4-state model, Global+Per-PR `SessionPool`, SQLite schema, `ReviewBackend` trait)*
3. [UI_DESIGN.md](UI_DESIGN.md) *(Tray icon, Toolbox popup, slide-in Configure & Progress subviews, multi-window Review Results, 5-tab Settings window)*
4. [IMPLEMENTATION_PLAN.md](IMPLEMENTATION_PLAN.md) *(Milestones 1–6, deliverables, and verification gates)*
5. Detailed extraction specifications under `docs/pr-reviewer-spec/`:
   - [docs/pr-reviewer-spec/README.md](docs/pr-reviewer-spec/README.md)
   - [docs/pr-reviewer-spec/01-domain-models-and-config.md](docs/pr-reviewer-spec/01-domain-models-and-config.md)
   - [docs/pr-reviewer-spec/02-phases-and-templates.md](docs/pr-reviewer-spec/02-phases-and-templates.md)
   - [docs/pr-reviewer-spec/03-review-pipeline-and-critic.md](docs/pr-reviewer-spec/03-review-pipeline-and-critic.md)
   - [docs/pr-reviewer-spec/04-prompts-and-tools.md](docs/pr-reviewer-spec/04-prompts-and-tools.md)
   - [docs/pr-reviewer-spec/05-infrastructure-and-providers.md](docs/pr-reviewer-spec/05-infrastructure-and-providers.md)
   - [docs/pr-reviewer-spec/06-gpui-kit-and-card-layouts.md](docs/pr-reviewer-spec/06-gpui-kit-and-card-layouts.md)

---

## Non-Negotiable Architectural Invariants

1. **Strictly 4 Canonical PR States**
   - Every PR is in exactly one of: `Ready`, `Pending`, `Reviewing`, `Reviewed`.
   - Do **not** add a 5th `Failed` or `Cancelled` state. Errors and cancellations are tracked orthogonally in `last_error: Option<PrErrorInfo>` (dismissible inline strip + Retry + desktop notification).
   - On failure/cancellation: a first-time review reverts to `Ready`; a re-review of an already-`Reviewed` PR reverts to `Reviewed` and preserves the prior completed review intact.
   - A `Reviewed` PR stays `Reviewed` forever (persisted in SQLite), even after it is merged or closed on the remote. Re-review overwrites the latest persisted review record on success.

2. **In-Progress PRs Cannot Open in a Review Window**
   - Clicking a `Reviewed` PR opens (or focuses) a dedicated `ReviewResultsWindow` deduplicated by `PrKey`. Multiple PR results windows may be open simultaneously.
   - Clicking a `Reviewing` PR opens the slide-in `Review Progress` subview inside the tray popup—**never** a standalone review window.

3. **Global (`G`) + Per-PR (`P`) `SessionPool` Concurrency**
   - Never spawn unbounded Copilot sessions. Every phase execution and Critic pass must hold a `SessionPermit` from the single shared `SessionPool` (bounded by `global_parallelism`, `G`) **and** respect the job's `per_pr_parallelism` cap (`P`, `1..=G`).
   - `SessionPool` must support dynamic resizing when the user adjusts `G` in Settings without restarting the app.

4. **Per-Job Worktree Isolation & Direct-Checkout Locking**
   - Key active worktrees by `job_id` (directory `{repo_slug}_pr_{pr_number}_{job_id}`), never solely by `repo_root`, so concurrent PRs on the same repo do not clobber each other.
   - If Git Worktree mode is disabled, enforce a per-`repo_root` lock so two `Reviewing` jobs cannot check out the same local repository simultaneously.
   - Maintain a single ref-counted `SleepGuard` (`active_reviewing_jobs > 0`) and per-job `watch::channel(false)` cancellation.

5. **Always Persist `ReviewComment::code_lines` in SQLite**
   - Temporary worktrees are cleaned up after Critic finishes. `ReviewComment::target_line_length()` computes UTF-16 line length from `code_lines` so line comments can still be posted to Azure DevOps later.
   - Persist `posted` and `dismissed` comment flags to SQLite immediately on user action.

6. **Secrets & Storage Isolation**
   - **Never** serialize secrets (`pat`, `token`, `github_oauth_token`) to `settings.json`—always mark them `#[serde(skip)]` and store them in the OS Keychain under service `"stitch-review-rs"`.
   - **Share** `~/.stitch/pr-reviewer/` (`config.json`, `phases/*.md`, `templates/*.md`) with `stitch-rs`.
   - **Isolate** app data (`ProjectDirs::from("com", "stitch", "StitchReview").data_local_dir()`, fallback `~/.stitch-review/`) for `settings.json` and `stitch-review.db`. Only read `stitch-rs` data when the user explicitly clicks **Import from Stitch**.

7. **Keep `STITCH_REVIEW_MOCK=1` Working**
   - All UI views communicate through the `ReviewBackend` trait. Keep `MockBackend` compiling and working across all milestones so UI changes can always be verified without network/Copilot credentials.

8. **Windows-First & `gpui-kit` v0.7 Pitfalls**
   - Windows child `git` processes must set `CREATE_NO_WINDOW` (`0x0800_0000`). Normalize `\` to `/` before glob matching or path containment checks.
   - On Windows, call `.occlude().on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())` on custom `TitleBar` buttons so the drag hitbox does not swallow clicks.
   - Create the system tray icon **on the main thread inside** `gpui_kit::application().run(...)`, never before `run()`. Always provide a fallback (open popup window) if tray creation fails.
   - Guard blur-to-dismiss on the tray popup while OS file/directory pickers or modal dialogs are open.
   - Include a monotonic revision counter in `TextView::markdown` `ElementId`s (`format!("pr-comment-md-{}-{}", id, rev)`) and bump `rev` when comment text is edited, because `TextView::markdown` caches parsed layout by `ElementId`.
   - Guard all async UI callbacks with monotonic `u64` generation counters; never block the GPUI UI thread (use `spawn_tokio` / `tokio::sync::mpsc::unbounded_channel`).

---

## Standard Commands

```sh
# Type-check all targets
cargo check

# Run unit and integration tests
cargo test

# Lint
cargo clippy --all-targets

# Run UI immediately with mock backend (works from Milestone 1 onward)
STITCH_REVIEW_MOCK=1 cargo run

# Run with live backend
cargo run
```

---

## How to Pick Up Work

1. Check `git status` and [IMPLEMENTATION_PLAN.md](IMPLEMENTATION_PLAN.md) to identify the current active milestone.
2. Implement one milestone at a time without skipping ahead or leaving broken `cargo check` / `cargo test`.
3. Follow the exact schemas, prompts, and traits in `docs/pr-reviewer-spec/01..06`—do not invent alternative prompt formats or JSONL schemas.
4. Before finishing a milestone, run `cargo check`, `cargo test`, `cargo clippy --all-targets`, and verify `STITCH_REVIEW_MOCK=1 cargo run` launches cleanly.
