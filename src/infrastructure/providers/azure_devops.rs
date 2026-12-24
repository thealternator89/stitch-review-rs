use async_trait::async_trait;
use base64::Engine as _;
use serde_json::{Value, json};
use url::Url;

use crate::domain::{
    CommentAttribution, DiffLineSide, ExistingPrCommentLineRange, ExistingPrCommentThread,
    ExistingPrThreadComment, ParsedPrUrl, ParsedRemoteUrl, PostPrCommentRequest, PrChangedFile,
    PrDiffStatus, PrHostType, PrMetadata, PrReviewer, PrSearchType, PrVoteAction,
    ReviewCommentType, TicketData,
};
use crate::infrastructure::constants::format_pr_comment_body;
use crate::infrastructure::git::{normalize_safe_rel_path, validate_commit_ref};
use crate::infrastructure::providers::{
    CodeReviewProvider, IssueTrackerProvider, build_http_client, percent_decode,
};

const AZURE_API_VERSION: &str = "7.1";
const AZURE_CONNECTION_DATA_API_VERSION: &str = "7.1-preview.1";

#[derive(Debug, Clone)]
pub struct AzureDevOpsClient {
    http: reqwest::Client,
    org_url: String,
    project: String,
    pat: String,
}

impl AzureDevOpsClient {
    pub fn new(org: String, project: String, pat: String) -> anyhow::Result<Self> {
        Ok(Self {
            http: build_http_client()?,
            org_url: normalize_org_url(&org),
            project: project.trim().to_string(),
            pat: pat.trim().to_string(),
        })
    }

    fn auth_header(&self) -> String {
        let encoded =
            base64::engine::general_purpose::STANDARD.encode(format!(":{}", self.pat));
        format!("Basic {encoded}")
    }

    fn get(&self, url: &str) -> reqwest::RequestBuilder {
        self.http
            .get(url)
            .header(reqwest::header::AUTHORIZATION, self.auth_header())
            .header(reqwest::header::ACCEPT, "application/json")
    }

    fn post(&self, url: &str) -> reqwest::RequestBuilder {
        self.http
            .post(url)
            .header(reqwest::header::AUTHORIZATION, self.auth_header())
            .header(reqwest::header::ACCEPT, "application/json")
    }

    fn patch(&self, url: &str) -> reqwest::RequestBuilder {
        self.http
            .patch(url)
            .header(reqwest::header::AUTHORIZATION, self.auth_header())
            .header(reqwest::header::ACCEPT, "application/json")
    }

    fn put(&self, url: &str) -> reqwest::RequestBuilder {
        self.http
            .put(url)
            .header(reqwest::header::AUTHORIZATION, self.auth_header())
            .header(reqwest::header::ACCEPT, "application/json")
    }

    async fn fetch_connection_user(&self) -> anyhow::Result<(String, String)> {
        let url = connection_data_url(&self.org_url);
        let resp = self.get(&url).send().await?;
        let status = resp.status();
        if status == reqwest::StatusCode::NON_AUTHORITATIVE_INFORMATION
            || status == reqwest::StatusCode::UNAUTHORIZED
        {
            anyhow::bail!(
                "Azure DevOps authentication failed (HTTP {status}). Check that your PAT is valid and not expired."
            );
        }
        if !status.is_success() {
            let body = resp.text().await.unwrap_or_default();
            let detail = format_azure_error_body(&body);
            anyhow::bail!("Azure DevOps connectionData failed (HTTP {status}): {detail}");
        }
        let json: Value = resp.json().await?;
        let user = json
            .get("authorizedUser")
            .or_else(|| json.get("authenticatedUser"))
            .ok_or_else(|| anyhow::anyhow!("Azure DevOps response missing authorizedUser"))?;
        let id = user
            .get("id")
            .and_then(|v| v.as_str())
            .unwrap_or_default()
            .to_string();
        let display_name = user
            .get("providerDisplayName")
            .or_else(|| user.get("customDisplayName"))
            .and_then(|v| v.as_str())
            .unwrap_or("Azure DevOps user")
            .to_string();
        Ok((id, display_name))
    }

    pub async fn test_connection(&self) -> anyhow::Result<String> {
        if self.org_url.is_empty() {
            anyhow::bail!("Azure DevOps Organization is required.");
        }
        if self.pat.is_empty() {
            anyhow::bail!("Azure DevOps PAT is required.");
        }
        let (_, display_name) = self.fetch_connection_user().await?;
        if !self.project.is_empty() {
            let proj_url = format!(
                "{}/_apis/projects/{}?api-version={AZURE_API_VERSION}",
                self.org_url,
                urlencoding_segment(&self.project)
            );
            let resp = self.get(&proj_url).send().await?;
            let status = resp.status();
            if !status.is_success() {
                let body = resp.text().await.unwrap_or_default();
                let detail = format_azure_error_body(&body);
                anyhow::bail!(
                    "Connected as {display_name}, but project '{}' check failed (HTTP {status}): {detail}",
                    self.project
                );
            }
            return Ok(format!(
                "Connected to Azure DevOps ({}/{}) as {display_name}.",
                self.org_url, self.project
            ));
        }
        Ok(format!(
            "Connected to Azure DevOps ({}) as {display_name}.",
            self.org_url
        ))
    }

    fn resolve_target(
        &self,
        pr_url_or_id: &str,
        remote_url: Option<&str>,
    ) -> anyhow::Result<(String, String, String)> {
        if let Some(parsed) = parse_azure_pr_url(pr_url_or_id) {
            return Ok((
                normalize_org_url(&parsed.org),
                parsed.project,
                parsed.pr_number.to_string(),
            ));
        }
        let trimmed_id = pr_url_or_id.trim();
        if trimmed_id.is_empty() {
            anyhow::bail!("Pull request ID or URL is empty.");
        }
        if let Some(remote) = remote_url.and_then(parse_azure_remote_url) {
            return Ok((
                normalize_org_url(&remote.org),
                remote.project,
                trimmed_id.to_string(),
            ));
        }
        if self.org_url.is_empty() {
            anyhow::bail!("Azure DevOps Organization is not configured.");
        }
        Ok((
            self.org_url.clone(),
            self.project.clone(),
            trimmed_id.to_string(),
        ))
    }

