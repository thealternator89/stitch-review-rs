mod configure_modal;
mod diff_panel;
mod file_tree;
mod overview;
mod progress_drawer;
mod vote_popover;

use std::cell::Cell;
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;

use chrono::Utc;
use gpui_kit::assets::IconName as LucideIcon;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::diff::{DiffEvent, DiffFile, DiffLineRange, DiffMode, DiffState};
use gpui_kit::component::input::{InputEvent, InputState, TextareaState};
use gpui_kit::component::resizable::{ResizableState, h_resizable, resizable_panel};
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Icon, Sizable as _, StyledExt as _, TitleBar,
    WindowExt as _, h_flex, v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    App, AppContext as _, Bounds, Context, Entity, InteractiveElement as _, IntoElement,
    MouseButton, ParentElement as _, Pixels, Render, Styled as _, Subscription, Window, div, px,
};

use crate::backend::{BackendEvent, ReviewBackend};
use crate::domain::{
    CommentPostEdit, DiffLineSide, FileReviewStatus, ManualCommentKind, ManualDraftComment,
    PersistedPrReview, PrErrorInfo, PrFileDiffContent, PrKey, PrMetadata, PrOverviewData,
    PrReviewState, PrVoteAction, PrWorkspaceState, RepoLocationStatus, ReviewComment,
    ReviewCommentStatus, ReviewCommentType, ReviewJobConfig, ReviewPhase, ReviewProgressSnapshot,
    ThemeMode, default_parallelism, is_phase_model_missing, lookup_remembered_author_persona,
    pr_author_key, resolve_effective_parallelism, system_cpu_count, utf16_line_len,
};
use crate::infrastructure::runtime::spawn_tokio;
use crate::ui::components::comment_card::CommentCardCallbacks;
use crate::ui::components::dialogs::{
    open_auto_clone_dialog, open_dirty_repo_dialog, open_edit_comment_dialog,
    open_repo_name_conflict_dialog,
};
use crate::ui::components::titlebar_button_slot;
use crate::ui::review_window::configure_modal::open_configure_ai_modal;
use crate::ui::review_window::diff_panel::{
    ComposerAnchor, DiffPanelCallbacks, from_gpui_side, render_diff_panel,
};
use crate::ui::review_window::file_tree::{
    FileIndicators, FileTreeCallbacks, render_file_tree_sidebar,
};
use crate::ui::review_window::overview::{
    CommentsMode, OverviewCallbacks, render_overview_panel,
};
use crate::ui::review_window::progress_drawer::render_progress_drawer;
use crate::ui::review_window::vote_popover::render_approve_split_button;
use crate::ui::theme::{
    apply_theme_mode, color_amber, color_amber_surface, color_green, color_green_surface,
    color_red, color_red_surface,
};
use crate::ui::window_manager::WindowManager;

pub type ReviewResultsWindow = PrReviewWindow;

pub struct PrReviewWindow {
    pr_key: PrKey,
    backend: Arc<dyn ReviewBackend>,
    metadata: PrMetadata,
    overview: Option<PrOverviewData>,
    overview_loading: bool,
    overview_error: Option<String>,
    workspace: PrWorkspaceState,
    phases: Vec<ReviewPhase>,
    review: Option<PersistedPrReview>,
    live_state: PrReviewState,
    live_snippet: Option<String>,
    progress_snapshot: Option<ReviewProgressSnapshot>,
    progress_drawer_expanded: bool,
    ai_completed_banner: bool,
    new_commits_sha: Option<String>,
    is_stale: bool,
    ai_error: Option<PrErrorInfo>,
    action_error: Option<String>,

    // Navigation & layout
    selected_file: Option<String>,
    collapsed_dirs: HashSet<String>,
    file_search_input: Entity<InputState>,
    resizable_state: Entity<ResizableState>,

    // Diff viewer
    diff_state: Entity<DiffState>,
    diff_mode: DiffMode,
    selected_range: Option<DiffLineRange>,
    selection_bar_bounds: Rc<Cell<Option<Bounds<Pixels>>>>,
    active_diff_content: Option<PrFileDiffContent>,
    file_diff_loading: bool,
    file_diff_error: Option<String>,
    file_diff_cache: HashMap<(String, String), PrFileDiffContent>,

    // Comments & AI state
    mode: CommentsMode,
    collapsed_ai_comments: HashSet<String>,
    expanded_rejected: HashSet<String>,
    expanded_resolved_threads: HashSet<u64>,
    posting_ids: HashSet<String>,
    comment_revisions: HashMap<String, u64>,
    setting_finished: bool,
    submitting_vote: bool,

    // Persistent input states (never recreated per render)
    general_composer_input: Entity<TextareaState>,
    general_composer_kind: ManualCommentKind,
    general_composer_phase_id: Option<String>,
    composer_anchor: Option<ComposerAnchor>,
    inline_composer_input: Entity<TextareaState>,
    inline_composer_kind: ManualCommentKind,
    inline_composer_phase_id: Option<String>,
    editing_draft_id: Option<String>,
    edit_draft_input: Entity<TextareaState>,
    edit_draft_phase_id: Option<String>,
    replying_thread_id: Option<u64>,
    reply_input: Entity<TextareaState>,

    // Async generation guards
    overview_gen: u64,
    file_diff_gen: u64,
    review_gen: u64,
    ai_trigger_gen: u64,
    _subscriptions: Vec<Subscription>,
}

impl PrReviewWindow {
    pub fn new(
        pr_key: PrKey,
        backend: Arc<dyn ReviewBackend>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let appearance_sub = window.observe_window_appearance(|window, cx| {
            if WindowManager::current_theme(cx) == ThemeMode::Auto {
                apply_theme_mode(ThemeMode::Auto, Some(window), cx);
            }
        });

        let activation_sub = cx.observe_window_activation(window, |this, window, _cx| {
            if window.is_window_active()
                && let Some(ref mut rev) = this.review
                && rev.viewed_at.is_none()
            {
                rev.viewed_at = Some(Utc::now());
                let backend = this.backend.clone();
                let key = this.pr_key.clone();
                crate::infrastructure::runtime::runtime().spawn(async move {
                    let _ = backend.mark_review_viewed(&key).await;
                });
            }
        });

        let file_search_input = cx.new(|cx| {
            let mut s = InputState::new(window, cx);
            s.set_placeholder("Filter files...", window, cx);
            s
        });
        let general_composer_input = cx.new(|cx| {
            let mut s = TextareaState::new(window, cx);
            s.set_placeholder("Write a general PR comment...", window, cx);
            s
        });
        let inline_composer_input = cx.new(|cx| {
            let mut s = TextareaState::new(window, cx);
            s.set_placeholder("Write a review comment...", window, cx);
            s
        });
        let edit_draft_input = cx.new(|cx| TextareaState::new(window, cx));
        let reply_input = cx.new(|cx| {
            let mut s = TextareaState::new(window, cx);
            s.set_placeholder("Write a reply...", window, cx);
            s
        });

        let resizable_state = cx.new(|_| ResizableState::default());
        let diff_state = cx.new(|cx| DiffState::new([], cx).with_context_lines(Some(3)).with_expansion_lines(20));

        let mut subscriptions = vec![appearance_sub, activation_sub];

        let search_sub = cx.subscribe(&file_search_input, |_, _, ev, cx| {
            if matches!(ev, InputEvent::Change) {
                cx.notify();
            }
        });
        let gen_sub = cx.subscribe(&general_composer_input, |_, _, ev, cx| {
            if matches!(ev, InputEvent::Change) {
                cx.notify();
            }
        });
        let inline_sub = cx.subscribe(&inline_composer_input, |_, _, ev, cx| {
            if matches!(ev, InputEvent::Change) {
                cx.notify();
            }
        });
        let edit_sub = cx.subscribe(&edit_draft_input, |_, _, ev, cx| {
            if matches!(ev, InputEvent::Change) {
                cx.notify();
            }
        });
        let reply_sub = cx.subscribe(&reply_input, |_, _, ev, cx| {
            if matches!(ev, InputEvent::Change) {
                cx.notify();
            }
        });
        let diff_sub = cx.subscribe_in(&diff_state, window, |this, _, ev: &DiffEvent, window, cx| match ev {
            DiffEvent::SelectionChanged(Some(range)) => {
                this.selected_range = Some(range.clone());
                cx.notify();
            }
            DiffEvent::SelectionChanged(None) => {
                let pos = window.mouse_position();
                let in_bar = this
                    .selection_bar_bounds
                    .get()
                    .is_some_and(|b| b.contains(&pos));
                if !in_bar {
                    this.selected_range = None;
                    this.selection_bar_bounds.set(None);
                    cx.notify();
                }
            }
            DiffEvent::SelectionEnded(range) => {
                this.selected_range = Some(range.clone());
                cx.notify();
            }
            _ => {}
        });
        subscriptions.extend([search_sub, gen_sub, inline_sub, edit_sub, reply_sub, diff_sub]);

        let initial_meta = PrMetadata {
            id: pr_key.pr_id.clone(),
            repository_name: pr_key.repository_name.clone(),
            host_type: pr_key.host_type,
            title: format!("PR #{}", pr_key.pr_id),
            ..Default::default()
        };

        let remembered_file = WindowManager::get_last_selected_file(&pr_key, cx);

        let mut view = Self {
            pr_key,
            backend,
            metadata: initial_meta,
            overview: None,
            overview_loading: true,
            overview_error: None,
            workspace: PrWorkspaceState::default(),
            phases: Vec::new(),
            review: None,
            live_state: PrReviewState::Ready,
            live_snippet: None,
            progress_snapshot: None,
            progress_drawer_expanded: false,
            ai_completed_banner: false,
            new_commits_sha: None,
            is_stale: false,
            ai_error: None,
            action_error: None,
            selected_file: remembered_file,
            collapsed_dirs: HashSet::new(),
            file_search_input,
            resizable_state,
            diff_state,
            diff_mode: DiffMode::Unified,
            selected_range: None,
            selection_bar_bounds: Rc::new(Cell::new(None)),
            active_diff_content: None,
            file_diff_loading: false,
            file_diff_error: None,
            file_diff_cache: HashMap::new(),
            mode: CommentsMode::Critiqued,
            collapsed_ai_comments: HashSet::new(),
            expanded_rejected: HashSet::new(),
            expanded_resolved_threads: HashSet::new(),
            posting_ids: HashSet::new(),
            comment_revisions: HashMap::new(),
            setting_finished: false,
            submitting_vote: false,
            general_composer_input,
            general_composer_kind: ManualCommentKind::PrComment,
            general_composer_phase_id: None,
            composer_anchor: None,
            inline_composer_input,
            inline_composer_kind: ManualCommentKind::PrComment,
            inline_composer_phase_id: None,
            editing_draft_id: None,
            edit_draft_input,
            edit_draft_phase_id: None,
            replying_thread_id: None,
            reply_input,
            overview_gen: 0,
            file_diff_gen: 0,
            review_gen: 0,
            ai_trigger_gen: 0,
            _subscriptions: subscriptions,
        };

        view.reload_overview(window, cx);
        view.reload_workspace(window, cx);
        view.reload_phases(window, cx);
        view.reload_review(window, cx);
        view.refresh_live_status(window, cx);
        view.listen_to_events(window, cx);
        view
    }

