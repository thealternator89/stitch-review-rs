# PR Reviewer Standalone Extraction Specification

This specification suite documents the complete architecture, domain models, configuration formats, prompts, Copilot SDK integration, Git/worktree operations, external API providers, and `gpui-kit` UI patterns of the **PR Reviewer** component in `stitch-rs`.

It is organized so an autonomous coding agent can build PR Reviewer as a standalone Rust + `gpui-kit` application with a **queued, thread-pool, background/systray UI paradigm** while preserving full compatibility with the existing review engine, phase files, templates, prompts, and providers.

---

## Architecture Overview

```mermaid
flowchart TD
    Disk["Disk Config & Phases (~/.stitch/pr-reviewer/)"] --> Loader["Phase Loader & Template Engine"]
    Settings["AppSettings (JSON) + OS Keychain (keyring)"] --> Providers["External Providers (Azure DevOps / GitHub / Confluence)"]
    Settings --> Copilot["CopilotService (github-copilot-sdk)"]
    Providers --> Git["GitService (Fetch PR / Detached Worktree / Diff)"]
    Loader --> Pool["Parallel Phase Worker Pool (JoinSet)"]
    Git --> Pool
    Copilot --> Pool
    Providers --> Pool
    Pool --> Critic["AI Critic Pass (Deduplicate, Edit, Merge, Reply)"]
    Providers --> Critic
    Copilot --> Critic
    Critic --> Results["Persisted Review Results & Telemetry (SQLite)"]
    Results --> UI["gpui-kit Results UI & Comment Poster"]
    Providers --> UI
```

---

## Specification Documents (Recommended Implementation Order)

| Order | Document | Scope |
| :--- | :--- | :--- |
| 1 | [01-domain-models-and-config.md](01-domain-models-and-config.md) | All Rust domain structs/enums, serde rules, parallelism formulas, `AppSettings`, persona validation, OS Keychain (`keyring`), and SQLite telemetry (`UsageDatabase`). |
| 2 | [02-phases-and-templates.md](02-phases-and-templates.md) | Directory layout, `config.json`, custom YAML frontmatter parser, `<%content%>` template engine with traversal security, 3-tier deterministic sorting, and `globset` file filtering. |
| 3 | [03-review-pipeline-and-critic.md](03-review-pipeline-and-critic.md) | End-to-end review lifecycle: repo verification, checkout/worktree, PR description & linked-story/Confluence enrichment, parallel phase execution, AI Critic decision application, and comment posting. |
| 4 | [04-prompts-and-tools.md](04-prompts-and-tools.md) | Verbatim phase review & critic prompts, JSONL output schemas, resilient streaming JSONL parser, and custom Copilot tools (`report_intent`, `request_documentation`, `get_existing_comments`). |
| 5 | [05-infrastructure-and-providers.md](05-infrastructure-and-providers.md) | `CopilotService` (SDK v1 lifecycle, auth chain, 180s watchdog, usage accumulation), GitHub OAuth Device Flow, `GitService`, Azure DevOps / GitHub / Confluence clients, Tokio bridge, `SleepGuard`, and `NotificationService`. |
| 6 | [06-gpui-kit-and-card-layouts.md](06-gpui-kit-and-card-layouts.md) | `gpui-kit` v0.7 bootstrap, theming, async bridge, widget recipes, and general component/card layouts (comment cards, rejected section, progress cards, setup checklist, dialogs). |

---

## Required `Cargo.toml` Dependencies

Exact crate versions and feature flags used by `stitch-rs` (`edition = "2024"`):

```toml
[dependencies]
anyhow = "1"
async-trait = "0.1"
base64 = "0.22"
chrono = "0.4"
directories = "6"
github-copilot-sdk = { version = "1", default-features = false, features = ["runtime"] }
globset = "0.4"
gpui-kit = "0.7"
keyring = { version = "3", features = ["apple-native", "windows-native", "sync-secret-service"] }
libsqlite3-sys = { version = "0.40.0", features = ["bundled"] }
notify-rust = { version = "4.19", default-features = false }
reqwest = { version = "0.13", default-features = false, features = ["rustls", "charset", "http2", "json", "query"] }
serde = { version = "1", features = ["derive"] }
serde_json = "1"
tokio = { version = "1", features = ["rt-multi-thread", "sync", "time", "macros", "process", "fs"] }
url = "2"

# Optional: only needed if rendering fenced ```mermaid blocks inline inside comment cards
resvg = "0.46"
rusty-mermaid = { version = "0.2", features = ["svg"] }