    fn parse_pr_metadata(&self, item: &Value, org_url: &str, project: &str) -> PrMetadata {
        let id = item
            .get("pullRequestId")
            .and_then(|v| v.as_u64())
            .map(|n| n.to_string())
            .unwrap_or_default();
        let title = item
            .get("title")
            .and_then(|v| v.as_str())
            .unwrap_or_default()
            .to_string();
        let description = item
            .get("description")
            .and_then(|v| v.as_str())
            .unwrap_or_default()
            .to_string();
        let source_branch = strip_refs_heads(
            item.get("sourceRefName")
                .and_then(|v| v.as_str())
                .unwrap_or_default(),
        );
        let target_branch = strip_refs_heads(
            item.get("targetRefName")
                .and_then(|v| v.as_str())
                .unwrap_or_default(),
        );
        let author = item
            .pointer("/createdBy/displayName")
            .and_then(|v| v.as_str())
            .unwrap_or("Unknown")
            .to_string();
        let author_unique_name = item
            .pointer("/createdBy/uniqueName")
            .and_then(|v| v.as_str())
            .unwrap_or_default()
            .to_string();
        let repository_name = item
            .pointer("/repository/name")
            .and_then(|v| v.as_str())
            .unwrap_or_default()
            .to_string();
        let repository_id = item
            .pointer("/repository/id")
            .and_then(|v| v.as_str())
            .map(ToString::to_string);
        let proj_name = item
            .pointer("/repository/project/name")
            .and_then(|v| v.as_str())
            .unwrap_or(project);
        let url = if !org_url.is_empty()
            && !proj_name.is_empty()
            && !repository_name.is_empty()
            && !id.is_empty()
        {
            Some(format!(
                "{}/{}/_git/{}/pullrequest/{}",
                org_url.trim_end_matches('/'),
                urlencoding_segment(proj_name),
                urlencoding_segment(&repository_name),
                id
            ))
        } else {
            item.get("url")
                .and_then(|v| v.as_str())
                .map(ToString::to_string)
        };

        let head_commit_sha = item
            .pointer("/lastMergeSourceCommit/commitId")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string);
        let merge_commit_sha = item
            .pointer("/lastMergeCommit/commitId")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string);

        PrMetadata {
            id,
            title,
            description,
            source_branch,
            target_branch,
            author,
            author_unique_name,
            repository_name,
            repository_id,
            host_type: PrHostType::Azure,
            url,
            head_commit_sha,
            merge_commit_sha,
        }
    }
}

#[async_trait]
impl CodeReviewProvider for AzureDevOpsClient {
    fn parse_pr_url(&self, url: &str) -> Option<ParsedPrUrl> {
        parse_azure_pr_url(url)
    }

    fn parse_remote_url(&self, remote_url: &str) -> Option<ParsedRemoteUrl> {
        parse_azure_remote_url(remote_url)
    }

    async fn get_pr_details(
        &self,
        pr_url_or_id: &str,
        remote_url: Option<&str>,
    ) -> anyhow::Result<PrMetadata> {
        let (org_url, project, pr_id) = self.resolve_target(pr_url_or_id, remote_url)?;
        let api_url = if project.is_empty() {
            format!("{org_url}/_apis/git/pullrequests/{pr_id}?api-version={AZURE_API_VERSION}")
        } else {
            format!(
                "{org_url}/{}/_apis/git/pullrequests/{pr_id}?api-version={AZURE_API_VERSION}",
                urlencoding_segment(&project)
            )
        };
        let resp = self.get(&api_url).send().await?;
        let status = resp.status();
        if !status.is_success() {
            let body = resp.text().await.unwrap_or_default();
            let detail = format_azure_error_body(&body);
            anyhow::bail!("Azure DevOps get_pr_details failed (HTTP {status}): {detail}");
        }
        let json: Value = resp.json().await?;
        Ok(self.parse_pr_metadata(&json, &org_url, &project))
    }

    async fn get_project_prs(&self, search_type: PrSearchType) -> anyhow::Result<Vec<PrMetadata>> {
        if self.org_url.is_empty() {
            anyhow::bail!("Azure DevOps Organization is required.");
        }
        if self.project.is_empty() {
            anyhow::bail!("Azure DevOps Project is required to list project pull requests.");
        }

        let mut query: Vec<(&str, String)> = vec![
            ("api-version", AZURE_API_VERSION.to_string()),
            ("searchCriteria.status", "active".to_string()),
        ];

        match search_type {
            PrSearchType::Assigned => {
                let (user_id, _) = self.fetch_connection_user().await?;
                if !user_id.is_empty() {
                    query.push(("searchCriteria.reviewerId", user_id));
                }
            }
            PrSearchType::Created => {
                let (user_id, _) = self.fetch_connection_user().await?;
                if !user_id.is_empty() {
                    query.push(("searchCriteria.creatorId", user_id));
                }
            }
            PrSearchType::All => {}
        }

        let api_url = format!(
            "{}/{}/_apis/git/pullrequests",
            self.org_url,
            urlencoding_segment(&self.project)
        );
        let resp = self.get(&api_url).query(&query).send().await?;
        let status = resp.status();
        if !status.is_success() {
            let body = resp.text().await.unwrap_or_default();
            let detail = format_azure_error_body(&body);
            anyhow::bail!("Azure DevOps get_project_prs failed (HTTP {status}): {detail}");
        }
        let json: Value = resp.json().await?;
        let items = json
            .get("value")
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default();
        Ok(items
            .iter()
            .map(|item| self.parse_pr_metadata(item, &self.org_url, &self.project))
            .collect())
    }

    async fn get_linked_tickets(
        &self,
        pr_url_or_id: &str,
        repo_id_or_remote: Option<&str>,
    ) -> anyhow::Result<Vec<String>> {
        let (org_url, _project, pr_id) = self.resolve_target(pr_url_or_id, repo_id_or_remote)?;
        let repo_id = match repo_id_or_remote {
            Some(hint) if !hint.contains("://") && !hint.contains('@') && !hint.trim().is_empty() => {
                hint.trim().to_string()
            }
            _ => {
                let details = self.get_pr_details(pr_url_or_id, repo_id_or_remote).await?;
                details.repository_id.unwrap_or(details.repository_name)
            }
        };
        let url = format!(
            "{org_url}/_apis/git/repositories/{}/pullRequests/{pr_id}/workitems?api-version={AZURE_API_VERSION}",
            urlencoding_segment(&repo_id)
        );
        let resp = self.get(&url).send().await?;
        let status = resp.status();
        if !status.is_success() {
            let body = resp.text().await.unwrap_or_default();
            let detail = format_azure_error_body(&body);
            anyhow::bail!("Azure DevOps get_linked_tickets failed (HTTP {status}): {detail}");
        }
        let json: Value = resp.json().await?;
        let items = json
            .get("value")
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default();
        Ok(items
            .into_iter()
            .filter_map(|item| {
                item.get("id").and_then(|v| {
                    v.as_str()
                        .map(ToString::to_string)
                        .or_else(|| v.as_u64().map(|n| n.to_string()))
                })
            })
            .collect())
    }

