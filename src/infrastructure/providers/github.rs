use std::collections::{HashMap, HashSet};

use async_trait::async_trait;
use serde_json::{Value, json};
use url::Url;

use crate::domain::{
    DiffLineSide, ExistingPrCommentLineRange, ExistingPrCommentThread, ExistingPrThreadComment,
    ParsedPrUrl, ParsedRemoteUrl, PostPrCommentRequest, PrChangedFile, PrDiffStatus, PrHostType,
    PrMetadata, PrReviewer, PrSearchType, PrVoteAction, ReviewCommentType, TicketData,
};
use crate::infrastructure::constants::format_pr_comment_body;
use crate::infrastructure::git::{normalize_safe_rel_path, validate_commit_ref};
use crate::infrastructure::providers::{
    CodeReviewProvider, IssueTrackerProvider, build_http_client,
};

const GITHUB_API_BASE: &str = "https://api.github.com";

#[derive(Debug, Clone)]
pub struct GitHubClient {
    http: reqwest::Client,
    default_owner: String,
    token: String,
}

impl GitHubClient {
    pub fn new(default_owner: String, token: String) -> anyhow::Result<Self> {
        Ok(Self {
            http: build_http_client()?,
            default_owner: default_owner.trim().to_string(),
            token: token.trim().to_string(),
        })
    }

    fn apply_headers(&self, req: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
        req.header(reqwest::header::AUTHORIZATION, format!("Bearer {}", self.token))
            .header(reqwest::header::ACCEPT, "application/vnd.github+json")
            .header("X-GitHub-Api-Version", "2022-11-28")
            .header(reqwest::header::USER_AGENT, "Stitch-App")
    }

    fn get(&self, url: &str) -> reqwest::RequestBuilder {
        self.apply_headers(self.http.get(url))
    }

    fn post(&self, url: &str) -> reqwest::RequestBuilder {
        self.apply_headers(self.http.post(url))
    }

    async fn fetch_current_login(&self) -> anyhow::Result<String> {
        let resp = self.get(&format!("{GITHUB_API_BASE}/user")).send().await?;
        let status = resp.status();
        if !status.is_success() {
            let body = resp.text().await.unwrap_or_default();
            anyhow::bail!("GitHub /user failed (HTTP {status}): {body}");
        }
        let json: Value = resp.json().await?;
        json.get("login")
            .and_then(|v| v.as_str())
            .map(ToString::to_string)
            .ok_or_else(|| anyhow::anyhow!("GitHub /user response missing login"))
    }

    pub async fn test_connection(&self) -> anyhow::Result<String> {
        if self.token.is_empty() {
            anyhow::bail!("GitHub token is required.");
        }
        let login = self.fetch_current_login().await?;
        Ok(format!("Connected to GitHub API as @{login}."))
    }

    fn resolve_pr_coords(
        &self,
        pr_url_or_id: &str,
        remote_url: Option<&str>,
    ) -> anyhow::Result<(String, String, u64)> {
        if let Some(parsed) = parse_github_pr_url(pr_url_or_id) {
            return Ok((parsed.org, parsed.repo_name, parsed.pr_number));
        }

        let trimmed = pr_url_or_id.trim();
        let parts: Vec<&str> = trimmed.split('/').filter(|s| !s.is_empty()).collect();
        if parts.len() == 3
            && let Ok(num) = parts[2].parse::<u64>()
        {
            return Ok((parts[0].to_string(), parts[1].to_string(), num));
        }

        if let Some(remote) = remote_url.and_then(parse_github_remote_url)
            && let Ok(num) = trimmed.parse::<u64>()
        {
            return Ok((remote.org, remote.repo_name, num));
        }

        anyhow::bail!("Could not resolve GitHub PR owner/repo/number from '{pr_url_or_id}'.")
    }

    async fn search_prs_query(&self, q: &str) -> anyhow::Result<Vec<PrMetadata>> {
        let url = format!("{GITHUB_API_BASE}/search/issues");
        let resp = self
            .get(&url)
            .query(&[("q", q), ("per_page", "50")])
            .send()
            .await?;
        let status = resp.status();
        if !status.is_success() {
            let body = resp.text().await.unwrap_or_default();
            anyhow::bail!("GitHub search/issues failed (HTTP {status}): {body}");
        }
        let json: Value = resp.json().await?;
        let items = json
            .get("items")
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default();
        Ok(items.iter().filter_map(parse_search_issue_pr).collect())
    }
}

#[async_trait]
impl CodeReviewProvider for GitHubClient {
    fn parse_pr_url(&self, url: &str) -> Option<ParsedPrUrl> {
        parse_github_pr_url(url)
    }

    fn parse_remote_url(&self, remote_url: &str) -> Option<ParsedRemoteUrl> {
        parse_github_remote_url(remote_url)
    }

    async fn get_pr_details(
        &self,
        pr_url_or_id: &str,
        remote_url: Option<&str>,
    ) -> anyhow::Result<PrMetadata> {
        let (owner, repo, number) = self.resolve_pr_coords(pr_url_or_id, remote_url)?;
        let url = format!("{GITHUB_API_BASE}/repos/{owner}/{repo}/pulls/{number}");
        let resp = self.get(&url).send().await?;
        let status = resp.status();
        if !status.is_success() {
            let body = resp.text().await.unwrap_or_default();
            anyhow::bail!("GitHub get_pr_details failed (HTTP {status}): {body}");
        }
        let json: Value = resp.json().await?;
        Ok(parse_pull_details(&json, &owner, &repo))
    }

