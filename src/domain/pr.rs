use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use url::Url;

use crate::domain::{ExistingPrCommentThread, ReviewComment, ReviewCommentType};

/// Search filter for active remote PR tabs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum PrSearchType {
    Assigned,
    Created,
    All,
}

/// All tabs in the Toolbox Tray Popup.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum PrTab {
    Active,
    Assigned,
    Created,
    All,
    Reviewed,
}

impl PrTab {
    pub const ALL: [PrTab; 5] = [
        PrTab::Active,
        PrTab::Assigned,
        PrTab::Created,
        PrTab::All,
        PrTab::Reviewed,
    ];

    pub fn label(self) -> &'static str {
        match self {
            PrTab::Active => "Active",
            PrTab::Assigned => "Assigned",
            PrTab::Created => "Created",
            PrTab::All => "All",
            PrTab::Reviewed => "Reviewed",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PrHostType {
    #[default]
    Azure,
    GitHub,
}

impl PrHostType {
    pub fn label(self) -> &'static str {
        match self {
            PrHostType::Azure => "Azure DevOps",
            PrHostType::GitHub => "GitHub",
        }
    }
}

/// Canonical unique identifier for a PR across tabs, SQLite history, open windows, and the queue.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PrKey {
    pub host_type: PrHostType,
    pub repository_name: String,
    pub pr_id: String,
}

impl PrKey {
    pub fn new(
        host_type: PrHostType,
        repository_name: impl AsRef<str>,
        pr_id: impl AsRef<str>,
    ) -> Self {
        Self {
            host_type,
            repository_name: repository_name.as_ref().trim().to_ascii_lowercase(),
            pr_id: pr_id.as_ref().trim().to_string(),
        }
    }

