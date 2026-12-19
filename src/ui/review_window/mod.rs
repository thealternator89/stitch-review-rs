use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use std::sync::Arc;

use gpui_kit::assets::IconName as LucideIcon;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::spinner::Spinner;
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Icon, Sizable as _, StyledExt as _, TitleBar,
    WindowExt as _, h_flex, v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    App, Context, InteractiveElement as _, IntoElement, MouseButton, ParentElement as _, Render,
    Styled as _, Subscription, Window, div, px,
};

use crate::backend::{BackendEvent, ReviewBackend};
use crate::domain::{
    CommentPostEdit, CopilotUsage, PersistedPrReview, PrErrorInfo, PrKey, PrMetadata,
    PrReviewState, RepoLocationStatus, ReviewComment, ReviewCommentStatus, ReviewJobConfig,
    ThemeMode, default_parallelism, lookup_remembered_author_persona, pr_author_key,
    resolve_effective_parallelism, system_cpu_count,
};
use crate::infrastructure::runtime::spawn_tokio;
use crate::ui::components::comment_card::{
    CommentCardCallbacks, render_changed_files_panel, render_comment_card,
    render_rejected_comments_section,
};
use crate::ui::components::dialogs::{
    open_auto_clone_dialog, open_dirty_repo_dialog, open_edit_comment_dialog,
    open_repo_name_conflict_dialog,
};
use crate::ui::components::titlebar_button_slot;
use crate::ui::theme::{
    apply_theme_mode, color_amber, color_amber_surface, color_blue, color_blue_surface, color_red,
    color_red_surface,
};
use crate::ui::window_manager::WindowManager;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CommentsMode {
    Critiqued,
    Unvalidated,
}

pub struct ReviewResultsWindow {
    pr_key: PrKey,
    backend: Arc<dyn ReviewBackend>,
    review: Option<PersistedPrReview>,
    live_state: PrReviewState,
    live_snippet: Option<String>,
    is_stale: bool,
    latest_commit_sha: Option<String>,
    mode: CommentsMode,
    collapsed_comments: HashSet<String>,
    expanded_rejected: HashSet<String>,
    posting_comment_ids: HashSet<String>,
    comment_revisions: HashMap<String, u64>,
    changed_files_expanded: bool,
    rereview_error: Option<PrErrorInfo>,
    setting_finished: bool,
    load_gen: u64,
    rereview_gen: u64,
    _subscriptions: Vec<Subscription>,
}