    async fn get_project_prs(&self, search_type: PrSearchType) -> anyhow::Result<Vec<PrMetadata>> {
        if self.token.is_empty() {
            anyhow::bail!("GitHub token is required.");
        }
        let login = self.fetch_current_login().await?;
        let base_scope = if !self.default_owner.is_empty() {
            format!("user:{} is:pr is:open", self.default_owner)
        } else if search_type == PrSearchType::All {
            format!("involves:{login} is:pr is:open")
        } else {
            "is:pr is:open".to_string()
        };

        match search_type {
            PrSearchType::Created => {
                let q = format!("{base_scope} author:{login}");
                self.search_prs_query(&q).await
            }
            PrSearchType::All => self.search_prs_query(&base_scope).await,
            PrSearchType::Assigned => {
                let q1 = format!("{base_scope} review-requested:{login}");
                let q2 = format!("{base_scope} assignee:{login}");
                let (r1, r2) = tokio::join!(self.search_prs_query(&q1), self.search_prs_query(&q2));
                let mut combined = Vec::new();
                let mut seen = HashSet::new();
                for list in [r1?, r2?] {
                    for pr in list {
                        let key = (
                            pr.repository_id
                                .clone()
                                .unwrap_or_else(|| pr.repository_name.clone())
                                .to_ascii_lowercase(),
                            pr.id.clone(),
                        );
                        if seen.insert(key) {
                            combined.push(pr);
                        }
                    }
                }
                Ok(combined)
            }
        }
    }

    async fn get_linked_tickets(
        &self,
        pr_url_or_id: &str,
        repo_id_or_remote: Option<&str>,
    ) -> anyhow::Result<Vec<String>> {
        let (owner, repo, number) = self.resolve_pr_coords(pr_url_or_id, repo_id_or_remote)?;
        let details = self.get_pr_details(pr_url_or_id, repo_id_or_remote).await?;
        let _ = number;
        Ok(parse_github_linked_issues(&details.description, &owner, &repo))
    }

    async fn get_pr_comment_threads(
        &self,
        pr_url_or_id: &str,
        remote_url: Option<&str>,
    ) -> anyhow::Result<Vec<ExistingPrCommentThread>> {
        let (owner, repo, number) = self.resolve_pr_coords(pr_url_or_id, remote_url)?;
        let review_url =
            format!("{GITHUB_API_BASE}/repos/{owner}/{repo}/pulls/{number}/comments?per_page=100");
        let issue_url =
            format!("{GITHUB_API_BASE}/repos/{owner}/{repo}/issues/{number}/comments?per_page=100");

        let (rev_resp, iss_resp) = tokio::join!(self.get(&review_url).send(), self.get(&issue_url).send());
        let rev_resp = rev_resp?;
        if !rev_resp.status().is_success() {
            let status = rev_resp.status();
            let body = rev_resp.text().await.unwrap_or_default();
            anyhow::bail!("GitHub pull comments failed (HTTP {status}): {body}");
        }
        let iss_resp = iss_resp?;
        if !iss_resp.status().is_success() {
            let status = iss_resp.status();
            let body = iss_resp.text().await.unwrap_or_default();
            anyhow::bail!("GitHub issue comments failed (HTTP {status}): {body}");
        }

        let rev_json: Vec<Value> = rev_resp.json().await.unwrap_or_default();
        let iss_json: Vec<Value> = iss_resp.json().await.unwrap_or_default();
        Ok(group_github_comments(&rev_json, &iss_json))
    }

