# Stitch Review

A desktop system-tray app for Windows and macOS that runs AI-powered code reviews on your pull requests in the background—without interrupting your active work. Connect to Azure DevOps or GitHub, queue one or more PRs from the tray popup, and let Stitch Review apply your custom review checklists, filter out noisy findings, and organize actionable feedback you can edit and post directly to your PRs.

Stitch Review is based on the PR Reviewer feature of [Stitch](https://github.com/thealternator89/stitch-rs), shares its review phase and template configuration, and supports one-click **Import from Stitch** in Settings.

This was extracted to provide a better workflow with the ability to kick of multiple reviews simultaneously, and come back to the results later when you're ready.

Note that Stitch Review can be slower than Stitch at reviewing a single PR if you have many phases configured. Because Stitch Review is designed to run in the background it isn't allowed to consume as many resources as we allowed you to configure in Stitch. This is so that you can continue to use your computer while reviews are happening with limited interruption.

---

## What It Does for You

- **Reviews PRs in the background without interrupting your work**: Queue one or more pull requests from the system tray and let them run in detached Git worktrees so your active local checkouts remain untouched.
- **Applies structured, repeatable review standards**: Run multiple focused Markdown review phases (security, style, architecture, definition of done) scoped by file globs and custom personas.
- **Filters noise before you read**: An optional AI Critic pass validates, edits, merges, or rejects draft findings—and links replies to existing PR comment threads—so you only review high-signal comments.
- **Compare and act across multiple PRs**: Open dedicated, resizable Review Results windows for multiple reviewed PRs simultaneously, inspect code context snippets, edit wording, and post comments or thread replies directly to Azure DevOps or GitHub.
- **Keeps local history permanently**: Completed reviews—including code line context needed for posting line comments—are persisted in SQLite and remain accessible even after PRs are merged or closed remotely.

---

## Core Features

### System Tray & Toolbox Popup
- **Live Tray Status & Menu**: System tray icon with idle, active (`N reviewing, M pending`), and attention tooltips, plus quick actions (`Open Stitch Review`, `Settings...`, `Quit`).
- **PR Discovery & Filtering**: `Assigned`, `Created`, `All`, and persistent `Reviewed` tabs with live filtering by title, PR ID, repository, or author, plus direct Azure DevOps / GitHub PR URL loading from the search bar.
- **Strictly 4 Canonical PR States**: Every PR is `Ready`, `Pending`, `Reviewing`, or `Reviewed`. Errors and cancellations are tracked orthogonally with a dismissible inline error banner and one-click retry.
- **Slide-In Subviews**:
  - **Configure Review**: Select or auto-match local repository paths, toggle phases/groups, pick a Copilot model, select a review persona, adjust per-PR parallelism (`P`), toggle the AI Critic pass, and add custom instructions.
  - **Review Progress**: Watch overall completion percentage and live per-phase status (`Pending`, `Running` with live tool/intent status, `Completed`, `Skipped`) and Critic progress.

### Customizable Multi-Phase Reviews & AI Critic
- **On-Disk Phases & Templates (`~/.stitch/pr-reviewer/`)**: Define review phases as Markdown files with YAML frontmatter (`title`, `group`, `include`/`exclude` globs, `attach`, `model`, `template`; files starting with `_` or `.` are excluded), wrap prompts with `<%content%>` templates, define plain Markdown Critic instructions in `phases/_critic.md` (frontmatter ignored), and control group ordering (and fallback `criticInstruction`) in `config.json`.
- **Personas & Per-Author Memory**: Configure up to 5 custom review personas in Settings and automatically remember the last persona used per PR author.
- **AI Critic Pass**: Evaluates draft phase comments against existing PR threads and Critic instructions to approve, edit, merge, reject, or convert findings into replies on existing threads.

### Concurrent Queue & Git Worktree Isolation
- **Global (`G`) + Per-PR (`P`) Concurrency**: A dynamically resizable global `SessionPool` (`G`) bounds total concurrent Copilot sessions across all active jobs, while `per_pr_parallelism` (`P`, `1..=G`) controls how many phases a single PR runs at once. Adjusting `G` in Settings takes effect immediately without restarting.
- **Per-Job Worktree Isolation**: Each active review job checks out into its own worktree (`{repo_slug}_pr_{pr_number}_{job_id}`) with orphan worktree detection and cleanup in Settings. When Git Worktree mode is disabled, a per-repository lock prevents concurrent checkouts on the same local clone.
- **Repo Auto-Discovery**: Configure a Default Repos Root folder to automatically match remote repository names to local clones, alongside remembered `repository_name -> local_path` mappings.
- **System Ergonomics**: Ref-counted `SleepGuard` prevents OS sleep while reviews are actively running, and desktop notifications alert you when background reviews finish or fail.

### Multi-Window Review Results
- **One Window per Reviewed PR**: Open multiple `Reviewed` PRs side by side; clicking an already-open PR focuses its existing window.
- **Critiqued vs. Unvalidated Toggle**: Switch between Critic-curated comments and raw phase output, or expand the collapsible **Rejected Comments** section.
- **Rich Comment Cards**: Phase and Critic badges (`Approved`, `Edited by Critic`, `Merged by Critic`, `Reply to Thread #N`), `file:line` location, dark code-context snippet with highlighted target line, Markdown rendering, token/cost usage summary, collapsible Changed Files panel, inline Edit dialog, Dismiss/Expand, and direct **Post** / **Reply** actions.

### Provider Integrations & Security
- **Code, Issues & Docs**: Supports Azure DevOps and GitHub for PRs and linked issues/work items, plus Atlassian Confluence for on-demand documentation lookups via Copilot tools.
- **Copilot Authentication**: Supports GitHub OAuth 2.0 Device Flow in Settings or implicit Copilot CLI (`gh` / `copilot`) authentication fallback, with live model discovery and billing multiplier badges.
- **Secrets & Storage Isolation**: All secrets (Azure DevOps PAT, GitHub PAT, Confluence API token, GitHub OAuth token) are stored in the OS Keychain under service `"stitch-review-rs"` and are never serialized to `settings.json`. Review history and 30-day usage telemetry live in an isolated SQLite database (`stitch-review.db`).

---

## Development Setup

### Prerequisites
- **Rust**: Toolchain supporting Rust Edition 2024 (Rust 1.85+).
- **Git**: `git` available on `PATH`.
- **For live reviews** (not required in mock mode):
  - GitHub Copilot CLI runtime (or `COPILOT_CLI_PATH` set), authenticated via GitHub OAuth Device Flow in Settings or an authenticated local `gh` / `copilot` CLI.
  - Provider credentials for Azure DevOps, GitHub, and/or Atlassian Confluence.

### Quick Start (Mock Mode)

Mock mode runs the full desktop UI against an in-memory `MockBackend` with deterministic sample PRs across all tabs and states, simulated streaming phase progress, and in-memory comment actions—no network access or credentials required.

**macOS / Linux:**
```sh
STITCH_REVIEW_MOCK=1 cargo run
```

**Windows (PowerShell):**
```powershell
$env:STITCH_REVIEW_MOCK="1"; cargo run
```

### Running Live

```sh
cargo run
```

On first launch, open **Settings** from the tray icon or popup header to:
1. Configure **Connectors & Auth** (or click **Import from Stitch** if you already have `stitch-rs` configured).
2. Sign in under **Copilot & Models** (GitHub OAuth Device Flow or implicit CLI) and choose a default model.
3. Adjust **Concurrency & Git** (`G`, `P`, Git Worktrees, Default Repos Root).
4. Open `~/.stitch/pr-reviewer/` from **General** to customize your review phases and templates.

### Review Phases & Templates (`~/.stitch/pr-reviewer/`)

```text
~/.stitch/pr-reviewer/
├── config.json
├── phases/
│   ├── _critic.md
│   ├── 010-definition-of-done.md
│   ├── 020-security.md
│   └── 030-style.md
└── templates/
    └── standard-phase.md
```

Example `config.json` (`criticInstruction` is optional and used as a fallback if `phases/_critic.md` is missing):
```json
{
  "groups": ["Security", "Performance", "Style"],
  "criticInstruction": "Keep actionable correctness and security feedback; reject purely cosmetic nitpicks."
}
```

Files in `phases/` starting with `_` or `.` (such as `phases/_critic.md`) are excluded from review phase discovery. `phases/_critic.md` is read as plain Markdown (any YAML frontmatter is ignored, and templates cannot be applied).

Example `phases/020-security.md`:
```markdown
---
title: Security Review
group: Security
include: ["**/*.rs", "**/*.ts"]
exclude: ["**/tests/**"]
attach: ["description", "story"]
template: standard-phase.md
---

Check for authentication, authorization, injection, secret handling, and path traversal issues.
```

Templates in `templates/` wrap the phase body by substituting `<%content%>`.

### Data & Storage Locations

| Artifact | Location | Notes |
| :--- | :--- | :--- |
| Phases, Templates, `config.json` | `~/.stitch/pr-reviewer/` | Shared phase/template directory |
| `settings.json` | `ProjectDirs("com", "stitch", "StitchReview").data_local_dir()` (fallback `~/.stitch-review/`) | Atomic JSON save; secrets excluded |
| SQLite Database | `<data_local_dir>/stitch-review.db` | Review history, comment state, 30-day telemetry |
| OS Keychain | Service `"stitch-review-rs"` | `github_oauth_token`, `azure_pat`, `github_token`, `confluence_token` |

### Common Commands

```sh
# Type-check all targets
cargo check

# Run unit and integration tests
cargo test

# Run Clippy lints
cargo clippy --all-targets

# Build release binary
cargo build --release
```

### Project Layout

```text
src/
├── main.rs            # Entry point, Tokio runtime, system tray & gpui-kit bootstrap
├── branding.rs        # Embedded assets and platform window/app icons
├── domain/            # Core models (PRs, states, phases, comments, settings, Copilot types)
├── infrastructure/    # Settings/Keychain, SQLite DB, phase loader, Git, OAuth, Copilot, providers
├── engine/            # SessionPool (G), ReviewQueueScheduler (P), pipeline, prompts, Critic
├── backend/           # ReviewBackend trait, MockBackend, LiveBackend
└── ui/                # Tray, WindowManager, Toolbox popup, Review Results & Settings windows
```