    async fn get_pr_comment_threads(
        &self,
        pr_url_or_id: &str,
        remote_url: Option<&str>,
    ) -> anyhow::Result<Vec<ExistingPrCommentThread>> {
        let (org_url, project, pr_id) = self.resolve_target(pr_url_or_id, remote_url)?;
        let details = self.get_pr_details(pr_url_or_id, remote_url).await?;
        let repo_id = details.repository_id.unwrap_or(details.repository_name);
        let proj_prefix = if project.is_empty() {
            String::new()
        } else {
            format!("/{}", urlencoding_segment(&project))
        };
        let url = format!(
            "{org_url}{proj_prefix}/_apis/git/repositories/{}/pullRequests/{pr_id}/threads?api-version={AZURE_API_VERSION}",
            urlencoding_segment(&repo_id)
        );
        let resp = self.get(&url).send().await?;
        let status = resp.status();
        if !status.is_success() {
            let body = resp.text().await.unwrap_or_default();
            let detail = format_azure_error_body(&body);
            anyhow::bail!("Azure DevOps get_pr_comment_threads failed (HTTP {status}): {detail}");
        }
        let json: Value = resp.json().await?;
        Ok(parse_azure_threads_response(&json))
    }

    async fn post_pr_comment(
        &self,
        pr_url_or_id: &str,
        request: &PostPrCommentRequest,
        remote_url: Option<&str>,
    ) -> anyhow::Result<()> {
        let (org_url, project, pr_id) = self.resolve_target(pr_url_or_id, remote_url)?;
        let details = self.get_pr_details(pr_url_or_id, remote_url).await?;
        let repo_id = details.repository_id.unwrap_or(details.repository_name);
        let proj_prefix = if project.is_empty() {
            String::new()
        } else {
            format!("/{}", urlencoding_segment(&project))
        };
        let content = format_pr_comment_body(&request.comment, request.attribution);

        if let Some(thread_id) = request.thread_id {
            let reply_url = format!(
                "{org_url}{proj_prefix}/_apis/git/repositories/{}/pullRequests/{pr_id}/threads/{thread_id}/comments?api-version={AZURE_API_VERSION}",
                urlencoding_segment(&repo_id)
            );
            let resp = self
                .post(&reply_url)
                .json(&json!({
                    "parentCommentId": 1,
                    "content": content,
                    "commentType": 1
                }))
                .send()
                .await?;
            let status = resp.status();
            if !status.is_success() {
                let body = resp.text().await.unwrap_or_default();
                let detail = format_azure_error_body(&body);
                anyhow::bail!("Azure DevOps reply comment failed (HTTP {status}): {detail}");
            }

            let patch_url = format!(
                "{org_url}{proj_prefix}/_apis/git/repositories/{}/pullRequests/{pr_id}/threads/{thread_id}?api-version={AZURE_API_VERSION}",
                urlencoding_segment(&repo_id)
            );
            let _ = self
                .patch(&patch_url)
                .json(&json!({ "status": 1 }))
                .send()
                .await;
            return Ok(());
        }

        let thread_url = format!(
            "{org_url}{proj_prefix}/_apis/git/repositories/{}/pullRequests/{pr_id}/threads?api-version={AZURE_API_VERSION}",
            urlencoding_segment(&repo_id)
        );
        let payload = build_azure_thread_payload(&content, request);

        let resp = self.post(&thread_url).json(&payload).send().await?;
        let status = resp.status();
        if !status.is_success() {
            let body = resp.text().await.unwrap_or_default();
            let detail = format_azure_error_body(&body);
            anyhow::bail!("Azure DevOps post_pr_comment failed (HTTP {status}): {detail}");
        }
        Ok(())
    }

    async fn get_file_at_commit(
        &self,
        pr_url_or_id: &str,
        commit_sha: &str,
        file_path: &str,
        remote_url: Option<&str>,
    ) -> anyhow::Result<Option<String>> {
        let sha = validate_commit_ref(commit_sha)?;
        let Some(safe_path) = normalize_safe_rel_path(file_path) else {
            return Ok(None);
        };
        let (org_url, project, _pr_id) = self.resolve_target(pr_url_or_id, remote_url)?;
        let details = self.get_pr_details(pr_url_or_id, remote_url).await?;
        let repo_id = details.repository_id.unwrap_or(details.repository_name);
        let proj_prefix = if project.is_empty() {
            String::new()
        } else {
            format!("/{}", urlencoding_segment(&project))
        };
        let url = format!(
            "{org_url}{proj_prefix}/_apis/git/repositories/{}/items",
            urlencoding_segment(&repo_id)
        );
        let item_path = format!("/{safe_path}");
        let resp = self
            .http
            .get(&url)
            .header(reqwest::header::AUTHORIZATION, self.auth_header())
            .header(reqwest::header::ACCEPT, "text/plain")
            .query(&[
                ("path", item_path.as_str()),
                ("versionDescriptor.version", sha.as_str()),
                ("versionDescriptor.versionType", "commit"),
                ("api-version", AZURE_API_VERSION),
            ])
            .send()
            .await?;
        let status = resp.status();
        if status == reqwest::StatusCode::NOT_FOUND {
            return Ok(None);
        }
        if !status.is_success() {
            let body = resp.text().await.unwrap_or_default();
            let detail = format_azure_error_body(&body);
            anyhow::bail!("Azure DevOps get_file_at_commit failed (HTTP {status}): {detail}");
        }
        Ok(Some(resp.text().await?))
    }

    async fn get_pr_changed_files(
        &self,
        pr_url_or_id: &str,
        remote_url: Option<&str>,
    ) -> anyhow::Result<(Option<String>, Option<String>, Vec<PrChangedFile>)> {
        let (org_url, project, pr_id) = self.resolve_target(pr_url_or_id, remote_url)?;
        let details = self.get_pr_details(pr_url_or_id, remote_url).await?;
        let repo_id = details.repository_id.unwrap_or(details.repository_name);
        let proj_prefix = if project.is_empty() {
            String::new()
        } else {
            format!("/{}", urlencoding_segment(&project))
        };

        let iters_url = format!(
            "{org_url}{proj_prefix}/_apis/git/repositories/{}/pullRequests/{pr_id}/iterations?api-version={AZURE_API_VERSION}",
            urlencoding_segment(&repo_id)
        );
        let resp = self.get(&iters_url).send().await?;
        let status = resp.status();
        if !status.is_success() {
            let body = resp.text().await.unwrap_or_default();
            let detail = format_azure_error_body(&body);
            anyhow::bail!("Azure DevOps get iterations failed (HTTP {status}): {detail}");
        }
        let iters_json: Value = resp.json().await?;
        let Some(latest_iter) = iters_json
            .get("value")
            .and_then(|v| v.as_array())
            .and_then(|arr| arr.last())
        else {
            return Ok((None, details.head_commit_sha, Vec::new()));
        };
        let iter_id = latest_iter
            .get("id")
            .and_then(|v| v.as_u64())
            .unwrap_or(1);
        let base_sha = latest_iter
            .pointer("/commonRefCommit/commitId")
            .or_else(|| latest_iter.pointer("/targetRefCommit/commitId"))
            .and_then(|v| v.as_str())
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        let head_sha = latest_iter
            .pointer("/sourceRefCommit/commitId")
            .and_then(|v| v.as_str())
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .or(details.head_commit_sha);

        let mut files = Vec::new();
        let mut skip: usize = 0;
        let top: usize = 200;
        for _ in 0..10 {
            let changes_url = format!(
                "{org_url}{proj_prefix}/_apis/git/repositories/{}/pullRequests/{pr_id}/iterations/{iter_id}/changes",
                urlencoding_segment(&repo_id)
            );
            let resp = self
                .get(&changes_url)
                .query(&[
                    ("$top", top.to_string()),
                    ("$skip", skip.to_string()),
                    ("api-version", AZURE_API_VERSION.to_string()),
                ])
                .send()
                .await?;
            let status = resp.status();
            if !status.is_success() {
                let body = resp.text().await.unwrap_or_default();
                let detail = format_azure_error_body(&body);
                anyhow::bail!("Azure DevOps get iteration changes failed (HTTP {status}): {detail}");
            }
            let changes_json: Value = resp.json().await?;
            let (batch, next_skip) = parse_azure_iteration_changes(&changes_json);
            files.extend(batch);
            match next_skip {
                Some(ns) if ns > skip => skip = ns,
                _ => break,
            }
        }

        Ok((base_sha, head_sha, files))
    }