    async fn post_pr_comment(
        &self,
        pr_url_or_id: &str,
        request: &PostPrCommentRequest,
        remote_url: Option<&str>,
    ) -> anyhow::Result<()> {
        let (owner, repo, number) = self.resolve_pr_coords(pr_url_or_id, remote_url)?;
        let body_text = format_pr_comment_body(&request.comment, request.attribution);

        if let Some(thread_id) = request.thread_id
            && matches!(
                request.comment_type,
                ReviewCommentType::Line | ReviewCommentType::File
            )
        {
            let url = format!(
                "{GITHUB_API_BASE}/repos/{owner}/{repo}/pulls/{number}/comments/{thread_id}/replies"
            );
            let resp = self
                .post(&url)
                .json(&json!({ "body": body_text }))
                .send()
                .await?;
            let status = resp.status();
            if !status.is_success() {
                let text = resp.text().await.unwrap_or_default();
                anyhow::bail!("GitHub reply failed (HTTP {status}): {text}");
            }
            return Ok(());
        }

        if matches!(
            request.comment_type,
            ReviewCommentType::Line | ReviewCommentType::File
        ) && let Some(file) = request.file.as_deref()
            && (request.comment_type == ReviewCommentType::File || request.line.is_some())
        {
            let pr_url = format!("{GITHUB_API_BASE}/repos/{owner}/{repo}/pulls/{number}");
            let pr_resp = self.get(&pr_url).send().await?;
            let pr_status = pr_resp.status();
            if !pr_status.is_success() {
                let text = pr_resp.text().await.unwrap_or_default();
                anyhow::bail!("GitHub get head SHA failed (HTTP {pr_status}): {text}");
            }
            let pr_json: Value = pr_resp.json().await?;
            let commit_id = pr_json
                .pointer("/head/sha")
                .and_then(|v| v.as_str())
                .ok_or_else(|| anyhow::anyhow!("GitHub PR missing head.sha"))?;

            let comment_url =
                format!("{GITHUB_API_BASE}/repos/{owner}/{repo}/pulls/{number}/comments");
            let payload = build_github_comment_payload(&body_text, commit_id, file, request);
            let resp = self.post(&comment_url).json(&payload).send().await?;
            let status = resp.status();
            if !status.is_success() {
                let text = resp.text().await.unwrap_or_default();
                anyhow::bail!("GitHub line comment failed (HTTP {status}): {text}");
            }
            return Ok(());
        }

        let issue_url =
            format!("{GITHUB_API_BASE}/repos/{owner}/{repo}/issues/{number}/comments");
        let resp = self
            .post(&issue_url)
            .json(&json!({ "body": body_text }))
            .send()
            .await?;
        let status = resp.status();
        if !status.is_success() {
            let text = resp.text().await.unwrap_or_default();
            anyhow::bail!("GitHub general comment failed (HTTP {status}): {text}");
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
        let (owner, repo, _number) = self.resolve_pr_coords(pr_url_or_id, remote_url)?;
        let encoded_path = safe_path
            .split('/')
            .map(|seg| {
                url::form_urlencoded::byte_serialize(seg.as_bytes())
                    .collect::<String>()
                    .replace('+', "%20")
            })
            .collect::<Vec<_>>()
            .join("/");
        let url = format!("{GITHUB_API_BASE}/repos/{owner}/{repo}/contents/{encoded_path}");
        let resp = self
            .http
            .get(&url)
            .header(reqwest::header::AUTHORIZATION, format!("Bearer {}", self.token))
            .header(reqwest::header::ACCEPT, "application/vnd.github.raw+json")
            .header("X-GitHub-Api-Version", "2022-11-28")
            .header(reqwest::header::USER_AGENT, "Stitch-App")
            .query(&[("ref", sha.as_str())])
            .send()
            .await?;
        let status = resp.status();
        if status == reqwest::StatusCode::NOT_FOUND {
            return Ok(None);
        }
        if !status.is_success() {
            let text = resp.text().await.unwrap_or_default();
            anyhow::bail!("GitHub get_file_at_commit failed (HTTP {status}): {text}");
        }
        Ok(Some(resp.text().await?))
    }

    async fn get_pr_changed_files(
        &self,
        pr_url_or_id: &str,
        remote_url: Option<&str>,
    ) -> anyhow::Result<(Option<String>, Option<String>, Vec<PrChangedFile>)> {
        let (owner, repo, number) = self.resolve_pr_coords(pr_url_or_id, remote_url)?;
        let pr_url = format!("{GITHUB_API_BASE}/repos/{owner}/{repo}/pulls/{number}");
        let pr_resp = self.get(&pr_url).send().await?;
        let pr_status = pr_resp.status();
        if !pr_status.is_success() {
            let body = pr_resp.text().await.unwrap_or_default();
            anyhow::bail!("GitHub get_pr_changed_files PR details failed (HTTP {pr_status}): {body}");
        }
        let pr_json: Value = pr_resp.json().await?;
        let base_sha = pr_json
            .pointer("/base/sha")
            .and_then(|v| v.as_str())
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        let head_sha = pr_json
            .pointer("/head/sha")
            .and_then(|v| v.as_str())
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());

        let mut files = Vec::new();
        for page in 1..=5u32 {
            let url = format!("{GITHUB_API_BASE}/repos/{owner}/{repo}/pulls/{number}/files");
            let resp = self
                .get(&url)
                .query(&[("per_page", "100"), ("page", &page.to_string())])
                .send()
                .await?;
            let status = resp.status();
            if !status.is_success() {
                let body = resp.text().await.unwrap_or_default();
                anyhow::bail!("GitHub list PR files failed (HTTP {status}): {body}");
            }
            let items: Vec<Value> = resp.json().await.unwrap_or_default();
            let count = items.len();
            for item in &items {
                if let Some(f) = parse_github_changed_file(item) {
                    files.push(f);
                }
            }
            if count < 100 {
                break;
            }
        }

        Ok((base_sha, head_sha, files))
    }

    async fn get_pr_reviewers(
        &self,
        pr_url_or_id: &str,
        remote_url: Option<&str>,
    ) -> anyhow::Result<Vec<PrReviewer>> {
        let (owner, repo, number) = self.resolve_pr_coords(pr_url_or_id, remote_url)?;
        let pr_url = format!("{GITHUB_API_BASE}/repos/{owner}/{repo}/pulls/{number}");
        let rev_url =
            format!("{GITHUB_API_BASE}/repos/{owner}/{repo}/pulls/{number}/reviews?per_page=100");
        let (pr_resp, rev_resp) = tokio::join!(self.get(&pr_url).send(), self.get(&rev_url).send());
        let pr_resp = pr_resp?;
        if !pr_resp.status().is_success() {
            let status = pr_resp.status();
            let body = pr_resp.text().await.unwrap_or_default();
            anyhow::bail!("GitHub get_pr_reviewers PR failed (HTTP {status}): {body}");
        }
        let pr_json: Value = pr_resp.json().await?;
        let reviews_json: Vec<Value> = match rev_resp {
            Ok(r) if r.status().is_success() => r.json().await.unwrap_or_default(),
            _ => Vec::new(),
        };
        Ok(parse_github_reviewers(&pr_json, &reviews_json))
    }

