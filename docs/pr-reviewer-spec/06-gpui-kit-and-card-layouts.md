# 06 — `gpui-kit` Architecture & General Card/Component Layouts

Source files:
- `src/main.rs`, `src/branding.rs`, `src/app_state.rs`, `src/ui/shell.rs`
- `src/ui/components/{markdown_view,model_dropdown,file_actions,auth_modal}.rs`
- `src/features/pr_reviewer/view/{comment_card,comments_pane,progress_pane,selector_pane,setup_config_pane,comment_actions}.rs`
- `src/features/settings/pr_reviewer.rs`

> **Note**: Per extraction requirements, this document intentionally omits `stitch-rs`'s single-PR two-stage navigation shell and focuses on the explicit `gpui-kit` v0.7 patterns and reusable card/component layouts.

---

## 1. `gpui-kit` v0.7 Core Patterns

### 1.1 Application Bootstrap & Assets (`src/main.rs`, `src/branding.rs`)
- Entry point: `gpui_kit::application().with_assets(AppAssets).run(|cx| { gpui_kit::init(cx); ... })`.
- `AppAssets` implements `gpui_kit::AssetSource` by matching custom embedded `include_bytes!` branding paths and delegating everything else to `gpui_kit::assets::AllAssets` (Lucide icon SVGs).
- Window creation:
  - `let options = WindowOptions { window_bounds: Some(WindowBounds::Windowed(bounds)), titlebar: Some(titlebar), ..TitleBar::window_options() };`
  - `gpui_kit::open_window(options, cx, |window, cx| { ... })`
- Windows titlebar buttons: call `.occlude().on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())` so `TitleBar`'s drag hitbox does not swallow clicks.
- macOS Dock icon: `objc2_app_kit::NSApplication::sharedApplication(mtm).setApplicationIconImage(...)`.

### 1.2 Theme & Semantic Colors
- Access active theme via `use gpui_kit::component::ActiveTheme as _;` → `cx.theme()`.
- Key theme fields: `theme.background`, `theme.sidebar`, `theme.secondary`, `theme.foreground`, `theme.muted_foreground`, `theme.primary`, `theme.primary_foreground`, `theme.border`, `theme.radius`, `theme.radius_lg`, `theme.mono_font_family`, `theme.mode`.
- Theme switching: `Theme::sync_system_appearance(window, cx)` for `Auto`, `Theme::change(gpui_kit::component::ThemeMode::Light|Dark, window, cx)`. Observe OS appearance changes with `window.observe_window_appearance(...)`.
- Semantic HSLA accents used across PR Reviewer cards:
  - **Green** (success/approved/posted/worktree): `hsla(152.0 / 360.0, 0.76, 0.40, 1.0)`
  - **Amber** (warning/edited/modified/skipped/local checkout): `hsla(38.0 / 360.0, 0.92, 0.50, 1.0)`
  - **Red** (error/rejected/deleted/missing model): `hsla(0.0, 0.78, 0.55, 1.0)`
  - **Blue** (info/reply/phase badge): `hsla(212.0 / 360.0, 0.88, 0.56, 1.0)` with `hsla(212.0 / 360.0, 0.70, 0.50, 0.10)` surface.

### 1.3 UI-Thread ↔ Tokio Async Bridge
- `gpui-kit` runs UI state on the main thread; network/SDK/git I/O runs on the global Tokio runtime (`spawn_tokio`).
- **One-shot async action**:
  ```rust
  window.spawn(cx, async move |cx| { // or cx.spawn(async move |_, cx| { ... })
      let res = spawn_tokio(async move { /* Tokio work */ }).await;
      let _ = cx.update(|window, cx| {
          view.update(cx, |this, cx| {
              // check generation counter before mutating state
              cx.notify();
          });
      });
  }).detach();
  ```
- **Streaming pipeline**: Spawn worker onto `runtime().spawn(...)` sending events over `tokio::sync::mpsc::unbounded_channel`, and loop `while let Some(ev) = rx.recv().await` inside `window.spawn(cx, ...)` to update UI state and call `cx.notify()`.
- Always guard stale async callbacks with monotonic `u64` generation counters (e.g., `review_gen`, `post_gen`, `prs_request_gen`).

