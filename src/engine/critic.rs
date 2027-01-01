use std::collections::HashSet;
use std::path::Path;

use serde_json::Value;

use crate::domain::{ReviewComment, ReviewCommentStatus, ReviewCommentType};
use crate::infrastructure::git::extract_file_context;

fn parse_u64_value(val: Option<&Value>) -> Option<u64> {
    let val = val?;
    if let Some(u) = val.as_u64() {
        return Some(u);
    }
    if let Some(i) = val.as_i64()
        && i >= 0
    {
        return u64::try_from(i).ok();
    }
    val.as_str()?.trim().parse::<u64>().ok()
}

fn parse_one_based_index(val: Option<&Value>, max_len: usize) -> Option<usize> {
    let one_based = parse_u64_value(val)?;
    if one_based == 0 {
        return None;
    }
    let idx = usize::try_from(one_based - 1).ok()?;
    (idx < max_len).then_some(idx)
}

fn parse_one_based_indices(val: Option<&Value>, max_len: usize) -> Vec<usize> {
    let Some(arr) = val.and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for item in arr {
        if let Some(idx) = parse_one_based_index(Some(item), max_len)
            && seen.insert(idx)
        {
            out.push(idx);
        }
    }
    out
}

fn parse_line_number(val: Option<&Value>) -> Option<usize> {
    let n = parse_u64_value(val)?;
    if n == 0 {
        return None;
    }
    usize::try_from(n).ok()
}

fn parse_comment_type(val: Option<&Value>) -> Option<ReviewCommentType> {
    let raw = val.and_then(Value::as_str)?.trim();
    if raw.eq_ignore_ascii_case("general") {
        Some(ReviewCommentType::General)
    } else if raw.eq_ignore_ascii_case("line") {
        Some(ReviewCommentType::Line)
    } else {
        None
    }
}

fn resolve_code_lines_for_line_comment(
    effective_repo_path: Option<&Path>,
    file: Option<&str>,
    line: Option<usize>,
    context_size: usize,
    existing_code_lines: Option<&Vec<crate::domain::CodeContextLine>>,
    relocated: bool,
) -> Option<Vec<crate::domain::CodeContextLine>> {
    if !relocated && existing_code_lines.is_some() {
        return existing_code_lines.cloned();
    }
    let repo = effective_repo_path?;
    let file = file.map(str::trim).filter(|s| !s.is_empty())?;
    let line = line.filter(|&l| l > 0)?;
    extract_file_context(repo, file, line, context_size)
}