    async fn submit_pr_vote(
        &self,
        pr_url_or_id: &str,
        action: PrVoteAction,
        summary: Option<&str>,
        remote_url: Option<&str>,
    ) -> anyhow::Result<()> {
        let event = github_review_event(action)?;
        let body_text = summary.map(str::trim).unwrap_or("");
        if action.requires_summary(PrHostType::GitHub) && body_text.is_empty() {
            anyhow::bail!(
                "A summary comment is required when submitting '{}'.",
                action.label()
            );
        }
        let (owner, repo, number) = self.resolve_pr_coords(pr_url_or_id, remote_url)?;
        let url = format!("{GITHUB_API_BASE}/repos/{owner}/{repo}/pulls/{number}/reviews");
        let payload = json!({
            "event": event,
            "body": body_text
        });
        let resp = self.post(&url).json(&payload).send().await?;
        let status = resp.status();
        if !status.is_success() {
            let text = resp.text().await.unwrap_or_default();
            anyhow::bail!("GitHub submit_pr_vote failed (HTTP {status}): {text}");
        }
        Ok(())
    }
}

#[async_trait]
impl IssueTrackerProvider for GitHubClient {
    async fn fetch_ticket(&self, ticket_id: &str) -> anyhow::Result<TicketData> {
        let parts: Vec<&str> = ticket_id
            .trim()
            .split('/')
            .filter(|s| !s.is_empty())
            .collect();
        if parts.len() != 3 {
            anyhow::bail!("Expected GitHub ticket format 'owner/repo/number', got '{ticket_id}'");
        }
        let url = format!(
            "{GITHUB_API_BASE}/repos/{}/{}/issues/{}",
            parts[0], parts[1], parts[2]
        );
        let resp = self.get(&url).send().await?;
        let status = resp.status();
        if !status.is_success() {
            let text = resp.text().await.unwrap_or_default();
            anyhow::bail!("GitHub fetch_ticket failed (HTTP {status}): {text}");
        }
        let json: Value = resp.json().await?;
        Ok(TicketData {
            id: Some(ticket_id.trim().to_string()),
            title: json
                .get("title")
                .and_then(|v| v.as_str())
                .unwrap_or_default()
                .to_string(),
            description: json
                .get("body")
                .and_then(|v| v.as_str())
                .unwrap_or_default()
                .to_string(),
            acceptance_criteria: None,
        })
    }

    async fn search_tickets(&self, query: &str) -> anyhow::Result<Vec<TicketData>> {
        let q = if self.default_owner.is_empty() {
            format!("is:issue {query}")
        } else {
            format!("user:{} is:issue {query}", self.default_owner)
        };
        let url = format!("{GITHUB_API_BASE}/search/issues");
        let resp = self
            .get(&url)
            .query(&[("q", q.as_str()), ("per_page", "10")])
            .send()
            .await?;
        let status = resp.status();
        if !status.is_success() {
            let text = resp.text().await.unwrap_or_default();
            anyhow::bail!("GitHub search_tickets failed (HTTP {status}): {text}");
        }
        let json: Value = resp.json().await?;
        let items = json
            .get("items")
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default();
        Ok(items
            .into_iter()
            .map(|item| TicketData {
                id: item
                    .get("number")
                    .and_then(|v| v.as_u64())
                    .map(|n| n.to_string()),
                title: item
                    .get("title")
                    .and_then(|v| v.as_str())
                    .unwrap_or_default()
                    .to_string(),
                description: item
                    .get("body")
                    .and_then(|v| v.as_str())
                    .unwrap_or_default()
                    .to_string(),
                acceptance_criteria: None,
            })
            .collect())
    }

    async fn create_ticket(
        &self,
        title: &str,
        description: &str,
        _acceptance_criteria: Option<&str>,
    ) -> anyhow::Result<TicketData> {
        anyhow::bail!(
            "Creating GitHub issues without a target repository is not supported ({title}: {} chars).",
            description.len()
        )
    }

    async fn add_comment(&self, ticket_id: &str, comment: &str) -> anyhow::Result<()> {
        let parts: Vec<&str> = ticket_id
            .trim()
            .split('/')
            .filter(|s| !s.is_empty())
            .collect();
        if parts.len() != 3 {
            anyhow::bail!("Expected GitHub ticket format 'owner/repo/number', got '{ticket_id}'");
        }
        let url = format!(
            "{GITHUB_API_BASE}/repos/{}/{}/issues/{}/comments",
            parts[0], parts[1], parts[2]
        );
        let resp = self
            .post(&url)
            .json(&json!({ "body": comment }))
            .send()
            .await?;
        let status = resp.status();
        if !status.is_success() {
            let text = resp.text().await.unwrap_or_default();
            anyhow::bail!("GitHub add_comment failed (HTTP {status}): {text}");
        }
        Ok(())
    }
}

