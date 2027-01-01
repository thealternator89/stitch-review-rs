use crate::domain::{DiffLineSide, KnownDoc, PrDiffFile, ReviewComment, ReviewCommentType};

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ReviewerAgentInput {
    pub flags: Vec<PromptFlag>,
    pub context_comments: Vec<PromptContextComment>,
}

impl ReviewerAgentInput {
    pub fn is_empty(&self) -> bool {
        self.flags.is_empty() && self.context_comments.is_empty()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PromptFlag {
    pub file_path: String,
    pub side: Option<DiffLineSide>,
    pub line: Option<usize>,
    pub target_phase_label: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PromptContextComment {
    pub comment_type: ReviewCommentType,
    pub file: Option<String>,
    pub side: DiffLineSide,
    pub start_line: Option<usize>,
    pub end_line: Option<usize>,
    pub body: String,
    pub target_phase_label: Option<String>,
}

fn format_diff_side_label(side: DiffLineSide) -> &'static str {
    match side {
        DiffLineSide::Original => "original/deleted",
        DiffLineSide::Modified => "modified",
    }
}

fn format_reviewer_agent_input_block(input: &ReviewerAgentInput, for_critic: bool) -> String {
    if input.is_empty() {
        return String::new();
    }

    let mut sections = Vec::new();
    if for_critic {
        sections.push(
            "The human reviewer explicitly flagged the following areas and/or provided these context notes for this review.\nGive extra weight to proposed comments that directly investigate or address these flagged locations or reviewer notes; do not reject them as nitpicks or out-of-scope unless they are factually incorrect, inaccurate, or already resolved."
                .to_string(),
        );
    } else {
        sections.push(
            "The human reviewer flagged specific areas and/or provided context notes for this review.\nGive special consideration and heightened scrutiny to these files, lines, and questions/notes when applying `<phase_guidelines>`.\nStill only emit comments when you find genuine, actionable issues — never emit \"looks good\" comments if everything is safe."
                .to_string(),
        );
    }

    if !input.flags.is_empty() {
        let mut lines = vec!["Flagged areas:".to_string()];
        for flag in &input.flags {
            let loc = match flag.line {
                Some(line) => {
                    let side_str = format_diff_side_label(flag.side.unwrap_or_default());
                    format!("`{}` (line {line}, {side_str})", flag.file_path)
                }
                None => format!("`{}` (entire file)", flag.file_path),
            };
            let phase_suffix = if for_critic {
                flag.target_phase_label
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(|l| format!(" [Target: {l}]"))
                    .unwrap_or_default()
            } else {
                String::new()
            };
            lines.push(format!("- {loc}{phase_suffix}"));
        }
        sections.push(lines.join("\n"));
    }

    if !input.context_comments.is_empty() {
        let mut lines = vec!["Reviewer context & questions:".to_string()];
        for note in &input.context_comments {
            let loc = match note.comment_type {
                ReviewCommentType::General => "General PR note".to_string(),
                ReviewCommentType::File => match note.file.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                    Some(file) => format!("`{file}` (entire file)"),
                    None => "General PR note".to_string(),
                },
                ReviewCommentType::Line => match note.file.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                    Some(file) => {
                        let side_str = format_diff_side_label(note.side);
                        match (note.start_line, note.end_line) {
                            (Some(s), Some(e)) if s != e => {
                                format!("`{file}` (lines {s}-{e}, {side_str})")
                            }
                            (Some(s), _) => format!("`{file}` (line {s}, {side_str})"),
                            (None, Some(e)) => format!("`{file}` (line {e}, {side_str})"),
                            (None, None) => format!("`{file}` (entire file)"),
                        }
                    }
                    None => "General PR note".to_string(),
                },
            };
            let phase_suffix = if for_critic {
                note.target_phase_label
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(|l| format!(" [Target: {l}]"))
                    .unwrap_or_default()
            } else {
                String::new()
            };
            let body_indented = note
                .body
                .trim()
                .lines()
                .map(|l| format!("  {l}"))
                .collect::<Vec<_>>()
                .join("\n");
            lines.push(format!("- {loc}{phase_suffix}:\n{body_indented}"));
        }
        sections.push(lines.join("\n"));
    }

    format!(
        "\n<reviewer_flagged_areas_and_context>\n{}\n</reviewer_flagged_areas_and_context>\n",
        sections.join("\n\n")
    )
}