### 1.4 Key `gpui-kit` Widgets Used
- **Layout**: `h_flex()`, `v_flex()`, `div()`, `px(...)`, `relative(...)`, `.overflow_y_scrollbar()` (`ScrollableElement`).
- **Buttons**: `Button::new(id).primary() | .ghost() | .danger()`, `.small() | .xsmall()`, `.disabled(...)`, `.loading(...)`, `.icon(Icon::new(LucideIcon::...).small())`, `.label(...)`, `.on_click(cx.listener(...))`.
- **Icons**: `gpui_kit::assets::IconName as LucideIcon`, `Icon::new(LucideIcon::...)` with `Sizable` (`.xsmall()`, `.small()`, `.with_size(Size::Medium | Size::Large)`).
- **Inputs & Textareas**: `InputState::new(window, cx).placeholder(...)` + `Input::new(&state)`; `TextareaState::new(window, cx)` + `Textarea::new(&state).h(px(...))`. Subscribe with `cx.subscribe(&input, |this, _, event, cx| ...)` for `InputEvent::Change` / `InputEvent::PressEnter`.
- **Select / Dropdowns**: `SelectState::new(SearchableVec::new(items), Some(IndexPath::default().row(0)), window, cx).searchable(true)` + `Select::new(&state)`. Items implement `SelectItem` (`title`, `value`, optional custom `render` for billing multiplier badges in `ModelDropdown`).
- **Checkbox & Slider**: `Checkbox::new(id).small().checked(bool).disabled(bool).label(...).on_click(...)`; `SliderState::new().min(1.0).max(...).step(1.0).default_value(...)` + `Slider::new(&state).horizontal()`, subscribing to `SliderEvent::Change` / `SliderEvent::Release`.
- **Spinner & Tooltip**: `Spinner::new().small().color(...)`; `.tooltip(move |window, cx| Tooltip::new(text).build(window, cx))`.
- **Markdown**: `TextView::markdown(id, text).selectable(true)` (wrapped in `MarkdownView` if inline `mermaid` blocks are supported). **Important**: `TextView::markdown` caches parsed layout by `ElementId`—include a revision counter in the ID (`format!("pr-comment-md-{}-{}", comment.id, rev)`) and bump `rev` when comment text is edited.
- **Dialogs & File Pickers**: `window.open_dialog(cx, |dialog, window, cx| dialog.w(px(640.)).overlay_closable(true).close_button(true).title(...).child(...).footer(...))` and `window.close_dialog(cx)`. Directory picker via `cx.prompt_for_paths(PathPromptOptions { files: false, directories: true, multiple: false, prompt })`.

---

## 2. General Component & Card Layouts

### 2.1 Active Review Comment Card (`comment_card.rs`)
Supports **Expanded** and **Collapsed** states (tracked in `collapsed_comments: HashSet<String>`):
- **Expanded Card** (`v_flex`, `p_4`, `gap_3`, `rounded(theme.radius_lg)`, `border_1`, `bg(theme.sidebar)`; if `Line` comment, adds `.border_l(px(4.)).border_color(theme.primary)`):
  1. **Header row** (`pb_2`, `border_b_1`):
     - Left: Phase pill (`bg(info_surface)`, blue text), optional **Critic Status Badge**, and `"General PR Comment"` label if not a line comment.
     - Right (for line comments): `render_truncated_path` (right-aligned directory prefix truncated + non-shrinking filename with middle-ellipsis + full `file:line` hover `Tooltip`).
  2. **Code Context Snippet** (for `Line` comments with non-empty `code_lines`):
     - Dark container (`hsla(0, 0, 0.12, 1.0)`), horizontal scrollbar, monospace `text_xs`.
     - Each `CodeContextLine` row has a `40px` right-aligned line number and code text; target line (`is_target`) gets a `3px` yellow left border (`hsla(54/360, 1, 0.62, 1)`) and `0.15` alpha background highlight.
  3. **Comment Body**: `MarkdownView::new(md_id, comment.comment).selectable(true)`.
  4. **Footer Actions** (`pt_2`, `border_t_1`, right-aligned):
     - `Dismiss` (ghost button → inserts into `collapsed_comments`)
     - `Edit` (opens Edit Comment Dialog)
     - `Post` / `Reply` (primary button, disabled + loading spinner while in `posting_comment_ids`; label switches to `"Reply"` / `"Replying..."` when `status == Some(Reply)`).
- **Collapsed Card** (compact single-row bar `p_2p5`):
  - Shows phase pill, Critic badge, status (`CircleCheck` `"Posted to PR"` in green if `comment.posted`, else `EyeOff` `"Dismissed"`), truncated `file:line`, and an `Expand` ghost button.