[target.'cfg(target_os = "macos")'.dependencies]
objc2 = "0.6"
objc2-app-kit = { version = "0.3.2", default-features = false, features = ["NSApplication", "NSImage"] }
objc2-foundation = { version = "0.3.2", default-features = false, features = ["NSData", "NSError", "NSFileManager", "NSObjCRuntime", "NSString", "NSURL"] }
```

---

## Architectural Adaptation Notes for Queued / Thread-Pool / Systray Mode

The original `stitch-rs` implementation runs one active PR review at a time inside a single `PrReviewerView` entity. When rebuilding as a background/systray application with a queued thread-pool architecture, adapt these six areas:

1. **Per-Job Worktree Isolation (Critical for Concurrent PRs on the Same Repo)**
   - In `stitch-rs`, `PrReviewerService` tracks `active_worktrees: HashMap<PathBuf, PathBuf>` keyed by `repo_root`, and `checkout_pr_with_progress` calls `cleanup_checkout(&repo_root)` before starting—which would clobber another concurrent review on the same repository.
   - **Adaptation**: Key active worktrees by `job_id` (e.g., worktree directory `{repo_slug}_pr_{pr_number}_{job_id}`). Enforce Git worktree mode for concurrent jobs targeting the same `repo_root`, or serialize direct local checkouts per `repo_root` with a per-repo `tokio::sync::Mutex`.

2. **Job-Level vs. Phase-Level Concurrency Budgeting**
   - `stitch-rs` spawns up to `max_parallelism` Tokio worker tasks per PR review (`JoinSet` + `AtomicUsize` cursor).
   - **Adaptation**: If multiple PR jobs run concurrently in an outer queue pool, bound total concurrent Copilot sessions across all active jobs using a shared global `Arc<tokio::sync::Semaphore>` (or separate outer job slots from inner phase slots) so CPU/API rate limits are respected.

3. **Persisting Completed Review Results (Including `code_lines`)**
   - In `stitch-rs`, `PrMetadata`, `SessionCheckoutInfo`, `PhaseProgress`, raw `comments`, and `critiqued_comments` live only in `PrReviewerView` memory.
   - **Adaptation**: Because systray/background reviews complete when no results window is open (or across app restarts), persist the full job record in SQLite: job status, `PrMetadata`, `commit_sha`, `diff_files`, `Vec<PhaseProgress>`, raw `comments`, `critiqued_comments`, `CopilotUsage`, and per-comment `posted` / `dismissed` flags.
   - **Important**: Always persist `ReviewComment::code_lines` alongside each comment. `ReviewComment::target_line_length()` computes the UTF-16 line length from `code_lines` when posting Azure DevOps line comments, allowing comments to be posted even after the temporary Git worktree has been cleaned up.

4. **Ref-Counted `SleepGuard`**
   - `stitch-rs` acquires a `SleepGuard` (spawning `caffeinate -i -w <pid>` on macOS or `systemd-inhibit` on Linux) inside `review_pr` and `critique_comments`.
   - **Adaptation**: Maintain a single shared `SleepGuard` managed by an active-job counter (`active_jobs > 0`) so concurrent jobs do not spawn redundant OS inhibitor processes.

5. **Systray-Aware Notifications**
   - `stitch-rs` calls `NotificationService::show_if_unfocused(window, ...)` because a window is always present.
   - **Adaptation**: In a systray app where the results window may be closed or minimized to the tray, call `NotificationService::show(...)` whenever a background job finishes/fails and no results window is currently focused (or unconditionally when running in tray-only mode).

6. **Shared `CopilotService` & Per-Job Cancellation**
   - A single `Arc<CopilotService>` safely multiplexes multiple concurrent `create_session` calls over the underlying Copilot CLI client. Give each queued job its own `watch::channel(false)` cancellation pair so cancelling one queued/active PR does not affect others.
