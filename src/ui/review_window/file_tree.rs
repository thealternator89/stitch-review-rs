use std::collections::{BTreeMap, HashMap, HashSet};
use std::rc::Rc;

use gpui_kit::assets::IconName as LucideIcon;
use gpui_kit::component::input::{Input, InputState};
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::{ActiveTheme as _, Icon, Sizable as _, StyledExt as _, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, App, ElementId, Entity, InteractiveElement as _, IntoElement, ParentElement as _,
    StatefulInteractiveElement as _, Styled as _, Window, div, px,
};

use crate::domain::{FileReviewStatus, PrChangedFile, PrDiffStatus};
use crate::ui::theme::{
    color_amber, color_amber_surface, color_blue, color_blue_surface, color_green, color_purple,
    color_purple_surface, color_red,
};

#[derive(Debug, Clone, Default)]
pub struct FileIndicators {
    pub pending_drafts: usize,
    pub agent_notes: usize,
    pub flags: usize,
    pub unresolved_threads: usize,
    pub status: Option<FileReviewStatus>,
}

enum TreeNode {
    Dir {
        name: String,
        full_path: String,
        children: Vec<TreeNode>,
    },
    File {
        name: String,
        file: PrChangedFile,
    },
}

struct DirBuilder {
    dirs: BTreeMap<String, DirBuilder>,
    files: Vec<(String, PrChangedFile)>,
}

impl DirBuilder {
    fn new() -> Self {
        Self {
            dirs: BTreeMap::new(),
            files: Vec::new(),
        }
    }

    fn insert(&mut self, parts: &[&str], file: PrChangedFile) {
        if parts.len() <= 1 {
            let name = parts.first().copied().unwrap_or(&file.path).to_string();
            self.files.push((name, file));
        } else {
            self.dirs
                .entry(parts[0].to_string())
                .or_insert_with(DirBuilder::new)
                .insert(&parts[1..], file);
        }
    }

    fn into_nodes(self, prefix: &str) -> Vec<TreeNode> {
        let mut nodes = Vec::new();
        for (dir_name, sub) in self.dirs {
            let mut full = if prefix.is_empty() {
                dir_name.clone()
            } else {
                format!("{prefix}/{dir_name}")
            };
            let mut compacted_name = dir_name;
            let mut cur = sub;
            // Compact single-child directory chains (e.g. src/api/middleware)
            while cur.dirs.len() == 1 && cur.files.is_empty() {
                let (next_name, next_sub) = cur.dirs.into_iter().next().unwrap();
                compacted_name = format!("{compacted_name}/{next_name}");
                full = format!("{full}/{next_name}");
                cur = next_sub;
            }
            nodes.push(TreeNode::Dir {
                name: compacted_name,
                full_path: full.clone(),
                children: cur.into_nodes(&full),
            });
        }
        let mut files = self.files;
        files.sort_by_key(|a| a.0.to_ascii_lowercase());
        for (name, file) in files {
            nodes.push(TreeNode::File { name, file });
        }
        nodes
    }
}

fn build_file_tree(files: &[PrChangedFile], filter: &str) -> Vec<TreeNode> {
    let q = filter.trim().to_ascii_lowercase();
    let mut root = DirBuilder::new();
    for file in files {
        if !q.is_empty() && !file.path.to_ascii_lowercase().contains(&q) {
            continue;
        }
        let parts: Vec<&str> = file.path.split('/').filter(|s| !s.is_empty()).collect();
        root.insert(&parts, file.clone());
    }
    root.into_nodes("")
}

#[allow(clippy::type_complexity)]
pub struct FileTreeCallbacks {
    pub on_select_overview: Rc<dyn Fn(&mut Window, &mut App)>,
    pub on_select_file: Rc<dyn Fn(String, &mut Window, &mut App)>,
    pub on_toggle_dir: Rc<dyn Fn(String, &mut Window, &mut App)>,
}