    fn listen_to_events(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let mut rx = self.backend.subscribe();
        let entity = cx.entity().clone();
        window
            .spawn(cx, async move |cx| {
                while let Ok(ev) = rx.recv().await {
                    let ok = cx.update(|window, cx| {
                        entity.update(cx, |this, cx| match ev {
                            BackendEvent::ReviewCompleted(ref k) if *k == this.pr_key => {
                                this.live_state = PrReviewState::Reviewed;
                                this.live_snippet = None;
                                this.ai_error = None;
                                this.ai_completed_banner = true;
                                this.reload_review(window, cx);
                                this.reload_workspace(window, cx);
                                this.refresh_live_status(window, cx);
                            }
                            BackendEvent::SettingsChanged(_) => {
                                this.reload_phases(window, cx);
                            }
                            BackendEvent::ReviewResultUpdated(ref k) if *k == this.pr_key => {
                                this.reload_review(window, cx);
                                this.refresh_live_status(window, cx);
                            }
                            BackendEvent::PrWorkspaceUpdated(ref k) if *k == this.pr_key => {
                                this.reload_workspace(window, cx);
                            }
                            BackendEvent::ReviewProgressUpdated(ref snap)
                                if snap.pr_key == this.pr_key =>
                            {
                                this.live_state = PrReviewState::Reviewing;
                                this.ai_error = None;
                                this.ai_completed_banner = false;
                                let running = snap
                                    .phases
                                    .iter()
                                    .find(|p| p.status == crate::domain::PhaseRunStatus::Running)
                                    .and_then(|p| p.status_text.clone())
                                    .or_else(|| snap.critic_status_text.clone());
                                this.live_snippet = running;
                                this.progress_snapshot = Some(snap.clone());
                                cx.notify();
                            }
                            BackendEvent::ReviewError {
                                ref pr_key,
                                ref error,
                            } if *pr_key == this.pr_key => {
                                this.live_state = if this.review.is_some() {
                                    PrReviewState::Reviewed
                                } else {
                                    PrReviewState::Ready
                                };
                                this.live_snippet = None;
                                this.ai_error = Some(error.clone());
                                if error.is_dirty_repo && !window.has_active_dialog(cx) {
                                    open_dirty_repo_dialog(error.message.clone(), window, cx);
                                }
                                cx.notify();
                            }
                            BackendEvent::PrListChanged => {
                                this.refresh_live_status(window, cx);
                            }
                            _ => {}
                        });
                    });
                    if ok.is_err() {
                        break;
                    }
                }
            })
            .detach();
    }

    fn reload_overview(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.overview_gen = self.overview_gen.wrapping_add(1);
        let req_gen = self.overview_gen;
        self.overview_loading = true;
        self.overview_error = None;
        cx.notify();

        let key = self.pr_key.clone();
        let backend = self.backend.clone();
        let entity = cx.entity().clone();
        window
            .spawn(cx, async move |cx| {
                let res = spawn_tokio(async move { backend.get_pr_overview(&key).await }).await;
                let _ = cx.update(|window, cx| {
                    entity.update(cx, |this, cx| {
                        if this.overview_gen != req_gen {
                            return;
                        }
                        this.overview_loading = false;
                        match res {
                            Ok(data) => {
                                this.metadata = data.metadata.clone();
                                this.new_commits_sha = None;
                                window.set_window_title(&format!(
                                    "PR #{} — {} — Stitch Review",
                                    data.metadata.id, data.metadata.title
                                ));
                                let restored_path = this.selected_file.clone().filter(|p| {
                                    data.files.iter().any(|f| f.path == *p)
                                });
                                this.overview = Some(data);
                                if let Some(path) = restored_path {
                                    this.load_file_diff(path, window, cx);
                                } else {
                                    this.selected_file = None;
                                }
                                cx.notify();
                            }
                            Err(err) => {
                                this.overview_error = Some(err.to_string());
                                cx.notify();
                            }
                        }
                    });
                });
            })
            .detach();
    }

    fn reload_workspace(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let key = self.pr_key.clone();
        let backend = self.backend.clone();
        let entity = cx.entity().clone();
        window
            .spawn(cx, async move |cx| {
                let res = spawn_tokio(async move { backend.get_pr_workspace(&key).await }).await;
                let _ = cx.update(|_, cx| {
                    entity.update(cx, |this, cx| {
                        if let Ok(ws) = res {
                            this.workspace = ws;
                            cx.notify();
                        }
                    });
                });
            })
            .detach();
    }

    fn reload_phases(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let backend = self.backend.clone();
        let entity = cx.entity().clone();
        window
            .spawn(cx, async move |cx| {
                let res = spawn_tokio(async move { backend.load_phases().await }).await;
                let _ = cx.update(|_, cx| {
                    entity.update(cx, |this, cx| {
                        if let Ok(phases) = res {
                            this.phases = phases;
                            cx.notify();
                        }
                    });
                });
            })
            .detach();
    }

    fn reload_review(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.review_gen = self.review_gen.wrapping_add(1);
        let req_gen = self.review_gen;
        let key = self.pr_key.clone();
        let backend = self.backend.clone();
        let entity = cx.entity().clone();
        window
            .spawn(cx, async move |cx| {
                let res = spawn_tokio(async move { backend.get_review_result(&key).await }).await;
                let _ = cx.update(|window, cx| {
                    entity.update(cx, |this, cx| {
                        if this.review_gen != req_gen {
                            return;
                        }
                        if let Ok(Some(mut rev)) = res {
                            if rev.viewed_at.is_none() && window.is_window_active() {
                                rev.viewed_at = Some(Utc::now());
                                let b = this.backend.clone();
                                let k = this.pr_key.clone();
                                crate::infrastructure::runtime::runtime().spawn(async move {
                                    let _ = b.mark_review_viewed(&k).await;
                                });
                            }
                            if !rev.critic_ran {
                                this.mode = CommentsMode::Unvalidated;
                            }
                            for id in &rev.dismissed_ids {
                                this.collapsed_ai_comments.insert(id.clone());
                            }
                            if this.overview.is_none() {
                                this.metadata = rev.metadata.clone();
                                window.set_window_title(&format!(
                                    "PR #{} — {} — Stitch Review",
                                    rev.metadata.id, rev.metadata.title
                                ));
                            }
                            this.review = Some(rev);
                            cx.notify();
                        }
                    });
                });
            })
            .detach();
    }

    fn refresh_live_status(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let key = self.pr_key.clone();
        let backend = self.backend.clone();
        let entity = cx.entity().clone();
        window
            .spawn(cx, async move |cx| {
                let (item, prog) = spawn_tokio(async move {
                    let mut found = None;
                    if let Ok(items) = backend.list_prs(crate::domain::PrTab::All).await {
                        found = items.into_iter().find(|i| i.key == key);
                    }
                    if found.is_none()
                        && let Ok(items) = backend.list_prs(crate::domain::PrTab::Reviewed).await
                    {
                        found = items.into_iter().find(|i| i.key == key);
                    }
                    let snap = backend.get_review_progress(&key).await.ok().flatten();
                    (found, snap)
                })
                .await;
                let _ = cx.update(|_, cx| {
                    entity.update(cx, |this, cx| {
                        if let Some(it) = item {
                            this.live_state = it.state;
                            this.live_snippet = it.active_status_snippet;
                            this.is_stale = it.is_stale;
                            if this.overview.is_none() {
                                this.metadata = it.metadata.clone();
                            }
                            if let (Some(ov), Some(latest)) = (
                                this.overview.as_ref(),
                                it.metadata.head_commit_sha.as_deref(),
                            ) && let Some(loaded) = ov.head_commit_sha.as_deref()
                                && !latest.trim().is_empty()
                                && !loaded.trim().is_empty()
                                && !latest.eq_ignore_ascii_case(loaded)
                            {
                                this.new_commits_sha = Some(latest.to_string());
                            }
                        }
                        if let Some(snap) = prog {
                            this.progress_snapshot = Some(snap);
                        }
                        cx.notify();
                    });
                });
            })
            .detach();
    }

    fn select_overview(&mut self, cx: &mut Context<Self>) {
        self.selected_file = None;
        self.selected_range = None;
        self.selection_bar_bounds.set(None);
        self.composer_anchor = None;
        WindowManager::set_last_selected_file(&self.pr_key, None, cx);
        cx.notify();
    }

    fn select_file(&mut self, path: String, window: &mut Window, cx: &mut Context<Self>) {
        self.selected_file = Some(path.clone());
        self.selected_range = None;
        self.selection_bar_bounds.set(None);
        self.composer_anchor = None;
        self.replying_thread_id = None;
        self.editing_draft_id = None;
        WindowManager::set_last_selected_file(&self.pr_key, Some(path.clone()), cx);
        self.load_file_diff(path, window, cx);
        cx.notify();
    }

