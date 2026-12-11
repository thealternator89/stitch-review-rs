use serde::{Deserialize, Serialize};

pub fn utf16_line_len(text: &str) -> usize {
    text.trim_end_matches(&['\r', '\n'][..])
        .encode_utf16()
        .count()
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
pub enum ReviewCommentType {
    #[default]
    General,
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
pub struct PostPrCommentRequest {
    pub comment_type: ReviewCommentType,
    pub file: Option<String>,
    pub line: Option<usize>,
    pub line_length: Option<usize>,
    pub comment: String,
    pub edited: bool,
    pub thread_id: Option<u64>,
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
}