#[allow(clippy::too_many_arguments)]
pub fn render_file_tree_sidebar(
    search_input: &Entity<InputState>,
    search_query: &str,
    files: &[PrChangedFile],
    selected_file: Option<&str>,
    collapsed_dirs: &HashSet<String>,
    indicators: &HashMap<String, FileIndicators>,
    general_pending_drafts: usize,
    general_agent_notes: usize,
    general_unresolved_threads: usize,
    loading_overview: bool,
    callbacks: &FileTreeCallbacks,
    _window: &mut Window,
    cx: &mut App,
) -> AnyElement {
    let theme = cx.theme().clone();
    let nodes = build_file_tree(files, search_query);
    let is_overview_selected = selected_file.is_none();
    let on_overview = callbacks.on_select_overview.clone();

    let finished_count = files
        .iter()
        .filter(|f| {
            indicators
                .get(&f.path)
                .is_some_and(|i| i.status == Some(FileReviewStatus::Finished))
        })
        .count();

    let mut tree_items: Vec<AnyElement> = Vec::new();
    flatten_tree_nodes(
        &nodes,
        0,
        selected_file,
        collapsed_dirs,
        indicators,
        callbacks,
        cx,
        &mut tree_items,
    );

    v_flex()
        .size_full()
        .bg(theme.sidebar)
        .border_r_1()
        .border_color(theme.border)
        // Search input
        .child(
            div()
                .p_2()
                .border_b_1()
                .border_color(theme.border)
                .child(
                    Input::new(search_input)
                        .small()
                        .cleanable(true)
                        .prefix(
                            Icon::new(LucideIcon::Search)
                                .xsmall()
                                .text_color(theme.muted_foreground),
                        ),
                ),
        )
        // Pinned Overview item
        .child(
            div().px_2().pt_2().pb_1().child(
                h_flex()
                    .id("mc-sidebar-overview")
                    .w_full()
                    .px_2()
                    .py_1p5()
                    .gap_2()
                    .items_center()
                    .justify_between()
                    .rounded(theme.radius)
                    .cursor_pointer()
                    .when(is_overview_selected, |el| el.bg(theme.secondary))
                    .when(!is_overview_selected, |el| {
                        el.hover(|s| s.bg(theme.secondary_hover))
                    })
                    .on_click(move |_, window, cx| {
                        on_overview(window, cx);
                    })
                    .child(
                        h_flex()
                            .gap_1p5()
                            .items_center()
                            .min_w_0()
                            .flex_1()
                            .child(
                                Icon::new(LucideIcon::GitPullRequest)
                                    .xsmall()
                                    .text_color(if is_overview_selected {
                                        theme.primary
                                    } else {
                                        theme.muted_foreground
                                    }),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .font_semibold()
                                    .text_color(theme.foreground)
                                    .truncate()
                                    .child("Overview"),
                            ),
                    )
                    .child(
                        h_flex()
                            .gap_1()
                            .items_center()
                            .flex_shrink_0()
                            .when(general_unresolved_threads > 0, |el| {
                                el.child(
                                    h_flex()
                                        .gap_0p5()
                                        .items_center()
                                        .text_xs()
                                        .text_color(color_blue())
                                        .child(Icon::new(LucideIcon::MessageSquare).xsmall())
                                        .child(format!("{general_unresolved_threads}")),
                                )
                            })
                            .when(general_agent_notes > 0, |el| {
                                el.child(
                                    h_flex()
                                        .gap_0p5()
                                        .items_center()
                                        .px_1p5()
                                        .py_0p5()
                                        .rounded(px(999.))
                                        .bg(color_purple_surface())
                                        .text_xs()
                                        .font_semibold()
                                        .text_color(color_purple())
                                        .child(Icon::new(LucideIcon::Sparkles).xsmall())
                                        .child(format!("{general_agent_notes}")),
                                )
                            })
                            .when(general_pending_drafts > 0, |el| {
                                el.child(
                                    div()
                                        .px_1p5()
                                        .py_0p5()
                                        .rounded(px(999.))
                                        .bg(color_blue_surface())
                                        .text_xs()
                                        .font_semibold()
                                        .text_color(color_blue())
                                        .child(format!("{general_pending_drafts}")),
                                )
                            }),
                    ),
            ),
        )
        // Files header summary
        .child(
            h_flex()
                .w_full()
                .px_3()
                .py_1()
                .items_center()
                .justify_between()
                .child(
                    div()
                        .text_xs()
                        .font_semibold()
                        .text_color(theme.muted_foreground)
                        .child(format!("FILES ({})", files.len())),
                )
                .when(!files.is_empty(), |el| {
                    el.child(
                        div()
                            .text_xs()
                            .text_color(if finished_count == files.len() {
                                color_green()
                            } else {
                                theme.muted_foreground
                            })
                            .child(format!("{finished_count}/{} done", files.len())),
                    )
                }),
        )
        // Scrollable tree
        .child(
            div()
                .flex_1()
                .min_h_0()
                .w_full()
                .overflow_y_scrollbar()
                .child(
                    v_flex()
                        .w_full()
                        .px_1p5()
                        .pb_3()
                        .gap_0p5()
                        .when(loading_overview && files.is_empty(), |el| {
                            el.child(
                                div()
                                    .px_2()
                                    .py_3()
                                    .text_xs()
                                    .text_color(theme.muted_foreground)
                                    .child("Loading changed files..."),
                            )
                        })
                        .when(!loading_overview && tree_items.is_empty(), |el| {
                            el.child(
                                div()
                                    .px_2()
                                    .py_3()
                                    .text_xs()
                                    .text_color(theme.muted_foreground)
                                    .child(if search_query.trim().is_empty() {
                                        "No changed files."
                                    } else {
                                        "No files match filter."
                                    }),
                            )
                        })
                        .children(tree_items),
                ),
        )
        .into_any_element()
}