    fn clear_line_selection(&mut self, cx: &mut Context<Self>) {
        self.selected_range = None;
        self.selection_bar_bounds.set(None);
        self.diff_state.update(cx, |ds, cx| {
            ds.set_selected_lines(None, cx);
        });
        cx.notify();
    }

    fn load_file_diff(&mut self, path: String, window: &mut Window, cx: &mut Context<Self>) {
        let Some(ref ov) = self.overview else {
            return;
        };
        let Some(file) = ov.files.iter().find(|f| f.path == path).cloned() else {
            return;
        };
        let fp_key = file.fingerprint.clone().unwrap_or_default();
        if let Some(cached) = self.file_diff_cache.get(&(path.clone(), fp_key.clone())).cloned() {
            self.file_diff_loading = false;
            self.file_diff_error = None;
            self.apply_diff_content(cached, cx);
            return;
        }

        self.file_diff_gen = self.file_diff_gen.wrapping_add(1);
        let req_gen = self.file_diff_gen;
        self.file_diff_loading = true;
        self.file_diff_error = None;
        self.active_diff_content = None;
        cx.notify();

        let key = self.pr_key.clone();
        let backend = self.backend.clone();
        let base_sha = ov.base_commit_sha.clone();
        let head_sha = ov.head_commit_sha.clone();
        let entity = cx.entity().clone();
        window
            .spawn(cx, async move |cx| {
                let res = spawn_tokio(async move {
                    backend
                        .get_pr_file_diff(&key, &file, base_sha.as_deref(), head_sha.as_deref())
                        .await
                })
                .await;
                let _ = cx.update(|_, cx| {
                    entity.update(cx, |this, cx| {
                        if this.file_diff_gen != req_gen {
                            return;
                        }
                        this.file_diff_loading = false;
                        match res {
                            Ok(content) => {
                                this.file_diff_cache
                                    .insert((path, fp_key), content.clone());
                                this.apply_diff_content(content, cx);
                            }
                            Err(err) => {
                                this.file_diff_error = Some(err.to_string());
                                cx.notify();
                            }
                        }
                    });
                });
            })
            .detach();
    }

    fn apply_diff_content(&mut self, content: PrFileDiffContent, cx: &mut Context<Self>) {
        let parsed = if content.is_binary || content.unified_patch.trim().is_empty() {
            Vec::new()
        } else {
            DiffFile::parse(&content.unified_patch).unwrap_or_default()
        };
        let mode = self.diff_mode;
        self.diff_state.update(cx, |ds, cx| {
            ds.set_mode(mode, cx);
            ds.set_files(parsed, cx);
            ds.set_selected_lines(None, cx);
        });
        self.active_diff_content = Some(content);
        cx.notify();
    }

    fn compute_line_length(&self, side: DiffLineSide, line: usize) -> Option<usize> {
        let content = self.active_diff_content.as_ref()?;
        let lines = match side {
            DiffLineSide::Original => &content.original_lines,
            DiffLineSide::Modified => &content.modified_lines,
        };
        lines.get(line.checked_sub(1)?).map(|s| utf16_line_len(s))
    }

    fn advance_to_next_unfinished(&mut self, from_path: &str, window: &mut Window, cx: &mut Context<Self>) {
        let Some(ref ov) = self.overview else {
            return;
        };
        let files = &ov.files;
        if files.is_empty() {
            return;
        }
        let start_idx = files.iter().position(|f| f.path == from_path).unwrap_or(0);
        for offset in 1..=files.len() {
            let idx = (start_idx + offset) % files.len();
            let candidate = &files[idx];
            if candidate.path != from_path
                && self
                    .workspace
                    .file_status(&candidate.path, candidate.fingerprint.as_deref())
                    != FileReviewStatus::Finished
            {
                let next_path = candidate.path.clone();
                self.select_file(next_path, window, cx);
                return;
            }
        }
    }

    fn save_manual_draft(
        &mut self,
        draft: ManualDraftComment,
        clear_input: Option<Entity<TextareaState>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let key = self.pr_key.clone();
        let backend = self.backend.clone();
        let entity = cx.entity().clone();
        window
            .spawn(cx, async move |cx| {
                let res = spawn_tokio(async move { backend.save_manual_draft(&key, draft).await }).await;
                let _ = cx.update(|window, cx| {
                    entity.update(cx, |this, cx| match res {
                        Ok(ws) => {
                            this.workspace = ws;
                            this.action_error = None;
                            this.editing_draft_id = None;
                            this.edit_draft_phase_id = None;
                            this.composer_anchor = None;
                            if let Some(inp) = clear_input {
                                inp.update(cx, |s, cx| s.set_value("", window, cx));
                            }
                            cx.notify();
                        }
                        Err(err) => {
                            this.action_error = Some(err.to_string());
                            cx.notify();
                        }
                    });
                });
            })
            .detach();
    }

    fn post_manual_draft(
        &mut self,
        draft: ManualDraftComment,
        busy_id: String,
        clear_input: Option<Entity<TextareaState>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let line_length = draft
            .end_line
            .or(draft.start_line)
            .and_then(|ln| self.compute_line_length(draft.side, ln));
        self.posting_ids.insert(busy_id.clone());
        self.action_error = None;
        cx.notify();

        let key = self.pr_key.clone();
        let backend = self.backend.clone();
        let entity = cx.entity().clone();
        window
            .spawn(cx, async move |cx| {
                let res = spawn_tokio(async move {
                    backend.post_manual_comment(&key, draft, line_length).await
                })
                .await;
                let _ = cx.update(|window, cx| {
                    entity.update(cx, |this, cx| {
                        this.posting_ids.remove(&busy_id);
                        match res {
                            Ok(ws) => {
                                this.workspace = ws;
                                this.composer_anchor = None;
                                if let Some(inp) = clear_input {
                                    inp.update(cx, |s, cx| s.set_value("", window, cx));
                                }
                                this.reload_overview(window, cx);
                            }
                            Err(err) => {
                                this.action_error = Some(format!("Failed to post comment: {err}"));
                            }
                        }
                        cx.notify();
                    });
                });
            })
            .detach();
    }

    fn delete_manual_draft(&mut self, draft_id: String, window: &mut Window, cx: &mut Context<Self>) {
        let key = self.pr_key.clone();
        let backend = self.backend.clone();
        let entity = cx.entity().clone();
        window
            .spawn(cx, async move |cx| {
                let res =
                    spawn_tokio(async move { backend.delete_manual_draft(&key, &draft_id).await })
                        .await;
                let _ = cx.update(|_, cx| {
                    entity.update(cx, |this, cx| {
                        if let Ok(ws) = res {
                            this.workspace = ws;
                            cx.notify();
                        }
                    });
                });
            })
            .detach();
    }

    fn submit_reply(&mut self, thread_id: u64, window: &mut Window, cx: &mut Context<Self>) {
        let body = self.reply_input.read(cx).value().trim().to_string();
        if body.is_empty() {
            return;
        }
        let comment_type = self
            .overview
            .as_ref()
            .and_then(|o| o.threads.iter().find(|t| t.id == thread_id))
            .map(|t| t.comment_type)
            .unwrap_or(ReviewCommentType::General);
        let busy_key = format!("reply-{thread_id}");
        self.posting_ids.insert(busy_key.clone());
        self.action_error = None;
        cx.notify();

        let key = self.pr_key.clone();
        let backend = self.backend.clone();
        let entity = cx.entity().clone();
        let reply_input = self.reply_input.clone();
        window
            .spawn(cx, async move |cx| {
                let res = spawn_tokio(async move {
                    backend
                        .reply_to_remote_thread(&key, thread_id, comment_type, body)
                        .await
                })
                .await;
                let _ = cx.update(|window, cx| {
                    entity.update(cx, |this, cx| {
                        this.posting_ids.remove(&busy_key);
                        match res {
                            Ok(threads) => {
                                if let Some(ref mut ov) = this.overview {
                                    ov.threads = threads;
                                }
                                this.replying_thread_id = None;
                                reply_input.update(cx, |s, cx| s.set_value("", window, cx));
                            }
                            Err(err) => {
                                this.action_error = Some(format!("Reply failed: {err}"));
                            }
                        }
                        cx.notify();
                    });
                });
            })
            .detach();
    }

    fn toggle_flag(
        &mut self,
        file_path: String,
        side: Option<DiffLineSide>,
        line: Option<usize>,
        target_phase_id: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if line.is_some() && self.selected_range.is_some() {
            self.clear_line_selection(cx);
        }
        let commit_sha = self
            .overview
            .as_ref()
            .and_then(|o| o.head_commit_sha.clone())
            .or_else(|| self.metadata.head_commit_sha.clone());
        let key = self.pr_key.clone();
        let backend = self.backend.clone();
        let entity = cx.entity().clone();
        window
            .spawn(cx, async move |cx| {
                let res = spawn_tokio(async move {
                    backend
                        .toggle_pr_flag(&key, file_path, side, line, commit_sha, target_phase_id)
                        .await
                })
                .await;
                let _ = cx.update(|_, cx| {
                    entity.update(cx, |this, cx| {
                        if let Ok(ws) = res {
                            this.workspace = ws;
                            cx.notify();
                        }
                    });
                });
            })
            .detach();
    }

    fn set_flag_phase(
        &mut self,
        flag_id: String,
        target_phase_id: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.selected_range.is_some() {
            self.clear_line_selection(cx);
        }
        let key = self.pr_key.clone();
        let backend = self.backend.clone();
        let entity = cx.entity().clone();
        window
            .spawn(cx, async move |cx| {
                let res = spawn_tokio(async move {
                    backend
                        .set_pr_flag_phase(&key, &flag_id, target_phase_id)
                        .await
                })
                .await;
                let _ = cx.update(|_, cx| {
                    entity.update(cx, |this, cx| {
                        if let Ok(ws) = res {
                            this.workspace = ws;
                            cx.notify();
                        }
                    });
                });
            })
            .detach();
    }