pub fn parse_github_pr_url(url: &str) -> Option<ParsedPrUrl> {
    let parsed = Url::parse(url.trim()).ok()?;
    let host = parsed.host_str()?.to_ascii_lowercase();
    if host != "github.com" && !host.ends_with(".github.com") {
        return None;
    }
    let segments: Vec<&str> = parsed.path_segments()?.filter(|s| !s.is_empty()).collect();
    if segments.len() >= 4 && segments[2].eq_ignore_ascii_case("pull") {
        let pr_number = segments[3].parse::<u64>().ok()?;
        return Some(ParsedPrUrl {
            org: segments[0].to_string(),
            project: String::new(),
            repo_name: segments[1].to_string(),
            pr_number,
        });
    }
    None
}

pub fn parse_github_remote_url(remote_url: &str) -> Option<ParsedRemoteUrl> {
    let trimmed = remote_url.trim();
    if let Some(after_git) = trimmed.strip_prefix("git@")
        && let Some((host, rest)) = after_git.split_once(':')
    {
        let host_lower = host.to_ascii_lowercase();
        if host_lower == "github.com" || host_lower.ends_with(".github.com") {
            let parts: Vec<&str> = rest.split('/').filter(|s| !s.is_empty()).collect();
            if parts.len() >= 2 {
                return Some(ParsedRemoteUrl {
                    org: parts[0].to_string(),
                    project: String::new(),
                    repo_name: parts[1].trim_end_matches(".git").to_string(),
                });
            }
        }
    }
    let parsed = Url::parse(trimmed).ok()?;
    let host = parsed.host_str()?.to_ascii_lowercase();
    if host != "github.com" && !host.ends_with(".github.com") {
        return None;
    }
    let segments: Vec<&str> = parsed.path_segments()?.filter(|s| !s.is_empty()).collect();
    if segments.len() >= 2 {
        return Some(ParsedRemoteUrl {
            org: segments[0].to_string(),
            project: String::new(),
            repo_name: segments[1].trim_end_matches(".git").to_string(),
        });
    }
    None
}

pub fn parse_github_linked_issues(body: &str, owner: &str, repo: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    let bytes = body.as_bytes();

    // 1. Full URLs: https://github.com/{o}/{r}/issues/{num}
    let mut rest = body;
    while let Some(pos) = rest.find("github.com/") {
        let after = &rest[pos + "github.com/".len()..];
        let end = after
            .find(|c: char| c.is_whitespace() || matches!(c, ')' | ']' | '"' | '\'' | '<' | '>'))
            .unwrap_or(after.len());
        let path = &after[..end];
        let segs: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
        if segs.len() >= 4
            && segs[2].eq_ignore_ascii_case("issues")
            && let Some(num) = take_leading_digits(segs[3])
        {
            let key = format!("{}/{}/{}", segs[0], segs[1], num);
            if seen.insert(key.to_ascii_lowercase()) {
                out.push(key);
            }
        }
        rest = &after[end..];
    }

    // 2. Relative `issues/{num}`
    let mut idx = 0;
    while let Some(rel) = body[idx..].find("issues/") {
        let abs = idx + rel;
        let prev_ok = abs == 0
            || !(bytes[abs - 1].is_ascii_alphanumeric() || bytes[abs - 1] == b'/' || bytes[abs - 1] == b'_');
        let after = &body[abs + "issues/".len()..];
        if prev_ok
            && let Some(num) = take_leading_digits(after)
            && !owner.is_empty()
            && !repo.is_empty()
        {
            let key = format!("{owner}/{repo}/{num}");
            if seen.insert(key.to_ascii_lowercase()) {
                out.push(key);
            }
        }
        idx = abs + "issues/".len();
    }

    // 3. `{o}/{r}#{num}` or `#{num}`
    for (pos, ch) in body.char_indices() {
        if ch != '#' {
            continue;
        }
        let after = &body[pos + 1..];
        let Some(num) = take_leading_digits(after) else {
            continue;
        };
        let prefix = &body[..pos];
        // Check if preceded by owner/repo
        let token_start = prefix
            .rfind(|c: char| c.is_whitespace() || matches!(c, '(' | '[' | ',' | ';' | ':'))
            .map(|i| i + 1)
            .unwrap_or(0);
        let token = &prefix[token_start..];
        if let Some((o, r)) = token.split_once('/')
            && !o.is_empty()
            && !r.is_empty()
            && is_github_slug(o)
            && is_github_slug(r)
        {
            let key = format!("{o}/{r}/{num}");
            if seen.insert(key.to_ascii_lowercase()) {
                out.push(key);
            }
            continue;
        }
        if token.is_empty() && !owner.is_empty() && !repo.is_empty() {
            let key = format!("{owner}/{repo}/{num}");
            if seen.insert(key.to_ascii_lowercase()) {
                out.push(key);
            }
        }
    }

    out
}

fn take_leading_digits(s: &str) -> Option<&str> {
    let len = s.bytes().take_while(|b| b.is_ascii_digit()).count();
    (len > 0).then(|| &s[..len])
}

