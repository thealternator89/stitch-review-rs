use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use url::Url;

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
}