    fn set_file_finished(
        &mut self,
        file_path: String,
        finished: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let fingerprint = self
            .overview
            .as_ref()
            .and_then(|o| o.files.iter().find(|f| f.path == file_path))
            .and_then(|f| f.fingerprint.clone());
        let commit_sha = self
            .overview
            .as_ref()
            .and_then(|o| o.head_commit_sha.clone())
            .or_else(|| self.metadata.head_commit_sha.clone());
        let fp_advance = file_path.clone();
        let key = self.pr_key.clone();
        let backend = self.backend.clone();
        let entity = cx.entity().clone();
        window
            .spawn(cx, async move |cx| {
                let res = spawn_tokio(async move {
                    backend
                        .set_file_finished(&key, file_path, fingerprint, commit_sha, finished)
                        .await
                })
                .await;
                let _ = cx.update(|window, cx| {
                    entity.update(cx, |this, cx| {
                        if let Ok(ws) = res {
                            this.workspace = ws;
                            if finished {
                                this.advance_to_next_unfinished(&fp_advance, window, cx);
                            }
                            cx.notify();
                        }
                    });
                });
            })
            .detach();
    }

    fn post_ai_comment(
        &mut self,
        comment_id: String,
        edit: Option<CommentPostEdit>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.posting_ids.insert(comment_id.clone());
        if edit.is_some() {
            let entry = self.comment_revisions.entry(comment_id.clone()).or_insert(0);
            *entry += 1;
        }
        cx.notify();

        let key = self.pr_key.clone();
        let backend = self.backend.clone();
        let entity = cx.entity().clone();
        window
            .spawn(cx, async move |cx| {
                let res = spawn_tokio(async move {
                    backend.post_comment(&key, &comment_id, edit).await
                })
                .await;
                let _ = cx.update(|window, cx| {
                    entity.update(cx, |this, cx| {
                        this.posting_ids.clear();
                        match res {
                            Ok(updated) => {
                                for c in updated
                                    .critiqued_comments
                                    .iter()
                                    .chain(updated.raw_comments.iter())
                                {
                                    if c.posted {
                                        this.collapsed_ai_comments.insert(c.id.clone());
                                    }
                                }
                                this.review = Some(updated);
                                this.reload_overview(window, cx);
                            }
                            Err(err) => {
                                this.action_error = Some(format!("Failed to post AI comment: {err}"));
                            }
                        }
                        cx.notify();
                    });
                });
            })
            .detach();
    }

    fn set_ai_dismissed(
        &mut self,
        comment_id: String,
        dismissed: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if dismissed {
            self.collapsed_ai_comments.insert(comment_id.clone());
        } else {
            self.collapsed_ai_comments.remove(&comment_id);
        }
        cx.notify();

        let key = self.pr_key.clone();
        let backend = self.backend.clone();
        let entity = cx.entity().clone();
        window
            .spawn(cx, async move |cx| {
                let res = spawn_tokio(async move {
                    backend
                        .set_comment_dismissed(&key, &comment_id, dismissed)
                        .await
                })
                .await;
                let _ = cx.update(|_, cx| {
                    entity.update(cx, |this, cx| {
                        if let Ok(updated) = res {
                            this.review = Some(updated);
                        }
                        cx.notify();
                    });
                });
            })
            .detach();
    }

    fn set_finished(&mut self, finished: bool, window: &mut Window, cx: &mut Context<Self>) {
        if self.setting_finished {
            return;
        }
        self.setting_finished = true;
        cx.notify();

        let key = self.pr_key.clone();
        let key_close = self.pr_key.clone();
        let backend = self.backend.clone();
        let entity = cx.entity().clone();
        window
            .spawn(cx, async move |cx| {
                let res =
                    spawn_tokio(async move { backend.set_review_finished(&key, finished).await })
                        .await;
                let _ = cx.update(|window, cx| match res {
                    Ok(_) if finished => {
                        WindowManager::close_review_window(&key_close, window, cx);
                    }
                    Ok(updated_opt) => {
                        entity.update(cx, |this, cx| {
                            this.setting_finished = false;
                            if let Some(updated) = updated_opt {
                                this.review = Some(updated);
                            }
                            this.reload_workspace(window, cx);
                            cx.notify();
                        });
                    }
                    Err(err) => {
                        entity.update(cx, |this, cx| {
                            this.setting_finished = false;
                            this.action_error = Some(err.to_string());
                            cx.notify();
                        });
                    }
                });
            })
            .detach();
    }

    fn submit_vote(
        &mut self,
        action: PrVoteAction,
        summary: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.submitting_vote {
            return;
        }
        self.submitting_vote = true;
        self.action_error = None;
        cx.notify();

        let key = self.pr_key.clone();
        let key_close = self.pr_key.clone();
        let backend = self.backend.clone();
        let entity = cx.entity().clone();
        window
            .spawn(cx, async move |cx| {
                let res = spawn_tokio(async move {
                    backend.submit_pr_vote(&key, action, summary).await
                })
                .await;
                let _ = cx.update(|window, cx| match res {
                    Ok(()) => {
                        WindowManager::close_review_window(&key_close, window, cx);
                    }
                    Err(err) => {
                        entity.update(cx, |this, cx| {
                            this.submitting_vote = false;
                            this.action_error = Some(format!("Vote failed: {err}"));
                            cx.notify();
                        });
                    }
                });
            })
            .detach();
    }

    fn open_inline_configure(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let pr = self.metadata.clone();
        let is_rereview = self.review.is_some();
        let workspace = self.workspace.clone();
        let backend = self.backend.clone();
        window
            .spawn(cx, async move |cx| {
                let pr_check = pr.clone();
                let b = backend.clone();
                let (repo_status, settings, phases, models) = spawn_tokio(async move {
                    tokio::join!(
                        b.inspect_repo_location(&pr_check),
                        b.get_settings(),
                        b.load_phases(),
                        b.list_models(),
                    )
                })
                .await;
                let _ = cx.update(|window, cx| {
                    let (Ok(settings), Ok(phases), Ok(models)) = (settings, phases, models) else {
                        return;
                    };
                    let initial_repo = match repo_status {
                        Ok(RepoLocationStatus::Found(p)) => Some(p),
                        _ => None,
                    };
                    open_configure_ai_modal(
                        pr,
                        is_rereview,
                        backend,
                        initial_repo,
                        settings,
                        phases,
                        models,
                        workspace,
                        window,
                        cx,
                    );
                });
            })
            .detach();
    }

    #[allow(clippy::too_many_arguments)]
    fn enqueue_ai_review_with_path(
        backend: Arc<dyn ReviewBackend>,
        pr: PrMetadata,
        repo_path: PathBuf,
        settings: &crate::domain::AppSettings,
        phases: &[crate::domain::ReviewPhase],
        models: &[crate::domain::CopilotModelInfo],
        workspace: &PrWorkspaceState,
        window: &mut Window,
        cx: &mut App,
    ) {
        if settings.git_worktree_base_dir.is_none() {
            open_configure_ai_modal(
                pr,
                false,
                backend,
                Some(repo_path),
                settings.clone(),
                phases.to_vec(),
                models.to_vec(),
                workspace.clone(),
                window,
                cx,
            );
            return;
        }
        let enabled_phase_ids: Vec<String> = phases
            .iter()
            .filter(|p| {
                p.mode.runs_in_manual()
                    && p.template_error.is_none()
                    && !is_phase_model_missing(p, models, false)
            })
            .map(|p| p.id.clone())
            .collect();
        if enabled_phase_ids.is_empty() {
            open_configure_ai_modal(
                pr,
                false,
                backend,
                Some(repo_path),
                settings.clone(),
                phases.to_vec(),
                models.to_vec(),
                workspace.clone(),
                window,
                cx,
            );
            return;
        }

        let cpu = system_cpu_count();
        let g = settings
            .global_parallelism
            .unwrap_or_else(|| default_parallelism(cpu))
            .max(1);
        let p = resolve_effective_parallelism(
            settings.per_pr_parallelism,
            settings.max_parallelism,
            cpu,
        )
        .clamp(1, g);
        let config = ReviewJobConfig {
            repo_path,
            enabled_phase_ids,
            model_override: settings.copilot_model.clone(),
            persona_name: lookup_remembered_author_persona(settings, &pr_author_key(&pr)),
            per_pr_parallelism: p,
            critic_enabled: settings.pr_reviewer.critic_enabled,
            custom_instructions: String::new(),
            is_auto: false,
        };
        crate::infrastructure::runtime::runtime().spawn(async move {
            let _ = backend.enqueue_review(pr, config).await;
        });
    }