#[allow(clippy::too_many_arguments)]
pub fn build_phase_review_prompt(
    phase_title: &str,
    phase_content: &str,
    changed_files: &[PrDiffFile],
    pr_description: &str,
    story_content: &str,
    known_docs: &[KnownDoc],
    custom_instructions: &str,
    persona_guidelines: &str,
    reviewer_focus: &ReviewerAgentInput,
) -> String {
    let persona_instruction = if persona_guidelines.trim().is_empty() {
        String::new()
    } else {
        format!(
            "\n<review_focus>\nApply these focus and tone guidelines to your review:\n{}\n</review_focus>\n",
            persona_guidelines.trim()
        )
    };

    let files_list = changed_files
        .iter()
        .map(|f| format!("- {} ({})", f.path, f.status.label()))
        .collect::<Vec<_>>()
        .join("\n");

    let pr_description_block = if pr_description.trim().is_empty() {
        String::new()
    } else {
        format!(
            "\n<pr_description>\n{}\n</pr_description>\n",
            pr_description.trim()
        )
    };

    let story_content_block = if story_content.trim().is_empty() {
        String::new()
    } else {
        format!(
            "\n<linked_story>\n{}\n</linked_story>\n",
            story_content.trim()
        )
    };

    let docs_instructions = if known_docs.is_empty() {
        String::new()
    } else {
        let doc_lines = known_docs
            .iter()
            .map(|d| format!("- \"{}\" (ID: {})", d.title, d.id))
            .collect::<Vec<_>>()
            .join("\n");
        format!(
            "\n<available_documentation>\nFetch any of these documents with the `request_documentation` tool using its ID:\n{doc_lines}\n</available_documentation>\n"
        )
    };

    let reviewer_focus_block = format_reviewer_agent_input_block(reviewer_focus, false);

    let custom_instructions_block = if custom_instructions.trim().is_empty() {
        String::new()
    } else {
        format!(
            "\n<custom_instructions>\n{}\n</custom_instructions>\n",
            custom_instructions.trim()
        )
    };

    format!(
        r#"Review the Pull Request changes in the repository for phase "{phase_title}".
{persona_instruction}
<changed_files>
{files_list}
</changed_files>
{pr_description_block}{story_content_block}{docs_instructions}
<phase_guidelines>
{phase_content}
</phase_guidelines>
{reviewer_focus_block}{custom_instructions_block}
## Constraints & Scope
- Read-only: inspect the repository without modifying, creating, or deleting any files or running mutating commands.
- Inspect the changed files and use git history (`git diff` or `git log`) to identify the exact added and modified lines.
- Strictly limit feedback to `<phase_guidelines>`. Ignore issues outside these guidelines, even if important, because separate phases handle other concerns.
- Anchor "line" comments only to added or modified lines in the diff, using the 1-based line number in the modified file and setting "context" to an integer number of surrounding lines before and after the target line (e.g., `0` for only line 42, or `5` for 5 lines before and after).
- Only emit comments when you have genuine issues or actionable feedback. Never output "looks good" comments, and emit nothing if there are no findings.
- Progress updates: call `report_intent` periodically (e.g., `report_intent(intent: "Checking authService.ts for logic flaws")`); do not emit status updates as text or JSON lines.

## Output Format
Respond strictly in JSON Lines (JSONL): every line must be a single, standalone, valid JSON object, with no wrapping array, markdown code fences, or surrounding prose. Escape double quotes as `\"` and newlines as `\n` inside string values.

Use one of these schemas per line:
- General comment (for PR-wide or whole-file feedback):
  `{{"type": "general", "comment": "Your review comment in Markdown format"}}`
- Line comment (anchored to a changed line):
  `{{"type": "line", "file": "path/to/file", "line": 42, "context": 5, "comment": "Your line-specific review comment in Markdown format"}}`"#
    )
}

fn escape_xml_attr(val: &str) -> String {
    val.replace('&', "&amp;").replace('"', "&quot;")
}