impl ReviewResultsWindow {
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
                rev.viewed_at = Some(chrono::Utc::now());
                let backend = this.backend.clone();
                let key = this.pr_key.clone();
                crate::infrastructure::runtime::runtime().spawn(async move {
                    let _ = backend.mark_review_viewed(&key).await;
                });
            }
        });

        let mut view = Self {
            pr_key,
            backend,
            review: None,
            live_state: PrReviewState::Reviewed,
            live_snippet: None,
            is_stale: false,
            latest_commit_sha: None,
            mode: CommentsMode::Critiqued,
            collapsed_comments: HashSet::new(),
            expanded_rejected: HashSet::new(),
            posting_comment_ids: HashSet::new(),
            comment_revisions: HashMap::new(),
            changed_files_expanded: false,
            rereview_error: None,
            setting_finished: false,
            load_gen: 0,
            rereview_gen: 0,
            _subscriptions: vec![appearance_sub, activation_sub],
        };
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
                            BackendEvent::ReviewCompleted(ref k)
                            | BackendEvent::ReviewResultUpdated(ref k)
                                if *k == this.pr_key =>
                            {
                                this.live_state = PrReviewState::Reviewed;
                                this.live_snippet = None;
                                this.is_stale = false;
                                this.latest_commit_sha = None;
                                this.rereview_error = None;
                                this.reload_review(window, cx);
                                this.refresh_live_status(window, cx);
                            }
                            BackendEvent::ReviewProgressUpdated(ref snap)
                                if snap.pr_key == this.pr_key =>
                            {
                                this.live_state = PrReviewState::Reviewing;
                                this.rereview_error = None;
                                let running = snap
                                    .phases
                                    .iter()
                                    .find(|p| p.status == crate::domain::PhaseRunStatus::Running)
                                    .and_then(|p| p.status_text.clone())
                                    .or_else(|| snap.critic_status_text.clone());
                                this.live_snippet = running;
                                cx.notify();
                            }
                            BackendEvent::ReviewError { ref pr_key, ref error }
                                if *pr_key == this.pr_key =>
                            {
                                this.live_state = PrReviewState::Reviewed;
                                this.live_snippet = None;
                                this.rereview_error = Some(error.clone());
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

    fn reload_review(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.load_gen = self.load_gen.wrapping_add(1);
        let req_gen = self.load_gen;
        let key = self.pr_key.clone();
        let backend = self.backend.clone();
        let entity = cx.entity().clone();

        window
            .spawn(cx, async move |cx| {
                let res = spawn_tokio(async move { backend.get_review_result(&key).await }).await;
                let _ = cx.update(|window, cx| {
                    entity.update(cx, |this, cx| {
                        if this.load_gen != req_gen {
                            return;
                        }
                        if let Ok(Some(mut rev)) = res {
                            if rev.viewed_at.is_none() && window.is_window_active() {
                                rev.viewed_at = Some(chrono::Utc::now());
                                let backend = this.backend.clone();
                                let key = this.pr_key.clone();
                                crate::infrastructure::runtime::runtime().spawn(async move {
                                    let _ = backend.mark_review_viewed(&key).await;
                                });
                            }
                            if !rev.critic_ran {
                                this.mode = CommentsMode::Unvalidated;
                            }
                            for id in &rev.dismissed_ids {
                                this.collapsed_comments.insert(id.clone());
                            }
                            window.set_window_title(&format!(
                                "PR #{} — {} — Stitch Review",
                                rev.metadata.id, rev.metadata.title
                            ));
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
                let found = spawn_tokio(async move {
                    if let Ok(items) = backend.list_prs(crate::domain::PrTab::Reviewed).await
                        && let Some(item) = items.into_iter().find(|i| i.key == key)
                    {
                        return Some(item);
                    }
                    if let Ok(items) = backend.list_prs(crate::domain::PrTab::All).await {
                        return items.into_iter().find(|i| i.key == key);
                    }
                    None
                })
                .await;
                let _ = cx.update(|_, cx| {
                    entity.update(cx, |this, cx| {
                        if let Some(item) = found {
                            this.live_state = item.state;
                            this.live_snippet = item.active_status_snippet;
                            this.is_stale = item.is_stale;
                            this.latest_commit_sha = item.metadata.head_commit_sha;
                            cx.notify();
                        }
                    });
                });
            })
            .detach();
    }

    fn enqueue_rereview_with_path(
        backend: Arc<dyn ReviewBackend>,
        pr: PrMetadata,
        repo_path: std::path::PathBuf,
        settings: &crate::domain::AppSettings,
        phases: &[crate::domain::ReviewPhase],
        models: &[crate::domain::CopilotModelInfo],
        cx: &mut App,
    ) {
        if settings.git_worktree_base_dir.is_none() {
            WindowManager::open_configure_in_popup_manual(pr, true, cx);
            return;
        }
        let enabled_phase_ids: Vec<String> = phases
            .iter()
            .filter(|p| {
                p.mode.runs_in_manual()
                    && p.template_error.is_none()
                    && !crate::domain::is_phase_model_missing(p, models, false)
            })
            .map(|p| p.id.clone())
            .collect();
        if enabled_phase_ids.is_empty() {
            WindowManager::open_configure_in_popup_manual(pr, true, cx);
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
        .min(g)
        .max(1);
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
        let backend_enqueue = backend;
        crate::infrastructure::runtime::runtime().spawn(async move {
            let _ = backend_enqueue.enqueue_review(pr, config).await;
        });
    }

    fn trigger_rereview(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(ref rev) = self.review else {
            return;
        };
        self.rereview_error = None;
        self.rereview_gen = self.rereview_gen.wrapping_add(1);
        let req_gen = self.rereview_gen;
        cx.notify();
        let pr = rev.metadata.clone();
        let pr_check = pr.clone();
        let backend = self.backend.clone();
        let entity = cx.entity().clone();
        window
            .spawn(cx, async move |cx| {
                let (repo_status, settings, phases, models) = spawn_tokio(async move {
                    tokio::join!(
                        backend.inspect_repo_location(&pr_check),
                        backend.get_settings(),
                        backend.load_phases(),
                        backend.list_models(),
                    )
                })
                .await;

                let _ = cx.update(|window, cx| {
                    let (Ok(settings), Ok(phases), Ok(models)) = (settings, phases, models) else {
                        WindowManager::open_configure_in_popup_manual(pr, true, cx);
                        return;
                    };

                    let valid_gen = entity.read(cx).rereview_gen == req_gen;
                    if !valid_gen {
                        return;
                    }

                    match repo_status {
                        Ok(RepoLocationStatus::Found(repo_path)) => {
                            let backend_for_enqueue = entity.read(cx).backend.clone();
                            Self::enqueue_rereview_with_path(
                                backend_for_enqueue,
                                pr,
                                repo_path,
                                &settings,
                                &phases,
                                &models,
                                cx,
                            );
                        }
                        Ok(RepoLocationStatus::NeedsClone(plan)) => {
                            if window.has_active_dialog(cx) {
                                return;
                            }
                            let backend_for_dialog = entity.read(cx).backend.clone();
                            let backend_for_enqueue = backend_for_dialog.clone();
                            let pr_cloned = pr.clone();
                            let pr_manual = pr.clone();
                            open_auto_clone_dialog(
                                pr,
                                plan,
                                backend_for_dialog,
                                Some("Select Manually"),
                                Rc::new(move |cloned_path, _window, cx| {
                                    Self::enqueue_rereview_with_path(
                                        backend_for_enqueue.clone(),
                                        pr_cloned.clone(),
                                        cloned_path,
                                        &settings,
                                        &phases,
                                        &models,
                                        cx,
                                    );
                                }),
                                Some(Rc::new(move |_window, cx| {
                                    WindowManager::open_configure_in_popup_manual(
                                        pr_manual.clone(),
                                        true,
                                        cx,
                                    );
                                })),
                                window,
                                cx,
                            );
                        }
                        Ok(RepoLocationStatus::NameConflict(conflict)) => {
                            if window.has_active_dialog(cx) {
                                return;
                            }
                            let pr_manual = pr.clone();
                            open_repo_name_conflict_dialog(
                                pr,
                                conflict,
                                Some("Select Manually"),
                                Some(Rc::new(move |_window, cx| {
                                    WindowManager::open_configure_in_popup_manual(
                                        pr_manual.clone(),
                                        true,
                                        cx,
                                    );
                                })),
                                window,
                                cx,
                            );
                        }
                        Ok(RepoLocationStatus::NoBaseDir)
                        | Ok(RepoLocationStatus::CloneUnavailable { .. })
                        | Err(_) => {
                            WindowManager::open_configure_in_popup_manual(pr, true, cx);
                        }
                    }
                });
            })
            .detach();
    }

    fn post_comment(
        &mut self,
        comment_id: String,
        edit: Option<CommentPostEdit>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.posting_comment_ids.insert(comment_id.clone());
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
                let _ = cx.update(|_, cx| {
                    entity.update(cx, |this, cx| {
                        this.posting_comment_ids.clear();
                        if let Ok(updated) = res {
                            for c in updated
                                .critiqued_comments
                                .iter()
                                .chain(updated.raw_comments.iter())
                            {
                                if c.posted {
                                    this.collapsed_comments.insert(c.id.clone());
                                }
                            }
                            this.review = Some(updated);
                        }
                        cx.notify();
                    });
                });
            })
            .detach();
    }

    fn set_dismissed(
        &mut self,
        comment_id: String,
        dismissed: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if dismissed {
            self.collapsed_comments.insert(comment_id.clone());
        } else {
            self.collapsed_comments.remove(&comment_id);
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

        if let Some(ref mut rev) = self.review {
            let now = chrono::Utc::now();
            rev.finished_at = finished.then_some(now);
            if finished && rev.viewed_at.is_none() {
                rev.viewed_at = Some(now);
            }
        }
        cx.notify();

        let key = self.pr_key.clone();
        let key_for_close = self.pr_key.clone();
        let backend = self.backend.clone();
        let entity = cx.entity().clone();
        window
            .spawn(cx, async move |cx| {
                let res =
                    spawn_tokio(async move { backend.set_review_finished(&key, finished).await })
                        .await;
                let _ = cx.update(|window, cx| match res {
                    Ok(_) if finished => {
                        WindowManager::close_review_window(&key_for_close, window, cx);
                    }
                    Ok(updated) => {
                        entity.update(cx, |this, cx| {
                            this.setting_finished = false;
                            this.review = Some(updated);
                            cx.notify();
                        });
                    }
                    Err(_) => {
                        entity.update(cx, |this, cx| {
                            this.setting_finished = false;
                            this.reload_review(window, cx);
                        });
                    }
                });
            })
            .detach();
    }
}

impl Render for ReviewResultsWindow {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let entity = cx.entity().clone();

        let title_text = match self.review {
            Some(ref r) => format!("PR #{} — {}", r.metadata.id, r.metadata.title),
            None => format!("PR #{}", self.pr_key.pr_id),
        };

        let mut root = v_flex()
            .size_full()
            .bg(theme.background)
            .text_color(theme.foreground)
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

        if let Some(ref err) = self.rereview_error {
            let accent = if err.is_dirty_repo {
                color_amber()
            } else {
                color_red()
            };
            let surface = if err.is_dirty_repo {
                color_amber_surface()
            } else {
                color_red_surface()
            };
            let raw_err = err.message.clone();
            let is_dirty = err.is_dirty_repo;
            root = root.child(
                h_flex()
                    .w_full()
                    .px_4()
                    .py_2()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .bg(surface)
                    .border_b_1()
                    .border_color(accent)
                    .child(
                        h_flex()
                            .gap_2()
                            .items_center()
                            .flex_1()
                            .min_w_0()
                            .child(Icon::new(LucideIcon::TriangleAlert).small().text_color(accent))
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(theme.foreground)
                                    .truncate()
                                    .child(err.message.clone()),
                            ),
                    )
                    .child(
                        h_flex()
                            .gap_1p5()
                            .items_center()
                            .when(is_dirty, |el| {
                                el.child(
                                    Button::new("rw-err-details")
                                        .ghost()
                                        .xsmall()
                                        .label("Details")
                                        .on_click(move |_, window, cx| {
                                            open_dirty_repo_dialog(raw_err.clone(), window, cx);
                                        }),
                                )
                            })
                            .child(
                                Button::new("rw-err-retry")
                                    .ghost()
                                    .xsmall()
                                    .label("Retry")
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.trigger_rereview(window, cx);
                                    })),
                            )
                            .child(
                                Button::new("rw-err-dismiss")
                                    .ghost()
                                    .xsmall()
                                    .icon(Icon::new(LucideIcon::X).xsmall())
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.rereview_error = None;
                                        cx.notify();
                                    })),
                            ),
                    ),
            );
        }

        let Some(ref review) = self.review else {
            return root
                .child(
                    div()
                        .flex_1()
                        .flex()
                        .items_center()
                        .justify_center()
                        .text_sm()
                        .text_color(theme.muted_foreground)
                        .child("Loading review results..."),
                )
                .into_any_element();
        };

        let pr = &review.metadata;
        let short_sha: String = review.commit_sha.chars().take(8).collect();
        let reviewed_ts = review.reviewed_at.format("%Y-%m-%d %H:%M UTC").to_string();

        // Re-review banner when Pending or Reviewing
        if matches!(
            self.live_state,
            PrReviewState::Pending | PrReviewState::Reviewing
        ) {
            let is_pending = self.live_state == PrReviewState::Pending;
            let key_cancel = self.pr_key.clone();
            let ent_cancel = entity.clone();
            root = root.child(
                h_flex()
                    .w_full()
                    .px_4()
                    .py_2()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .bg(if is_pending {
                        color_amber_surface()
                    } else {
                        color_blue_surface()
                    })
                    .border_b_1()
                    .border_color(if is_pending {
                        color_amber()
                    } else {
                        color_blue()
                    })
                    .child(
                        h_flex()
                            .gap_2()
                            .items_center()
                            .child(Spinner::new().small().color(if is_pending {
                                color_amber()
                            } else {
                                color_blue()
                            }))
                            .child(
                                div().text_xs().font_semibold().child(
                                    self.live_snippet
                                        .clone()
                                        .unwrap_or_else(|| "Re-review in progress...".to_string()),
                                ),
                            ),
                    )
                    .child(
                        Button::new("rw-cancel-rereview")
                            .danger()
                            .xsmall()
                            .label("Cancel")
                            .on_click(move |_, window, cx| {
                                let k = key_cancel.clone();
                                ent_cancel.update(cx, |this, cx| {
                                    let backend = this.backend.clone();
                                    window
                                        .spawn(cx, async move |_| {
                                            let _ = spawn_tokio(async move {
                                                backend.cancel_review(&k).await
                                            })
                                            .await;
                                        })
                                        .detach();
                                });
                            }),
                    ),
            );
        }

        // Stale review warning banner
        if self.is_stale && self.live_state == PrReviewState::Reviewed {
            let latest_short = self
                .latest_commit_sha
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(|s| s.chars().take(8).collect::<String>());
            let banner_text = match latest_short {
                Some(latest) => format!(
                    "Stale review — this review ran on commit {short_sha}, but the PR is now at {latest}. Comments and line numbers may be outdated."
                ),
                None => format!(
                    "Stale review — new commits were pushed after commit {short_sha}. Comments and line numbers may be outdated."
                ),
            };
            root = root.child(
                h_flex()
                    .w_full()
                    .px_4()
                    .py_2()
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
                            .flex_1()
                            .min_w_0()
                            .child(
                                Icon::new(LucideIcon::TriangleAlert)
                                    .small()
                                    .text_color(color_amber()),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .font_semibold()
                                    .text_color(theme.foreground)
                                    .child(banner_text),
                            ),
                    )
                    .child(
                        Button::new("rw-stale-rereview")
                            .primary()
                            .xsmall()
                            .icon(Icon::new(LucideIcon::RotateCcw).xsmall())
                            .label("Re-review")
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.trigger_rereview(window, cx);
                            })),
                    ),
            );
        }

        // Header Bar
        let pr_url = pr.web_url().map(ToString::to_string);
        let pr_for_cfg = pr.clone();
        root = root.child(
            h_flex()
                .w_full()
                .px_5()
                .py_3()
                .border_b_1()
                .border_color(theme.border)
                .bg(theme.sidebar)
                .items_start()
                .justify_between()
                .gap_4()
                .child(
                    v_flex()
                        .gap_1()
                        .min_w_0()
                        .flex_1()
                        .child(
                            h_flex()
                                .gap_2()
                                .items_center()
                                .child(
                                    div()
                                        .text_sm()
                                        .font_semibold()
                                        .text_color(theme.primary)
                                        .child(format!("PR #{}", pr.id)),
                                )
                                .child(
                                    div()
                                        .px_2()
                                        .py_0p5()
                                        .rounded(px(4.))
                                        .bg(theme.secondary)
                                        .text_xs()
                                        .child(pr.repository_name.clone()),
                                )
                                .when(
                                    self.is_stale && self.live_state == PrReviewState::Reviewed,
                                    |el| {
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
                                                .child(
                                                    Icon::new(LucideIcon::TriangleAlert)
                                                        .xsmall()
                                                        .text_color(color_amber()),
                                                )
                                                .child("Stale"),
                                        )
                                    },
                                )
                                .when(
                                    !self.is_stale
                                        && self.live_state == PrReviewState::Reviewed
                                        && review.finished_at.is_some(),
                                    |el| {
                                        el.child(
                                            h_flex()
                                                .gap_1()
                                                .items_center()
                                                .px_2()
                                                .py_0p5()
                                                .rounded(px(999.))
                                                .bg(theme.secondary)
                                                .text_xs()
                                                .font_semibold()
                                                .text_color(theme.muted_foreground)
                                                .child(
                                                    Icon::new(LucideIcon::CircleCheck)
                                                        .xsmall()
                                                        .text_color(theme.muted_foreground),
                                                )
                                                .child("Finished"),
                                        )
                                    },
                                )
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(theme.muted_foreground)
                                        .child(format!(
                                            "{} -> {}",
                                            pr.source_branch, pr.target_branch
                                        )),
                                ),
                        )
                        .child(div().text_base().font_semibold().child(pr.title.clone()))
                        .child(
                            div()
                                .text_xs()
                                .text_color(theme.muted_foreground)
                                .child(format!(
                                    "By {} · Reviewed {reviewed_ts} · Commit {short_sha}",
                                    pr.author
                                )),
                        ),
                )
                .child(
                    v_flex()
                        .items_end()
                        .gap_2()
                        .child(
                            div()
                                .px_2()
                                .py_0p5()
                                .rounded(px(999.))
                                .bg(theme.secondary)
                                .text_xs()
                                .text_color(theme.muted_foreground)
                                .child(format_usage_badge(&review.usage)),
                        )
                        .child(
                            h_flex()
                                .gap_1p5()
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
                                                    .icon(
                                                        Icon::new(LucideIcon::ExternalLink)
                                                            .xsmall(),
                                                    )
                                                    .label("Open in Browser")
                                                    .on_click(move |_, _, cx| {
                                                        cx.open_url(&url);
                                                    }),
                                            ),
                                    )
                                })
                                .child(
                                    Button::new("rw-cfg-rereview")
                                        .ghost()
                                        .small()
                                        .icon(Icon::new(LucideIcon::SlidersHorizontal).xsmall())
                                        .label("Configure")
                                        .on_click(move |_, _, cx| {
                                            WindowManager::open_configure_in_popup(
                                                pr_for_cfg.clone(),
                                                true,
                                                cx,
                                            );
                                        }),
                                )
                                .child({
                                    let is_finished =
                                        review.finished_at.is_some() && !self.is_stale;
                                    let finished_disabled = self.is_stale
                                        || self.live_state != PrReviewState::Reviewed
                                        || self.setting_finished;
                                    let tooltip = if self.is_stale {
                                        "Re-review before marking finished"
                                    } else if self.live_state != PrReviewState::Reviewed {
                                        "Wait for re-review to finish"
                                    } else if is_finished {
                                        "Move review back to the Reviewed tab"
                                    } else {
                                        "Mark review as finished, hide from Reviewed tab, and close window"
                                    };
                                    Button::new("rw-finished")
                                        .small()
                                        .when(!is_finished, |b| b.outline())
                                        .when(is_finished, |b| b.ghost())
                                        .disabled(finished_disabled)
                                        .icon(Icon::new(LucideIcon::CircleCheck).xsmall())
                                        .label(if is_finished {
                                            "Unfinish"
                                        } else {
                                            "Finished"
                                        })
                                        .tooltip(tooltip)
                                        .on_click(cx.listener(move |this, _, window, cx| {
                                            this.set_finished(!is_finished, window, cx);
                                        }))
                                })
                                .child(
                                    Button::new("rw-rereview")
                                        .primary()
                                        .small()
                                        .icon(Icon::new(LucideIcon::RotateCcw).xsmall())
                                        .label("Re-review")
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            this.trigger_rereview(window, cx);
                                        })),
                                ),
                        ),
                ),
        );

        let active_critiqued: Vec<&ReviewComment> = review
            .critiqued_comments
            .iter()
            .filter(|c| c.status != Some(ReviewCommentStatus::Rejected))
            .collect();
        let rejected_comments: Vec<&ReviewComment> = review
            .critiqued_comments
            .iter()
            .filter(|c| c.status == Some(ReviewCommentStatus::Rejected))
            .collect();

        let displayed_comments: Vec<&ReviewComment> = match self.mode {
            CommentsMode::Critiqued if review.critic_ran => active_critiqued.clone(),
            _ => review.raw_comments.iter().collect(),
        };

        let e_dismiss = entity.clone();
        let e_expand = entity.clone();
        let e_edit = entity.clone();
        let e_post = entity.clone();

        let edit_pr_key = self.pr_key.clone();
        let edit_commit_sha = review.commit_sha.clone();
        let edit_pr_metadata = pr.clone();
        let edit_backend = self.backend.clone();

        let callbacks = CommentCardCallbacks {
            on_dismiss: Rc::new(move |id, window, cx| {
                e_dismiss.update(cx, |this, cx| this.set_dismissed(id, true, window, cx));
            }),
            on_expand: Rc::new(move |id, window, cx| {
                e_expand.update(cx, |this, cx| this.set_dismissed(id, false, window, cx));
            }),
            on_edit: Rc::new(move |comment, window, cx| {
                let cid = comment.id.clone();
                let e_sub = e_edit.clone();
                let thread_url = edit_pr_metadata.comment_thread_web_url(&comment);
                open_edit_comment_dialog(
                    edit_pr_key.clone(),
                    edit_commit_sha.clone(),
                    &comment,
                    thread_url,
                    edit_backend.clone(),
                    Rc::new(move |edit, window, cx| {
                        e_sub.update(cx, |this, cx| {
                            this.post_comment(cid.clone(), Some(edit), window, cx);
                        });
                    }),
                    window,
                    cx,
                );
            }),
            on_post: Rc::new(move |comment, window, cx| {
                e_post.update(cx, |this, cx| {
                    this.post_comment(comment.id, None, window, cx);
                });
            }),
        };

        let e_rej = entity.clone();
        let e_files = entity;

        root = root.child(
            div().flex_1().min_h_0().w_full().overflow_y_scrollbar().child(
                v_flex()
                    .w_full()
                    .p_5()
                    .gap_4()
                    // Critiqued vs Unvalidated segmented toggle
                    .when(review.critic_ran, |el| {
                        el.child(
                            h_flex()
                                .w_full()
                                .items_center()
                                .justify_between()
                                .child(
                                    h_flex()
                                        .p_1()
                                        .gap_1()
                                        .rounded(theme.radius)
                                        .bg(theme.secondary)
                                        .child(
                                            Button::new("mode-critiqued")
                                                .small()
                                                .when(self.mode == CommentsMode::Critiqued, |b| {
                                                    b.primary()
                                                })
                                                .when(self.mode != CommentsMode::Critiqued, |b| {
                                                    b.ghost()
                                                })
                                                .icon(Icon::new(LucideIcon::UserCheck).xsmall())
                                                .label(format!(
                                                    "Critiqued ({})",
                                                    active_critiqued.len()
                                                ))
                                                .on_click(cx.listener(|this, _, _, cx| {
                                                    this.mode = CommentsMode::Critiqued;
                                                    cx.notify();
                                                })),
                                        )
                                        .child(
                                            Button::new("mode-unvalidated")
                                                .small()
                                                .when(
                                                    self.mode == CommentsMode::Unvalidated,
                                                    |b| b.primary(),
                                                )
                                                .when(
                                                    self.mode != CommentsMode::Unvalidated,
                                                    |b| b.ghost(),
                                                )
                                                .icon(Icon::new(LucideIcon::List).xsmall())
                                                .label(format!(
                                                    "Unvalidated ({})",
                                                    review.raw_comments.len()
                                                ))
                                                .on_click(cx.listener(|this, _, _, cx| {
                                                    this.mode = CommentsMode::Unvalidated;
                                                    cx.notify();
                                                })),
                                        ),
                                ),
                        )
                    })
                    // Active Comment Cards
                    .when(displayed_comments.is_empty(), |el| {
                        el.child(
                            div()
                                .w_full()
                                .py_8()
                                .text_center()
                                .text_sm()
                                .text_color(theme.muted_foreground)
                                .child("No review comments in this view."),
                        )
                    })
                    .children(displayed_comments.into_iter().map(|comment| {
                        let rev = self.comment_revisions.get(&comment.id).copied().unwrap_or(0);
                        let is_collapsed = self.collapsed_comments.contains(&comment.id);
                        let is_dismissed = review.dismissed_ids.contains(&comment.id);
                        let is_posting = self.posting_comment_ids.contains(&comment.id);
                        let thread_url = pr.comment_thread_web_url(comment);
                        render_comment_card(
                            comment,
                            thread_url,
                            rev,
                            is_collapsed,
                            is_dismissed,
                            is_posting,
                            &callbacks,
                            window,
                            cx,
                        )
                    }))
                    // Rejected Comments section
                    .when(
                        self.mode == CommentsMode::Critiqued && !rejected_comments.is_empty(),
                        |el| {
                            el.child(render_rejected_comments_section(
                                &rejected_comments,
                                &self.expanded_rejected,
                                Rc::new(move |id, _, cx| {
                                    e_rej.update(cx, |this, cx| {
                                        if !this.expanded_rejected.remove(&id) {
                                            this.expanded_rejected.insert(id);
                                        }
                                        cx.notify();
                                    });
                                }),
                                cx,
                            ))
                        },
                    )
                    // Collapsible Changed Files panel
                    .child(render_changed_files_panel(
                        &review.diff_files,
                        self.changed_files_expanded,
                        Rc::new(move |_, cx| {
                            e_files.update(cx, |this, cx| {
                                this.changed_files_expanded = !this.changed_files_expanded;
                                cx.notify();
                            });
                        }),
                        cx,
                    )),
            ),
        );

        root.into_any_element()
    }
}