    async fn get_pr_reviewers(
        &self,
        pr_url_or_id: &str,
        remote_url: Option<&str>,
    ) -> anyhow::Result<Vec<PrReviewer>> {
        let (org_url, project, pr_id) = self.resolve_target(pr_url_or_id, remote_url)?;
        let proj_prefix = if project.is_empty() {
            String::new()
        } else {
            format!("/{}", urlencoding_segment(&project))
        };
        let url = format!(
            "{org_url}{proj_prefix}/_apis/git/pullrequests/{pr_id}?api-version={AZURE_API_VERSION}"
        );
        let resp = self.get(&url).send().await?;
        let status = resp.status();
        if !status.is_success() {
            let body = resp.text().await.unwrap_or_default();
            let detail = format_azure_error_body(&body);
            anyhow::bail!("Azure DevOps get_pr_reviewers failed (HTTP {status}): {detail}");
        }
        let json: Value = resp.json().await?;
        Ok(parse_azure_reviewers(&json))
    }

    async fn submit_pr_vote(
        &self,
        pr_url_or_id: &str,
        action: PrVoteAction,
        summary: Option<&str>,
        remote_url: Option<&str>,
    ) -> anyhow::Result<()> {
        let vote = azure_vote_code(action)?;
        let (org_url, project, pr_id) = self.resolve_target(pr_url_or_id, remote_url)?;
        let details = self.get_pr_details(pr_url_or_id, remote_url).await?;
        let repo_id = details.repository_id.unwrap_or(details.repository_name);
        let (user_id, _) = self.fetch_connection_user().await?;
        let proj_prefix = if project.is_empty() {
            String::new()
        } else {
            format!("/{}", urlencoding_segment(&project))
        };
        let url = format!(
            "{org_url}{proj_prefix}/_apis/git/repositories/{}/pullRequests/{pr_id}/reviewers/{}?api-version={AZURE_API_VERSION}",
            urlencoding_segment(&repo_id),
            urlencoding_segment(&user_id)
        );
        let resp = self.put(&url).json(&json!({ "vote": vote })).send().await?;
        let status = resp.status();
        if !status.is_success() {
            let body = resp.text().await.unwrap_or_default();
            let detail = format_azure_error_body(&body);
            anyhow::bail!("Azure DevOps submit_pr_vote failed (HTTP {status}): {detail}");
        }

        if let Some(msg) = summary.map(str::trim).filter(|s| !s.is_empty()) {
            let req = PostPrCommentRequest {
                comment_type: ReviewCommentType::General,
                file: None,
                side: DiffLineSide::Modified,
                start_line: None,
                line: None,
                start_line_length: None,
                line_length: None,
                comment: msg.to_string(),
                attribution: CommentAttribution::None,
                thread_id: None,
            };
            self.post_pr_comment(pr_url_or_id, &req, remote_url).await?;
        }
        Ok(())
    }
}

#[async_trait]
impl IssueTrackerProvider for AzureDevOpsClient {
    async fn fetch_ticket(&self, ticket_id: &str) -> anyhow::Result<TicketData> {
        let id = ticket_id.trim();
        let url = format!(
            "{}/_apis/wit/workitems/{id}?api-version={AZURE_API_VERSION}",
            self.org_url
        );
        let resp = self.get(&url).send().await?;
        let status = resp.status();
        if !status.is_success() {
            let body = resp.text().await.unwrap_or_default();
            let detail = format_azure_error_body(&body);
            anyhow::bail!("Azure DevOps fetch_ticket failed (HTTP {status}): {detail}");
        }
        let json: Value = resp.json().await?;
        let fields = json.get("fields").unwrap_or(&Value::Null);
        Ok(TicketData {
            id: Some(id.to_string()),
            title: fields
                .get("System.Title")
                .and_then(|v| v.as_str())
                .unwrap_or_default()
                .to_string(),
            description: fields
                .get("System.Description")
                .and_then(|v| v.as_str())
                .unwrap_or_default()
                .to_string(),
            acceptance_criteria: fields
                .get("Microsoft.VSTS.Common.AcceptanceCriteria")
                .and_then(|v| v.as_str())
                .map(ToString::to_string),
        })
    }

    async fn search_tickets(&self, query: &str) -> anyhow::Result<Vec<TicketData>> {
        if self.project.is_empty() {
            anyhow::bail!("Azure DevOps Project is required to search work items.");
        }
        let wiql_url = format!(
            "{}/{}/_apis/wit/wiql?api-version={AZURE_API_VERSION}",
            self.org_url,
            urlencoding_segment(&self.project)
        );
        let escaped = query.replace('\'', "''");
        let wiql = format!(
            "SELECT [System.Id] FROM WorkItems WHERE [System.Title] CONTAINS '{escaped}' ORDER BY [System.ChangedDate] DESC"
        );
        let resp = self
            .post(&wiql_url)
            .json(&json!({ "query": wiql }))
            .send()
            .await?;
        let status = resp.status();
        if !status.is_success() {
            let body = resp.text().await.unwrap_or_default();
            let detail = format_azure_error_body(&body);
            anyhow::bail!("Azure DevOps search_tickets failed (HTTP {status}): {detail}");
        }
        let json: Value = resp.json().await?;
        let ids: Vec<String> = json
            .get("workItems")
            .and_then(|v| v.as_array())
            .into_iter()
            .flatten()
            .filter_map(|w| w.get("id").and_then(|v| v.as_u64()).map(|n| n.to_string()))
            .take(10)
            .collect();
        let mut results = Vec::new();
        for id in ids {
            if let Ok(ticket) = self.fetch_ticket(&id).await {
                results.push(ticket);
            }
        }
        Ok(results)
    }