fn is_github_slug(s: &str) -> bool {
    s.bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

pub fn group_github_comments(
    review_comments: &[Value],
    issue_comments: &[Value],
) -> Vec<ExistingPrCommentThread> {
    let mut threads_by_root: HashMap<u64, ExistingPrCommentThread> = HashMap::new();
    let mut order: Vec<u64> = Vec::new();

    for item in review_comments {
        let Some(id) = item.get("id").and_then(|v| v.as_u64()) else {
            continue;
        };
        let body = item
            .get("body")
            .and_then(|v| v.as_str())
            .unwrap_or_default()
            .trim();
        if body.is_empty() {
            continue;
        }
        let root_id = item
            .get("in_reply_to_id")
            .and_then(|v| v.as_u64())
            .unwrap_or(id);
        let author = item
            .pointer("/user/login")
            .and_then(|v| v.as_str())
            .unwrap_or("unknown")
            .to_string();
        let published_date = item
            .get("created_at")
            .and_then(|v| v.as_str())
            .map(ToString::to_string);

        let entry = threads_by_root.entry(root_id).or_insert_with(|| {
            order.push(root_id);
            let file = item
                .get("path")
                .and_then(|v| v.as_str())
                .map(|s| s.trim_start_matches('/').to_string());
            let subject_type = item
                .get("subject_type")
                .and_then(|v| v.as_str())
                .unwrap_or("");
            let side = if item
                .get("side")
                .and_then(|v| v.as_str())
                .is_some_and(|s| s.eq_ignore_ascii_case("LEFT"))
            {
                DiffLineSide::Original
            } else {
                DiffLineSide::Modified
            };
            let end_line = item
                .get("line")
                .or_else(|| item.get("original_line"))
                .and_then(|v| v.as_u64())
                .map(|n| n as usize);
            let start_line = item
                .get("start_line")
                .or_else(|| item.get("original_start_line"))
                .and_then(|v| v.as_u64())
                .map(|n| n as usize)
                .or(end_line);
            let comment_type = if subject_type.eq_ignore_ascii_case("file") || end_line.is_none() {
                ReviewCommentType::File
            } else {
                ReviewCommentType::Line
            };
            ExistingPrCommentThread {
                id: root_id,
                status: "active".to_string(),
                is_resolved: false,
                comment_type,
                file,
                line_range: if comment_type == ReviewCommentType::Line {
                    Some(ExistingPrCommentLineRange {
                        start_line,
                        end_line,
                        side,
                    })
                } else {
                    None
                },
                comments: Vec::new(),
            }
        });

        entry.comments.push(ExistingPrThreadComment {
            id: Some(id),
            author,
            content: body.to_string(),
            published_date,
        });
    }

    let mut out: Vec<ExistingPrCommentThread> = order
        .into_iter()
        .filter_map(|id| threads_by_root.remove(&id))
        .collect();

    for item in issue_comments {
        let Some(id) = item.get("id").and_then(|v| v.as_u64()) else {
            continue;
        };
        let body = item
            .get("body")
            .and_then(|v| v.as_str())
            .unwrap_or_default()
            .trim();
        if body.is_empty() {
            continue;
        }
        out.push(ExistingPrCommentThread {
            id,
            status: "active".to_string(),
            is_resolved: false,
            comment_type: ReviewCommentType::General,
            file: None,
            line_range: None,
            comments: vec![ExistingPrThreadComment {
                id: Some(id),
                author: item
                    .pointer("/user/login")
                    .and_then(|v| v.as_str())
                    .unwrap_or("unknown")
                    .to_string(),
                content: body.to_string(),
                published_date: item
                    .get("created_at")
                    .and_then(|v| v.as_str())
                    .map(ToString::to_string),
            }],
        });
    }

    out
}

fn github_review_event(action: PrVoteAction) -> anyhow::Result<&'static str> {
    match action {
        PrVoteAction::Approve => Ok("APPROVE"),
        PrVoteAction::RequestChanges => Ok("REQUEST_CHANGES"),
        PrVoteAction::Comment => Ok("COMMENT"),
        other => anyhow::bail!("Vote action '{}' is not supported on GitHub.", other.label()),
    }
}

fn build_github_comment_payload(
    body_text: &str,
    commit_id: &str,
    file: &str,
    request: &PostPrCommentRequest,
) -> Value {
    let path = file.trim().trim_start_matches('/').replace('\\', "/");
    if request.comment_type == ReviewCommentType::File {
        return json!({
            "body": body_text,
            "commit_id": commit_id,
            "path": path,
            "subject_type": "file"
        });
    }
    let side_str = match request.side {
        DiffLineSide::Original => "LEFT",
        DiffLineSide::Modified => "RIGHT",
    };
    let end_line = request.line.unwrap_or(1);
    let mut payload = json!({
        "body": body_text,
        "commit_id": commit_id,
        "path": path,
        "line": end_line,
        "side": side_str
    });
    if let Some(start_line) = request.start_line
        && start_line < end_line
    {
        payload["start_line"] = json!(start_line);
        payload["start_side"] = json!(side_str);
    }
    payload
}

fn parse_github_changed_file(item: &Value) -> Option<PrChangedFile> {
    let path = item
        .get("filename")
        .and_then(|v| v.as_str())
        .map(|s| s.trim().trim_start_matches('/').replace('\\', "/"))
        .filter(|s| !s.is_empty())?;
    let previous_path = item
        .get("previous_filename")
        .and_then(|v| v.as_str())
        .map(|s| s.trim().trim_start_matches('/').replace('\\', "/"))
        .filter(|s| !s.is_empty() && *s != path);
    let status = match item
        .get("status")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_ascii_lowercase()
        .as_str()
    {
        "added" => PrDiffStatus::Added,
        "removed" | "deleted" => PrDiffStatus::Deleted,
        "modified" | "changed" => PrDiffStatus::Modified,
        "renamed" => PrDiffStatus::Renamed,
        _ => PrDiffStatus::Unknown,
    };
    let additions = item.get("additions").and_then(|v| v.as_u64()).map(|n| n as usize);
    let deletions = item.get("deletions").and_then(|v| v.as_u64()).map(|n| n as usize);
    let fingerprint = item
        .get("sha")
        .and_then(|v| v.as_str())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let patch = item
        .get("patch")
        .and_then(|v| v.as_str())
        .map(ToString::to_string);
    let is_binary = patch.is_none()
        && additions.unwrap_or(0) == 0
        && deletions.unwrap_or(0) == 0
        && !matches!(status, PrDiffStatus::Renamed);
    Some(PrChangedFile {
        path,
        previous_path,
        status,
        additions,
        deletions,
        fingerprint,
        patch,
        is_binary,
    })
}