- **Critic Status Badges** (`render_critic_status_badge`):
  - `Approved` → Green `Check` `"Approved"`
  - `Edited` → Amber `Pencil` `"Edited by Critic"`
  - `Merged` → Primary `GitMerge` `"Merged by Critic"`
  - `Reply` → Blue `Reply` `"Reply to Thread #{tid}"` (or `"Reply #{tid}"` when collapsed)

### 2.2 Rejected Comments Section (`comment_card.rs`)
Displayed below active cards in `Critiqued` mode when Critic rejected ≥ 1 comment:
- Header: `Ban` icon (red) + `"Rejected Comments ({count})"`.
- Each rejected card (`p_3`, `bg(theme.sidebar)`):
  - Header row: Red pill (`CircleX` + terse `reason` or `"Rejected"`), phase pill, truncated `file:line`, and `Expand`/`Collapse` toggle (`expanded_rejected_comments`).
  - Expanded body (hidden by default): optional Code Context Snippet + `MarkdownView` of the rejected comment.

### 2.3 Critiqued vs. Unvalidated Toggle (`comments_pane.rs`)
When `has_critiqued` is true, the comments header renders a segmented pill toggle:
- `Critiqued ({active_critiqued_count})` (`UserCheck` icon) — shows non-rejected critiqued comments + Rejected section below.
- `Unvalidated ({raw_count})` (`List` icon) — shows the original raw phase comments.

### 2.4 Phase Progress Card (`progress_pane.rs`)
- Overall header: `"Review Progress"` + `"{percent}% Complete"` pill + `8px` progress bar (`completed / non_skipped`).
- Per-phase card (`p_3`, `rounded(theme.radius)`, highlighted border/bg when `Running`):
  - Left: Status icon (`Clock` for `Pending`, `Spinner` for `Running`, `CircleCheck` green for `Completed`, `SkipForward` amber for `Skipped`) + `phase.title`.
  - Right: Monospace status badge (`"Pending"` / `"Queued"` for Critic, `"Running"`, `"Ready"` / `"Done"` / `"Done ({N} draft comment[s])"`, `"Skipped"`).
  - Sub-lines: `phase.group` (if non-empty) + live `status_text` (while running, or checkout SHA/file summary) or `reason` (when skipped).
- Collapsible **Changed Files** panel: lists `checkout.diff_files` with status-colored icon (`FilePlus` green, `FileMinus` red, `FileDiff` amber, `ArrowRight` primary, `FileCode` muted), truncated path, and `status.label()`.

### 2.5 PR Summary / Selector Card (`selector_pane.rs`)
- Selectable card (`p_3`, `gap_1`, primary border/tint when selected):
  - Top row: `"PR #{pr.id}"` (bold primary) + `pr.repository_name` pill.
  - Middle: `pr.title` (semibold).
  - Bottom row: `"By {pr.author}"` + `"{source_branch} -> {target_branch}"`.

### 2.6 Phase Group Checklist Card (`setup_config_pane.rs`)
- Grouped by `RenderedPhaseGroup` (`group_phases_for_render`):
  - Group-level `Checkbox` (disabled if `selectable_count == 0`) + `"partial"` badge when `some_checked`.
  - Indented (`pl_5`, `border_l_1`) child `Checkbox` per phase, disabled and unchecked if `model_missing`.
  - Optional model badge next to phase title: red `"Model not available: {model_id}"` if missing, else muted model name badge.
  - Inline red `template_error` row below the phase if present.
- Divider + `Critic` `Checkbox` with helper caption.

### 2.7 Personas & Concurrency Settings Cards (`features/settings/pr_reviewer.rs`)
- **Personas Card**: Header with `"Unsaved"` badge and `"{n} / 5 Personas"` counter; list of persona rows (`name_input` with `len/20` counter + `Trash` delete button, single-line `guidelines_input` with `len/160` counter, inline validation errors) + `Add Persona` / `Save Personas` buttons.
- **Concurrency Card**: Info banner locked to `1` if `cpu_count < 4`; else horizontal `Slider` (`1..=max_limit`) + `"{N} Worker(s)"` pill.

### 2.8 Dialogs (`comment_actions.rs`)
- **Edit Comment Dialog** (`w(px(640.))`): displays `file:line` or `"Reply to Thread #{tid}"` monospace pill, `Textarea` (`h(px(240.))`), `Cancel` + `Post`/`Reply` buttons.
- **Dirty Repository Dialog** (`w(px(520.))`): amber `TriangleAlert` `"Local Repository Is Dirty"`, advises committing/stashing or enabling Git Worktree Support, displays raw Git error detail, `Dismiss` button.