    async fn create_ticket(
        &self,
        title: &str,
        description: &str,
        acceptance_criteria: Option<&str>,
    ) -> anyhow::Result<TicketData> {
        if self.project.is_empty() {
            anyhow::bail!("Azure DevOps Project is required to create work items.");
        }
        let url = format!(
            "{}/{}/_apis/wit/workitems/$User%20Story?api-version={AZURE_API_VERSION}",
            self.org_url,
            urlencoding_segment(&self.project)
        );
        let mut ops = vec![
            json!({ "op": "add", "path": "/fields/System.Title", "value": title }),
            json!({ "op": "add", "path": "/fields/System.Description", "value": description }),
        ];
        if let Some(ac) = acceptance_criteria {
            ops.push(json!({
                "op": "add",
                "path": "/fields/Microsoft.VSTS.Common.AcceptanceCriteria",
                "value": ac
            }));
        }
        let resp = self
            .post(&url)
            .header(reqwest::header::CONTENT_TYPE, "application/json-patch+json")
            .json(&ops)
            .send()
            .await?;
        let status = resp.status();
        if !status.is_success() {
            let body = resp.text().await.unwrap_or_default();
            let detail = format_azure_error_body(&body);
            anyhow::bail!("Azure DevOps create_ticket failed (HTTP {status}): {detail}");
        }
        let json: Value = resp.json().await?;
        Ok(TicketData {
            id: json
                .get("id")
                .and_then(|v| v.as_u64())
                .map(|n| n.to_string()),
            title: title.to_string(),
            description: description.to_string(),
            acceptance_criteria: acceptance_criteria.map(ToString::to_string),
        })
    }

    async fn add_comment(&self, ticket_id: &str, comment: &str) -> anyhow::Result<()> {
        if self.project.is_empty() {
            anyhow::bail!("Azure DevOps Project is required to add work item comments.");
        }
        let url = format!(
            "{}/{}/_apis/wit/workitems/{}/comments?api-version=7.1-preview.4",
            self.org_url,
            urlencoding_segment(&self.project),
            ticket_id.trim()
        );
        let resp = self
            .post(&url)
            .json(&json!({ "text": comment }))
            .send()
            .await?;
        let status = resp.status();
        if !status.is_success() {
            let body = resp.text().await.unwrap_or_default();
            let detail = format_azure_error_body(&body);
            anyhow::bail!("Azure DevOps add_comment failed (HTTP {status}): {detail}");
        }
        Ok(())
    }
}

pub fn normalize_org_url(org: &str) -> String {
    let trimmed = org.trim().trim_end_matches('/');
    if trimmed.is_empty() {
        return String::new();
    }
    if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
        trimmed.to_string()
    } else {
        format!("https://dev.azure.com/{trimmed}")
    }
}

pub fn parse_azure_pr_url(url: &str) -> Option<ParsedPrUrl> {
    let parsed = Url::parse(url.trim()).ok()?;
    let host = parsed.host_str()?.to_ascii_lowercase();
    let segments: Vec<String> = parsed
        .path_segments()?
        .filter(|s| !s.is_empty())
        .map(percent_decode)
        .collect();

    if host == "dev.azure.com" {
        if segments.len() >= 6
            && segments[2].eq_ignore_ascii_case("_git")
            && segments[4].eq_ignore_ascii_case("pullrequest")
        {
            let pr_number = segments[5].parse::<u64>().ok()?;
            return Some(ParsedPrUrl {
                org: segments[0].clone(),
                project: segments[1].clone(),
                repo_name: segments[3].clone(),
                pr_number,
            });
        }
        return None;
    }

    if let Some(org) = host.strip_suffix(".visualstudio.com") {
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
            return Some(ParsedPrUrl {
                org: org.to_string(),
                project: segments[offset].clone(),
                repo_name: segments[offset + 2].clone(),
                pr_number,
            });
        }
    }

    None
}

pub fn parse_azure_remote_url(remote_url: &str) -> Option<ParsedRemoteUrl> {
    let trimmed = remote_url.trim();
    if trimmed.is_empty() {
        return None;
    }

    // SSH SCP-like: git@ssh.dev.azure.com:v3/{org}/{project}/{repo}
    if let Some(rest) = trimmed.strip_prefix("git@ssh.dev.azure.com:") {
        let parts: Vec<String> = rest
            .split('/')
            .filter(|s| !s.is_empty())
            .map(percent_decode)
            .collect();
        if parts.len() >= 4 && parts[0].eq_ignore_ascii_case("v3") {
            return Some(ParsedRemoteUrl {
                org: parts[1].clone(),
                project: parts[2].clone(),
                repo_name: parts[3].trim_end_matches(".git").to_string(),
            });
        }
    }

    // SSH SCP-like visualstudio: {org}@vs-ssh.visualstudio.com:v3/{org}/{project}/{repo}
    if let Some((_, after_at)) = trimmed.split_once('@')
        && let Some(rest) = after_at.strip_prefix("vs-ssh.visualstudio.com:")
    {
        let parts: Vec<String> = rest
            .split('/')
            .filter(|s| !s.is_empty())
            .map(percent_decode)
            .collect();
        if parts.len() >= 4 && parts[0].eq_ignore_ascii_case("v3") {
            return Some(ParsedRemoteUrl {
                org: parts[1].clone(),
                project: parts[2].clone(),
                repo_name: parts[3].trim_end_matches(".git").to_string(),
            });
        }
    }

    let parsed = Url::parse(trimmed).ok()?;
    let host = parsed.host_str()?.to_ascii_lowercase();
    let segments: Vec<String> = parsed
        .path_segments()?
        .filter(|s| !s.is_empty())
        .map(percent_decode)
        .collect();

    if (host == "ssh.dev.azure.com" || host == "vs-ssh.visualstudio.com")
        && segments.len() >= 4
        && segments[0].eq_ignore_ascii_case("v3")
    {
        return Some(ParsedRemoteUrl {
            org: segments[1].clone(),
            project: segments[2].clone(),
            repo_name: segments[3].trim_end_matches(".git").to_string(),
        });
    }

    if host == "dev.azure.com" && segments.len() >= 4 && segments[2].eq_ignore_ascii_case("_git") {
        return Some(ParsedRemoteUrl {
            org: segments[0].clone(),
            project: segments[1].clone(),
            repo_name: segments[3].trim_end_matches(".git").to_string(),
        });
    }

    if host == "dev.azure.com" && segments.len() == 3 && segments[1].eq_ignore_ascii_case("_git") {
        let repo = segments[2].trim_end_matches(".git").to_string();
        return Some(ParsedRemoteUrl {
            org: segments[0].clone(),
            project: repo.clone(),
            repo_name: repo,
        });
    }

    if let Some(org) = host.strip_suffix(".visualstudio.com") {
        let offset = usize::from(
            segments
                .first()
                .is_some_and(|s| s.eq_ignore_ascii_case("DefaultCollection")),
        );
        if segments.len() >= offset + 3 && segments[offset + 1].eq_ignore_ascii_case("_git") {
            return Some(ParsedRemoteUrl {
                org: org.to_string(),
                project: segments[offset].clone(),
                repo_name: segments[offset + 2].trim_end_matches(".git").to_string(),
            });
        }
    }

    None
}

