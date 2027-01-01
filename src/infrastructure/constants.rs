pub const APP_VERSION: &str = env!("STITCH_APP_VERSION");
pub const UPDATE_MANIFEST_URL: &str =
    "https://github.com/thealternator89/stitch-review-rs/releases/latest/download/update-manifest.json";

#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
pub const APP_DISPLAY_NAME: &str = "Stitch Review";
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
pub const WINDOWS_APP_USER_MODEL_ID: &str = "nz.thealternator.StitchReview";
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
pub const WINDOWS_RUNNING_EVENT_NAME: &str = "Local\\nz.thealternator.StitchReview.Running";
pub const RUNNING_LOCK_FILE_NAME: &str = "running.lock";

pub const KEYCHAIN_SERVICE: &str = "stitch-review-rs";
pub const STITCH_KEYCHAIN_SERVICE: &str = "stitch-rs";

pub const KEYCHAIN_GITHUB_OAUTH_TOKEN: &str = "github_oauth_token";
pub const KEYCHAIN_AZURE_PAT: &str = "azure_pat";
pub const KEYCHAIN_GITHUB_TOKEN: &str = "github_token";
pub const KEYCHAIN_CONFLUENCE_TOKEN: &str = "confluence_token";

use crate::domain::CommentAttribution;

pub const PR_COMMENT_ATTRIBUTION_GENERATED: &str = "> Generated with Stitch Review<sup>[^](https://www.thealternator.nz/stitch-review)</sup> and GitHub Copilot<sup>[^](https://github.com/features/copilot)</sup>.";
pub const PR_COMMENT_ATTRIBUTION_ASSISTED: &str = "> Assisted by Stitch Review<sup>[^](https://www.thealternator.nz/stitch-review)</sup> and GitHub Copilot<sup>[^](https://github.com/features/copilot)</sup>.";

pub fn format_pr_comment_body(body: &str, attribution: CommentAttribution) -> String {
    let trimmed = body.trim_end();
    match attribution {
        CommentAttribution::None => trimmed.to_string(),
        CommentAttribution::Generated => {
            format!("{trimmed}\n\n{PR_COMMENT_ATTRIBUTION_GENERATED}")
        }
        CommentAttribution::Assisted => {
            format!("{trimmed}\n\n{PR_COMMENT_ATTRIBUTION_ASSISTED}")
        }
    }
}

#[allow(dead_code)]
pub fn format_pr_comment_with_attribution(body: &str, edited: bool) -> String {
    let attribution = if edited {
        CommentAttribution::Assisted
    } else {
        CommentAttribution::Generated
    };
    format_pr_comment_body(body, attribution)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn attribution_footer_formats_none_generated_and_assisted() {
        let manual = format_pr_comment_body("Human comment.\n", CommentAttribution::None);
        assert_eq!(manual, "Human comment.");
        assert!(!manual.contains("Stitch Review"));
        assert!(!manual.contains("GitHub Copilot"));

        let generated = format_pr_comment_body("Please handle null.\n", CommentAttribution::Generated);
        assert!(generated.starts_with("Please handle null.\n\n> Generated with Stitch Review"));
        assert!(generated.contains("https://www.thealternator.nz/stitch-review"));
        assert!(generated.contains("GitHub Copilot"));

        let assisted = format_pr_comment_body("Updated comment", CommentAttribution::Assisted);
        assert!(assisted.starts_with("Updated comment\n\n> Assisted by Stitch Review"));
        assert!(assisted.contains("https://www.thealternator.nz/stitch-review"));
        assert!(assisted.contains("GitHub Copilot"));

        assert_eq!(
            format_pr_comment_with_attribution("Same text", false),
            format_pr_comment_body("Same text", CommentAttribution::Generated)
        );
        assert_eq!(
            format_pr_comment_with_attribution("Same text", true),
            format_pr_comment_body("Same text", CommentAttribution::Assisted)
        );
    }
}