fn parse_github_reviewers(pr_json: &Value, reviews_json: &[Value]) -> Vec<PrReviewer> {
    let mut by_login: HashMap<String, PrReviewer> = HashMap::new();
    let mut order: Vec<String> = Vec::new();

    if let Some(requested) = pr_json.get("requested_reviewers").and_then(|v| v.as_array()) {
        for user in requested {
            if let Some(login) = user.get("login").and_then(|v| v.as_str()) {
                let key = login.to_ascii_lowercase();
                if let std::collections::hash_map::Entry::Vacant(e) = by_login.entry(key.clone()) {
                    order.push(key);
                    e.insert(PrReviewer {
                        display_name: login.to_string(),
                        unique_name: login.to_string(),
                        vote_label: "Requested".to_string(),
                        is_approved: false,
                        is_rejected: false,
                        is_required: false,
                    });
                }
            }
        }
    }

    for review in reviews_json {
        let Some(login) = review.pointer("/user/login").and_then(|v| v.as_str()) else {
            continue;
        };
        let state = review
            .get("state")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_ascii_uppercase();
        if state == "PENDING" || state == "DISMISSED" {
            continue;
        }
        let (vote_label, is_approved, is_rejected) = match state.as_str() {
            "APPROVED" => ("Approved", true, false),
            "CHANGES_REQUESTED" => ("Changes requested", false, true),
            "COMMENTED" => ("Commented", false, false),
            _ => continue,
        };
        let key = login.to_ascii_lowercase();
        let entry = by_login.entry(key.clone()).or_insert_with(|| {
            order.push(key);
            PrReviewer {
                display_name: login.to_string(),
                unique_name: login.to_string(),
                vote_label: String::new(),
                is_approved: false,
                is_rejected: false,
                is_required: false,
            }
        });
        // Keep decisive states over later plain comments when iterating chronologically.
        if vote_label != "Commented" || (!entry.is_approved && !entry.is_rejected) {
            entry.vote_label = vote_label.to_string();
            entry.is_approved = is_approved;
            entry.is_rejected = is_rejected;
        }
    }

    order
        .into_iter()
        .filter_map(|k| by_login.remove(&k))
        .collect()
}

fn parse_search_issue_pr(item: &Value) -> Option<PrMetadata> {
    let number = item.get("number").and_then(|v| v.as_u64())?;
    let html_url = item.get("html_url").and_then(|v| v.as_str());
    let (owner, repo) = html_url
        .and_then(parse_github_pr_url)
        .map(|p| (p.org, p.repo_name))
        .or_else(|| {
            let repo_url = item.get("repository_url").and_then(|v| v.as_str())?;
            let segs: Vec<&str> = repo_url.split('/').filter(|s| !s.is_empty()).collect();
            (segs.len() >= 2)
                .then(|| (segs[segs.len() - 2].to_string(), segs[segs.len() - 1].to_string()))
        })?;

    let login = item
        .pointer("/user/login")
        .and_then(|v| v.as_str())
        .unwrap_or("unknown")
        .to_string();

    Some(PrMetadata {
        id: number.to_string(),
        title: item
            .get("title")
            .and_then(|v| v.as_str())
            .unwrap_or_default()
            .to_string(),
        description: item
            .get("body")
            .and_then(|v| v.as_str())
            .unwrap_or_default()
            .to_string(),
        source_branch: String::new(),
        target_branch: String::new(),
        author: login.clone(),
        author_unique_name: login,
        repository_name: repo.clone(),
        repository_id: Some(format!("{owner}/{repo}")),
        host_type: PrHostType::GitHub,
        url: html_url.map(ToString::to_string),
        head_commit_sha: None,
        merge_commit_sha: None,
    })
}