pub fn map_azure_thread_status(status: &Value) -> (String, bool) {
    if let Some(code) = status.as_u64() {
        return match code {
            1 => ("active".to_string(), false),
            2 => ("fixed".to_string(), true),
            3 => ("wontFix".to_string(), true),
            4 => ("closed".to_string(), true),
            5 => ("byDesign".to_string(), true),
            6 => ("pending".to_string(), false),
            _ => ("unknown".to_string(), false),
        };
    }
    if let Some(s) = status.as_str() {
        return match s.trim().to_ascii_lowercase().as_str() {
            "active" | "1" => ("active".to_string(), false),
            "fixed" | "2" => ("fixed".to_string(), true),
            "wontfix" | "3" => ("wontFix".to_string(), true),
            "closed" | "4" => ("closed".to_string(), true),
            "bydesign" | "5" => ("byDesign".to_string(), true),
            "pending" | "6" => ("pending".to_string(), false),
            _ => ("unknown".to_string(), false),
        };
    }
    ("unknown".to_string(), false)
}

pub fn parse_azure_threads_response(value: &Value) -> Vec<ExistingPrCommentThread> {
    let Some(threads) = value.get("value").and_then(|v| v.as_array()) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for thread in threads {
        if thread
            .get("isDeleted")
            .and_then(|v| v.as_bool())
            .unwrap_or(false)
        {
            continue;
        }
        let Some(id) = thread.get("id").and_then(|v| v.as_u64()) else {
            continue;
        };
        let (status, is_resolved) =
            map_azure_thread_status(thread.get("status").unwrap_or(&Value::Null));

        let raw_comments = thread
            .get("comments")
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default();
        let comments: Vec<ExistingPrThreadComment> = raw_comments
            .into_iter()
            .filter_map(|c| {
                if c.get("isDeleted")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false)
                {
                    return None;
                }
                let content = c.get("content").and_then(|v| v.as_str())?.trim();
                if content.is_empty() {
                    return None;
                }
                Some(ExistingPrThreadComment {
                    id: c.get("id").and_then(|v| v.as_u64()),
                    author: c
                        .pointer("/author/displayName")
                        .and_then(|v| v.as_str())
                        .unwrap_or("Unknown")
                        .to_string(),
                    content: content.to_string(),
                    published_date: c
                        .get("publishedDate")
                        .and_then(|v| v.as_str())
                        .map(ToString::to_string),
                })
            })
            .collect();

        if comments.is_empty() {
            continue;
        }

        let file = thread
            .pointer("/threadContext/filePath")
            .and_then(|v| v.as_str())
            .map(|p| p.trim_start_matches('/').to_string())
            .filter(|p| !p.is_empty());

        let has_right = thread.pointer("/threadContext/rightFileStart/line").is_some()
            || thread.pointer("/threadContext/rightFileEnd/line").is_some();
        let has_left = thread.pointer("/threadContext/leftFileStart/line").is_some()
            || thread.pointer("/threadContext/leftFileEnd/line").is_some();
        let side = if has_left && !has_right {
            DiffLineSide::Original
        } else {
            DiffLineSide::Modified
        };

        let start_line = match side {
            DiffLineSide::Original => thread.pointer("/threadContext/leftFileStart/line"),
            DiffLineSide::Modified => thread.pointer("/threadContext/rightFileStart/line"),
        }
        .and_then(|v| v.as_u64())
        .map(|n| n as usize);
        let end_line = match side {
            DiffLineSide::Original => thread.pointer("/threadContext/leftFileEnd/line"),
            DiffLineSide::Modified => thread.pointer("/threadContext/rightFileEnd/line"),
        }
        .and_then(|v| v.as_u64())
        .map(|n| n as usize);

        let comment_type = if file.is_some() {
            if start_line.is_some() || end_line.is_some() {
                ReviewCommentType::Line
            } else {
                ReviewCommentType::File
            }
        } else {
            ReviewCommentType::General
        };
        let line_range = if start_line.is_some() || end_line.is_some() {
            Some(ExistingPrCommentLineRange {
                start_line,
                end_line,
                side,
            })
        } else {
            None
        };

        out.push(ExistingPrCommentThread {
            id,
            status,
            is_resolved,
            comment_type,
            file,
            line_range,
            comments,
        });
    }
    out
}

fn azure_vote_code(action: PrVoteAction) -> anyhow::Result<i32> {
    match action {
        PrVoteAction::Approve => Ok(10),
        PrVoteAction::ApproveWithSuggestions => Ok(5),
        PrVoteAction::WaitForAuthor => Ok(-5),
        PrVoteAction::Reject => Ok(-10),
        other => anyhow::bail!("Vote action '{}' is not supported on Azure DevOps.", other.label()),
    }
}

fn build_azure_thread_payload(content: &str, request: &PostPrCommentRequest) -> Value {
    let mut payload = json!({
        "status": 1,
        "comments": [{
            "parentCommentId": 0,
            "content": content,
            "commentType": 1
        }]
    });

    if let Some(file) = request.file.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        let normalized = file.replace('\\', "/");
        let file_path = if normalized.starts_with('/') {
            normalized
        } else {
            format!("/{normalized}")
        };
        match request.comment_type {
            ReviewCommentType::File => {
                payload["threadContext"] = json!({
                    "filePath": file_path
                });
            }
            ReviewCommentType::Line => {
                if let Some(end_line) = request.line {
                    let start_line = request.start_line.unwrap_or(end_line).min(end_line);
                    let (final_end_line, end_offset) = match request.line_length {
                        Some(len) => (end_line, len + 1),
                        None => (end_line + 1, 1),
                    };
                    let (start_key, end_key) = match request.side {
                        DiffLineSide::Original => ("leftFileStart", "leftFileEnd"),
                        DiffLineSide::Modified => ("rightFileStart", "rightFileEnd"),
                    };
                    payload["threadContext"] = json!({
                        "filePath": file_path,
                        start_key: { "line": start_line, "offset": 1 },
                        end_key: { "line": final_end_line, "offset": end_offset }
                    });
                }
            }
            ReviewCommentType::General => {}
        }
    }

    payload
}