    fn trigger_ai_review(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.ai_error = None;
        self.ai_completed_banner = false;
        self.ai_trigger_gen = self.ai_trigger_gen.wrapping_add(1);
        let req_gen = self.ai_trigger_gen;
        cx.notify();

        let pr = self.metadata.clone();
        let is_rereview = self.review.is_some();
        let workspace = self.workspace.clone();
        let backend = self.backend.clone();
        let entity = cx.entity().clone();
        window
            .spawn(cx, async move |cx| {
                let pr_check = pr.clone();
                let b = backend.clone();
                let (repo_status, settings, phases, models) = spawn_tokio(async move {
                    tokio::join!(
                        b.inspect_repo_location(&pr_check),
                        b.get_settings(),
                        b.load_phases(),
                        b.list_models(),
                    )
                })
                .await;
                let _ = cx.update(|window, cx| {
                    if entity.read(cx).ai_trigger_gen != req_gen {
                        return;
                    }
                    let (Ok(settings), Ok(phases), Ok(models)) = (settings, phases, models) else {
                        return;
                    };
                    match repo_status {
                        Ok(RepoLocationStatus::Found(repo_path)) => {
                            Self::enqueue_ai_review_with_path(
                                backend, pr, repo_path, &settings, &phases, &models, &workspace,
                                window, cx,
                            );
                        }
                        Ok(RepoLocationStatus::NeedsClone(plan)) => {
                            let b_dialog = backend.clone();
                            let b_enq = backend.clone();
                            let b_man = backend;
                            let pr_cloned = pr.clone();
                            let pr_man = pr.clone();
                            let s_clone = settings.clone();
                            let ph_clone = phases.clone();
                            let m_clone = models.clone();
                            let ws_clone = workspace.clone();
                            let ws_man = workspace;
                            open_auto_clone_dialog(
                                pr,
                                plan,
                                b_dialog,
                                Some("Configure Manually"),
                                Rc::new(move |cloned_path, window, cx| {
                                    Self::enqueue_ai_review_with_path(
                                        b_enq.clone(),
                                        pr_cloned.clone(),
                                        cloned_path,
                                        &s_clone,
                                        &ph_clone,
                                        &m_clone,
                                        &ws_clone,
                                        window,
                                        cx,
                                    );
                                }),
                                Some(Rc::new(move |window, cx| {
                                    open_configure_ai_modal(
                                        pr_man.clone(),
                                        is_rereview,
                                        b_man.clone(),
                                        None,
                                        settings.clone(),
                                        phases.clone(),
                                        models.clone(),
                                        ws_man.clone(),
                                        window,
                                        cx,
                                    );
                                })),
                                window,
                                cx,
                            );
                        }
                        Ok(RepoLocationStatus::NameConflict(conflict)) => {
                            let pr_man = pr.clone();
                            let b_man = backend;
                            let ws_man = workspace;
                            open_repo_name_conflict_dialog(
                                pr,
                                conflict,
                                Some("Configure Manually"),
                                Some(Rc::new(move |window, cx| {
                                    open_configure_ai_modal(
                                        pr_man.clone(),
                                        is_rereview,
                                        b_man.clone(),
                                        None,
                                        settings.clone(),
                                        phases.clone(),
                                        models.clone(),
                                        ws_man.clone(),
                                        window,
                                        cx,
                                    );
                                })),
                                window,
                                cx,
                            );
                        }
                        _ => {
                            open_configure_ai_modal(
                                pr,
                                is_rereview,
                                backend,
                                None,
                                settings,
                                phases,
                                models,
                                workspace,
                                window,
                                cx,
                            );
                        }
                    }
                });
            })
            .detach();
    }

    fn active_ai_comments(&self) -> Vec<&ReviewComment> {
        let Some(ref rev) = self.review else {
            return Vec::new();
        };
        match self.mode {
            CommentsMode::Critiqued if rev.critic_ran => rev
                .critiqued_comments
                .iter()
                .filter(|c| c.status != Some(ReviewCommentStatus::Rejected))
                .collect(),
            _ => rev.raw_comments.iter().collect(),
        }
    }

    fn rejected_ai_comments(&self) -> Vec<&ReviewComment> {
        self.review
            .as_ref()
            .map(|rev| {
                rev.critiqued_comments
                    .iter()
                    .filter(|c| c.status == Some(ReviewCommentStatus::Rejected))
                    .collect()
            })
            .unwrap_or_default()
    }
}

impl Render for PrReviewWindow {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let entity = cx.entity().clone();
        let pr = self.metadata.clone();
        let title_text = format!("PR #{} — {}", pr.id, pr.title);
        let is_ai_running = matches!(
            self.live_state,
            PrReviewState::Pending | PrReviewState::Reviewing
        );
        let is_finished = !self.is_stale
            && (self.workspace.manual_finished_at.is_some()
                || self.review.as_ref().is_some_and(|r| r.finished_at.is_some()));

        let mut root = v_flex()
            .size_full()
            .bg(theme.background)
            .text_color(theme.foreground)
            // Custom TitleBar
            .child(
                TitleBar::new().child(
                    h_flex()
                        .w_full()
                        .items_center()
                        .justify_between()
                        .pr_2()
                        .gap_2()
                        .child(
                            div()
                                .text_xs()
                                .font_semibold()
                                .truncate()
                                .child(title_text),
                        )
                        .child(titlebar_button_slot(
                            Button::new("rw-titlebar-settings")
                                .ghost()
                                .xsmall()
                                .icon(Icon::new(LucideIcon::Settings).xsmall())
                                .on_click(|_, _, cx| {
                                    WindowManager::open_settings_window(cx);
                                }),
                        )),
                ),
            );

