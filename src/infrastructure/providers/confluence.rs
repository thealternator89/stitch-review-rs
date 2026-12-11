use std::collections::HashSet;

use async_trait::async_trait;
use base64::Engine as _;
use serde_json::Value;
use url::Url;

use crate::domain::DocPageData;
use crate::infrastructure::providers::{DocumentationProvider, build_http_client};

#[derive(Debug, Clone)]
pub struct ConfluenceClient {
    http: reqwest::Client,
    base_url: String,
    username: String,
    token: String,
}

impl ConfluenceClient {
    pub fn new(base_url: String, username: String, token: String) -> anyhow::Result<Self> {
        Ok(Self {
            http: build_http_client()?,
            base_url: normalize_base_url(&base_url),
            username: username.trim().to_string(),
            token: token.trim().to_string(),
        })
    }

    fn auth_header(&self) -> String {
        if self.username.is_empty() {
            format!("Bearer {}", self.token)
        } else {
            let encoded = base64::engine::general_purpose::STANDARD
                .encode(format!("{}:{}", self.username, self.token));
            format!("Basic {encoded}")
        }
    }

    fn get(&self, url: &str) -> reqwest::RequestBuilder {
        self.http
            .get(url)
            .header(reqwest::header::AUTHORIZATION, self.auth_header())
            .header(reqwest::header::ACCEPT, "application/json")
    }

    pub async fn test_connection(&self) -> anyhow::Result<String> {
        if self.base_url.is_empty() {
            anyhow::bail!("Confluence URL is required.");
        }
        if self.token.is_empty() {
            anyhow::bail!("Confluence API token is required.");
        }
        let url = format!("{}/rest/api/user/current", self.base_url);
        let resp = self.get(&url).send().await?;
        let status = resp.status();
        if !status.is_success() {
            let body = resp.text().await.unwrap_or_default();
            anyhow::bail!("Confluence returned HTTP {status}: {body}");
        }
        let json: Value = resp.json().await.unwrap_or(Value::Null);
        let display_name = json
            .get("displayName")
            .or_else(|| json.get("username"))
            .and_then(|v| v.as_str())
            .unwrap_or("authenticated user");
        Ok(format!(
            "Connected to Atlassian Confluence as {display_name}."
        ))
    }
}

#[async_trait]
impl DocumentationProvider for ConfluenceClient {
    async fn fetch_page(&self, page_id: &str) -> anyhow::Result<DocPageData> {
        let id = page_id.trim();
        let url = format!(
            "{}/rest/api/content/{id}?expand=body.storage",
            self.base_url
        );
        let resp = self.get(&url).send().await?;
        let status = resp.status();
        if !status.is_success() {
            let body = resp.text().await.unwrap_or_default();
            anyhow::bail!("Confluence fetch_page failed (HTTP {status}): {body}");
        }
        let json: Value = resp.json().await?;
        let title = json
            .get("title")
            .and_then(|v| v.as_str())
            .unwrap_or_default()
            .to_string();
        let body = json
            .pointer("/body/storage/value")
            .and_then(|v| v.as_str())
            .unwrap_or_default()
            .to_string();
        Ok(DocPageData {
            id: json
                .get("id")
                .and_then(|v| v.as_str())
                .unwrap_or(id)
                .to_string(),
            title,
            body,
        })
    }

    async fn search_pages(&self, query: &str) -> anyhow::Result<Vec<DocPageData>> {
        let cql = format!("type = page AND text ~ \"{}\"", query.replace('"', "\\\""));
        let url = format!("{}/rest/api/content/search", self.base_url);
        let resp = self
            .get(&url)
            .query(&[("cql", cql.as_str()), ("limit", "10")])
            .send()
            .await?;
        let status = resp.status();
        if !status.is_success() {
            let body = resp.text().await.unwrap_or_default();
            anyhow::bail!("Confluence search_pages failed (HTTP {status}): {body}");
        }
        let json: Value = resp.json().await?;
        let results = json
            .get("results")
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default();
        Ok(results
            .into_iter()
            .filter_map(|item| {
                let id = item.get("id")?.as_str()?.to_string();
                let title = item
                    .get("title")
                    .and_then(|v| v.as_str())
                    .unwrap_or_default()
                    .to_string();
                Some(DocPageData {
                    id,
                    title,
                    body: String::new(),
                })
            })
            .collect())
    }