pub fn parse_azure_iteration_changes(value: &Value) -> (Vec<PrChangedFile>, Option<usize>) {
    let entries = value
        .get("changeEntries")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    let mut files = Vec::new();
    for entry in entries {
        let change_type = entry
            .get("changeType")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        let is_folder = entry
            .pointer("/item/isFolder")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        if is_folder {
            continue;
        }
        let status = if change_type.contains("rename") {
            PrDiffStatus::Renamed
        } else if change_type.contains("add") {
            PrDiffStatus::Added
        } else if change_type.contains("delete") {
            PrDiffStatus::Deleted
        } else if change_type.contains("edit") {
            PrDiffStatus::Modified
        } else {
            PrDiffStatus::Unknown
        };
        let path_raw = entry
            .pointer("/item/path")
            .or_else(|| entry.get("originalPath"))
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim()
            .replace('\\', "/");
        let path = path_raw.trim_start_matches('/').to_string();
        if path.is_empty() {
            continue;
        }
        let previous_path = entry
            .get("originalPath")
            .and_then(|v| v.as_str())
            .map(|p| p.trim().replace('\\', "/").trim_start_matches('/').to_string())
            .filter(|p| !p.is_empty() && *p != path);
        let orig_oid = entry
            .pointer("/item/originalObjectId")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        let obj_oid = entry
            .pointer("/item/objectId")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        let fingerprint = if !orig_oid.is_empty() || !obj_oid.is_empty() {
            Some(format!("{orig_oid}:{obj_oid}"))
        } else {
            None
        };
        files.push(PrChangedFile {
            path,
            previous_path,
            status,
            additions: None,
            deletions: None,
            fingerprint,
            patch: None,
            is_binary: false,
        });
    }
    let next_skip = value
        .get("nextSkip")
        .and_then(|v| v.as_u64())
        .map(|n| n as usize)
        .filter(|&n| n > 0);
    (files, next_skip)
}

pub fn parse_azure_reviewers(value: &Value) -> Vec<PrReviewer> {
    let Some(arr) = value.get("reviewers").and_then(|v| v.as_array()) else {
        return Vec::new();
    };
    arr.iter()
        .map(|r| {
            let vote = r.get("vote").and_then(|v| v.as_i64()).unwrap_or(0);
            let vote_label = match vote {
                10 => "Approved",
                5 => "Approved with suggestions",
                -5 => "Waiting for author",
                -10 => "Rejected",
                _ => "No vote",
            }
            .to_string();
            PrReviewer {
                display_name: r
                    .get("displayName")
                    .and_then(|v| v.as_str())
                    .unwrap_or("Reviewer")
                    .to_string(),
                unique_name: r
                    .get("uniqueName")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string(),
                vote_label,
                is_approved: vote >= 5,
                is_rejected: vote <= -5,
                is_required: r
                    .get("isRequired")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false),
            }
        })
        .collect()
}

fn connection_data_url(org_url: &str) -> String {
    format!("{org_url}/_apis/connectionData?api-version={AZURE_CONNECTION_DATA_API_VERSION}")
}

fn format_azure_error_body(body: &str) -> String {
    let trimmed = body.trim();
    if trimmed.is_empty() {
        return "empty response body".to_string();
    }
    if let Ok(json) = serde_json::from_str::<Value>(trimmed)
        && let Some(msg) = json
            .get("message")
            .or_else(|| json.get("Message"))
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
    {
        return msg.to_string();
    }
    let lower = trimmed.to_ascii_lowercase();
    if lower.starts_with("<!doctype html") || lower.starts_with("<html") {
        return "Unexpected HTML response (check your Azure DevOps organization URL and PAT)."
            .to_string();
    }
    let collapsed = trimmed.split_whitespace().collect::<Vec<_>>().join(" ");
    const MAX_LEN: usize = 240;
    if collapsed.chars().count() > MAX_LEN {
        let prefix: String = collapsed.chars().take(MAX_LEN).collect();
        format!("{prefix}...")
    } else {
        collapsed
    }
}

fn strip_refs_heads(r: &str) -> String {
    r.trim()
        .strip_prefix("refs/heads/")
        .unwrap_or(r.trim())
        .to_string()
}

pub fn parse_azure_org_setting(org: &str) -> Option<(String, Option<String>)> {
    let trimmed = org.trim().trim_end_matches('/');
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
        let parsed = Url::parse(trimmed).ok()?;
        let host = parsed.host_str()?.to_ascii_lowercase();
        if let Some(org_name) = host.strip_suffix(".visualstudio.com") {
            let org_clean = org_name.trim();
            if org_clean.is_empty() {
                return None;
            }
            return Some((org_clean.to_string(), Some(host)));
        }
        if host == "dev.azure.com" {
            let first = parsed
                .path_segments()?
                .filter(|s| !s.is_empty())
                .map(percent_decode)
                .next()?;
            return Some((first, None));
        }
        return None;
    }
    Some((trimmed.to_string(), None))
}

