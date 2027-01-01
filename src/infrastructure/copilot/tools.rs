use std::collections::HashSet;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use github_copilot_sdk::tool::ToolHandler;
use github_copilot_sdk::types::{Tool, ToolInvocation, ToolResult};
use serde_json::{Value, json};

use crate::domain::{ExistingPrCommentThread, ReviewCommentType};
use crate::infrastructure::providers::{CodeReviewProvider, DocumentationProvider};

#[allow(dead_code)]
pub fn create_report_intent_tool() -> Tool {
    Tool::new("report_intent")
        .with_description("Report the current intent, status, or progress of the agent to the user.")
        .with_parameters(json!({
            "type": "object",
            "properties": {
                "intent": {
                    "type": "string",
                    "description": "The status or intent message to report to the user."
                }
            },
            "required": ["intent"]
        }))
        .with_skip_permission(true)
        .with_handler(Arc::new(ReportIntentTool))
}

struct ReportIntentTool;

#[async_trait]
impl ToolHandler for ReportIntentTool {
    async fn call(&self, invocation: ToolInvocation) -> Result<ToolResult, github_copilot_sdk::Error> {
        let intent = invocation
            .arguments
            .get("intent")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("Working...");
        Ok(ToolResult::Text(format!("Status updated: \"{intent}\"")))
    }
}

#[allow(dead_code)]
pub fn create_request_documentation_tool(
    doc_provider: Option<Arc<dyn DocumentationProvider>>,
    on_status: Option<Arc<dyn Fn(String) + Send + Sync>>,
) -> Tool {
    Tool::new("request_documentation")
        .with_description(
            "Request the content of a document by its ID (e.g. from Confluence) to read its content.",
        )
        .with_parameters(json!({
            "type": "object",
            "properties": {
                "documentId": {
                    "type": "string",
                    "description": "The ID of the document to request."
                }
            },
            "required": ["documentId"]
        }))
        .with_skip_permission(true)
        .with_handler(Arc::new(RequestDocumentationTool {
            doc_provider,
            on_status,
            provided_doc_ids: Mutex::new(HashSet::new()),
        }))
}

struct RequestDocumentationTool {
    doc_provider: Option<Arc<dyn DocumentationProvider>>,
    on_status: Option<Arc<dyn Fn(String) + Send + Sync>>,
    provided_doc_ids: Mutex<HashSet<String>>,
}

impl RequestDocumentationTool {
    fn emit_status(&self, msg: String) {
        if let Some(ref cb) = self.on_status {
            cb(msg);
        }
    }
}

#[async_trait]
impl ToolHandler for RequestDocumentationTool {
    async fn call(&self, invocation: ToolInvocation) -> Result<ToolResult, github_copilot_sdk::Error> {
        let doc_id = invocation
            .arguments
            .get("documentId")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("")
            .to_string();

        if doc_id.is_empty() {
            return Ok(ToolResult::Text(
                "Error: documentId is required.".to_string(),
            ));
        }

        let Some(ref provider) = self.doc_provider else {
            return Ok(ToolResult::Text(
                "Error: Documentation provider not configured. Cannot retrieve document."
                    .to_string(),
            ));
        };

        {
            let guard = self
                .provided_doc_ids
                .lock()
                .expect("provided_doc_ids mutex poisoned");
            if guard.contains(&doc_id) {
                drop(guard);
                self.emit_status(format!(
                    "Agent requested duplicate document ID: {doc_id} (declined)"
                ));
                return Ok(ToolResult::Text(format!(
                    "Error: Document with ID {doc_id} has already been provided to you. Do not request it again. Use the information already in your context."
                )));
            }
        }

        match provider.fetch_page(&doc_id).await {
            Ok(page) => {
                {
                    let mut guard = self
                        .provided_doc_ids
                        .lock()
                        .expect("provided_doc_ids mutex poisoned");
                    guard.insert(doc_id);
                    if !page.id.trim().is_empty() {
                        guard.insert(page.id.clone());
                    }
                }
                self.emit_status(format!("Agent viewed document: {}", page.title));
                Ok(ToolResult::Text(format!(
                    "Title: {}\nID: {}\nContent:\n{}",
                    page.title, page.id, page.body
                )))
            }
            Err(err) => {
                self.emit_status(format!("Failed to fetch document {doc_id}: {err}"));
                Ok(ToolResult::Text(format!(
                    "Error: Failed to fetch document: {err}"
                )))
            }
        }
    }
}

