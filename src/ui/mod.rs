pub mod components;
pub mod onboarding_wizard;
pub mod popup;
pub mod review_window;
pub mod settings_window;
pub mod theme;
pub mod tray;
pub mod window_manager;

pub(crate) fn worktree_dir_placeholder() -> &'static str {
    if cfg!(target_os = "windows") {
        r"C:\stitch-worktrees"
    } else {
        "/tmp/stitch-worktrees"
    }
}

pub(crate) fn repos_root_placeholder() -> &'static str {
    if cfg!(target_os = "windows") {
        r"C:\Users\dev\repos"
    } else if cfg!(target_os = "macos") {
        "/Users/dev/repos"
    } else {
        "/home/dev/repos"
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn placeholders_match_target_platform_separator() {
        let wt = worktree_dir_placeholder();
        let root = repos_root_placeholder();
        if cfg!(target_os = "windows") {
            assert!(wt.contains('\\'));
            assert!(root.contains('\\'));
            assert!(!wt.contains('/'));
            assert!(!root.contains('/'));
        } else {
            assert!(wt.starts_with('/'));
            assert!(root.starts_with('/'));
            assert!(!wt.contains('\\'));
            assert!(!root.contains('\\'));
        }
    }
}