pub fn build_critic_prompt(
    comments: &[ReviewComment],
    pr_description: &str,
    persona_guidelines: &str,
    critic_instruction: &str,
    reviewer_focus: &ReviewerAgentInput,
) -> String {
    let count = comments.len();
    let comments_formatted = comments
        .iter()
        .enumerate()
        .map(|(idx, c)| {
            let num = idx + 1;
            let type_str = match c.comment_type {
                ReviewCommentType::General => "general",
                ReviewCommentType::File => "file",
                ReviewCommentType::Line => "line",
            };
            let mut attrs = format!(r#"index="{num}" type="{type_str}""#);
            if let Some(ref file) = c.file
                && !file.trim().is_empty()
            {
                attrs.push_str(&format!(r#" file="{}""#, escape_xml_attr(file)));
            }
            if let Some(line) = c.line {
                attrs.push_str(&format!(r#" line="{line}""#));
            }
            if let Some(ref phase) = c.phase
                && !phase.trim().is_empty()
            {
                attrs.push_str(&format!(r#" phase="{}""#, escape_xml_attr(phase)));
            }
            format!("<comment {attrs}>\n{}\n</comment>", c.comment)
        })
        .collect::<Vec<_>>()
        .join("\n");

    let critic_instruction_block = if critic_instruction.trim().is_empty() {
        String::new()
    } else {
        format!(
            "\n<critic_instructions>\n{}\n</critic_instructions>\n",
            critic_instruction.trim()
        )
    };

    let pr_description_block = if pr_description.trim().is_empty() {
        String::new()
    } else {
        format!(
            "\n<pr_description>\n{}\n</pr_description>\n",
            pr_description.trim()
        )
    };

    let persona_instruction = if persona_guidelines.trim().is_empty() {
        String::new()
    } else {
        format!(
            "\n<review_focus>\nThe draft comments were generated using these focus and tone guidelines — factor them into your evaluation:\n{}\n</review_focus>\n",
            persona_guidelines.trim()
        )
    };

    let reviewer_focus_block = format_reviewer_agent_input_block(reviewer_focus, true);

    format!(
        r#"Evaluate the {count} draft pull request review comments below and decide the disposition of each.
{critic_instruction_block}{pr_description_block}{persona_instruction}{reviewer_focus_block}
<proposed_comments>
{comments_formatted}
</proposed_comments>

## Constraints & Verification
- Read-only: inspect repository source files without modifying, creating, or deleting any files or running mutating commands.
- Progress updates: call `report_intent` periodically (e.g., `report_intent(intent: "Verifying comment against auth handler...")`); do not emit status updates as text or JSON lines.
- Verify accuracy and scope: inspect the repository source files to verify that each proposed comment is technically sound and within the scope of the pull request changes.
- Check existing PR threads: call `get_existing_comments` (by `file` with `startLine`/`endLine`, by `file` with `keywords`, or by `keywords` alone for general PR comments) to see whether an issue has already been raised or resolved.
- Duplicate prevention: never allow two or more surviving comments on the exact same line of the same file — merge them into one comment or reject the redundant ones.
- Completeness: account for every input comment (`1` through `{count}`) in an action.

## Decision Options
1. `approve`: Accurate, actionable, relevant to changed code within PR scope, and worth raising.
2. `edit`: Valid and useful, but wording, explanation, or formatting should be improved. You may edit general or line comments, convert a line comment to `"type": "general"`, or relocate a line comment to another `"file"` and/or `"line"` (e.g., anchoring to a method signature or class declaration).
3. `reject`: Invalid, false positive, out of scope, overly pedantic/nitpicky, inaccurate, or redundant. Provide a terse reason of a few words maximum (e.g., `"False positive"`, `"Out of scope"`, `"Duplicate"`, `"Pedantic nitpick"`, or `"Already raised"`).
4. `merge`: Two or more comments address the same root issue, file section, or exact file and line. Combine them into a single general or line comment.
5. `reply`: When `get_existing_comments` shows an issue is already covered by an existing PR thread, only reply (specifying `threadId` and the reply text) if the issue persists and the thread is resolved (replying automatically reactivates the thread) or if you add useful context not already covered in the thread; otherwise choose `reject` with reason `"Already raised"`.

## Output Format
Respond strictly in JSON Lines (JSONL): every line must be a single, standalone, valid JSON object, with no wrapping array, markdown code fences, or surrounding prose. Escape double quotes as `\"` and newlines as `\n` inside string values. `commentIndex` and elements of `commentIndices` are 1-based integers matching the `index` attributes above.

Use one of these schemas per line:
- Approve unchanged:
  `{{"action": "approve", "commentIndex": 1}}`
- Edit a line comment (wording, file, or line):
  `{{"action": "edit", "commentIndex": 1, "type": "line", "file": "path/to/file", "line": 42, "comment": "Updated markdown comment text..."}}`
- Edit or convert to a general PR comment:
  `{{"action": "edit", "commentIndex": 2, "type": "general", "comment": "Updated general PR comment text..."}}`
- Reject a comment:
  `{{"action": "reject", "commentIndex": 3, "reason": "Out of scope"}}`
- Merge multiple comments into a line comment:
  `{{"action": "merge", "commentIndices": [4, 5], "type": "line", "file": "path/to/file", "line": 42, "comment": "Combined merged line comment text..."}}`
- Merge multiple comments into a general PR comment:
  `{{"action": "merge", "commentIndices": [6, 7], "type": "general", "comment": "Combined general PR comment text..."}}`
- Reply to an existing thread for one comment:
  `{{"action": "reply", "commentIndex": 8, "threadId": 12345, "comment": "Reply markdown comment text..."}}`
- Merge multiple comments into a reply to an existing thread:
  `{{"action": "reply", "commentIndices": [9, 10], "threadId": 12345, "comment": "Combined reply markdown comment text..."}}`"#
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::PrDiffStatus;

    #[test]
    fn phase_review_prompt_includes_and_omits_optional_blocks_verbatim() {
        let files = vec![
            PrDiffFile {
                path: "src/auth.rs".into(),
                status: PrDiffStatus::Modified,
            },
            PrDiffFile {
                path: "src/new.rs".into(),
                status: PrDiffStatus::Added,
            },
        ];

        let minimal = build_phase_review_prompt(
            "Security Audit",
            "Check auth tokens.",
            &files,
            "   ",
            "",
            &[],
            "\n  ",
            "",
            &ReviewerAgentInput::default(),
        );
        assert!(minimal.contains(
            r#"Review the Pull Request changes in the repository for phase "Security Audit"."#
        ));
        assert!(minimal.contains("- src/auth.rs (modified)\n- src/new.rs (added)"));
        assert!(minimal.contains("<phase_guidelines>\nCheck auth tokens.\n</phase_guidelines>"));
        assert!(!minimal.contains("<review_focus>"));
        assert!(!minimal.contains("<pr_description>"));
        assert!(!minimal.contains("<linked_story>"));
        assert!(!minimal.contains("<available_documentation>"));
        assert!(!minimal.contains("<reviewer_flagged_areas_and_context>"));
        assert!(!minimal.contains("<custom_instructions>"));
        assert!(minimal.contains(
            r#"{"type": "general", "comment": "Your review comment in Markdown format"}"#
        ));
        assert!(minimal.contains(
            r#"{"type": "line", "file": "path/to/file", "line": 42, "context": 5, "comment": "Your line-specific review comment in Markdown format"}"#
        ));

        let docs = vec![KnownDoc {
            id: "12345".into(),
            title: "Auth Architecture".into(),
        }];
        let full = build_phase_review_prompt(
            "Security Audit",
            "Check auth tokens.",
            &files,
            "  Adds JWT validation  ",
            "  Ticket ID: 99  ",
            &docs,
            "  Focus on edge cases  ",
            "  Be concise  ",
            &ReviewerAgentInput::default(),
        );
        assert!(full.contains("<review_focus>\nApply these focus and tone guidelines to your review:\nBe concise\n</review_focus>"));
        assert!(full.contains("<pr_description>\nAdds JWT validation\n</pr_description>"));
        assert!(full.contains("<linked_story>\nTicket ID: 99\n</linked_story>"));
        assert!(full.contains("<available_documentation>\nFetch any of these documents with the `request_documentation` tool using its ID:\n- \"Auth Architecture\" (ID: 12345)\n</available_documentation>"));
        assert!(full.contains("<custom_instructions>\nFocus on edge cases\n</custom_instructions>"));
        assert!(!full.contains("<reviewer_flagged_areas_and_context>"));
    }

    #[test]
    fn phase_and_critic_prompts_format_reviewer_flags_and_context_comments() {
        let files = vec![PrDiffFile {
            path: "src/auth.rs".into(),
            status: PrDiffStatus::Modified,
        }];
        let focus = ReviewerAgentInput {
            flags: vec![
                PromptFlag {
                    file_path: "src/auth.rs".into(),
                    side: None,
                    line: None,
                    target_phase_label: None,
                },
                PromptFlag {
                    file_path: "src/auth.rs".into(),
                    side: Some(DiffLineSide::Original),
                    line: Some(12),
                    target_phase_label: Some("Security Audit".into()),
                },
            ],
            context_comments: vec![
                PromptContextComment {
                    comment_type: ReviewCommentType::General,
                    file: None,
                    side: DiffLineSide::Modified,
                    start_line: None,
                    end_line: None,
                    body: "Focus on token rotation.".into(),
                    target_phase_label: None,
                },
                PromptContextComment {
                    comment_type: ReviewCommentType::File,
                    file: Some("src/auth.rs".into()),
                    side: DiffLineSide::Modified,
                    start_line: None,
                    end_line: None,
                    body: "Whole file note.".into(),
                    target_phase_label: Some("Security Audit".into()),
                },
                PromptContextComment {
                    comment_type: ReviewCommentType::Line,
                    file: Some("src/auth.rs".into()),
                    side: DiffLineSide::Modified,
                    start_line: Some(40),
                    end_line: Some(44),
                    body: "Line one\nLine two".into(),
                    target_phase_label: Some("Security Audit".into()),
                },
            ],
        };

        let phase_prompt = build_phase_review_prompt(
            "Security Audit",
            "Check auth.",
            &files,
            "",
            "",
            &[],
            "",
            "",
            &focus,
        );
        assert!(phase_prompt.contains("<reviewer_flagged_areas_and_context>"));
        assert!(phase_prompt.contains("never emit \"looks good\" comments if everything is safe."));
        assert!(phase_prompt.contains("- `src/auth.rs` (entire file)"));
        assert!(phase_prompt.contains("- `src/auth.rs` (line 12, original/deleted)"));
        assert!(phase_prompt.contains("- General PR note:\n  Focus on token rotation."));
        assert!(phase_prompt.contains("- `src/auth.rs` (entire file):\n  Whole file note."));
        assert!(phase_prompt.contains("- `src/auth.rs` (lines 40-44, modified):\n  Line one\n  Line two"));
        assert!(!phase_prompt.contains("[Target: Security Audit]"));

        let critic_prompt = build_critic_prompt(&[], "", "", "", &focus);
        assert!(critic_prompt.contains("<reviewer_flagged_areas_and_context>"));
        assert!(critic_prompt.contains("Give extra weight to proposed comments"));
        assert!(critic_prompt.contains("- `src/auth.rs` (line 12, original/deleted) [Target: Security Audit]"));
        assert!(critic_prompt.contains("- `src/auth.rs` (entire file) [Target: Security Audit]:\n  Whole file note."));
        assert!(critic_prompt.contains("- `src/auth.rs` (lines 40-44, modified) [Target: Security Audit]:\n  Line one\n  Line two"));
        assert!(critic_prompt.contains("- General PR note:\n  Focus on token rotation."));
    }

    #[test]
    fn critic_prompt_escapes_xml_attrs_and_formats_optional_blocks() {
        let comments = vec![
            ReviewComment {
                id: "raw-1-sec".into(),
                comment_type: ReviewCommentType::Line,
                file: Some(r#"src/"special"&file.rs"#.into()),
                line: Some(42),
                context: Some(3),
                comment: "Missing token expiration check.".into(),
                phase: Some(r#"Security & "Auth""#.into()),
                phase_id: Some("010-sec.md".into()),
                code_lines: None,
                posted: false,
                status: None,
                reason: None,
                thread_id: None,
                merged_from_indices: None,
            },
            ReviewComment {
                id: "raw-2-gen".into(),
                comment_type: ReviewCommentType::General,
                file: None,
                line: None,
                context: None,
                comment: "Add integration tests.".into(),
                phase: None,
                phase_id: None,
                code_lines: None,
                posted: false,
                status: None,
                reason: None,
                thread_id: None,
                merged_from_indices: None,
            },
        ];

        let prompt = build_critic_prompt(
            &comments,
            "  PR Desc  ",
            "  Mentor tone  ",
            "  Be strict  ",
            &ReviewerAgentInput::default(),
        );
        assert!(prompt.contains(
            "Evaluate the 2 draft pull request review comments below and decide the disposition of each."
        ));
        assert!(prompt.contains("<critic_instructions>\nBe strict\n</critic_instructions>"));
        assert!(prompt.contains("<pr_description>\nPR Desc\n</pr_description>"));
        assert!(prompt.contains("<review_focus>\nThe draft comments were generated using these focus and tone guidelines — factor them into your evaluation:\nMentor tone\n</review_focus>"));
        assert!(prompt.contains(
            r#"<comment index="1" type="line" file="src/&quot;special&quot;&amp;file.rs" line="42" phase="Security &amp; &quot;Auth&quot;">"#
        ));
        assert!(prompt.contains(r#"<comment index="2" type="general">"#));
        assert!(prompt.contains("account for every input comment (`1` through `2`) in an action."));

        let minimal = build_critic_prompt(
            &comments,
            " ",
            "",
            "",
            &ReviewerAgentInput::default(),
        );
        assert!(!minimal.contains("<critic_instructions>"));
        assert!(!minimal.contains("<pr_description>"));
        assert!(!minimal.contains("<review_focus>"));
        assert!(!minimal.contains("<reviewer_flagged_areas_and_context>"));
    }
}