#[allow(dead_code)]
pub fn create_view_existing_comments_tool(
    provider: Arc<dyn CodeReviewProvider>,
    pr_url_or_id: String,
    remote_url: Option<String>,
) -> Tool {
    Tool::new("get_existing_comments")
        .with_description(
            "Fetch and search existing comment threads already posted on this Pull Request. File-based search can be either line-based (by specifying \"file\" and optional \"startLine\"/\"endLine\") or keyword-based (by specifying \"file\" and \"keywords\"). You can also search general PR comments by providing \"keywords\" without a \"file\". Use this tool to check if an issue has already been reported or resolved on the PR, and consider suggesting a reply to the existing thread instead of creating a duplicate comment.",
        )
        .with_parameters(json!({
            "type": "object",
            "properties": {
                "keywords": {
                    "type": "string",
                    "description": "Optional space-separated keywords to filter comments."
                },
                "file": {
                    "type": "string",
                    "description": "Optional repository-relative file path for line comments."
                },
                "startLine": {
                    "type": "number",
                    "description": "Optional 1-based start line for line-range search."
                },
                "endLine": {
                    "type": "number",
                    "description": "Optional 1-based end line for line-range search."
                }
            }
        }))
        .with_skip_permission(true)
        .with_handler(Arc::new(GetExistingCommentsTool {
            provider,
            pr_url_or_id,
            remote_url,
            cached_threads: tokio::sync::Mutex::new(None),
        }))
}

struct GetExistingCommentsTool {
    provider: Arc<dyn CodeReviewProvider>,
    pr_url_or_id: String,
    remote_url: Option<String>,
    cached_threads: tokio::sync::Mutex<Option<Vec<ExistingPrCommentThread>>>,
}

fn parse_optional_usize_arg(val: Option<&Value>) -> Option<usize> {
    let val = val?;
    if let Some(u) = val.as_u64() {
        return usize::try_from(u).ok();
    }
    if let Some(i) = val.as_i64()
        && i >= 0
    {
        return usize::try_from(i as u64).ok();
    }
    if let Some(f) = val.as_f64()
        && f.is_finite()
        && f >= 0.0
    {
        return Some(f.round() as usize);
    }
    val.as_str()?.trim().parse::<usize>().ok()
}

#[async_trait]
impl ToolHandler for GetExistingCommentsTool {
    async fn call(&self, invocation: ToolInvocation) -> Result<ToolResult, github_copilot_sdk::Error> {
        let mut cache = self.cached_threads.lock().await;
        if cache.is_none() {
            match self
                .provider
                .get_pr_comment_threads(&self.pr_url_or_id, self.remote_url.as_deref())
                .await
            {
                Ok(threads) => {
                    *cache = Some(threads);
                }
                Err(err) => {
                    return Ok(ToolResult::Text(format!(
                        "Error: Failed to fetch existing PR comments: {err}"
                    )));
                }
            }
        }
        let threads = cache.as_deref().unwrap_or(&[]);

        let file = invocation
            .arguments
            .get("file")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let keywords = invocation
            .arguments
            .get("keywords")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let start_line = parse_optional_usize_arg(invocation.arguments.get("startLine"));
        let end_line = parse_optional_usize_arg(invocation.arguments.get("endLine"));

        let filtered =
            filter_existing_comment_threads(threads, file, start_line, end_line, keywords);
        Ok(ToolResult::Text(format_existing_comment_threads(&filtered)))
    }
}

fn normalize_thread_path(path: &str) -> String {
    let mut s = path.trim().replace('\\', "/").to_ascii_lowercase();
    loop {
        if let Some(rest) = s.strip_prefix("./") {
            s = rest.to_string();
        } else if let Some(rest) = s.strip_prefix('/') {
            s = rest.to_string();
        } else {
            break;
        }
    }
    s
}

