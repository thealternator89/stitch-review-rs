pub const APP_VERSION: &str = env!("STITCH_APP_VERSION");

pub const KEYCHAIN_SERVICE: &str = "stitch-review-rs";
pub const STITCH_KEYCHAIN_SERVICE: &str = "stitch-rs";

pub const KEYCHAIN_GITHUB_OAUTH_TOKEN: &str = "github_oauth_token";
pub const KEYCHAIN_AZURE_PAT: &str = "azure_pat";
pub const KEYCHAIN_GITHUB_TOKEN: &str = "github_token";
pub const KEYCHAIN_CONFLUENCE_TOKEN: &str = "confluence_token";

pub const PR_COMMENT_ATTRIBUTION_GENERATED: &str = "> Generated with Stitch<sup>[^](https://github.com/thealternator89/stitch/#readme)</sup> and GitHub Copilot<sup>[^](https://github.com/features/copilot)</sup>.";
pub const PR_COMMENT_ATTRIBUTION_ASSISTED: &str = "> Assisted by Stitch<sup>[^](https://github.com/thealternator89/stitch/#readme)</sup> and GitHub Copilot<sup>[^](https://github.com/features/copilot)</sup>.";

pub fn format_pr_comment_with_attribution(body: &str, edited: bool) -> String {
    let attribution = if edited {
        PR_COMMENT_ATTRIBUTION_ASSISTED
    } else {
        PR_COMMENT_ATTRIBUTION_GENERATED
    };
    format!("{}\n\n{}", body.trim_end(), attribution)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn attribution_footer_formats_generated_and_assisted() {
        let generated = format_pr_comment_with_attribution("Please handle null.\n", false);
        assert!(generated.starts_with("Please handle null.\n\n> Generated with Stitch"));
        assert!(generated.contains("GitHub Copilot"));

        let assisted = format_pr_comment_with_attribution("Updated comment", true);
        assert!(assisted.starts_with("Updated comment\n\n> Assisted by Stitch"));
        assert!(assisted.contains("GitHub Copilot"));
    }
}