pub fn apply_critic_decisions(
    original_comments: &[ReviewComment],
    decision_lines: &[String],
    effective_repo_path: Option<&Path>,
) -> Vec<ReviewComment> {
    let mut results = Vec::new();
    let mut handled_original_indices = HashSet::new();
    let mut next_id = 1usize;

    let mut alloc_id = || {
        let id = format!("critic-{next_id}");
        next_id += 1;
        id
    };

    for raw_line in decision_lines {
        let trimmed = raw_line.trim();
        if trimmed.is_empty() || trimmed.starts_with("```") {
            continue;
        }
        let Ok(Value::Object(obj)) = serde_json::from_str::<Value>(trimmed) else {
            continue;
        };
        let Some(action) = obj.get("action").and_then(Value::as_str).map(str::trim) else {
            continue;
        };

        if action.eq_ignore_ascii_case("approve") {
            let Some(idx) = parse_one_based_index(obj.get("commentIndex"), original_comments.len())
            else {
                continue;
            };
            handled_original_indices.insert(idx);
            let mut c = original_comments[idx].clone();
            c.id = alloc_id();
            c.posted = false;
            c.status = Some(ReviewCommentStatus::Approved);
            c.reason = None;
            c.thread_id = None;
            c.merged_from_indices = None;
            results.push(c);
        } else if action.eq_ignore_ascii_case("edit") {
            let Some(idx) = parse_one_based_index(obj.get("commentIndex"), original_comments.len())
            else {
                continue;
            };
            let Some(new_comment) = obj
                .get("comment")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            else {
                continue;
            };
            handled_original_indices.insert(idx);
            let orig = &original_comments[idx];
            let target_type =
                parse_comment_type(obj.get("type")).unwrap_or(orig.comment_type);
            let mut c = orig.clone();
            c.id = alloc_id();
            c.comment_type = target_type;
            c.comment = new_comment.to_string();
            c.posted = false;
            c.status = Some(ReviewCommentStatus::Edited);
            c.reason = None;
            c.thread_id = None;
            c.merged_from_indices = None;

            match target_type {
                ReviewCommentType::General => {
                    c.file = None;
                    c.line = None;
                    c.context = None;
                    c.code_lines = None;
                }
                ReviewCommentType::File => {
                    let explicit_file = obj
                        .get("file")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(ToString::to_string);
                    c.file = explicit_file.or_else(|| orig.file.clone());
                    c.line = None;
                    c.context = None;
                    c.code_lines = None;
                }
                ReviewCommentType::Line => {
                    let explicit_file = obj
                        .get("file")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(ToString::to_string);
                    let explicit_line = parse_line_number(obj.get("line"));
                    let next_file = explicit_file.or_else(|| orig.file.clone());
                    let next_line = explicit_line.or(orig.line);
                    let relocated = next_file != orig.file || next_line != orig.line;
                    c.code_lines = resolve_code_lines_for_line_comment(
                        effective_repo_path,
                        next_file.as_deref(),
                        next_line,
                        orig.context.unwrap_or(5),
                        orig.code_lines.as_ref(),
                        relocated,
                    );
                    c.file = next_file;
                    c.line = next_line;
                }
            }
            results.push(c);
        } else if action.eq_ignore_ascii_case("reject") {
            let Some(idx) = parse_one_based_index(obj.get("commentIndex"), original_comments.len())
            else {
                continue;
            };
            handled_original_indices.insert(idx);
            let reason = obj
                .get("reason")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or("Rejected by Critic")
                .to_string();
            let mut c = original_comments[idx].clone();
            c.id = alloc_id();
            c.posted = false;
            c.status = Some(ReviewCommentStatus::Rejected);
            c.reason = Some(reason);
            c.thread_id = None;
            c.merged_from_indices = None;
            results.push(c);
        } else if action.eq_ignore_ascii_case("merge") {
            let indices =
                parse_one_based_indices(obj.get("commentIndices"), original_comments.len());
            if indices.is_empty() {
                continue;
            }
            let Some(new_comment) = obj
                .get("comment")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            else {
                continue;
            };
            for &idx in &indices {
                handled_original_indices.insert(idx);
            }
            let base = &original_comments[indices[0]];
            let explicit_file = obj
                .get("file")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToString::to_string);
            let target_type = parse_comment_type(obj.get("type")).unwrap_or_else(|| {
                if explicit_file.is_some() {
                    ReviewCommentType::Line
                } else {
                    base.comment_type
                }
            });

            let mut c = base.clone();
            c.id = alloc_id();
            c.comment_type = target_type;
            c.comment = new_comment.to_string();
            c.posted = false;
            c.status = Some(ReviewCommentStatus::Merged);
            c.reason = None;
            c.thread_id = None;
            c.merged_from_indices = Some(indices);

            match target_type {
                ReviewCommentType::General => {
                    c.file = None;
                    c.line = None;
                    c.context = None;
                    c.code_lines = None;
                }
                ReviewCommentType::File => {
                    c.file = explicit_file.or_else(|| base.file.clone());
                    c.line = None;
                    c.context = None;
                    c.code_lines = None;
                }
                ReviewCommentType::Line => {
                    let next_file = explicit_file.or_else(|| base.file.clone());
                    let next_line = parse_line_number(obj.get("line")).or(base.line);
                    let relocated = next_file != base.file || next_line != base.line;
                    c.code_lines = resolve_code_lines_for_line_comment(
                        effective_repo_path,
                        next_file.as_deref(),
                        next_line,
                        base.context.unwrap_or(5),
                        base.code_lines.as_ref(),
                        relocated,
                    );
                    c.file = next_file;
                    c.line = next_line;
                }
            }
            results.push(c);
        } else if action.eq_ignore_ascii_case("reply") {
            let Some(thread_id) = parse_u64_value(obj.get("threadId")).filter(|&id| id > 0) else {
                continue;
            };
            let multi_indices =
                parse_one_based_indices(obj.get("commentIndices"), original_comments.len());
            let (base_idx, merged_from) = if !multi_indices.is_empty() {
                (multi_indices[0], Some(multi_indices))
            } else if let Some(single) =
                parse_one_based_index(obj.get("commentIndex"), original_comments.len())
            {
                (single, None)
            } else {
                continue;
            };

            if let Some(ref indices) = merged_from {
                for &idx in indices {
                    handled_original_indices.insert(idx);
                }
            } else {
                handled_original_indices.insert(base_idx);
            }

            let mut c = original_comments[base_idx].clone();
            c.id = alloc_id();
            if let Some(override_text) = obj
                .get("comment")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                c.comment = override_text.to_string();
            }
            c.posted = false;
            c.status = Some(ReviewCommentStatus::Reply);
            c.reason = None;
            c.thread_id = Some(thread_id);
            c.merged_from_indices = merged_from;
            results.push(c);
        }
    }

    // Fallback: preserve any original comment not accounted for by the Critic.
    for (idx, orig) in original_comments.iter().enumerate() {
        if !handled_original_indices.contains(&idx) {
            let mut c = orig.clone();
            c.id = alloc_id();
            c.posted = false;
            c.status = Some(ReviewCommentStatus::Approved);
            c.reason = None;
            c.thread_id = None;
            c.merged_from_indices = None;
            results.push(c);
        }
    }

    results
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::CodeContextLine;
    use chrono::Utc;
    use std::path::PathBuf;

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "stitch_review_critic_{name}_{}",
            Utc::now().timestamp_nanos_opt().unwrap_or(0)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn line_comment(id: &str, file: &str, line: usize, text: &str) -> ReviewComment {
        ReviewComment {
            id: id.into(),
            comment_type: ReviewCommentType::Line,
            file: Some(file.into()),
            line: Some(line),
            context: Some(1),
            comment: text.into(),
            phase: Some("Security".into()),
            phase_id: Some("010-sec.md".into()),
            code_lines: Some(vec![CodeContextLine {
                line,
                text: format!("old line {line}"),
                is_target: true,
            }]),
            posted: false,
            status: None,
            reason: None,
            thread_id: None,
            merged_from_indices: None,
        }
    }

    #[test]
    fn apply_critic_decisions_handles_all_actions_relocation_and_fallback() {
        let repo = temp_dir("relocate");
        std::fs::create_dir_all(repo.join("src")).unwrap();
        std::fs::write(
            repo.join("src/auth.rs"),
            "fn one() {}\nfn two() {}\nfn three() {}\nfn four() {}\n",
        )
        .unwrap();

        let originals = vec![
            line_comment("raw-1", "src/auth.rs", 1, "Approve me"),
            line_comment("raw-2", "src/auth.rs", 2, "Needs relocation"),
            line_comment("raw-3", "src/auth.rs", 3, "Convert to general"),
            line_comment("raw-4", "src/auth.rs", 4, "False positive"),
            line_comment("raw-5", "src/auth.rs", 2, "Dup A"),
            line_comment("raw-6", "src/auth.rs", 2, "Dup B"),
            line_comment("raw-7", "src/auth.rs", 1, "Already in thread"),
            line_comment("raw-8", "src/auth.rs", 4, "Forgot by critic"),
        ];

        let decisions = vec![
            "".to_string(),
            "```json".to_string(),
            "not json".to_string(),
            r#"{"action": "approve", "commentIndex": 1}"#.to_string(),
            r#"{"action": "edit", "commentIndex": 2, "type": "line", "file": "src/auth.rs", "line": 3, "comment": "Relocated to line 3"}"#.to_string(),
            r#"{"action": "edit", "commentIndex": 3, "type": "general", "comment": "General advice"}"#.to_string(),
            r#"{"action": "reject", "commentIndex": 4}"#.to_string(),
            r#"{"action": "merge", "commentIndices": [5, 6], "type": "line", "file": "src/auth.rs", "line": 2, "comment": "Combined issue"}"#.to_string(),
            r#"{"action": "reply", "commentIndex": 7, "threadId": "98765", "comment": "Still happening"}"#.to_string(),
            "```".to_string(),
        ];

        let out = apply_critic_decisions(&originals, &decisions, Some(&repo));
        assert_eq!(out.len(), 7);

        // 1: Approved
        assert_eq!(out[0].id, "critic-1");
        assert_eq!(out[0].status, Some(ReviewCommentStatus::Approved));
        assert_eq!(out[0].comment, "Approve me");

        // 2: Edited + relocated line -> re-extracted code_lines
        assert_eq!(out[1].id, "critic-2");
        assert_eq!(out[1].status, Some(ReviewCommentStatus::Edited));
        assert_eq!(out[1].line, Some(3));
        assert_eq!(out[1].comment, "Relocated to line 3");
        let target = out[1]
            .code_lines
            .as_ref()
            .unwrap()
            .iter()
            .find(|l| l.is_target)
            .unwrap();
        assert_eq!(target.line, 3);
        assert_eq!(target.text, "fn three() {}");

        // 3: Edited + converted to general -> clears file/line/context/code_lines
        assert_eq!(out[2].id, "critic-3");
        assert_eq!(out[2].comment_type, ReviewCommentType::General);
        assert!(out[2].file.is_none());
        assert!(out[2].line.is_none());
        assert!(out[2].context.is_none());
        assert!(out[2].code_lines.is_none());

        // 4: Rejected with default reason
        assert_eq!(out[3].id, "critic-4");
        assert_eq!(out[3].status, Some(ReviewCommentStatus::Rejected));
        assert_eq!(out[3].reason.as_deref(), Some("Rejected by Critic"));

        // 5: Merged
        assert_eq!(out[4].id, "critic-5");
        assert_eq!(out[4].status, Some(ReviewCommentStatus::Merged));
        assert_eq!(out[4].merged_from_indices, Some(vec![4, 5]));
        assert_eq!(out[4].comment, "Combined issue");

        // 6: Reply with string threadId
        assert_eq!(out[5].id, "critic-6");
        assert_eq!(out[5].status, Some(ReviewCommentStatus::Reply));
        assert_eq!(out[5].thread_id, Some(98765));
        assert_eq!(out[5].comment, "Still happening");

        // 7: Unhandled fallback
        assert_eq!(out[6].id, "critic-7");
        assert_eq!(out[6].status, Some(ReviewCommentStatus::Approved));
        assert_eq!(out[6].comment, "Forgot by critic");

        let _ = std::fs::remove_dir_all(&repo);
    }
}