fn thread_matches_keywords(thread: &ExistingPrCommentThread, keywords: &str) -> bool {
    let terms: Vec<String> = keywords
        .split_whitespace()
        .map(str::to_ascii_lowercase)
        .filter(|s| !s.is_empty())
        .collect();
    if terms.is_empty() {
        return true;
    }
    let joined_body = thread
        .comments
        .iter()
        .map(|c| c.content.to_ascii_lowercase())
        .collect::<Vec<_>>()
        .join("\n");
    terms.iter().all(|term| joined_body.contains(term))
}

pub fn filter_existing_comment_threads<'a>(
    threads: &'a [ExistingPrCommentThread],
    file: Option<&str>,
    start_line: Option<usize>,
    end_line: Option<usize>,
    keywords: Option<&str>,
) -> Vec<&'a ExistingPrCommentThread> {
    let target_file = file
        .map(normalize_thread_path)
        .filter(|s| !s.is_empty());
    let clean_keywords = keywords.map(str::trim).filter(|s| !s.is_empty());

    let mut seen_ids = HashSet::new();
    let mut results = Vec::new();

    for thread in threads {
        if let Some(ref target) = target_file {
            if thread.comment_type != ReviewCommentType::Line {
                continue;
            }
            let Some(ref raw_tf) = thread.file else {
                continue;
            };
            let thread_file = normalize_thread_path(raw_tf);
            if thread_file.is_empty()
                || !(thread_file.ends_with(target) || target.ends_with(&thread_file))
            {
                continue;
            }

            if start_line.is_some() || end_line.is_some() {
                let mut eff_start = start_line.or(end_line).unwrap_or(0);
                let mut eff_end = end_line.or(start_line).unwrap_or(0);
                if eff_start > eff_end {
                    std::mem::swap(&mut eff_start, &mut eff_end);
                }
                let Some(ref range) = thread.line_range else {
                    continue;
                };
                let t_start = range.start_line.or(range.end_line);
                let t_end = range.end_line.or(range.start_line);
                let (Some(mut ts), Some(mut te)) = (t_start, t_end) else {
                    continue;
                };
                if ts > te {
                    std::mem::swap(&mut ts, &mut te);
                }
                if te < eff_start || ts > eff_end {
                    continue;
                }
            }

            if let Some(kw) = clean_keywords
                && !thread_matches_keywords(thread, kw)
            {
                continue;
            }
        } else if let Some(kw) = clean_keywords {
            if thread.comment_type != ReviewCommentType::General {
                continue;
            }
            if !thread_matches_keywords(thread, kw) {
                continue;
            }
        }

        if seen_ids.insert(thread.id) {
            results.push(thread);
        }
    }

    results
}

pub fn format_existing_comment_threads(threads: &[&ExistingPrCommentThread]) -> String {
    if threads.is_empty() {
        return "No existing comment threads found matching the specified criteria.".to_string();
    }

    let mut out = format!(
        "Found {} relevant comment thread(s) on the Pull Request:\n\n",
        threads.len()
    );

    for (idx, thread) in threads.iter().enumerate() {
        if idx > 0 {
            out.push('\n');
        }
        let loc_tag = match thread.comment_type {
            ReviewCommentType::General => "General PR Comment".to_string(),
            ReviewCommentType::File => {
                let file = thread.file.as_deref().unwrap_or("<unknown>");
                format!("File Comment on {file}")
            }
            ReviewCommentType::Line => {
                let file = thread.file.as_deref().unwrap_or("<unknown>");
                match thread.line_range.as_ref() {
                    Some(lr) => match (lr.start_line.or(lr.end_line), lr.end_line.or(lr.start_line)) {
                        (Some(s), Some(e)) => format!("Line Comment on {file}:{s}-{e}"),
                        _ => format!("Line Comment on {file}"),
                    },
                    None => format!("Line Comment on {file}"),
                }
            }
        };
        let resolved_str = if thread.is_resolved { "YES" } else { "NO" };
        out.push_str(&format!(
            "--- Thread #{} [{}]\nStatus: {} (Resolved: {}) ---\n",
            thread.id, loc_tag, thread.status, resolved_str
        ));

        for (c_idx, comment) in thread.comments.iter().enumerate() {
            let date_part = comment
                .published_date
                .as_deref()
                .map(str::trim)
                .filter(|d| !d.is_empty())
                .map(|d| format!(" at {d}"))
                .unwrap_or_default();
            out.push_str(&format!(
                "  [Comment {} by {}{}]:\n",
                c_idx + 1,
                comment.author,
                date_part
            ));
            for line in comment.content.lines() {
                out.push_str(&format!("    {line}\n"));
            }
            if comment.content.is_empty() {
                out.push_str("    \n");
            }
        }
        out.push_str(&format!("--- End Thread #{} ---\n", thread.id));
    }

    out
}