fn format_usage_badge(usage: &CopilotUsage) -> String {
    let cache_pct = if usage.input_tokens == 0 {
        0
    } else {
        ((usage.cache_read_tokens as f64 / usage.input_tokens as f64) * 100.0)
            .clamp(0.0, 100.0)
            .round() as u64
    };
    format!(
        "{} in / {} out tok · {}% from cache",
        usage.input_tokens, usage.output_tokens, cache_pct
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn format_usage_badge_displays_cache_percentage() {
        let usage = CopilotUsage {
            input_tokens: 24_810,
            output_tokens: 3_190,
            cache_read_tokens: 12_400,
            cost: 0.068,
            ..Default::default()
        };
        assert_eq!(
            format_usage_badge(&usage),
            "24810 in / 3190 out tok · 50% from cache"
        );
    }

    #[test]
    fn format_usage_badge_handles_zero_input_and_clamps() {
        let zero_usage = CopilotUsage::default();
        assert_eq!(
            format_usage_badge(&zero_usage),
            "0 in / 0 out tok · 0% from cache"
        );

        let over_usage = CopilotUsage {
            input_tokens: 100,
            output_tokens: 25,
            cache_read_tokens: 150,
            ..Default::default()
        };
        assert_eq!(
            format_usage_badge(&over_usage),
            "100 in / 25 out tok · 100% from cache"
        );
    }
}