fn parse_pull_details(item: &Value, owner: &str, repo: &str) -> PrMetadata {
    let number = item
        .get("number")
        .and_then(|v| v.as_u64())
        .map(|n| n.to_string())
        .unwrap_or_default();
    let login = item
        .pointer("/user/login")
        .and_then(|v| v.as_str())
        .unwrap_or("unknown")
        .to_string();

    PrMetadata {
        id: number,
        title: item
            .get("title")
            .and_then(|v| v.as_str())
            .unwrap_or_default()
            .to_string(),
        description: item
            .get("body")
            .and_then(|v| v.as_str())
            .unwrap_or_default()
            .to_string(),
        source_branch: item
            .pointer("/head/ref")
            .and_then(|v| v.as_str())
            .unwrap_or_default()
            .to_string(),
        target_branch: item
            .pointer("/base/ref")
            .and_then(|v| v.as_str())
            .unwrap_or_default()
            .to_string(),
        author: login.clone(),
        author_unique_name: login,
        repository_name: repo.to_string(),
        repository_id: Some(format!("{owner}/{repo}")),
        host_type: PrHostType::GitHub,
        url: item
            .get("html_url")
            .and_then(|v| v.as_str())
            .map(ToString::to_string),
        head_commit_sha: item
            .pointer("/head/sha")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string),
        merge_commit_sha: item
            .get("merge_commit_sha")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_github_urls_and_remotes() {
        let pr = parse_github_pr_url("https://github.com/octocat/hello-world/pull/42/files")
            .unwrap();
        assert_eq!(pr.org, "octocat");
        assert_eq!(pr.repo_name, "hello-world");
        assert_eq!(pr.pr_number, 42);

        let ssh = parse_github_remote_url("git@github.com:octocat/hello-world.git").unwrap();
        assert_eq!(ssh.org, "octocat");
        assert_eq!(ssh.repo_name, "hello-world");

        let https = parse_github_remote_url("https://github.com/octocat/hello-world.git").unwrap();
        assert_eq!(https.org, "octocat");
        assert_eq!(https.repo_name, "hello-world");
    }

    #[test]
    fn parses_linked_issues_and_deduplicates() {
        let body = "Fixes #123, closes issues/456, see other-org/core#78 and https://github.com/octocat/hello-world/issues/123.";
        let tickets = parse_github_linked_issues(body, "octocat", "hello-world");
        assert_eq!(
            tickets,
            vec![
                "octocat/hello-world/123",
                "octocat/hello-world/456",
                "other-org/core/78",
            ]
        );
    }

    #[test]
    fn groups_github_review_and_issue_comments() {
        let review = vec![
            json!({
                "id": 100,
                "path": "src/lib.rs",
                "line": 15,
                "body": "Root comment",
                "user": { "login": "alice" },
                "created_at": "2026-01-01T00:00:00Z"
            }),
            json!({
                "id": 101,
                "in_reply_to_id": 100,
                "path": "src/lib.rs",
                "line": 15,
                "body": "Follow-up",
                "user": { "login": "bob" },
                "created_at": "2026-01-01T00:05:00Z"
            }),
        ];
        let issue = vec![json!({
            "id": 200,
            "body": "LGTM overall",
            "user": { "login": "carol" }
        })];

        let threads = group_github_comments(&review, &issue);
        assert_eq!(threads.len(), 2);
        assert_eq!(threads[0].comment_type, ReviewCommentType::Line);
        assert_eq!(threads[0].comments.len(), 2);
        assert_eq!(threads[1].comment_type, ReviewCommentType::General);
        assert_eq!(threads[1].comments.len(), 1);
    }

    #[test]
    fn parse_pull_details_extracts_head_and_merge_commit_shas() {
        let item = json!({
            "number": 42,
            "title": "Fix auth",
            "body": "Desc",
            "head": { "ref": "fix/auth", "sha": "  gh_head_abc  " },
            "base": { "ref": "main" },
            "merge_commit_sha": "gh_merge_def",
            "user": { "login": "alice" },
            "html_url": "https://github.com/octocat/hello-world/pull/42"
        });
        let meta = parse_pull_details(&item, "octocat", "hello-world");
        assert_eq!(meta.head_commit_sha.as_deref(), Some("gh_head_abc"));
        assert_eq!(meta.merge_commit_sha.as_deref(), Some("gh_merge_def"));
    }

    #[test]
    fn builds_github_comment_payloads_for_left_multiline_and_file() {
        let multi = PostPrCommentRequest {
            comment_type: ReviewCommentType::Line,
            file: Some("/src/app.rs".into()),
            side: DiffLineSide::Original,
            start_line: Some(3),
            line: Some(7),
            start_line_length: None,
            line_length: None,
            comment: "Check deletion".into(),
            attribution: crate::domain::CommentAttribution::None,
            thread_id: None,
        };
        let payload = build_github_comment_payload("Check deletion", "sha123", "/src/app.rs", &multi);
        assert_eq!(payload["path"], "src/app.rs");
        assert_eq!(payload["side"], "LEFT");
        assert_eq!(payload["start_side"], "LEFT");
        assert_eq!(payload["start_line"], 3);
        assert_eq!(payload["line"], 7);

        let file_req = PostPrCommentRequest {
            comment_type: ReviewCommentType::File,
            file: Some("README.md".into()),
            side: DiffLineSide::Modified,
            start_line: None,
            line: None,
            start_line_length: None,
            line_length: None,
            comment: "File note".into(),
            attribution: crate::domain::CommentAttribution::None,
            thread_id: None,
        };
        let file_payload = build_github_comment_payload("File note", "sha123", "README.md", &file_req);
        assert_eq!(file_payload["subject_type"], "file");
        assert!(file_payload.get("line").is_none());

        assert_eq!(github_review_event(PrVoteAction::Approve).unwrap(), "APPROVE");
        assert_eq!(
            github_review_event(PrVoteAction::RequestChanges).unwrap(),
            "REQUEST_CHANGES"
        );
        assert_eq!(github_review_event(PrVoteAction::Comment).unwrap(), "COMMENT");
        assert!(github_review_event(PrVoteAction::WaitForAuthor).is_err());
    }
}