pub(crate) fn urlencoding_segment(seg: &str) -> String {
    url::form_urlencoded::byte_serialize(seg.as_bytes())
        .collect::<String>()
        .replace('+', "%20")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_org_url() {
        assert_eq!(normalize_org_url("my-org"), "https://dev.azure.com/my-org");
        assert_eq!(
            normalize_org_url("https://dev.azure.com/my-org/"),
            "https://dev.azure.com/my-org"
        );
    }

    #[test]
    fn parses_azure_pr_and_remote_urls() {
        let pr1 = parse_azure_pr_url(
            "https://dev.azure.com/MyOrg/My%20Project/_git/api-core/pullrequest/142",
        )
        .unwrap();
        assert_eq!(pr1.org, "MyOrg");
        assert_eq!(pr1.project, "My Project");
        assert_eq!(pr1.repo_name, "api-core");
        assert_eq!(pr1.pr_number, 142);

        let pr2 = parse_azure_pr_url(
            "https://myorg.visualstudio.com/DefaultCollection/Proj/_git/Repo/pullrequest/99",
        )
        .unwrap();
        assert_eq!(pr2.org, "myorg");
        assert_eq!(pr2.project, "Proj");
        assert_eq!(pr2.repo_name, "Repo");
        assert_eq!(pr2.pr_number, 99);

        let ssh = parse_azure_remote_url("git@ssh.dev.azure.com:v3/MyOrg/My%20Proj/MyRepo").unwrap();
        assert_eq!(ssh.org, "MyOrg");
        assert_eq!(ssh.project, "My Proj");
        assert_eq!(ssh.repo_name, "MyRepo");

        let https = parse_azure_remote_url(
            "https://myorg.visualstudio.com/DefaultCollection/Proj/_git/Repo.git",
        )
        .unwrap();
        assert_eq!(https.org, "myorg");
        assert_eq!(https.project, "Proj");
        assert_eq!(https.repo_name, "Repo");
    }

    #[test]
    fn maps_azure_thread_statuses_and_filters_deleted_or_empty() {
        assert_eq!(map_azure_thread_status(&json!(1)), ("active".into(), false));
        assert_eq!(map_azure_thread_status(&json!(2)), ("fixed".into(), true));
        assert_eq!(map_azure_thread_status(&json!(3)), ("wontFix".into(), true));
        assert_eq!(map_azure_thread_status(&json!(4)), ("closed".into(), true));
        assert_eq!(map_azure_thread_status(&json!(5)), ("byDesign".into(), true));
        assert_eq!(map_azure_thread_status(&json!(6)), ("pending".into(), false));
        assert_eq!(
            map_azure_thread_status(&json!("wontFix")),
            ("wontFix".into(), true)
        );

        let payload = json!({
            "value": [
                {
                    "id": 10,
                    "status": 1,
                    "isDeleted": false,
                    "threadContext": {
                        "filePath": "/src/main.rs",
                        "rightFileStart": { "line": 12 },
                        "rightFileEnd": { "line": 14 }
                    },
                    "comments": [
                        { "id": 1, "content": "  ", "author": { "displayName": "A" } },
                        { "id": 2, "content": "Fix this", "author": { "displayName": "Alice" } },
                        { "id": 3, "isDeleted": true, "content": "Gone", "author": { "displayName": "B" } }
                    ]
                },
                {
                    "id": 11,
                    "status": 2,
                    "isDeleted": true,
                    "comments": [{ "id": 4, "content": "Deleted thread" }]
                }
            ]
        });

        let threads = parse_azure_threads_response(&payload);
        assert_eq!(threads.len(), 1);
        assert_eq!(threads[0].id, 10);
        assert_eq!(threads[0].file.as_deref(), Some("src/main.rs"));
        assert_eq!(threads[0].comments.len(), 1);
        assert_eq!(threads[0].comments[0].content, "Fix this");
    }

    #[test]
    fn parse_pr_metadata_extracts_head_and_merge_commit_shas() {
        let client = AzureDevOpsClient::new("myorg".into(), "myproj".into(), "pat".into()).unwrap();
        let item = json!({
            "pullRequestId": 142,
            "title": "Fix race",
            "description": "Details",
            "sourceRefName": "refs/heads/fix/race",
            "targetRefName": "refs/heads/main",
            "createdBy": { "displayName": "Alice", "uniqueName": "alice@acme.dev" },
            "repository": { "id": "repo-1", "name": "my-repo", "project": { "name": "myproj" } },
            "lastMergeSourceCommit": { "commitId": "  head1234  " },
            "lastMergeCommit": { "commitId": "merge5678" }
        });
        let meta = client.parse_pr_metadata(&item, "https://dev.azure.com/myorg", "myproj");
        assert_eq!(meta.head_commit_sha.as_deref(), Some("head1234"));
        assert_eq!(meta.merge_commit_sha.as_deref(), Some("merge5678"));
    }

    #[test]
    fn connection_data_url_uses_preview_api_version() {
        assert_eq!(
            connection_data_url("https://dev.azure.com/my-org"),
            "https://dev.azure.com/my-org/_apis/connectionData?api-version=7.1-preview.1"
        );
    }

    #[test]
    fn formats_azure_error_bodies_cleanly() {
        assert_eq!(format_azure_error_body("   "), "empty response body");

        let json_err = r#"{"$id":"1","message":"The resource cannot be found.","typeName":"Microsoft.VisualStudio.Services.WebApi.VssResourceNotFoundException"}"#;
        assert_eq!(
            format_azure_error_body(json_err),
            "The resource cannot be found."
        );

        let html_err = "<!DOCTYPE html><html><head><title>Sign In</title></head></html>";
        assert_eq!(
            format_azure_error_body(html_err),
            "Unexpected HTML response (check your Azure DevOps organization URL and PAT)."
        );

        let long_text = format!("  {}  ", "a".repeat(300));
        let formatted = format_azure_error_body(&long_text);
        assert_eq!(formatted.chars().count(), 243);
        assert!(formatted.ends_with("..."));
    }

    #[test]
    fn builds_azure_payloads_for_left_right_multiline_and_file_comments() {
        let left_multi = PostPrCommentRequest {
            comment_type: ReviewCommentType::Line,
            file: Some("src/lib.rs".into()),
            side: DiffLineSide::Original,
            start_line: Some(10),
            line: Some(14),
            start_line_length: None,
            line_length: Some(20),
            comment: "Deleted range".into(),
            attribution: CommentAttribution::None,
            thread_id: None,
        };
        let payload = build_azure_thread_payload("Deleted range", &left_multi);
        assert_eq!(payload["threadContext"]["filePath"], "/src/lib.rs");
        assert_eq!(payload["threadContext"]["leftFileStart"]["line"], 10);
        assert_eq!(payload["threadContext"]["leftFileEnd"]["line"], 14);
        assert_eq!(payload["threadContext"]["leftFileEnd"]["offset"], 21);
        assert!(payload["threadContext"].get("rightFileStart").is_none());

        let file_req = PostPrCommentRequest {
            comment_type: ReviewCommentType::File,
            file: Some("src/main.rs".into()),
            side: DiffLineSide::Modified,
            start_line: None,
            line: None,
            start_line_length: None,
            line_length: None,
            comment: "Whole file note".into(),
            attribution: CommentAttribution::None,
            thread_id: None,
        };
        let file_payload = build_azure_thread_payload("Whole file note", &file_req);
        assert_eq!(file_payload["threadContext"]["filePath"], "/src/main.rs");
        assert!(file_payload["threadContext"].get("rightFileStart").is_none());
        assert!(file_payload["threadContext"].get("leftFileStart").is_none());
    }

    #[test]
    fn parses_azure_left_side_and_file_threads_and_votes() {
        let threads_json = json!({
            "value": [
                {
                    "id": 1,
                    "status": "active",
                    "comments": [{ "id": 1, "content": "Old line", "author": { "displayName": "A" } }],
                    "threadContext": {
                        "filePath": "/src/a.rs",
                        "leftFileStart": { "line": 3 },
                        "leftFileEnd": { "line": 5 }
                    }
                },
                {
                    "id": 2,
                    "status": "fixed",
                    "comments": [{ "id": 1, "content": "File note", "author": { "displayName": "B" } }],
                    "threadContext": { "filePath": "/src/b.rs" }
                }
            ]
        });
        let threads = parse_azure_threads_response(&threads_json);
        assert_eq!(threads.len(), 2);
        assert_eq!(threads[0].comment_type, ReviewCommentType::Line);
        assert_eq!(threads[0].line_range.as_ref().unwrap().side, DiffLineSide::Original);
        assert_eq!(threads[1].comment_type, ReviewCommentType::File);
        assert!(threads[1].is_resolved);

        assert_eq!(azure_vote_code(PrVoteAction::Approve).unwrap(), 10);
        assert_eq!(azure_vote_code(PrVoteAction::ApproveWithSuggestions).unwrap(), 5);
        assert_eq!(azure_vote_code(PrVoteAction::WaitForAuthor).unwrap(), -5);
        assert_eq!(azure_vote_code(PrVoteAction::Reject).unwrap(), -10);
        assert!(azure_vote_code(PrVoteAction::RequestChanges).is_err());
    }
}
