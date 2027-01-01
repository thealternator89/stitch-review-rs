pub mod azure_devops;
pub mod confluence;
pub mod github;

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;

use crate::domain::{
    AppSettings, DocPageData, ExistingPrCommentThread, ParsedPrUrl, ParsedRemoteUrl,
    PostPrCommentRequest, PrChangedFile, PrHostType, PrMetadata, PrReviewer, PrSearchType,
    PrVoteAction, TicketData,
};

use self::azure_devops::AzureDevOpsClient;
use self::confluence::ConfluenceClient;
use self::github::GitHubClient;

pub fn build_http_client() -> anyhow::Result<reqwest::Client> {
    Ok(reqwest::Client::builder()
        .timeout(Duration::from_secs(30))
        .build()?)
}

pub fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hi = (bytes[i + 1] as char).to_digit(16);
            let lo = (bytes[i + 2] as char).to_digit(16);
            if let (Some(h), Some(l)) = (hi, lo) {
                out.push(((h << 4) | l) as u8);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

#[async_trait]
#[allow(dead_code)]
pub trait CodeReviewProvider: Send + Sync {
    fn parse_pr_url(&self, url: &str) -> Option<ParsedPrUrl>;
    fn parse_remote_url(&self, remote_url: &str) -> Option<ParsedRemoteUrl>;

    async fn get_pr_details(
        &self,
        pr_url_or_id: &str,
        remote_url: Option<&str>,
    ) -> anyhow::Result<PrMetadata>;

    async fn get_project_prs(&self, search_type: PrSearchType) -> anyhow::Result<Vec<PrMetadata>>;

    async fn get_linked_tickets(
        &self,
        pr_url_or_id: &str,
        repo_id_or_remote: Option<&str>,
    ) -> anyhow::Result<Vec<String>>;

    async fn get_pr_comment_threads(
        &self,
        pr_url_or_id: &str,
        remote_url: Option<&str>,
    ) -> anyhow::Result<Vec<ExistingPrCommentThread>>;

    async fn post_pr_comment(
        &self,
        pr_url_or_id: &str,
        request: &PostPrCommentRequest,
        remote_url: Option<&str>,
    ) -> anyhow::Result<()>;

    /// Fetches the full text content of a repository-relative file at `commit_sha`.
    /// Returns `Ok(None)` when the file is unavailable or the provider does not implement it.
    async fn get_file_at_commit(
        &self,
        _pr_url_or_id: &str,
        _commit_sha: &str,
        _file_path: &str,
        _remote_url: Option<&str>,
    ) -> anyhow::Result<Option<String>> {
        Ok(None)
    }

    /// Returns `(base_commit_sha, head_commit_sha, changed_files)` for a PR.
    async fn get_pr_changed_files(
        &self,
        _pr_url_or_id: &str,
        _remote_url: Option<&str>,
    ) -> anyhow::Result<(Option<String>, Option<String>, Vec<PrChangedFile>)> {
        Ok((None, None, Vec::new()))
    }

    /// Returns reviewer vote status entries for a PR.
    async fn get_pr_reviewers(
        &self,
        _pr_url_or_id: &str,
        _remote_url: Option<&str>,
    ) -> anyhow::Result<Vec<PrReviewer>> {
        Ok(Vec::new())
    }

    /// Submits a review vote/decision on a PR.
    async fn submit_pr_vote(
        &self,
        _pr_url_or_id: &str,
        _action: PrVoteAction,
        _summary: Option<&str>,
        _remote_url: Option<&str>,
    ) -> anyhow::Result<()> {
        anyhow::bail!("Submitting PR votes is not supported by this provider.")
    }
}

#[async_trait]
#[allow(dead_code)]
pub trait IssueTrackerProvider: Send + Sync {
    async fn fetch_ticket(&self, ticket_id: &str) -> anyhow::Result<TicketData>;
    async fn search_tickets(&self, query: &str) -> anyhow::Result<Vec<TicketData>>;
    async fn create_ticket(
        &self,
        title: &str,
        description: &str,
        acceptance_criteria: Option<&str>,
    ) -> anyhow::Result<TicketData>;
    async fn add_comment(&self, ticket_id: &str, comment: &str) -> anyhow::Result<()>;
}

#[async_trait]
#[allow(dead_code)]
pub trait DocumentationProvider: Send + Sync {
    async fn fetch_page(&self, page_id: &str) -> anyhow::Result<DocPageData>;
    async fn search_pages(&self, query: &str) -> anyhow::Result<Vec<DocPageData>>;
    fn is_doc_page_url(&self, url: &str) -> bool;
    fn extract_page_id(&self, url: &str) -> Option<String>;
}

pub fn create_code_review_provider(
    settings: &AppSettings,
) -> anyhow::Result<Option<Arc<dyn CodeReviewProvider>>> {
    match settings.sources.code.trim() {
        "azureDevOps" => create_code_review_provider_for_host(settings, PrHostType::Azure),
        "github" => create_code_review_provider_for_host(settings, PrHostType::GitHub),
        _ => Ok(None),
    }
}

pub fn create_code_review_provider_for_host(
    settings: &AppSettings,
    host: PrHostType,
) -> anyhow::Result<Option<Arc<dyn CodeReviewProvider>>> {
    match host {
        PrHostType::Azure => {
            if !settings.connectors.is_azure_configured() {
                return Ok(None);
            }
            let pat = settings
                .connectors
                .azure_dev_ops
                .pat
                .clone()
                .unwrap_or_default();
            let client = AzureDevOpsClient::new(
                settings.connectors.azure_dev_ops.org.clone(),
                settings.connectors.azure_dev_ops.project.clone(),
                pat,
            )?;
            Ok(Some(Arc::new(client)))
        }
        PrHostType::GitHub => {
            if !settings.connectors.is_github_configured() {
                return Ok(None);
            }
            let token = settings.connectors.github.token.clone().unwrap_or_default();
            let client = GitHubClient::new(settings.connectors.github.owner.clone(), token)?;
            Ok(Some(Arc::new(client)))
        }
    }
}

#[allow(dead_code)]
pub fn create_issue_tracker_provider(
    settings: &AppSettings,
) -> anyhow::Result<Option<Arc<dyn IssueTrackerProvider>>> {
    match settings.sources.issues.trim() {
        "azureDevOps" => {
            if !settings.connectors.is_azure_configured() {
                return Ok(None);
            }
            let pat = settings
                .connectors
                .azure_dev_ops
                .pat
                .clone()
                .unwrap_or_default();
            let client = AzureDevOpsClient::new(
                settings.connectors.azure_dev_ops.org.clone(),
                settings.connectors.azure_dev_ops.project.clone(),
                pat,
            )?;
            Ok(Some(Arc::new(client)))
        }
        "github" => {
            if !settings.connectors.is_github_configured() {
                return Ok(None);
            }
            let token = settings.connectors.github.token.clone().unwrap_or_default();
            let client = GitHubClient::new(settings.connectors.github.owner.clone(), token)?;
            Ok(Some(Arc::new(client)))
        }
        _ => Ok(None),
    }
}

#[allow(dead_code)]
pub fn create_documentation_provider(
    settings: &AppSettings,
) -> anyhow::Result<Option<Arc<dyn DocumentationProvider>>> {
    if settings.sources.docs.trim() != "atlassian" || !settings.connectors.is_atlassian_configured()
    {
        return Ok(None);
    }
    let token = settings
        .connectors
        .atlassian
        .token
        .clone()
        .unwrap_or_default();
    let client = ConfluenceClient::new(
        settings.connectors.atlassian.url.clone(),
        settings.connectors.atlassian.username.clone(),
        token,
    )?;
    Ok(Some(Arc::new(client)))
}
