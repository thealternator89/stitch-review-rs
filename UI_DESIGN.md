# UI_DESIGN.md — UI & Interaction Specification for `stitch-review-rs`

This document defines the user interface and interaction flows for `stitch-review-rs`, built with `gpui-kit` v0.7 and modeled after JetBrains Toolbox. Reusable card layouts, colors, and widget recipes are defined in [docs/pr-reviewer-spec/06-gpui-kit-and-card-layouts.md](docs/pr-reviewer-spec/06-gpui-kit-and-card-layouts.md).

---

## 1. Visual Language & Semantic Colors

- Uses `cx.theme()` (`ActiveTheme`) with `Theme::sync_system_appearance` (`Auto`) or `Theme::change` (`Light` / `Dark`).
- Semantic HSLA accents (from [docs/pr-reviewer-spec/06-gpui-kit-and-card-layouts.md](docs/pr-reviewer-spec/06-gpui-kit-and-card-layouts.md)):
  - **Green** (`hsla(152/360, 0.76, 0.40, 1.0)`): `Reviewed` badge, `Approved`, `Posted`, worktree mode.
  - **Amber** (`hsla(38/360, 0.92, 0.50, 1.0)`): `Pending` badge, `Edited by Critic`, `Modified`, `Skipped`, local checkout warning.
  - **Red** (`hsla(0.0, 0.78, 0.55, 1.0)`): `Rejected`, `Deleted`, error strip, missing model badge.
  - **Blue** (`hsla(212/360, 0.88, 0.56, 1.0)` + `0.10` surface): `Reviewing` spinner/badge, `Reply`, phase pill.

---

## 2. System Tray Icon & Context Menu

- **Tray Icon States**:
  - Idle: monochrome/branded app icon.
  - Active (`active_reviewing_jobs > 0`): badge/active indicator + tooltip `"Stitch Review — {N} reviewing, {M} pending"`.
  - Attention (`any last_error`): error indicator tooltip.
- **Left Click**: Toggles the Toolbox Tray Popup open/closed (or focuses it).
- **Right Click (`muda` Menu)**:
  - `Open Stitch Review`
  - `Settings...`
  - *(separator)*
  - `Quit`

---

## 3. Toolbox Tray Popup (`~420×640px`)

```text
+--------------------------------------------------+
| Stitch Review            [Refresh] [Gear] [Close]|
+--------------------------------------------------+
| [Search PRs or paste PR URL...               (x)]|
+--------------------------------------------------+
| [Assigned (3)] [Created (1)] [All (9)] [Reviewed]|
+--------------------------------------------------+
| +----------------------------------------------+ |
| | PR #142  [my-repo]              [Reviewing *]| |
| | Fix token refresh race condition             | |
| | Alice -> main               [View Progress >]| |
| +----------------------------------------------+ |
| | PR #139  [my-repo]                  [Ready]  | |
| | Add rate limiting middleware                 | |
| | Bob -> main         [Sliders] [Review]       | |
| +----------------------------------------------+ |
| | PR #131  [api-core]               [Reviewed] | |
| | Refactor SQLite connection pool              | |
| | Carol -> main   [Re-review] [Open Results >] | |
| +----------------------------------------------+ |
+--------------------------------------------------+
| Workers: 2/4 active  |  Copilot: Connected       |
+--------------------------------------------------+
```

### 3.1 Tabs & Search
- **Tabs**: `Assigned` | `Created` | `All` | `Reviewed` (each showing item count).
  - `Assigned`, `Created`, `All`: active remote PRs from the configured provider, each displaying its live state (`Ready`, `Pending`, `Reviewing`, `Reviewed`).
  - `Reviewed`: persistent local SQLite history of all reviewed PRs (newest `reviewed_at` first), remaining accessible even after remote PRs are merged/closed.
- **Search / PR URL Bar**:
  - Live-filters the active tab by PR title, `#id`, `repository_name`, or `author`.
  - If the input parses as an Azure DevOps or GitHub PR URL, displays a quick-action banner: `"Load PR #{id} from URL"` -> fetches metadata and lets the user Review/Configure or Open Results immediately.

