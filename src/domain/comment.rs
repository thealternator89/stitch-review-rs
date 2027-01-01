use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

pub const MAX_CONTEXT_LINES: usize = 25;

pub fn utf16_line_len(text: &str) -> usize {
    text.trim_end_matches(&['\r', '\n'][..])
        .encode_utf16()
        .count()
}

/// Builds 1-based context lines around `target_line` from full file lines.
/// Returns `None` if `target_line` is 0 or past the end of `all_lines`.
pub fn build_code_context_from_lines(
    all_lines: &[String],
    target_line: usize,
    context_size: usize,
) -> Option<Vec<CodeContextLine>> {
    if all_lines.is_empty() || target_line == 0 || target_line > all_lines.len() {
        return None;
    }

    let clamped = context_size.min(MAX_CONTEXT_LINES);
    let start = target_line.saturating_sub(clamped).max(1);
    let end = (target_line + clamped).min(all_lines.len());

    let mut result = Vec::with_capacity(end - start + 1);
    for ln in start..=end {
        result.push(CodeContextLine {
            line: ln,
            text: all_lines[ln - 1].clone(),
            is_target: ln == target_line,
        });
    }
    Some(result)
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CodeContextLine {
    pub line: usize,
    pub text: String,
    pub is_target: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CommentAttribution {
    #[default]
    None,
    Generated,
    Assisted,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DiffLineSide {
    Original,
    #[default]
    Modified,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ReviewCommentType {
    #[default]
    General,
    File,
    Line,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ReviewCommentStatus {
    Approved,
    Edited,
    Rejected,
    Merged,
    Reply,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReviewComment {
    pub id: String,
    #[serde(rename = "type")]
    pub comment_type: ReviewCommentType,
    pub file: Option<String>,
    pub line: Option<usize>,
    pub context: Option<usize>,
    pub comment: String,
    pub phase: Option<String>,
    pub phase_id: Option<String>,
    pub code_lines: Option<Vec<CodeContextLine>>,
    pub posted: bool,
    #[serde(default)]
    pub status: Option<ReviewCommentStatus>,
    #[serde(default)]
    pub reason: Option<String>,
    #[serde(default)]
    pub thread_id: Option<u64>,
    #[serde(default)]
    pub merged_from_indices: Option<Vec<usize>>,
}

impl ReviewComment {
    /// Returns `true` if this comment may change its line number within the same file
    /// or be detached into a general PR comment.
    ///
    /// General comments cannot be attached to a line, and thread replies remain bound
    /// to their existing remote thread.
    pub fn can_edit_location(&self) -> bool {
        self.comment_type == ReviewCommentType::Line
            && self.status != Some(ReviewCommentStatus::Reply)
            && self.thread_id.is_none()
            && self
                .file
                .as_deref()
                .is_some_and(|f| !f.trim().is_empty())
    }

    /// Computes UTF-16 length of the target line from persisted `code_lines`.
    pub fn target_line_length(&self) -> Option<usize> {
        if self.comment_type != ReviewCommentType::Line {
            return None;
        }
        let target_line = self.line.filter(|&l| l > 0)?;
        let code_lines = self.code_lines.as_ref()?;
        code_lines
            .iter()
            .find(|cl| cl.is_target && cl.line == target_line)
            .map(|cl| utf16_line_len(&cl.text))
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExistingPrCommentLineRange {
    pub start_line: Option<usize>,
    pub end_line: Option<usize>,
    #[serde(default)]
    pub side: DiffLineSide,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExistingPrThreadComment {
    pub id: Option<u64>,
    pub author: String,
    pub content: String,
    pub published_date: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExistingPrCommentThread {
    pub id: u64,
    pub status: String,
    pub is_resolved: bool,
    #[serde(rename = "type")]
    pub comment_type: ReviewCommentType,
    pub file: Option<String>,
    pub line_range: Option<ExistingPrCommentLineRange>,
    pub comments: Vec<ExistingPrThreadComment>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CommentLocationOverride {
    /// Move a line comment to a new line within its existing file.
    /// Deliberately omits `file` so changing a comment's file is unrepresentable.
    MoveLine {
        line: usize,
        code_lines: Option<Vec<CodeContextLine>>,
    },
    /// Detach a line comment into a general PR comment.
    DetachToGeneral,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CommentPostEdit {
    pub text: Option<String>,
    pub location: Option<CommentLocationOverride>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReviewFileSource {
    LocalGitCommit,
    RemoteProvider,
    Mock,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReviewFileContent {
    pub file_path: String,
    pub commit_sha: String,
    pub lines: Vec<String>,
    pub source: ReviewFileSource,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PostPrCommentRequest {
    pub comment_type: ReviewCommentType,
    pub file: Option<String>,
    pub side: DiffLineSide,
    pub start_line: Option<usize>,
    pub line: Option<usize>,
    pub start_line_length: Option<usize>,
    pub line_length: Option<usize>,
    pub comment: String,
    pub attribution: CommentAttribution,
    pub thread_id: Option<u64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ManualCommentKind {
    #[default]
    PrComment,
    AgentContext,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ManualDraftComment {
    pub id: String,
    pub comment_type: ReviewCommentType,
    pub file: Option<String>,
    #[serde(default)]
    pub side: DiffLineSide,
    pub start_line: Option<usize>,
    pub end_line: Option<usize>,
    pub body: String,
    #[serde(default)]
    pub posted: bool,
    #[serde(default)]
    pub kind: ManualCommentKind,
    #[serde(default)]
    pub target_phase_id: Option<String>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

impl ManualDraftComment {
    pub fn is_agent_context(&self) -> bool {
        self.kind == ManualCommentKind::AgentContext
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PrFlag {
    pub id: String,
    pub file_path: String,
    pub side: Option<DiffLineSide>,
    pub line: Option<usize>,
    pub commit_sha: Option<String>,
    #[serde(default)]
    pub target_phase_id: Option<String>,
    pub created_at: DateTime<Utc>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PrFileReviewState {
    pub file_path: String,
    pub finished_at: DateTime<Utc>,
    pub file_fingerprint: Option<String>,
    pub commit_sha: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn utf16_len_handles_surrogate_pairs_and_line_endings() {
        assert_eq!(utf16_line_len("let x = 1;\r\n"), 10);
        // Emoji U+1F680 takes 2 UTF-16 code units
        assert_eq!(utf16_line_len("🚀\n"), 2);
    }

    #[test]
    fn target_line_length_reads_persisted_code_lines() {
        let comment = ReviewComment {
            id: "c1".to_string(),
            comment_type: ReviewCommentType::Line,
            file: Some("src/main.rs".to_string()),
            line: Some(42),
            context: Some(2),
            comment: "Check this".to_string(),
            phase: Some("Security".to_string()),
            phase_id: Some("020.md".to_string()),
            code_lines: Some(vec![
                CodeContextLine {
                    line: 41,
                    text: "fn foo() {".to_string(),
                    is_target: false,
                },
                CodeContextLine {
                    line: 42,
                    text: "    let ok = true; // 🚀".to_string(),
                    is_target: true,
                },
            ]),
            posted: false,
            status: Some(ReviewCommentStatus::Approved),
            reason: None,
            thread_id: None,
            merged_from_indices: None,
        };
        assert_eq!(comment.target_line_length(), Some(24));
    }

    #[test]
    fn can_edit_location_enforces_line_non_reply_with_file() {
        let base = ReviewComment {
            id: "c1".to_string(),
            comment_type: ReviewCommentType::Line,
            file: Some("src/main.rs".to_string()),
            line: Some(10),
            context: Some(2),
            comment: "Check this".to_string(),
            phase: Some("Core".to_string()),
            phase_id: Some("010.md".to_string()),
            code_lines: None,
            posted: false,
            status: Some(ReviewCommentStatus::Approved),
            reason: None,
            thread_id: None,
            merged_from_indices: None,
        };
        assert!(base.can_edit_location());

        let mut general = base.clone();
        general.comment_type = ReviewCommentType::General;
        general.file = None;
        general.line = None;
        assert!(!general.can_edit_location());

        let mut reply_status = base.clone();
        reply_status.status = Some(ReviewCommentStatus::Reply);
        assert!(!reply_status.can_edit_location());

        let mut with_thread = base.clone();
        with_thread.thread_id = Some(42);
        assert!(!with_thread.can_edit_location());

        let mut no_file = base.clone();
        no_file.file = Some("   ".to_string());
        assert!(!no_file.can_edit_location());

        let mut missing_file = base;
        missing_file.file = None;
        assert!(!missing_file.can_edit_location());
    }

    #[test]
    fn build_code_context_from_lines_clamps_and_highlights_target() {
        let lines: Vec<String> = (1..=60).map(|i| format!("line {i}")).collect();

        let ctx = build_code_context_from_lines(&lines, 1, 2).unwrap();
        assert_eq!(ctx.len(), 3);
        assert_eq!(ctx[0].line, 1);
        assert!(ctx[0].is_target);
        assert!(!ctx[1].is_target);
        assert_eq!(ctx[2].line, 3);

        let clamped = build_code_context_from_lines(&lines, 30, 100).unwrap();
        assert_eq!(clamped.first().unwrap().line, 5);
        assert_eq!(clamped.last().unwrap().line, 55);
        assert_eq!(clamped.iter().filter(|l| l.is_target).count(), 1);
        assert!(clamped.iter().any(|l| l.line == 30 && l.is_target));

        assert!(build_code_context_from_lines(&lines, 0, 2).is_none());
        assert!(build_code_context_from_lines(&lines, 61, 2).is_none());
        assert!(build_code_context_from_lines(&[], 1, 2).is_none());
    }

    #[test]
    fn manual_draft_and_flag_serde_defaults_for_legacy_json() {
        let draft_json = r#"{
            "id": "d1",
            "commentType": "line",
            "file": "src/main.rs",
            "side": "modified",
            "startLine": 10,
            "endLine": 12,
            "body": "Legacy draft",
            "posted": false,
            "createdAt": "2026-01-01T00:00:00Z",
            "updatedAt": "2026-01-01T00:00:00Z"
        }"#;
        let draft: ManualDraftComment = serde_json::from_str(draft_json).unwrap();
        assert_eq!(draft.kind, ManualCommentKind::PrComment);
        assert_eq!(draft.target_phase_id, None);
        assert!(!draft.is_agent_context());

        let mut agent_draft = draft.clone();
        agent_draft.kind = ManualCommentKind::AgentContext;
        agent_draft.target_phase_id = Some("020-security.md".to_string());
        assert!(agent_draft.is_agent_context());
        let encoded = serde_json::to_string(&agent_draft).unwrap();
        assert!(encoded.contains("\"kind\":\"agent_context\""));
        assert!(encoded.contains("\"targetPhaseId\":\"020-security.md\""));

        let flag_json = r#"{
            "id": "f1",
            "filePath": "src/lib.rs",
            "side": "modified",
            "line": 7,
            "commitSha": "abc123",
            "createdAt": "2026-01-01T00:00:00Z"
        }"#;
        let flag: PrFlag = serde_json::from_str(flag_json).unwrap();
        assert_eq!(flag.target_phase_id, None);
    }
}