    pub fn from_metadata(pr: &PrMetadata) -> Self {
        Self::new(pr.host_type, &pr.repository_name, &pr.id)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedPrUrl {
    pub org: String,
    pub project: String,
    pub repo_name: String,
    pub pr_number: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedRemoteUrl {
    pub org: String,
    pub project: String,
    pub repo_name: String,
}

/// Parses an Azure DevOps or GitHub PR URL from user input.
pub fn parse_any_pr_url(input: &str) -> Option<(PrHostType, ParsedPrUrl)> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return None;
    }
    let url = Url::parse(trimmed).ok()?;
    let host = url.host_str()?.to_ascii_lowercase();
    let segments: Vec<&str> = url
        .path_segments()?
        .filter(|s| !s.is_empty())
        .collect();

    if host == "github.com" || host.ends_with(".github.com") {
        // https://github.com/{owner}/{repo}/pull/{number}
        if segments.len() >= 4 && segments[2].eq_ignore_ascii_case("pull") {
            let pr_number = segments[3].parse::<u64>().ok()?;
            return Some((
                PrHostType::GitHub,
                ParsedPrUrl {
                    org: segments[0].to_string(),
                    project: String::new(),
                    repo_name: segments[1].to_string(),
                    pr_number,
                },
            ));
        }
        return None;
    }

    if host == "dev.azure.com" {
        // https://dev.azure.com/{org}/{project}/_git/{repo}/pullrequest/{number}
        if segments.len() >= 6
            && segments[2].eq_ignore_ascii_case("_git")
            && segments[4].eq_ignore_ascii_case("pullrequest")
        {
            let pr_number = segments[5].parse::<u64>().ok()?;
            return Some((
                PrHostType::Azure,
                ParsedPrUrl {
                    org: segments[0].to_string(),
                    project: segments[1].to_string(),
                    repo_name: segments[3].to_string(),
                    pr_number,
                },
            ));
        }
        return None;
    }

    if let Some(org) = host.strip_suffix(".visualstudio.com") {
        // https://{org}.visualstudio.com[/DefaultCollection]/{project}/_git/{repo}/pullrequest/{number}
        let offset = usize::from(
            segments
                .first()
                .is_some_and(|s| s.eq_ignore_ascii_case("DefaultCollection")),
        );
        if segments.len() >= offset + 5
            && segments[offset + 1].eq_ignore_ascii_case("_git")
            && segments[offset + 3].eq_ignore_ascii_case("pullrequest")
        {
            let pr_number = segments[offset + 4].parse::<u64>().ok()?;
            return Some((
                PrHostType::Azure,
                ParsedPrUrl {
                    org: org.to_string(),
                    project: segments[offset].to_string(),
                    repo_name: segments[offset + 2].to_string(),
                    pr_number,
                },
            ));
        }
    }

    None
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PrMetadata {
    pub id: String,
    pub title: String,
    pub description: String,
    pub source_branch: String,
    pub target_branch: String,
    pub author: String,
    pub author_unique_name: String,
    pub repository_name: String,
    pub repository_id: Option<String>,
    pub host_type: PrHostType,
    pub url: Option<String>,
    #[serde(default)]
    pub head_commit_sha: Option<String>,
    #[serde(default)]
    pub merge_commit_sha: Option<String>,
}

impl PrMetadata {
    /// Returns the PR's web URL if it is a valid `http` or `https` URL.
    pub fn web_url(&self) -> Option<&str> {
        let trimmed = self.url.as_deref()?.trim();
        let parsed = Url::parse(trimmed).ok()?;
        matches!(parsed.scheme(), "http" | "https").then_some(trimmed)
    }

    /// Builds a direct web URL pointing to an existing comment thread on this PR.
    pub fn thread_web_url(
        &self,
        thread_id: u64,
        comment_type: ReviewCommentType,
    ) -> Option<String> {
        if thread_id == 0 {
            return None;
        }
        let base = self.web_url()?;
        let mut parsed = Url::parse(base).ok()?;

        let trimmed_path = parsed.path().trim_end_matches('/').to_string();
        if !trimmed_path.is_empty() && trimmed_path != parsed.path() {
            parsed.set_path(&trimmed_path);
        }

        match self.host_type {
            PrHostType::Azure => {
                parsed.set_query(None);
                parsed.set_fragment(None);
                parsed
                    .query_pairs_mut()
                    .append_pair("discussionId", &thread_id.to_string());
                Some(parsed.into())
            }
            PrHostType::GitHub => {
                let normalized_path = parsed.path_segments().and_then(|segs| {
                    let parts: Vec<&str> = segs.filter(|s| !s.is_empty()).collect();
                    if parts.len() > 4
                        && parts[2].eq_ignore_ascii_case("pull")
                        && parts[3].parse::<u64>().is_ok()
                    {
                        Some(format!(
                            "/{}/{}/{}/{}",
                            parts[0], parts[1], parts[2], parts[3]
                        ))
                    } else {
                        None
                    }
                });
                if let Some(path) = normalized_path {
                    parsed.set_path(&path);
                }
                parsed.set_query(None);
                let fragment = match comment_type {
                    ReviewCommentType::Line | ReviewCommentType::File => {
                        format!("discussion_r{thread_id}")
                    }
                    ReviewCommentType::General => format!("issuecomment-{thread_id}"),
                };
                parsed.set_fragment(Some(&fragment));
                Some(parsed.into())
            }
        }
    }

    /// Builds a direct web URL for a review comment that replies to an existing thread.
    pub fn comment_thread_web_url(&self, comment: &ReviewComment) -> Option<String> {
        let thread_id = comment.thread_id.filter(|&id| id > 0)?;
        self.thread_web_url(thread_id, comment.comment_type)
    }
}

/// Author key used for remembering author -> persona mappings.
pub fn pr_author_key(pr: &PrMetadata) -> String {
    let unique = pr.author_unique_name.trim();
    if !unique.is_empty() {
        unique.to_string()
    } else {
        pr.author.trim().to_string()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PrDiffStatus {
    Added,
    Deleted,
    Modified,
    Renamed,
    TypeChanged,
    #[default]
    Unknown,
}

impl PrDiffStatus {
    pub fn label(self) -> &'static str {
        match self {
            PrDiffStatus::Added => "added",
            PrDiffStatus::Deleted => "deleted",
            PrDiffStatus::Modified => "modified",
            PrDiffStatus::Renamed => "renamed",
            PrDiffStatus::TypeChanged => "type_changed",
            PrDiffStatus::Unknown => "unknown",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum PrVoteAction {
    Approve,
    ApproveWithSuggestions,
    WaitForAuthor,
    Reject,
    RequestChanges,
    Comment,
}

impl PrVoteAction {
    pub fn label(self) -> &'static str {
        match self {
            PrVoteAction::Approve => "Approve",
            PrVoteAction::ApproveWithSuggestions => "Approve with suggestions",
            PrVoteAction::WaitForAuthor => "Wait for author",
            PrVoteAction::Reject => "Reject",
            PrVoteAction::RequestChanges => "Request changes",
            PrVoteAction::Comment => "Comment",
        }
    }

    pub fn requires_summary(self, host: PrHostType) -> bool {
        match host {
            PrHostType::GitHub => matches!(
                self,
                PrVoteAction::RequestChanges | PrVoteAction::Comment
            ),
            PrHostType::Azure => false,
        }
    }

    pub fn supports_summary_popover(self, host: PrHostType) -> bool {
        match host {
            PrHostType::Azure => matches!(
                self,
                PrVoteAction::WaitForAuthor | PrVoteAction::Reject
            ),
            PrHostType::GitHub => matches!(
                self,
                PrVoteAction::RequestChanges | PrVoteAction::Comment
            ),
        }
    }

    pub fn secondary_actions_for_host(host: PrHostType) -> &'static [PrVoteAction] {
        match host {
            PrHostType::Azure => &[
                PrVoteAction::ApproveWithSuggestions,
                PrVoteAction::WaitForAuthor,
                PrVoteAction::Reject,
            ],
            PrHostType::GitHub => &[PrVoteAction::RequestChanges, PrVoteAction::Comment],
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PrReviewer {
    pub display_name: String,
    pub unique_name: String,
    pub vote_label: String,
    pub is_approved: bool,
    pub is_rejected: bool,
    pub is_required: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PrChangedFile {
    pub path: String,
    pub previous_path: Option<String>,
    pub status: PrDiffStatus,
    pub additions: Option<usize>,
    pub deletions: Option<usize>,
    pub fingerprint: Option<String>,
    pub patch: Option<String>,
    #[serde(default)]
    pub is_binary: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PrFileDiffContent {
    pub path: String,
    pub fingerprint: Option<String>,
    pub unified_patch: String,
    pub is_binary: bool,
    pub modified_lines: Vec<String>,
    pub original_lines: Vec<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PrOverviewData {
    pub metadata: PrMetadata,
    pub base_commit_sha: Option<String>,
    pub head_commit_sha: Option<String>,
    pub files: Vec<PrChangedFile>,
    pub threads: Vec<ExistingPrCommentThread>,
    pub reviewers: Vec<PrReviewer>,
    pub linked_tickets: Vec<TicketData>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PrDiffFile {
    pub path: String,
    pub status: PrDiffStatus,
}

#[derive(Debug, Clone, Default)]
pub struct WorktreeCheckResult {
    pub directories: Vec<PathBuf>,
}

#[derive(Debug, Clone, Default)]
pub struct WorktreeCleanResult {
    pub removed: usize,
    pub errors: Vec<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TicketData {
    pub id: Option<String>,
    pub title: String,
    pub description: String,
    pub acceptance_criteria: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DocPageData {
    pub id: String,
    pub title: String,
    pub body: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct KnownDoc {
    pub id: String,
    pub title: String,
}

/// Git transport protocol used when auto-cloning a repository.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum GitCloneProtocol {
    #[default]
    Https,
    Ssh,
}

impl GitCloneProtocol {
    pub fn label(self) -> &'static str {
        match self {
            GitCloneProtocol::Https => "HTTPS",
            GitCloneProtocol::Ssh => "SSH",
        }
    }
}

/// Information required to auto-clone a missing PR repository into the base directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepoAutoClonePlan {
    pub base_dir: PathBuf,
    pub target_dir: PathBuf,
    pub repo_display_name: String,
    pub https_url: String,
    pub ssh_url: String,
    pub preferred_protocol: GitCloneProtocol,
}

impl RepoAutoClonePlan {
    pub fn url_for(&self, protocol: GitCloneProtocol) -> &str {
        match protocol {
            GitCloneProtocol::Https => &self.https_url,
            GitCloneProtocol::Ssh => &self.ssh_url,
        }
    }
}

/// Reason a candidate `<base_dir>/<repo_name>` entry cannot be used or overwritten.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RepoConflictReason {
    /// Existing path is a file or non-directory entry.
    NotADirectory,
    /// Existing directory is not a Git repository.
    NotAGitRepo,
    /// Existing Git repository has no `origin` remote configured.
    NoOriginRemote,
    /// Existing Git repository's `origin` remote points to a different repository.
    DifferentRemote {
        existing_remote_url: String,
        expected_repo: String,
    },
}

/// Details shown in the Naming Conflict modal when auto-clone is disallowed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepoNameConflict {
    pub base_dir: PathBuf,
    pub existing_path: PathBuf,
    pub target_dir_name: String,
    pub reason: RepoConflictReason,
}

/// Result of checking whether a PR's repository is locally available, needs cloning, or conflicts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RepoLocationStatus {
    /// Either remembered in `settings.repo_paths` or verified at `<base_dir>/<repo_name>`.
    Found(PathBuf),
    /// `<base_dir>/<repo_name>` does not exist and can be auto-cloned.
    NeedsClone(RepoAutoClonePlan),
    /// `<base_dir>/<repo_name>` exists but does not match this PR's repository.
    NameConflict(RepoNameConflict),
    /// `default_repos_dir` is unset or does not exist on disk.
    NoBaseDir,
    /// Base directory exists, but clone URL or safe folder name could not be derived from PR metadata/settings.
    CloneUnavailable { reason: String },
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pr_key_normalizes_repo_name() {
        let a = PrKey::new(PrHostType::Azure, " My-Repo ", " 142 ");
        let b = PrKey::new(PrHostType::Azure, "my-repo", "142");
        assert_eq!(a, b);
    }

    #[test]
    fn parses_github_and_azure_pr_urls() {
        let (host, gh) =
            parse_any_pr_url("https://github.com/octocat/hello-world/pull/42").unwrap();
        assert_eq!(host, PrHostType::GitHub);
        assert_eq!(gh.org, "octocat");
        assert_eq!(gh.repo_name, "hello-world");
        assert_eq!(gh.pr_number, 42);

        let (host, az) = parse_any_pr_url(
            "https://dev.azure.com/myorg/myproj/_git/my-repo/pullrequest/139",
        )
        .unwrap();
        assert_eq!(host, PrHostType::Azure);
        assert_eq!(az.org, "myorg");
        assert_eq!(az.project, "myproj");
        assert_eq!(az.repo_name, "my-repo");
        assert_eq!(az.pr_number, 139);

        let (host, vs) = parse_any_pr_url(
            "https://myorg.visualstudio.com/DefaultCollection/myproj/_git/api-core/pullrequest/131",
        )
        .unwrap();
        assert_eq!(host, PrHostType::Azure);
        assert_eq!(vs.org, "myorg");
        assert_eq!(vs.project, "myproj");
        assert_eq!(vs.repo_name, "api-core");
        assert_eq!(vs.pr_number, 131);

        assert!(parse_any_pr_url("https://example.com/not-a-pr").is_none());
    }

    #[test]
    fn web_url_validates_http_and_https_schemes() {
        let mut pr = PrMetadata::default();
        assert_eq!(pr.web_url(), None);

        pr.url = Some("   ".to_string());
        assert_eq!(pr.web_url(), None);

        pr.url = Some("not a url".to_string());
        assert_eq!(pr.web_url(), None);

        pr.url = Some("file:///etc/passwd".to_string());
        assert_eq!(pr.web_url(), None);

        pr.url = Some("javascript:alert(1)".to_string());
        assert_eq!(pr.web_url(), None);

        pr.url = Some("  https://github.com/octocat/hello-world/pull/42  ".to_string());
        assert_eq!(
            pr.web_url(),
            Some("https://github.com/octocat/hello-world/pull/42")
        );

        pr.url = Some("http://dev.azure.com/org/proj/_git/repo/pullrequest/1".to_string());
        assert_eq!(
            pr.web_url(),
            Some("http://dev.azure.com/org/proj/_git/repo/pullrequest/1")
        );
    }

    #[test]
    fn thread_web_url_builds_azure_and_github_links() {
        let azure = PrMetadata {
            host_type: PrHostType::Azure,
            url: Some(
                "https://dev.azure.com/myorg/My%20Project/_git/my-repo/pullrequest/139/?_a=files&discussionId=1#foo"
                    .to_string(),
            ),
            ..Default::default()
        };
        assert_eq!(
            azure
                .thread_web_url(42, ReviewCommentType::Line)
                .as_deref(),
            Some(
                "https://dev.azure.com/myorg/My%20Project/_git/my-repo/pullrequest/139?discussionId=42"
            )
        );
        assert_eq!(
            azure
                .thread_web_url(77, ReviewCommentType::General)
                .as_deref(),
            Some(
                "https://dev.azure.com/myorg/My%20Project/_git/my-repo/pullrequest/139?discussionId=77"
            )
        );

        let vs = PrMetadata {
            host_type: PrHostType::Azure,
            url: Some(
                "https://myorg.visualstudio.com/DefaultCollection/myproj/_git/api-core/pullrequest/131"
                    .to_string(),
            ),
            ..Default::default()
        };
        assert_eq!(
            vs.thread_web_url(99, ReviewCommentType::Line).as_deref(),
            Some(
                "https://myorg.visualstudio.com/DefaultCollection/myproj/_git/api-core/pullrequest/131?discussionId=99"
            )
        );

        let github = PrMetadata {
            host_type: PrHostType::GitHub,
            url: Some("https://github.com/octocat/hello-world/pull/42".to_string()),
            ..Default::default()
        };
        assert_eq!(
            github
                .thread_web_url(12345, ReviewCommentType::Line)
                .as_deref(),
            Some("https://github.com/octocat/hello-world/pull/42#discussion_r12345")
        );
        assert_eq!(
            github
                .thread_web_url(67890, ReviewCommentType::General)
                .as_deref(),
            Some("https://github.com/octocat/hello-world/pull/42#issuecomment-67890")
        );

        let github_subtab = PrMetadata {
            host_type: PrHostType::GitHub,
            url: Some(
                "https://github.com/octocat/hello-world/pull/42/files?w=1#diff-abc".to_string(),
            ),
            ..Default::default()
        };
        assert_eq!(
            github_subtab
                .thread_web_url(12345, ReviewCommentType::Line)
                .as_deref(),
            Some("https://github.com/octocat/hello-world/pull/42#discussion_r12345")
        );
        assert_eq!(
            github_subtab
                .thread_web_url(67890, ReviewCommentType::General)
                .as_deref(),
            Some("https://github.com/octocat/hello-world/pull/42#issuecomment-67890")
        );
    }

    #[test]
    fn thread_web_url_rejects_invalid_inputs() {
        let mut pr = PrMetadata {
            host_type: PrHostType::GitHub,
            url: Some("https://github.com/octocat/hello-world/pull/42".to_string()),
            ..Default::default()
        };
        assert_eq!(pr.thread_web_url(0, ReviewCommentType::Line), None);

        let no_thread_comment = ReviewComment {
            id: "c1".to_string(),
            comment_type: ReviewCommentType::Line,
            file: Some("src/main.rs".to_string()),
            line: Some(10),
            context: None,
            comment: "hi".to_string(),
            phase: None,
            phase_id: None,
            code_lines: None,
            posted: false,
            status: None,
            reason: None,
            thread_id: None,
            merged_from_indices: None,
        };
        assert_eq!(pr.comment_thread_web_url(&no_thread_comment), None);

        let mut reply_comment = no_thread_comment;
        reply_comment.thread_id = Some(42);
        assert_eq!(
            pr.comment_thread_web_url(&reply_comment).as_deref(),
            Some("https://github.com/octocat/hello-world/pull/42#discussion_r42")
        );

        for invalid in [
            None,
            Some(""),
            Some("not a url"),
            Some("file:///etc/passwd"),
            Some("javascript:alert(1)"),
        ] {
            pr.url = invalid.map(ToString::to_string);
            assert_eq!(pr.thread_web_url(42, ReviewCommentType::Line), None);
            assert_eq!(pr.comment_thread_web_url(&reply_comment), None);
        }
    }
}