        // Action bar / Mission Control header
        let pr_url = pr.web_url().map(ToString::to_string);
        let ent_vote = entity.clone();
        root = root.child(
            h_flex()
                .w_full()
                .px_4()
                .py_2()
                .gap_3()
                .border_b_1()
                .border_color(theme.border)
                .bg(theme.sidebar)
                .items_center()
                .justify_between()
                .child(
                    h_flex()
                        .gap_2()
                        .items_center()
                        .min_w_0()
                        .flex_1()
                        .child(
                            div()
                                .flex_shrink_0()
                                .text_sm()
                                .font_semibold()
                                .text_color(theme.primary)
                                .child(format!("PR #{}", pr.id)),
                        )
                        .child(
                            div()
                                .px_1p5()
                                .py_0p5()
                                .rounded(px(4.))
                                .bg(theme.secondary)
                                .text_xs()
                                .text_color(theme.muted_foreground)
                                .flex_shrink_0()
                                .child(pr.repository_name.clone()),
                        )
                        .when(self.is_stale, |el| {
                            el.child(
                                h_flex()
                                    .gap_1()
                                    .items_center()
                                    .px_2()
                                    .py_0p5()
                                    .rounded(px(999.))
                                    .bg(color_amber_surface())
                                    .text_xs()
                                    .font_semibold()
                                    .text_color(color_amber())
                                    .child(Icon::new(LucideIcon::TriangleAlert).xsmall())
                                    .child("Stale"),
                            )
                        })
                        .when(is_finished, |el| {
                            el.child(
                                h_flex()
                                    .gap_1()
                                    .items_center()
                                    .px_2()
                                    .py_0p5()
                                    .rounded(px(999.))
                                    .bg(color_green_surface())
                                    .text_xs()
                                    .font_semibold()
                                    .text_color(color_green())
                                    .child(Icon::new(LucideIcon::CircleCheck).xsmall())
                                    .child("Finished"),
                            )
                        })
                        .child(
                            div()
                                .text_xs()
                                .text_color(theme.muted_foreground)
                                .truncate()
                                .child(pr.title.clone()),
                        ),
                )
                .child(
                    h_flex()
                        .gap_1p5()
                        .items_center()
                        .flex_shrink_0()
                        .child(
                            Button::new("mc-refresh")
                                .ghost()
                                .small()
                                .icon(Icon::new(LucideIcon::RefreshCw).xsmall())
                                .tooltip("Refresh PR diff and threads")
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.file_diff_cache.clear();
                                    this.reload_overview(window, cx);
                                    this.reload_workspace(window, cx);
                                    this.reload_phases(window, cx);
                                })),
                        )
                        .when_some(pr_url, |el, url| {
                            el.child(
                                div()
                                    .occlude()
                                    .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                        cx.stop_propagation();
                                    })
                                    .child(
                                        Button::new("rw-open-browser")
                                            .ghost()
                                            .small()
                                            .icon(Icon::new(LucideIcon::ExternalLink).xsmall())
                                            .tooltip("Open in Browser")
                                            .on_click(move |_, _, cx| {
                                                cx.open_url(&url);
                                            }),
                                    ),
                            )
                        })
                        .child(
                            h_flex()
                                .gap_0p5()
                                .items_center()
                                .child(
                                    Button::new("mc-ai-review")
                                        .outline()
                                        .small()
                                        .disabled(is_ai_running)
                                        .icon(Icon::new(LucideIcon::Sparkles).xsmall())
                                        .label(if self.review.is_some() {
                                            "Re-review"
                                        } else {
                                            "AI Review"
                                        })
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            this.trigger_ai_review(window, cx);
                                        })),
                                )
                                .child(
                                    Button::new("rw-cfg-rereview")
                                        .ghost()
                                        .small()
                                        .disabled(is_ai_running)
                                        .icon(Icon::new(LucideIcon::SlidersHorizontal).xsmall())
                                        .tooltip("Configure AI Review")
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            this.open_inline_configure(window, cx);
                                        })),
                                ),
                        )
                        .child(
                            Button::new("rw-finished")
                                .small()
                                .when(!is_finished, |b| b.outline())
                                .when(is_finished, |b| b.ghost())
                                .disabled(self.setting_finished)
                                .icon(Icon::new(LucideIcon::CircleCheck).xsmall())
                                .label(if is_finished { "Unfinish" } else { "Finished" })
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.set_finished(!is_finished, window, cx);
                                })),
                        )
                        .child(render_approve_split_button(
                            pr.host_type,
                            self.submitting_vote,
                            Rc::new(move |action, summary, window, cx| {
                                ent_vote.update(cx, |this, cx| {
                                    this.submit_vote(action, summary, window, cx);
                                });
                            }),
                            cx,
                        )),
                ),
        );

        // Live AI progress drawer (never displays partial comments before completion)
        if is_ai_running {
            let e_toggle = entity.clone();
            let e_cancel = entity.clone();
            root = root.child(render_progress_drawer(
                self.live_state,
                self.progress_snapshot.as_ref(),
                self.live_snippet.as_deref(),
                self.progress_drawer_expanded,
                Rc::new(move |_, cx| {
                    e_toggle.update(cx, |this, cx| {
                        this.progress_drawer_expanded = !this.progress_drawer_expanded;
                        cx.notify();
                    });
                }),
                Rc::new(move |window, cx| {
                    e_cancel.update(cx, |this, cx| {
                        let b = this.backend.clone();
                        let k = this.pr_key.clone();
                        window
                            .spawn(cx, async move |_| {
                                let _ = spawn_tokio(async move { b.cancel_review(&k).await }).await;
                            })
                            .detach();
                    });
                }),
                window,
                cx,
            ));
        }

        // New commits available banner (non-intrusive — never yanks scroll)
        if let Some(ref next_sha) = self.new_commits_sha {
            let short: String = next_sha.chars().take(8).collect();
            root = root.child(
                h_flex()
                    .w_full()
                    .px_4()
                    .py_1p5()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .bg(color_amber_surface())
                    .border_b_1()
                    .border_color(color_amber())
                    .child(
                        h_flex()
                            .gap_2()
                            .items_center()
                            .text_xs()
                            .text_color(theme.foreground)
                            .child(
                                Icon::new(LucideIcon::TriangleAlert)
                                    .xsmall()
                                    .text_color(color_amber()),
                            )
                            .child(format!(
                                "New commits available ({short}) — refresh to update diffs and file staleness."
                            )),
                    )
                    .child(
                        Button::new("mc-new-commits-refresh")
                            .primary()
                            .xsmall()
                            .label("Refresh")
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.file_diff_cache.clear();
                                this.new_commits_sha = None;
                                this.reload_overview(window, cx);
                            })),
                    ),
            );
        }

        // AI completed banner
        if self.ai_completed_banner {
            root = root.child(
                h_flex()
                    .w_full()
                    .px_4()
                    .py_1p5()
                    .items_center()
                    .justify_between()
                    .bg(color_green_surface())
                    .border_b_1()
                    .border_color(color_green())
                    .child(
                        h_flex()
                            .gap_2()
                            .items_center()
                            .text_xs()
                            .font_semibold()
                            .text_color(color_green())
                            .child(Icon::new(LucideIcon::CircleCheck).xsmall())
                            .child("AI review complete — draft comments are now shown inline and in Overview."),
                    )
                    .child(
                        Button::new("mc-ai-done-dismiss")
                            .ghost()
                            .xsmall()
                            .icon(Icon::new(LucideIcon::X).xsmall())
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.ai_completed_banner = false;
                                cx.notify();
                            })),
                    ),
            );
        }

        // Error banners
        if let Some(ref err) = self.ai_error {
            let raw = err.message.clone();
            let is_dirty = err.is_dirty_repo;
            root = root.child(
                h_flex()
                    .w_full()
                    .px_4()
                    .py_1p5()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .bg(color_red_surface())
                    .border_b_1()
                    .border_color(color_red())
                    .child(
                        div()
                            .text_xs()
                            .text_color(theme.foreground)
                            .truncate()
                            .child(err.message.clone()),
                    )
                    .child(
                        h_flex()
                            .gap_1()
                            .when(is_dirty, |el| {
                                el.child(
                                    Button::new("rw-err-details")
                                        .ghost()
                                        .xsmall()
                                        .label("Details")
                                        .on_click(move |_, window, cx| {
                                            open_dirty_repo_dialog(raw.clone(), window, cx);
                                        }),
                                )
                            })
                            .child(
                                Button::new("rw-err-retry")
                                    .ghost()
                                    .xsmall()
                                    .label("Retry")
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.trigger_ai_review(window, cx);
                                    })),
                            )
                            .child(
                                Button::new("rw-err-dismiss")
                                    .ghost()
                                    .xsmall()
                                    .icon(Icon::new(LucideIcon::X).xsmall())
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.ai_error = None;
                                        cx.notify();
                                    })),
                            ),
                    ),
            );
        }

        if let Some(ref msg) = self.action_error {
            root = root.child(
                h_flex()
                    .w_full()
                    .px_4()
                    .py_1p5()
                    .items_center()
                    .justify_between()
                    .bg(color_red_surface())
                    .border_b_1()
                    .border_color(color_red())
                    .child(div().text_xs().text_color(theme.foreground).child(msg.clone()))
                    .child(
                        Button::new("mc-action-err-dismiss")
                            .ghost()
                            .xsmall()
                            .icon(Icon::new(LucideIcon::X).xsmall())
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.action_error = None;
                                cx.notify();
                            })),
                    ),
            );
        }

        // Compute per-file indicators for the left sidebar
        let active_ai = self.active_ai_comments();
        let dismissed_ai_ids: HashSet<String> = self
            .review
            .as_ref()
            .map(|r| r.dismissed_ids.clone())
            .unwrap_or_default();
        let files = self
            .overview
            .as_ref()
            .map(|o| o.files.as_slice())
            .unwrap_or(&[]);
        let threads = self
            .overview
            .as_ref()
            .map(|o| o.threads.as_slice())
            .unwrap_or(&[]);

        let mut indicators: HashMap<String, FileIndicators> = HashMap::new();
        for f in files {
            let ai_pending = active_ai
                .iter()
                .filter(|c| {
                    !c.posted
                        && !dismissed_ai_ids.contains(&c.id)
                        && c.file.as_deref() == Some(f.path.as_str())
                })
                .count();
            let manual_pending = self.workspace.pending_manual_draft_count_for_file(&f.path);
            let agent_notes = self.workspace.agent_context_count_for_file(&f.path);
            let flags = self.workspace.flag_count_for_file(&f.path);
            let unresolved = threads
                .iter()
                .filter(|t| !t.is_resolved && t.file.as_deref() == Some(f.path.as_str()))
                .count();
            let st = self
                .workspace
                .file_status(&f.path, f.fingerprint.as_deref());
            indicators.insert(
                f.path.clone(),
                FileIndicators {
                    pending_drafts: ai_pending + manual_pending,
                    agent_notes,
                    flags,
                    unresolved_threads: unresolved,
                    status: (st != FileReviewStatus::Unfinished).then_some(st),
                },
            );
        }

        let general_ai_pending = active_ai
            .iter()
            .filter(|c| !c.posted && !dismissed_ai_ids.contains(&c.id) && c.file.is_none())
            .count();
        let general_pending = self.workspace.pending_general_draft_count() + general_ai_pending;
        let general_agent_notes = self.workspace.general_agent_context_count();
        let general_unresolved = threads
            .iter()
            .filter(|t| !t.is_resolved && t.comment_type == ReviewCommentType::General)
            .count();

        let search_query = self.file_search_input.read(cx).value().to_string();
        let e_ov = entity.clone();
        let e_sel = entity.clone();
        let e_dir = entity.clone();
        let tree_callbacks = FileTreeCallbacks {
            on_select_overview: Rc::new(move |_, cx| {
                e_ov.update(cx, |this, cx| this.select_overview(cx));
            }),
            on_select_file: Rc::new(move |path, window, cx| {
                e_sel.update(cx, |this, cx| this.select_file(path, window, cx));
            }),
            on_toggle_dir: Rc::new(move |dir, _, cx| {
                e_dir.update(cx, |this, cx| {
                    if !this.collapsed_dirs.remove(&dir) {
                        this.collapsed_dirs.insert(dir);
                    }
                    cx.notify();
                });
            }),
        };

        let sidebar = render_file_tree_sidebar(
            &self.file_search_input,
            &search_query,
            files,
            self.selected_file.as_deref(),
            &self.collapsed_dirs,
            &indicators,
            general_pending,
            general_agent_notes,
            general_unresolved,
            self.overview_loading,
            &tree_callbacks,
            window,
            cx,
        );

        // Shared AI comment callbacks
        let e_ai_dis = entity.clone();
        let e_ai_exp = entity.clone();
        let e_ai_edit = entity.clone();
        let e_ai_post = entity.clone();
        let edit_pr_key = self.pr_key.clone();
        let edit_sha = self
            .review
            .as_ref()
            .map(|r| r.commit_sha.clone())
            .unwrap_or_default();
        let edit_backend = self.backend.clone();
        let ai_callbacks = CommentCardCallbacks {
            on_dismiss: Rc::new(move |id, window, cx| {
                e_ai_dis.update(cx, |this, cx| this.set_ai_dismissed(id, true, window, cx));
            }),
            on_expand: Rc::new(move |id, window, cx| {
                e_ai_exp.update(cx, |this, cx| this.set_ai_dismissed(id, false, window, cx));
            }),
            on_edit: Rc::new(move |comment, window, cx| {
                let cid = comment.id.clone();
                let e_sub = e_ai_edit.clone();
                open_edit_comment_dialog(
                    edit_pr_key.clone(),
                    edit_sha.clone(),
                    &comment,
                    None,
                    edit_backend.clone(),
                    Rc::new(move |edit: CommentPostEdit, window, cx| {
                        e_sub.update(cx, |this, cx| {
                            this.post_ai_comment(cid.clone(), Some(edit), window, cx);
                        });
                    }),
                    window,
                    cx,
                );
            }),
            on_post: Rc::new(move |comment, window, cx| {
                e_ai_post.update(cx, |this, cx| {
                    this.post_ai_comment(comment.id, None, window, cx);
                });
            }),
        };

        // Main panel: Overview or selected file diff
        let main_panel = if let Some(ref sel_path) = self.selected_file
            && let Some(file_idx) = files.iter().position(|f| f.path == *sel_path)
        {
            let file = &files[file_idx];
            let file_status = self
                .workspace
                .file_status(&file.path, file.fingerprint.as_deref());
            let file_flags: Vec<_> = self
                .workspace
                .flags
                .iter()
                .filter(|fl| fl.file_path == file.path)
                .collect();
            let file_threads: Vec<_> = threads
                .iter()
                .filter(|t| t.file.as_deref() == Some(file.path.as_str()))
                .collect();
            let file_manual_drafts: Vec<_> = self
                .workspace
                .drafts
                .iter()
                .filter(|d| d.file.as_deref() == Some(file.path.as_str()))
                .collect();
            let file_ai_comments: Vec<_> = active_ai
                .iter()
                .copied()
                .filter(|c| c.file.as_deref() == Some(file.path.as_str()))
                .collect();

            let e_dm = entity.clone();
            let e_prev = entity.clone();
            let e_next = entity.clone();
            let e_fflag = entity.clone();
            let e_lflag = entity.clone();
            let e_fphase = entity.clone();
            let e_clrsel = entity.clone();
            let e_fc = entity.clone();
            let e_lc = entity.clone();
            let e_ffin = entity.clone();
            let e_csave = entity.clone();
            let e_cpost = entity.clone();
            let e_ccancel = entity.clone();
            let e_ckind = entity.clone();
            let e_cphase = entity.clone();
            let e_dpost = entity.clone();
            let e_ddel = entity.clone();
            let e_dedit = entity.clone();
            let e_dsave = entity.clone();
            let e_dcancel = entity.clone();
            let e_dephase = entity.clone();
            let e_dchphase = entity.clone();
            let e_ropen = entity.clone();
            let e_rsub = entity.clone();
            let e_rcancel = entity.clone();
            let e_tres = entity.clone();

            let diff_cb = DiffPanelCallbacks {
                on_set_diff_mode: Rc::new(move |mode, _, cx| {
                    e_dm.update(cx, |this, cx| {
                        this.diff_mode = mode;
                        this.diff_state.update(cx, |ds, cx| ds.set_mode(mode, cx));
                        cx.notify();
                    });
                }),
                on_prev_file: Rc::new(move |window, cx| {
                    e_prev.update(cx, |this, cx| {
                        if file_idx > 0
                            && let Some(ref ov) = this.overview
                        {
                            let p = ov.files[file_idx - 1].path.clone();
                            this.select_file(p, window, cx);
                        }
                    });
                }),
                on_next_file: Rc::new(move |window, cx| {
                    e_next.update(cx, |this, cx| {
                        if let Some(ref ov) = this.overview
                            && file_idx + 1 < ov.files.len()
                        {
                            let p = ov.files[file_idx + 1].path.clone();
                            this.select_file(p, window, cx);
                        }
                    });
                }),
                on_toggle_file_flag: Rc::new(move |fp, target_phase, window, cx| {
                    e_fflag.update(cx, |this, cx| {
                        this.toggle_flag(fp, None, None, target_phase, window, cx)
                    });
                }),
                on_toggle_line_flag: Rc::new(move |fp, side, line, target_phase, window, cx| {
                    e_lflag.update(cx, |this, cx| {
                        this.toggle_flag(fp, Some(side), Some(line), target_phase, window, cx)
                    });
                }),
                on_set_flag_phase: Rc::new(move |flag_id, target_phase, window, cx| {
                    e_fphase.update(cx, |this, cx| {
                        this.set_flag_phase(flag_id, target_phase, window, cx)
                    });
                }),
                on_clear_selection: Rc::new(move |_, cx| {
                    e_clrsel.update(cx, |this, cx| {
                        this.clear_line_selection(cx);
                    });
                }),
                on_open_file_composer: Rc::new(move |fp, _, cx| {
                    e_fc.update(cx, |this, cx| {
                        this.composer_anchor = Some(ComposerAnchor::File(fp));
                        cx.notify();
                    });
                }),
                on_open_line_composer: Rc::new(move |range, _, cx| {
                    e_lc.update(cx, |this, cx| {
                        let start = range.start().min(range.end());
                        let end = range.start().max(range.end());
                        this.composer_anchor = Some(ComposerAnchor::Line {
                            file: range.path().to_string(),
                            side: from_gpui_side(range.side()),
                            start_line: start,
                            end_line: end,
                        });
                        this.clear_line_selection(cx);
                    });
                }),
                on_toggle_file_finished: Rc::new(move |fp, fin, window, cx| {
                    e_ffin.update(cx, |this, cx| this.set_file_finished(fp, fin, window, cx));
                }),
                on_save_composer_draft: Rc::new(move |window, cx| {
                    e_csave.update(cx, |this, cx| {
                        let Some(anchor) = this.composer_anchor.clone() else {
                            return;
                        };
                        let body = this.inline_composer_input.read(cx).value().trim().to_string();
                        if body.is_empty() {
                            return;
                        }
                        let now = Utc::now();
                        let (comment_type, (start_line, end_line)) = match anchor.line_range() {
                            Some((s, e)) => (ReviewCommentType::Line, (Some(s), Some(e))),
                            None => (ReviewCommentType::File, (None, None)),
                        };
                        let kind = this.inline_composer_kind;
                        let target_phase_id = if kind == ManualCommentKind::AgentContext {
                            this.inline_composer_phase_id.clone()
                        } else {
                            None
                        };
                        let draft = ManualDraftComment {
                            id: format!("draft-{}", now.timestamp_nanos_opt().unwrap_or(0)),
                            comment_type,
                            file: Some(anchor.file_path().to_string()),
                            side: anchor.side(),
                            start_line,
                            end_line,
                            body,
                            posted: false,
                            kind,
                            target_phase_id,
                            created_at: now,
                            updated_at: now,
                        };
                        let inp = this.inline_composer_input.clone();
                        this.save_manual_draft(draft, Some(inp), window, cx);
                    });
                }),
                on_post_composer_comment: Rc::new(move |window, cx| {
                    e_cpost.update(cx, |this, cx| {
                        let Some(anchor) = this.composer_anchor.clone() else {
                            return;
                        };
                        let body = this.inline_composer_input.read(cx).value().trim().to_string();
                        if body.is_empty() {
                            return;
                        }
                        let now = Utc::now();
                        let (comment_type, (start_line, end_line)) = match anchor.line_range() {
                            Some((s, e)) => (ReviewCommentType::Line, (Some(s), Some(e))),
                            None => (ReviewCommentType::File, (None, None)),
                        };
                        let draft = ManualDraftComment {
                            id: format!("draft-{}", now.timestamp_nanos_opt().unwrap_or(0)),
                            comment_type,
                            file: Some(anchor.file_path().to_string()),
                            side: anchor.side(),
                            start_line,
                            end_line,
                            body,
                            posted: false,
                            kind: ManualCommentKind::PrComment,
                            target_phase_id: None,
                            created_at: now,
                            updated_at: now,
                        };
                        let inp = this.inline_composer_input.clone();
                        this.post_manual_draft(
                            draft,
                            "inline-composer".to_string(),
                            Some(inp),
                            window,
                            cx,
                        );
                    });
                }),
                on_cancel_composer: Rc::new(move |_, cx| {
                    e_ccancel.update(cx, |this, cx| {
                        this.composer_anchor = None;
                        cx.notify();
                    });
                }),
                on_set_composer_kind: Rc::new(move |kind, _, cx| {
                    e_ckind.update(cx, |this, cx| {
                        this.inline_composer_kind = kind;
                        cx.notify();
                    });
                }),
                on_set_composer_phase: Rc::new(move |phase, _, cx| {
                    e_cphase.update(cx, |this, cx| {
                        this.inline_composer_phase_id = phase;
                        cx.notify();
                    });
                }),
                on_post_manual_draft: Rc::new(move |draft, window, cx| {
                    let bid = draft.id.clone();
                    e_dpost.update(cx, |this, cx| {
                        this.post_manual_draft(draft, bid, None, window, cx);
                    });
                }),
                on_delete_manual_draft: Rc::new(move |id, window, cx| {
                    e_ddel.update(cx, |this, cx| this.delete_manual_draft(id, window, cx));
                }),
                on_start_edit_draft: Rc::new(move |draft, window, cx| {
                    e_dedit.update(cx, |this, cx| {
                        this.editing_draft_id = Some(draft.id);
                        this.edit_draft_phase_id = draft.target_phase_id;
                        this.edit_draft_input
                            .update(cx, |s, cx| s.set_value(draft.body, window, cx));
                        cx.notify();
                    });
                }),
                on_save_edit_draft: Rc::new(move |mut draft, window, cx| {
                    e_dsave.update(cx, |this, cx| {
                        let body = this.edit_draft_input.read(cx).value().trim().to_string();
                        if body.is_empty() {
                            return;
                        }
                        draft.body = body;
                        if draft.is_agent_context() {
                            draft.target_phase_id = this.edit_draft_phase_id.clone();
                        }
                        draft.updated_at = Utc::now();
                        this.save_manual_draft(draft, None, window, cx);
                    });
                }),
                on_cancel_edit_draft: Rc::new(move |_, cx| {
                    e_dcancel.update(cx, |this, cx| {
                        this.editing_draft_id = None;
                        this.edit_draft_phase_id = None;
                        cx.notify();
                    });
                }),
                on_set_edit_draft_phase: Rc::new(move |phase, _, cx| {
                    e_dephase.update(cx, |this, cx| {
                        this.edit_draft_phase_id = phase;
                        cx.notify();
                    });
                }),
                on_change_draft_phase: Rc::new(move |mut draft, phase, window, cx| {
                    e_dchphase.update(cx, |this, cx| {
                        draft.target_phase_id = phase;
                        draft.updated_at = Utc::now();
                        this.save_manual_draft(draft, None, window, cx);
                    });
                }),
                on_open_reply: Rc::new(move |tid, window, cx| {
                    e_ropen.update(cx, |this, cx| {
                        this.replying_thread_id = Some(tid);
                        this.reply_input
                            .update(cx, |s, cx| s.set_value("", window, cx));
                        cx.notify();
                    });
                }),
                on_submit_reply: Rc::new(move |tid, window, cx| {
                    e_rsub.update(cx, |this, cx| this.submit_reply(tid, window, cx));
                }),
                on_cancel_reply: Rc::new(move |_, cx| {
                    e_rcancel.update(cx, |this, cx| {
                        this.replying_thread_id = None;
                        cx.notify();
                    });
                }),
                on_toggle_resolved_thread: Rc::new(move |tid, _, cx| {
                    e_tres.update(cx, |this, cx| {
                        if !this.expanded_resolved_threads.remove(&tid) {
                            this.expanded_resolved_threads.insert(tid);
                        }
                        cx.notify();
                    });
                }),
                ai_comment_callbacks: ai_callbacks,
            };

            render_diff_panel(
                &pr,
                file,
                file_idx,
                files.len(),
                file_status,
                self.active_diff_content.as_ref(),
                self.file_diff_loading,
                self.file_diff_error.as_deref(),
                &self.diff_state,
                self.diff_mode,
                self.selected_range.as_ref(),
                self.selection_bar_bounds.clone(),
                &file_flags,
                &file_threads,
                &file_manual_drafts,
                &file_ai_comments,
                &self.phases,
                &self.collapsed_ai_comments,
                &dismissed_ai_ids,
                &self.posting_ids,
                &self.comment_revisions,
                &self.expanded_resolved_threads,
                self.composer_anchor.as_ref(),
                &self.inline_composer_input,
                self.inline_composer_kind,
                self.inline_composer_phase_id.as_deref(),
                self.editing_draft_id.as_deref(),
                &self.edit_draft_input,
                self.edit_draft_phase_id.as_deref(),
                self.replying_thread_id,
                &self.reply_input,
                &diff_cb,
                window,
                cx,
            )
        } else {
            let general_drafts: Vec<_> = self
                .workspace
                .drafts
                .iter()
                .filter(|d| d.file.is_none())
                .collect();
            let general_threads: Vec<_> = threads
                .iter()
                .filter(|t| t.comment_type == ReviewCommentType::General)
                .collect();
            let general_ai: Vec<_> = active_ai
                .iter()
                .copied()
                .filter(|c| c.file.is_none())
                .collect();
            let rejected_ai = self.rejected_ai_comments();

            let e_start = entity.clone();
            let e_mode = entity.clone();
            let e_rej = entity.clone();
            let e_gsave = entity.clone();
            let e_gpost = entity.clone();
            let e_gkind = entity.clone();
            let e_gphase = entity.clone();
            let e_dpost = entity.clone();
            let e_ddel = entity.clone();
            let e_dedit = entity.clone();
            let e_dsave = entity.clone();
            let e_dcancel = entity.clone();
            let e_dephase = entity.clone();
            let e_dchphase = entity.clone();
            let e_ropen = entity.clone();
            let e_rsub = entity.clone();
            let e_rcancel = entity.clone();
            let e_tres = entity;

            let ov_cb = OverviewCallbacks {
                on_start_reviewing_files: Rc::new(move |window, cx| {
                    e_start.update(cx, |this, cx| {
                        let Some(ref ov) = this.overview else {
                            return;
                        };
                        let target = ov
                            .files
                            .iter()
                            .find(|f| {
                                this.workspace
                                    .file_status(&f.path, f.fingerprint.as_deref())
                                    != FileReviewStatus::Finished
                            })
                            .or_else(|| ov.files.first())
                            .map(|f| f.path.clone());
                        if let Some(path) = target {
                            this.select_file(path, window, cx);
                        }
                    });
                }),
                on_set_mode: Rc::new(move |mode, _, cx| {
                    e_mode.update(cx, |this, cx| {
                        this.mode = mode;
                        cx.notify();
                    });
                }),
                on_toggle_rejected: Rc::new(move |id, _, cx| {
                    e_rej.update(cx, |this, cx| {
                        if !this.expanded_rejected.remove(&id) {
                            this.expanded_rejected.insert(id);
                        }
                        cx.notify();
                    });
                }),
                on_save_general_draft: Rc::new(move |window, cx| {
                    e_gsave.update(cx, |this, cx| {
                        let body = this.general_composer_input.read(cx).value().trim().to_string();
                        if body.is_empty() {
                            return;
                        }
                        let now = Utc::now();
                        let kind = this.general_composer_kind;
                        let target_phase_id = if kind == ManualCommentKind::AgentContext {
                            this.general_composer_phase_id.clone()
                        } else {
                            None
                        };
                        let draft = ManualDraftComment {
                            id: format!("draft-gen-{}", now.timestamp_nanos_opt().unwrap_or(0)),
                            comment_type: ReviewCommentType::General,
                            file: None,
                            side: DiffLineSide::Modified,
                            start_line: None,
                            end_line: None,
                            body,
                            posted: false,
                            kind,
                            target_phase_id,
                            created_at: now,
                            updated_at: now,
                        };
                        let inp = this.general_composer_input.clone();
                        this.save_manual_draft(draft, Some(inp), window, cx);
                    });
                }),
                on_post_general_comment: Rc::new(move |window, cx| {
                    e_gpost.update(cx, |this, cx| {
                        let body = this.general_composer_input.read(cx).value().trim().to_string();
                        if body.is_empty() {
                            return;
                        }
                        let now = Utc::now();
                        let draft = ManualDraftComment {
                            id: format!("draft-gen-{}", now.timestamp_nanos_opt().unwrap_or(0)),
                            comment_type: ReviewCommentType::General,
                            file: None,
                            side: DiffLineSide::Modified,
                            start_line: None,
                            end_line: None,
                            body,
                            posted: false,
                            kind: ManualCommentKind::PrComment,
                            target_phase_id: None,
                            created_at: now,
                            updated_at: now,
                        };
                        let inp = this.general_composer_input.clone();
                        this.post_manual_draft(
                            draft,
                            "new-general-comment".to_string(),
                            Some(inp),
                            window,
                            cx,
                        );
                    });
                }),
                on_set_general_composer_kind: Rc::new(move |kind, _, cx| {
                    e_gkind.update(cx, |this, cx| {
                        this.general_composer_kind = kind;
                        cx.notify();
                    });
                }),
                on_set_general_composer_phase: Rc::new(move |phase, _, cx| {
                    e_gphase.update(cx, |this, cx| {
                        this.general_composer_phase_id = phase;
                        cx.notify();
                    });
                }),
                on_post_manual_draft: Rc::new(move |draft, window, cx| {
                    let bid = draft.id.clone();
                    e_dpost.update(cx, |this, cx| {
                        this.post_manual_draft(draft, bid, None, window, cx);
                    });
                }),
                on_delete_manual_draft: Rc::new(move |id, window, cx| {
                    e_ddel.update(cx, |this, cx| this.delete_manual_draft(id, window, cx));
                }),
                on_start_edit_draft: Rc::new(move |draft, window, cx| {
                    e_dedit.update(cx, |this, cx| {
                        this.editing_draft_id = Some(draft.id);
                        this.edit_draft_phase_id = draft.target_phase_id;
                        this.edit_draft_input
                            .update(cx, |s, cx| s.set_value(draft.body, window, cx));
                        cx.notify();
                    });
                }),
                on_save_edit_draft: Rc::new(move |mut draft, window, cx| {
                    e_dsave.update(cx, |this, cx| {
                        let body = this.edit_draft_input.read(cx).value().trim().to_string();
                        if body.is_empty() {
                            return;
                        }
                        draft.body = body;
                        if draft.is_agent_context() {
                            draft.target_phase_id = this.edit_draft_phase_id.clone();
                        }
                        draft.updated_at = Utc::now();
                        this.save_manual_draft(draft, None, window, cx);
                    });
                }),
                on_cancel_edit_draft: Rc::new(move |_, cx| {
                    e_dcancel.update(cx, |this, cx| {
                        this.editing_draft_id = None;
                        this.edit_draft_phase_id = None;
                        cx.notify();
                    });
                }),
                on_set_edit_draft_phase: Rc::new(move |phase, _, cx| {
                    e_dephase.update(cx, |this, cx| {
                        this.edit_draft_phase_id = phase;
                        cx.notify();
                    });
                }),
                on_change_draft_phase: Rc::new(move |mut draft, phase, window, cx| {
                    e_dchphase.update(cx, |this, cx| {
                        draft.target_phase_id = phase;
                        draft.updated_at = Utc::now();
                        this.save_manual_draft(draft, None, window, cx);
                    });
                }),
                on_open_reply: Rc::new(move |tid, window, cx| {
                    e_ropen.update(cx, |this, cx| {
                        this.replying_thread_id = Some(tid);
                        this.reply_input
                            .update(cx, |s, cx| s.set_value("", window, cx));
                        cx.notify();
                    });
                }),
                on_submit_reply: Rc::new(move |tid, window, cx| {
                    e_rsub.update(cx, |this, cx| this.submit_reply(tid, window, cx));
                }),
                on_cancel_reply: Rc::new(move |_, cx| {
                    e_rcancel.update(cx, |this, cx| {
                        this.replying_thread_id = None;
                        cx.notify();
                    });
                }),
                on_toggle_resolved_thread: Rc::new(move |tid, _, cx| {
                    e_tres.update(cx, |this, cx| {
                        if !this.expanded_resolved_threads.remove(&tid) {
                            this.expanded_resolved_threads.insert(tid);
                        }
                        cx.notify();
                    });
                }),
                ai_comment_callbacks: ai_callbacks,
            };

            render_overview_panel(
                &pr,
                self.overview.as_ref(),
                self.overview_loading,
                self.overview_error.as_deref(),
                self.review.as_ref(),
                &self.phases,
                self.mode,
                &general_drafts,
                &general_threads,
                &general_ai,
                &rejected_ai,
                &self.collapsed_ai_comments,
                &dismissed_ai_ids,
                &self.posting_ids,
                &self.comment_revisions,
                &self.expanded_rejected,
                &self.expanded_resolved_threads,
                &self.general_composer_input,
                self.general_composer_kind,
                self.general_composer_phase_id.as_deref(),
                self.editing_draft_id.as_deref(),
                &self.edit_draft_input,
                self.edit_draft_phase_id.as_deref(),
                self.replying_thread_id,
                &self.reply_input,
                &ov_cb,
                window,
                cx,
            )
        };

        // Resizable split layout: Left file tree + Right main panel
        let split = h_resizable("mc-main-split")
            .with_state(&self.resizable_state)
            .child(
                resizable_panel()
                    .flex_none()
                    .size(px(280.))
                    .size_range(px(200.)..px(480.))
                    .child(div().size_full().overflow_hidden().child(sidebar)),
            )
            .child(
                resizable_panel().child(div().size_full().min_w_0().min_h_0().child(main_panel)),
            );

        root.child(div().flex_1().min_h_0().w_full().child(split))
    }
}