pub fn parse_resilient_jsonl<F>(buffer: &str, mut on_line: F) -> String
where
    F: FnMut(String),
{
    let mut temp = buffer.to_string();

    while let Some(start) = temp.find('{') {
        if start > 0 {
            temp.drain(..start);
        }

        let after_open = temp[1..].bytes().find(|b| !b.is_ascii_whitespace());
        match after_open {
            None => return temp,
            Some(b'"') | Some(b'}') => {}
            Some(_) => {
                temp.drain(..1);
                continue;
            }
        }

        let mut matched_end: Option<usize> = None;
        for (idx, _) in temp.match_indices('}') {
            let candidate = &temp[..=idx];
            if serde_json::from_str::<Value>(candidate).is_ok() {
                matched_end = Some(idx);
                break;
            }
        }

        if let Some(end_idx) = matched_end {
            let line = temp[..=end_idx].to_string();
            on_line(line);
            temp.drain(..=end_idx);
        } else {
            return temp;
        }
    }

    String::new()
}

fn path_basename(raw: &str) -> &str {
    let trimmed = raw.trim().trim_matches(|c| c == '"' || c == '\'');
    trimmed
        .rsplit(['/', '\\'])
        .find(|seg| !seg.is_empty())
        .unwrap_or(trimmed)
}

fn is_env_assignment(token: &str) -> bool {
    let Some((key, _)) = token.split_once('=') else {
        return false;
    };
    !key.is_empty()
        && key
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_')
}

fn extract_shell_commands(cmd: &str) -> Vec<String> {
    let normalized = cmd
        .replace("&&", "\n")
        .replace("||", "\n")
        .replace([';', '|'], "\n");
    let mut names = Vec::new();
    let mut seen = HashSet::new();

    for segment in normalized.lines() {
        let mut iter = segment.split_whitespace();
        let exe_tok = loop {
            let Some(tok) = iter.next() else {
                break None;
            };
            if is_env_assignment(tok) {
                continue;
            }
            break Some(tok);
        };
        if let Some(tok) = exe_tok {
            let base = path_basename(tok);
            if !base.is_empty() && seen.insert(base.to_string()) {
                names.push(base.to_string());
            }
        }
    }

    names
}