#[allow(clippy::too_many_arguments)]
fn flatten_tree_nodes(
    nodes: &[TreeNode],
    depth: usize,
    selected_file: Option<&str>,
    collapsed_dirs: &HashSet<String>,
    indicators: &HashMap<String, FileIndicators>,
    callbacks: &FileTreeCallbacks,
    cx: &App,
    out: &mut Vec<AnyElement>,
) {
    let theme = cx.theme();
    let indent_px = (depth as f32) * 12.0 + 6.0;

    for node in nodes {
        match node {
            TreeNode::Dir {
                name,
                full_path,
                children,
            } => {
                let is_collapsed = collapsed_dirs.contains(full_path);
                let on_toggle = callbacks.on_toggle_dir.clone();
                let dir_path = full_path.clone();

                out.push(
                    h_flex()
                        .id(ElementId::Name(format!("mc-dir-{full_path}").into()))
                        .w_full()
                        .pl(px(indent_px))
                        .pr_2()
                        .py_1()
                        .gap_1p5()
                        .items_center()
                        .rounded(theme.radius)
                        .cursor_pointer()
                        .hover(|s| s.bg(theme.secondary_hover))
                        .on_click(move |_, window, cx| {
                            on_toggle(dir_path.clone(), window, cx);
                        })
                        .child(
                            Icon::new(if is_collapsed {
                                LucideIcon::ChevronRight
                            } else {
                                LucideIcon::ChevronDown
                            })
                            .xsmall()
                            .text_color(theme.muted_foreground),
                        )
                        .child(
                            Icon::new(if is_collapsed {
                                LucideIcon::Folder
                            } else {
                                LucideIcon::FolderOpen
                            })
                            .xsmall()
                            .text_color(theme.muted_foreground),
                        )
                        .child(
                            div()
                                .text_xs()
                                .text_color(theme.muted_foreground)
                                .truncate()
                                .flex_1()
                                .min_w_0()
                                .child(name.clone()),
                        )
                        .into_any_element(),
                );

                if !is_collapsed {
                    flatten_tree_nodes(
                        children,
                        depth + 1,
                        selected_file,
                        collapsed_dirs,
                        indicators,
                        callbacks,
                        cx,
                        out,
                    );
                }
            }
            TreeNode::File { name, file } => {
                let is_selected = selected_file == Some(file.path.as_str());
                let ind = indicators.get(&file.path).cloned().unwrap_or_default();
                let is_finished = ind.status == Some(FileReviewStatus::Finished);
                let is_stale = ind.status == Some(FileReviewStatus::Stale);
                let (status_letter, status_color) = status_badge(file.status, theme.muted_foreground);

                let on_select = callbacks.on_select_file.clone();
                let file_path = file.path.clone();

                out.push(
                    h_flex()
                        .id(ElementId::Name(format!("mc-file-{}", file.path).into()))
                        .w_full()
                        .pl(px(indent_px))
                        .pr_1p5()
                        .py_1()
                        .gap_1p5()
                        .items_center()
                        .justify_between()
                        .rounded(theme.radius)
                        .cursor_pointer()
                        .when(is_selected, |el| el.bg(theme.secondary))
                        .when(!is_selected, |el| el.hover(|s| s.bg(theme.secondary_hover)))
                        .when(is_finished && !is_selected, |el| el.opacity(0.62))
                        .on_click(move |_, window, cx| {
                            on_select(file_path.clone(), window, cx);
                        })
                        .child(
                            h_flex()
                                .gap_1p5()
                                .items_center()
                                .flex_1()
                                .min_w_0()
                                .child(
                                    div()
                                        .w(px(12.))
                                        .flex_shrink_0()
                                        .text_xs()
                                        .font_semibold()
                                        .text_color(status_color)
                                        .child(status_letter),
                                )
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(if is_selected {
                                            theme.foreground
                                        } else if is_finished {
                                            theme.muted_foreground
                                        } else {
                                            theme.foreground
                                        })
                                        .truncate()
                                        .flex_1()
                                        .min_w_0()
                                        .child(name.clone()),
                                ),
                        )
                        .child(
                            h_flex()
                                .gap_1()
                                .items_center()
                                .flex_shrink_0()
                                .when(ind.agent_notes > 0, |el| {
                                    el.child(
                                        h_flex()
                                            .gap_0p5()
                                            .items_center()
                                            .px_1()
                                            .py_0p5()
                                            .rounded(px(999.))
                                            .bg(color_purple_surface())
                                            .text_xs()
                                            .font_semibold()
                                            .text_color(color_purple())
                                            .child(Icon::new(LucideIcon::Sparkles).xsmall())
                                            .when(ind.agent_notes > 1, |e| {
                                                e.child(format!("{}", ind.agent_notes))
                                            }),
                                    )
                                })
                                .when(ind.flags > 0, |el| {
                                    el.child(
                                        h_flex()
                                            .gap_0p5()
                                            .items_center()
                                            .text_xs()
                                            .text_color(color_amber())
                                            .child(Icon::new(LucideIcon::Flag).xsmall())
                                            .when(ind.flags > 1, |e| {
                                                e.child(format!("{}", ind.flags))
                                            }),
                                    )
                                })
                                .when(ind.unresolved_threads > 0, |el| {
                                    el.child(
                                        h_flex()
                                            .gap_0p5()
                                            .items_center()
                                            .text_xs()
                                            .text_color(theme.muted_foreground)
                                            .child(Icon::new(LucideIcon::MessageSquare).xsmall())
                                            .child(format!("{}", ind.unresolved_threads)),
                                    )
                                })
                                .when(ind.pending_drafts > 0, |el| {
                                    el.child(
                                        div()
                                            .px_1p5()
                                            .py_0p5()
                                            .rounded(px(999.))
                                            .bg(color_blue_surface())
                                            .text_xs()
                                            .font_semibold()
                                            .text_color(color_blue())
                                            .child(format!("{}", ind.pending_drafts)),
                                    )
                                })
                                .when(is_stale, |el| {
                                    el.child(
                                        div()
                                            .px_1()
                                            .py_0p5()
                                            .rounded(px(4.))
                                            .bg(color_amber_surface())
                                            .text_xs()
                                            .font_semibold()
                                            .text_color(color_amber())
                                            .child("Changed"),
                                    )
                                })
                                .when(is_finished && !is_stale, |el| {
                                    el.child(
                                        Icon::new(LucideIcon::CircleCheck)
                                            .xsmall()
                                            .text_color(color_green()),
                                    )
                                }),
                        )
                        .into_any_element(),
                );
            }
        }
    }
}

fn status_badge(status: PrDiffStatus, fallback: gpui_kit::Hsla) -> (&'static str, gpui_kit::Hsla) {
    match status {
        PrDiffStatus::Added => ("A", color_green()),
        PrDiffStatus::Deleted => ("D", color_red()),
        PrDiffStatus::Modified => ("M", color_amber()),
        PrDiffStatus::Renamed => ("R", color_blue()),
        PrDiffStatus::TypeChanged => ("T", color_blue()),
        PrDiffStatus::Unknown => ("•", fallback),
    }
}