    fn is_doc_page_url(&self, url: &str) -> bool {
        let Ok(base) = Url::parse(&self.base_url) else {
            return false;
        };
        let Ok(candidate) = Url::parse(url.trim()) else {
            return false;
        };
        match (base.host_str(), candidate.host_str()) {
            (Some(b), Some(c)) => b.eq_ignore_ascii_case(c),
            _ => false,
        }
    }

    fn extract_page_id(&self, url: &str) -> Option<String> {
        extract_confluence_page_id(url)
    }
}

pub fn normalize_base_url(url: &str) -> String {
    let trimmed = url.trim().trim_end_matches('/');
    if trimmed.is_empty() {
        return String::new();
    }
    let with_scheme = if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
        trimmed.to_string()
    } else {
        format!("https://{trimmed}")
    };
    if with_scheme.ends_with("/wiki") || with_scheme.contains("/wiki/") {
        with_scheme.trim_end_matches('/').to_string()
    } else {
        format!("{with_scheme}/wiki")
    }
}

#[allow(dead_code)]
pub fn extract_urls(text: &str) -> Vec<String> {
    let mut urls = Vec::new();
    let mut seen = HashSet::new();

    // Scan HTML href="..." and href='...' attributes
    for quote in ['"', '\''] {
        let needle = format!("href={quote}");
        let mut rest = text;
        while let Some(pos) = rest.find(&needle) {
            let after = &rest[pos + needle.len()..];
            if let Some(end) = after.find(quote) {
                let candidate = after[..end].trim();
                if (candidate.starts_with("http://") || candidate.starts_with("https://"))
                    && seen.insert(candidate.to_string())
                {
                    urls.push(candidate.to_string());
                }
                rest = &after[end + 1..];
            } else {
                break;
            }
        }
    }

    // Scan raw http(s):// tokens
    for scheme in ["https://", "http://"] {
        let mut rest = text;
        while let Some(pos) = rest.find(scheme) {
            let slice = &rest[pos..];
            let end = slice
                .find(|c: char| {
                    c.is_whitespace() || matches!(c, '"' | '\'' | '<' | '>' | ')' | ']')
                })
                .unwrap_or(slice.len());
            let raw = slice[..end].trim_end_matches(['.', ',', ';', ':', '!']);
            if !raw.is_empty() && seen.insert(raw.to_string()) {
                urls.push(raw.to_string());
            }
            rest = &slice[end..];
        }
    }

    urls
}

pub fn extract_confluence_page_id(url: &str) -> Option<String> {
    let parsed = Url::parse(url.trim()).ok()?;
    for (k, v) in parsed.query_pairs() {
        if k.eq_ignore_ascii_case("pageId") {
            let trimmed = v.trim();
            if !trimmed.is_empty() && trimmed.chars().all(|c| c.is_ascii_digit()) {
                return Some(trimmed.to_string());
            }
        }
    }

    let segments: Vec<&str> = parsed.path_segments()?.filter(|s| !s.is_empty()).collect();
    for pair in segments.windows(2) {
        if pair[0].eq_ignore_ascii_case("pages")
            && !pair[1].is_empty()
            && pair[1].chars().all(|c| c.is_ascii_digit())
        {
            return Some(pair[1].to_string());
        }
    }

    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_confluence_base_url() {
        assert_eq!(
            normalize_base_url("company.atlassian.net/"),
            "https://company.atlassian.net/wiki"
        );
        assert_eq!(
            normalize_base_url("https://company.atlassian.net/wiki/"),
            "https://company.atlassian.net/wiki"
        );
        assert_eq!(
            normalize_base_url("http://confluence.internal:8090"),
            "http://confluence.internal:8090/wiki"
        );
    }

    #[test]
    fn extracts_urls_and_page_ids() {
        let html = r#"See <a href="https://company.atlassian.net/wiki/spaces/ENG/pages/123456/Design">Spec</a> and https://company.atlassian.net/wiki/pages/viewpage.action?pageId=987654."#;
        let urls = extract_urls(html);
        assert_eq!(urls.len(), 2);
        assert_eq!(
            extract_confluence_page_id(&urls[0]).as_deref(),
            Some("123456")
        );
        assert_eq!(
            extract_confluence_page_id(&urls[1]).as_deref(),
            Some("987654")
        );

        let client = ConfluenceClient::new(
            "https://company.atlassian.net/wiki".into(),
            "user@company.com".into(),
            "tok".into(),
        )
        .unwrap();
        assert!(client.is_doc_page_url(&urls[0]));
        assert!(!client.is_doc_page_url("https://other.atlassian.net/wiki/pages/123"));
    }
}