pub fn format_tool_start(tool_name: &str, arguments: Option<&Value>) -> String {
    match tool_name {
        "report_intent" => arguments
            .and_then(|a| a.get("intent"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string)
            .unwrap_or_else(|| "Working...".to_string()),
        "grep" => {
            let target = arguments.and_then(|a| {
                a.get("pattern")
                    .or_else(|| a.get("query"))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
            });
            match target {
                Some(t) => format!("grep ({t})"),
                None => "grep".to_string(),
            }
        }
        "view" => {
            let file = arguments.and_then(|a| {
                a.get("path")
                    .or_else(|| a.get("file"))
                    .and_then(Value::as_str)
                    .map(path_basename)
                    .filter(|s| !s.is_empty())
            });
            match file {
                Some(f) => format!("view ({f})"),
                None => "view".to_string(),
            }
        }
        "bash" | "powershell" => {
            let cmd = arguments.and_then(|a| {
                a.get("command")
                    .or_else(|| a.get("cmd"))
                    .and_then(Value::as_str)
            });
            if let Some(cmd_str) = cmd {
                let names = extract_shell_commands(cmd_str);
                if !names.is_empty() {
                    return format!("{tool_name} ({})", names.join(", "));
                }
            }
            tool_name.to_string()
        }
        "get_existing_comments" => {
            let file = arguments
                .and_then(|a| a.get("file"))
                .and_then(Value::as_str)
                .map(path_basename)
                .filter(|s| !s.is_empty());
            let keywords = arguments
                .and_then(|a| a.get("keywords"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let mut parts = Vec::new();
            if let Some(f) = file {
                parts.push(f.to_string());
            }
            if let Some(k) = keywords {
                parts.push(k.to_string());
            }
            if parts.is_empty() {
                "get_existing_comments".to_string()
            } else {
                format!("get_existing_comments ({})", parts.join(", "))
            }
        }
        "request_documentation" => {
            let doc_id = arguments
                .and_then(|a| a.get("documentId"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty());
            match doc_id {
                Some(id) => format!("request_documentation ({id})"),
                None => "request_documentation".to_string(),
            }
        }
        other => other.to_string(),
    }
}

pub fn format_tool_complete(tool_name: &str, success: bool, error: Option<&str>) -> Option<String> {
    if success {
        return None;
    }
    let msg = error
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("unknown error");
    Some(format!("Tool failed: {tool_name} - {msg}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::{
        DocPageData, ExistingPrCommentLineRange, ExistingPrThreadComment, ParsedPrUrl,
        ParsedRemoteUrl, PostPrCommentRequest, PrMetadata, PrSearchType,
    };
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn parse_resilient_jsonl_handles_fragmented_chunks_and_noise() {
        let chunks = [
            "Sure! Here are my findings:\n```json\n{\"type\":\"general\",",
            "\"comment\":\"Missing check {here}\"}\n```\nSome prose {not json} before ",
            "{\"type\":\"line\",\"file\":\"src/auth.rs\",",
            "\"line\":42,\"comment\":\"Fix me\"}\nTrailing prose",
        ];

        let mut buf = String::new();
        let mut parsed = Vec::new();
        for chunk in chunks {
            buf.push_str(chunk);
            buf = parse_resilient_jsonl(&buf, |line| parsed.push(line));
        }

        assert_eq!(parsed.len(), 2);
        let v1: Value = serde_json::from_str(&parsed[0]).unwrap();
        assert_eq!(v1["type"], "general");
        assert_eq!(v1["comment"], "Missing check {here}");
        let v2: Value = serde_json::from_str(&parsed[1]).unwrap();
        assert_eq!(v2["type"], "line");
        assert_eq!(v2["line"], 42);
        assert!(buf.is_empty());

        // Incomplete JSON object remains buffered across chunks
        let rem = parse_resilient_jsonl("{\"type\":\"general\",\"comment\":\"part", |_| {
            panic!("should not emit incomplete JSON");
        });
        assert_eq!(rem, "{\"type\":\"general\",\"comment\":\"part");
    }

    #[test]
    fn format_tool_start_and_complete_match_spec() {
        assert_eq!(
            format_tool_start("report_intent", Some(&json!({"intent": "Checking auth"}))),
            "Checking auth"
        );
        assert_eq!(format_tool_start("report_intent", None), "Working...");
        assert_eq!(
            format_tool_start("grep", Some(&json!({"pattern": "unwrap\\("}))),
            "grep (unwrap\\()"
        );
        assert_eq!(
            format_tool_start("view", Some(&json!({"path": "C:\\repo\\src\\main.rs"}))),
            "view (main.rs)"
        );
        assert_eq!(
            format_tool_start(
                "bash",
                Some(&json!({
                    "command": "RUST_LOG=debug git diff main..HEAD | grep foo && /usr/bin/git status"
                }))
            ),
            "bash (git, grep)"
        );
        assert_eq!(
            format_tool_start(
                "get_existing_comments",
                Some(&json!({"file": "src/auth.rs", "keywords": "token expiry"}))
            ),
            "get_existing_comments (auth.rs, token expiry)"
        );
        assert_eq!(format_tool_complete("bash", true, None), None);
        assert_eq!(
            format_tool_complete("bash", false, Some("permission denied")),
            Some("Tool failed: bash - permission denied".to_string())
        );
    }

    #[test]
    fn filter_and_format_existing_comment_threads() {
        let threads = vec![
            ExistingPrCommentThread {
                id: 10,
                status: "active".into(),
                is_resolved: false,
                comment_type: ReviewCommentType::Line,
                file: Some("/src/auth/token.rs".into()),
                line_range: Some(ExistingPrCommentLineRange {
                    start_line: Some(15),
                    end_line: Some(25),
                    side: crate::domain::DiffLineSide::Modified,
                }),
                comments: vec![ExistingPrThreadComment {
                    id: Some(1),
                    author: "Alice".into(),
                    content: "Validate token expiration here.".into(),
                    published_date: Some("2026-01-01".into()),
                }],
            },
            ExistingPrCommentThread {
                id: 10, // duplicate ID should be deduplicated
                status: "active".into(),
                is_resolved: false,
                comment_type: ReviewCommentType::Line,
                file: Some("/src/auth/token.rs".into()),
                line_range: Some(ExistingPrCommentLineRange {
                    start_line: Some(15),
                    end_line: Some(25),
                    side: crate::domain::DiffLineSide::Modified,
                }),
                comments: vec![],
            },
            ExistingPrCommentThread {
                id: 20,
                status: "fixed".into(),
                is_resolved: true,
                comment_type: ReviewCommentType::General,
                file: None,
                line_range: None,
                comments: vec![ExistingPrThreadComment {
                    id: Some(2),
                    author: "Bob".into(),
                    content: "Please update architecture docs for token flow.".into(),
                    published_date: None,
                }],
            },
        ];

        // File + overlapping line range (Windows path normalized)
        let by_range =
            filter_existing_comment_threads(&threads, Some("src\\auth\\token.rs"), Some(20), Some(30), None);
        assert_eq!(by_range.len(), 1);
        assert_eq!(by_range[0].id, 10);

        // Non-overlapping line range
        let miss =
            filter_existing_comment_threads(&threads, Some("src/auth/token.rs"), Some(30), Some(40), None);
        assert!(miss.is_empty());

        // Single bound startLine only
        let single_line =
            filter_existing_comment_threads(&threads, Some("src/auth/token.rs"), Some(15), None, None);
        assert_eq!(single_line.len(), 1);

        // File + multi-keyword AND match
        let file_kw = filter_existing_comment_threads(
            &threads,
            Some("src/auth/token.rs"),
            None,
            None,
            Some("validate expiration"),
        );
        assert_eq!(file_kw.len(), 1);

        // Keywords without file searches only General threads
        let general_kw =
            filter_existing_comment_threads(&threads, None, None, None, Some("architecture docs"));
        assert_eq!(general_kw.len(), 1);
        assert_eq!(general_kw[0].id, 20);

        // Unfiltered deduplicates by ID
        let all = filter_existing_comment_threads(&threads, None, None, None, None);
        assert_eq!(all.len(), 2);

        let formatted = format_existing_comment_threads(&all);
        assert!(formatted.contains("Found 2 relevant comment thread(s)"));
        assert!(formatted.contains("--- Thread #10 [Line Comment on /src/auth/token.rs:15-25]"));
        assert!(formatted.contains("Status: active (Resolved: NO) ---"));
        assert!(formatted.contains("Status: fixed (Resolved: YES) ---"));

        assert_eq!(
            format_existing_comment_threads(&[]),
            "No existing comment threads found matching the specified criteria."
        );
    }

    struct MockDocProvider {
        fail_first: std::sync::atomic::AtomicBool,
    }

    #[async_trait]
    impl DocumentationProvider for MockDocProvider {
        async fn fetch_page(&self, page_id: &str) -> anyhow::Result<DocPageData> {
            if self.fail_first.swap(false, Ordering::SeqCst) {
                anyhow::bail!("temporary timeout");
            }
            Ok(DocPageData {
                id: format!("canon-{page_id}"),
                title: "Auth Spec".into(),
                body: "Use OAuth2".into(),
            })
        }

        async fn search_pages(&self, _query: &str) -> anyhow::Result<Vec<DocPageData>> {
            Ok(vec![])
        }

        fn is_doc_page_url(&self, _url: &str) -> bool {
            false
        }

        fn extract_page_id(&self, _url: &str) -> Option<String> {
            None
        }
    }

    struct MockCodeProvider {
        calls: AtomicUsize,
        threads: Vec<ExistingPrCommentThread>,
    }

    #[async_trait]
    impl CodeReviewProvider for MockCodeProvider {
        fn parse_pr_url(&self, _url: &str) -> Option<ParsedPrUrl> {
            None
        }
        fn parse_remote_url(&self, _remote_url: &str) -> Option<ParsedRemoteUrl> {
            None
        }
        async fn get_pr_details(&self, _: &str, _: Option<&str>) -> anyhow::Result<PrMetadata> {
            unimplemented!()
        }
        async fn get_project_prs(&self, _: PrSearchType) -> anyhow::Result<Vec<PrMetadata>> {
            Ok(vec![])
        }
        async fn get_linked_tickets(&self, _: &str, _: Option<&str>) -> anyhow::Result<Vec<String>> {
            Ok(vec![])
        }
        async fn get_pr_comment_threads(
            &self,
            _: &str,
            _: Option<&str>,
        ) -> anyhow::Result<Vec<ExistingPrCommentThread>> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Ok(self.threads.clone())
        }
        async fn post_pr_comment(
            &self,
            _: &str,
            _: &PostPrCommentRequest,
            _: Option<&str>,
        ) -> anyhow::Result<()> {
            Ok(())
        }
    }

    fn make_invocation(arguments: Value) -> ToolInvocation {
        let mut inv = ToolInvocation::default();
        inv.arguments = arguments;
        inv
    }

    #[tokio::test]
    async fn custom_tool_handlers_deduplicate_and_cache() {
        // report_intent
        let intent_tool = create_report_intent_tool();
        let inv = make_invocation(json!({"intent": "Scanning diff"}));
        let ToolResult::Text(txt) = intent_tool.handler().unwrap().call(inv).await.unwrap() else {
            panic!("expected text result");
        };
        assert_eq!(txt, "Status updated: \"Scanning diff\"");

        // request_documentation: retry allowed on error, duplicate declined on success
        let doc_tool = create_request_documentation_tool(
            Some(Arc::new(MockDocProvider {
                fail_first: std::sync::atomic::AtomicBool::new(true),
            })),
            None,
        );
        let handler = doc_tool.handler().unwrap();
        let ToolResult::Text(err_res) = handler
            .call(make_invocation(json!({"documentId": "42"})))
            .await
            .unwrap()
        else {
            panic!();
        };
        assert!(err_res.starts_with("Error: Failed to fetch document:"));

        let ToolResult::Text(ok_res) = handler
            .call(make_invocation(json!({"documentId": "42"})))
            .await
            .unwrap()
        else {
            panic!();
        };
        assert!(ok_res.contains("Title: Auth Spec"));

        let ToolResult::Text(dup_res) = handler
            .call(make_invocation(json!({"documentId": "canon-42"})))
            .await
            .unwrap()
        else {
            panic!();
        };
        assert!(dup_res.contains("has already been provided"));

        // get_existing_comments: caches threads across calls
        let provider = Arc::new(MockCodeProvider {
            calls: AtomicUsize::new(0),
            threads: vec![ExistingPrCommentThread {
                id: 7,
                status: "active".into(),
                is_resolved: false,
                comment_type: ReviewCommentType::General,
                file: None,
                line_range: None,
                comments: vec![ExistingPrThreadComment {
                    id: Some(1),
                    author: "Bob".into(),
                    content: "Check retry logic".into(),
                    published_date: None,
                }],
            }],
        });
        let comments_tool =
            create_view_existing_comments_tool(provider.clone(), "42".into(), None);
        let c_handler = comments_tool.handler().unwrap();
        let _ = c_handler
            .call(make_invocation(json!({"keywords": "retry"})))
            .await
            .unwrap();
        let ToolResult::Text(second) = c_handler
            .call(make_invocation(json!({"keywords": "missing"})))
            .await
            .unwrap()
        else {
            panic!();
        };
        assert_eq!(provider.calls.load(Ordering::SeqCst), 1);
        assert!(second.contains("No existing comment threads"));
    }
}