### 3.2 PR Row Card States (Strictly 4)
1. **`Ready`**: Neutral `Ready` pill. Actions: **Configure** (sliders icon -> slides in `Configure Review`) + primary **Review** button (1-click enqueue with smart defaults; if repo path isn't mapped and not auto-matched under Default Repos Root, transitions to `Configure Review` focused on repo selection).
2. **`Pending`**: Amber `Pending` pill (`"Queued #2"`). Actions: **Cancel** (removes from queue).
3. **`Reviewing`**: Blue `Reviewing` pill with `Spinner` + current phase/intent snippet. Actions: **View Progress** (slides in `Review Progress` subview) + **Cancel**. Clicking the row opens `Review Progress`—**never** a standalone Review Results window.
4. **`Reviewed`**: Green `Reviewed` pill (with comment count / posted count, e.g., `"4 comments"`). Actions: **Open Results** (opens or focuses dedicated `ReviewResultsWindow`) + **Re-review** (plus secondary Configure Re-review).
- **Orthogonal Error Strip**: If `last_error` is `Some(...)`, the card displays a compact red/amber banner with the error message, **Retry** button, and **Dismiss** (`×`) button.

### 3.3 Slide-In `Configure Review` Subview (Inside Tray Popup)
Replaces the popup body while keeping a `<- Back` header:
- PR summary (`PR #{id} — {title}`).
- **Repository Path**: Auto-matched or remembered local path + **Browse...** directory picker (`cx.prompt_for_paths`). Blocks Start Review if empty/invalid.
- **Phases Checklist**: Grouped by `RenderedPhaseGroup` ([docs/pr-reviewer-spec/06-gpui-kit-and-card-layouts.md](docs/pr-reviewer-spec/06-gpui-kit-and-card-layouts.md) §2.6) with group checkboxes, `"partial"` badges, per-phase model badges (red `"Model not available"` disables checkbox), and inline `template_error` rows.
- **Model Dropdown**: Searchable `Select` with billing multiplier badges (`0x`, `1x`, `0.33x`).
- **Persona Dropdown**: Defaults to remembered `author_personas` mapping (or `"None"`).
- **Per-PR Parallelism (`P`)**: Compact stepper/slider (`1..=G`).
- **Critic Toggle**: Checkbox `"Run AI Critic pass"` (default from settings).
- **Custom Instructions**: Optional `Textarea`.
- Footer: `Cancel` + primary `Start Review` button (disabled if 0 phases enabled, any enabled phase has `template_error`, or repo path missing).

### 3.4 Slide-In `Review Progress` Subview (Inside Tray Popup)
Opened when clicking a `Reviewing` PR:
- Header: `<- Back` + `PR #{id}` + `Cancel Review` button.
- Overall progress bar (`completed / non_skipped` + `"{percent}% Complete"`).
- Per-phase cards ([docs/pr-reviewer-spec/06-gpui-kit-and-card-layouts.md](docs/pr-reviewer-spec/06-gpui-kit-and-card-layouts.md) §2.4): `Pending`, `Running` (spinner + live `report_intent` / tool status), `Completed` (draft comment count), `Skipped` (reason), plus Critic card when active.
- When the review transitions to `Reviewed`, displays a green banner with **Open Results Window**.

---

## 4. Multi-Window Review Results (`~960×760px`, Resizable)

- **One window per `Reviewed` PR** (multiple allowed simultaneously; clicking an already-open `PrKey` focuses it).
- **Header Bar**:
  - Left: `PR #{id}`, `repository_name`, `title`, `"{source_branch} -> {target_branch}"`, reviewed timestamp & short `commit_sha`.
  - Right: Token/Cost usage pill (`input/output tokens`, `cost`), **Open in Browser** button, **Re-review** button (with dropdown/secondary **Configure Re-review**).
- **Re-review Banner**: If a re-review is triggered while this window is open, a top banner shows `Pending` / `Reviewing` progress with a **Cancel** button. When the new review finishes, the window refreshes seamlessly with the new results.
- **Comments Pane**:
  - Segmented toggle (when Critic ran): `Critiqued ({active_count})` vs `Unvalidated ({raw_count})`.
  - Active Comment Cards ([docs/pr-reviewer-spec/06-gpui-kit-and-card-layouts.md](docs/pr-reviewer-spec/06-gpui-kit-and-card-layouts.md) §2.1):
    - Expanded: Phase pill, Critic badge (`Approved` / `Edited by Critic` / `Merged by Critic` / `Reply to Thread #N`), truncated `file:line` + hover tooltip, dark `code_lines` snippet with yellow-highlighted target line, `MarkdownView` (with `rev` counter in `ElementId`), footer actions (`Dismiss`, `Edit`, `Post` / `Reply`).
    - Collapsed (when `posted` or `dismissed`): compact single-row bar with status (`Posted to PR` / `Dismissed`) and `Expand` button.
  - Collapsible **Rejected Comments (`N`)** section below active cards (§2.2).
- **Collapsible Changed Files Panel**: Lists `diff_files` with status icons (`Added`, `Modified`, `Deleted`, `Renamed`, `TypeChanged`).

---

## 5. Dedicated Settings Window (`~760×620px`, Resizable, Single-Instance)

Left navigation rail + scrollable right content pane across 5 tabs:

1. **Connectors & Auth**:
   - Active Sources routing (`Code`: Azure DevOps / GitHub; `Issues`: Azure DevOps / GitHub / None; `Docs`: Atlassian Confluence / None).
   - Azure DevOps (`Org`, `Project`, `PAT` masked input + Keychain status + `Test Connection`).
   - GitHub (`Owner`, `PAT` masked input + `Test Connection`).
   - Atlassian Confluence (`URL`, `Username`, `API Token` masked input + `Test Connection`).
   - **Import from Stitch** button (reads `stitch-rs` `settings.json` + `"stitch-rs"` keychain into `stitch-review-rs` without modifying `stitch-rs`).
2. **Copilot & Models**:
   - GitHub OAuth Device Flow (`Sign in with GitHub` -> displays `user_code` + Copy + Open `verification_uri` + live polling status; `Sign out`).
   - Implicit CLI (`gh` / `copilot`) fallback status indicator.
   - Default Copilot Model dropdown (with billing multiplier badges).
3. **Personas**:
   - Up to 5 personas, name (`<= 20` chars), guidelines (`<= 160` chars), inline validation & char counters per [docs/pr-reviewer-spec/06-gpui-kit-and-card-layouts.md](docs/pr-reviewer-spec/06-gpui-kit-and-card-layouts.md) §2.7.
4. **Concurrency & Git**:
   - **Global Worker Pool (`G`)**: horizontal `Slider` (`1..=max_parallelism_limit(cpu_count)`) + `"{G} Global Worker(s)"` pill (takes effect immediately).
   - **Default Per-PR Cap (`P`)**: horizontal `Slider` (`1..=G`) + `"{P} Phase(s) / PR"` pill.
   - **Git Worktrees**: `Checkbox` (default `true`) + Worktree Base Directory picker + `Check / Clean Orphan Worktrees` action.
   - **Default Repos Root Folder**: optional directory picker for auto-matching PR repository names.
   - **Remembered Repo Mappings**: list of `repository_name -> local_path` with Edit / Remove actions.
5. **General**:
   - Theme (`Auto`, `Light`, `Dark`).
   - Auto-Poll Interval (`Off`, `2 min`, `5 min`, `10 min`, `15 min`).
   - **Open Phases Folder (`~/.stitch/pr-reviewer/`)** button.
   - Usage Telemetry summary (30-day retention note).

---

## 6. Modal Dialogs

- **Edit Comment Dialog** (`w(px(640.))`): `file:line` or `"Reply to Thread #{tid}"` pill, `Textarea` (`h(px(240.))`), `Cancel`, `Post` / `Reply`.
- **Dirty Repository Dialog** (`w(px(520.))`): amber `TriangleAlert`, advises committing/stashing or enabling Git Worktrees, raw Git error detail, `Dismiss`.
