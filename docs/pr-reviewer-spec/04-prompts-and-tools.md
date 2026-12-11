# 04 — Verbatim Prompts, JSONL Schemas & Copilot Custom Tools

Source files:
- `src/features/pr_reviewer/prompts.rs`
- `src/infrastructure/copilot/tools.rs`

---

## 1. Phase Review Prompt (`build_phase_review_prompt`)

### 1.1 Optional Context Blocks

Each optional block is omitted completely if its input is empty/whitespace (or `known_docs.is_empty()`):

1. **`<review_focus>`** (when `persona_guidelines` is non-empty):
   ```xml

   <review_focus>
   Apply these focus and tone guidelines to your review:
   {persona_guidelines.trim()}
   </review_focus>

   ```
2. **`<changed_files>`** (always included):
   ```xml
   <changed_files>
   - {file.path} ({file.status.label()})
   </changed_files>
   ```
3. **`<pr_description>`** (when `pr_description` is non-empty, i.e., phase has `attach: description`):
   ```xml

   <pr_description>
   {pr_description.trim()}
   </pr_description>

   ```
4. **`<linked_story>`** (when `story_content` is non-empty, i.e., phase has `attach: story`):
   ```xml

   <linked_story>
   {story_content.trim()}
   </linked_story>

   ```
5. **`<available_documentation>`** (when `known_docs` is non-empty):
   ```xml

   <available_documentation>
   Fetch any of these documents with the `request_documentation` tool using its ID:
   - "{doc.title}" (ID: {doc.id})
   </available_documentation>

   ```
6. **`<custom_instructions>`** (when `custom_instructions` is non-empty):
   ```xml

   <custom_instructions>
   {custom_instructions.trim()}
   </custom_instructions>

   ```

### 1.2 Verbatim Prompt Template

```text
Review the Pull Request changes in the repository for phase "{phase_title}".
{persona_instruction}
<changed_files>
{files_list}
</changed_files>
{pr_description_block}{story_content_block}{docs_instructions}
<phase_guidelines>
{phase_content}
</phase_guidelines>
{custom_instructions_block}
## Constraints & Scope
- Read-only: inspect the repository without modifying, creating, or deleting any files or running mutating commands.
- Inspect the changed files and use git history (`git diff` or `git log`) to identify the exact added and modified lines.
- Strictly limit feedback to `<phase_guidelines>`. Ignore issues outside these guidelines, even if important, because separate phases handle other concerns.
- Anchor `"line"` comments only to added or modified lines in the diff, using the 1-based line number in the modified file and setting `"context"` to an integer number of surrounding lines before and after the target line (e.g., `0` for only line 42, or `5` for 5 lines before and after).
- Only emit comments when you have genuine issues or actionable feedback. Never output "looks good" comments, and emit nothing if there are no findings.
- Progress updates: call `report_intent` periodically (e.g., `report_intent(intent: "Checking authService.ts for logic flaws")`); do not emit status updates as text or JSON lines.

## Output Format
Respond strictly in JSON Lines (JSONL): every line must be a single, standalone, valid JSON object, with no wrapping array, markdown code fences, or surrounding prose. Escape double quotes as `\"` and newlines as `\n` inside string values.

Use one of these schemas per line:
- General comment (for PR-wide or whole-file feedback):
  `{"type": "general", "comment": "Your review comment in Markdown format"}`
- Line comment (anchored to a changed line):
  `{"type": "line", "file": "path/to/file", "line": 42, "context": 5, "comment": "Your line-specific review comment in Markdown format"}`
```

*(Note: `parse_review_jsonl_line` also supports legacy `{"type": "status", "status": "..."}` or `{"type": "status", "text": "..."}` lines for backwards compatibility.)*

---

## 2. AI Critic Prompt (`build_critic_prompt`)

### 2.1 `<proposed_comments>` Formatting

Each draft comment is formatted with 1-based `index="{num}"` and `type="general"|"line"`, plus optional `file="..."`, `line="..."`, `phase="..."` attributes. Attribute values escape `&` → `&amp;` and `"` → `&quot;`:

```xml
<comment index="1" type="line" file="src/auth.rs" line="42" phase="Security">
Missing token expiration check.
</comment>
```

Optional blocks (omitted if empty):
- `<critic_instructions>\n{critic_instruction.trim()}\n</critic_instructions>`
- `<pr_description>\n{pr_description.trim()}\n</pr_description>`
- `<review_focus>\nThe draft comments were generated using these focus and tone guidelines — factor them into your evaluation:\n{persona_guidelines.trim()}\n</review_focus>`

### 2.2 Verbatim Critic Prompt Template

```text
Evaluate the {count} draft pull request review comments below and decide the disposition of each.
{critic_instruction_block}{pr_description_block}{persona_instruction}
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
  `{"action": "approve", "commentIndex": 1}`
- Edit a line comment (wording, file, or line):
  `{"action": "edit", "commentIndex": 1, "type": "line", "file": "path/to/file", "line": 42, "comment": "Updated markdown comment text..."}`
- Edit or convert to a general PR comment:
  `{"action": "edit", "commentIndex": 2, "type": "general", "comment": "Updated general PR comment text..."}`
- Reject a comment:
  `{"action": "reject", "commentIndex": 3, "reason": "Out of scope"}`
- Merge multiple comments into a line comment:
  `{"action": "merge", "commentIndices": [4, 5], "type": "line", "file": "path/to/file", "line": 42, "comment": "Combined merged line comment text..."}`
- Merge multiple comments into a general PR comment:
  `{"action": "merge", "commentIndices": [6, 7], "type": "general", "comment": "Combined general PR comment text..."}`
- Reply to an existing thread for one comment:
  `{"action": "reply", "commentIndex": 8, "threadId": 12345, "comment": "Reply markdown comment text..."}`
- Merge multiple comments into a reply to an existing thread:
  `{"action": "reply", "commentIndices": [9, 10], "threadId": 12345, "comment": "Combined reply markdown comment text..."}`
```

---

## 3. Custom Copilot Tools (`src/infrastructure/copilot/tools.rs`)

All custom tools are created with `.with_skip_permission(true)`.

### 3.1 `report_intent`
- **Description**: `"Report the current intent, status, or progress of the agent to the user."`
- **Parameters**: `{"type": "object", "properties": {"intent": {"type": "string", "description": "The status or intent message to report to the user."}}, "required": ["intent"]}`
- **Handler**: Returns `ToolResult::Text(format!("Status updated: \"{intent}\""))`. Live UI status is captured from `tool.execution_start` events via `format_tool_start`.

### 3.2 `request_documentation`
- **Description**: `"Request the content of a document by its ID (e.g. from Confluence) to read its content."`
- **Parameters**: `{"type": "object", "properties": {"documentId": {"type": "string", "description": "The ID of the document to request."}}, "required": ["documentId"]}`
- **Deduplication & Error Handling**:
  - Maintains `provided_doc_ids: Mutex<HashSet<String>>` per tool instance (per phase session).
  - Empty ID → `"Error: documentId is required."`
  - Missing `doc_provider` → `"Error: Documentation provider not configured. Cannot retrieve document."`
  - Already in `provided_doc_ids` → emits status `"Agent requested duplicate document ID: {doc_id} (declined)"` and returns `"Error: Document with ID {doc_id} has already been provided to you. Do not request it again. Use the information already in your context."`
  - On `provider.fetch_page(&doc_id)` success: inserts both `doc_id` and `page.id` into `provided_doc_ids`, emits `"Agent viewed document: {page.title}"`, and returns:
    ```text
    Title: {page.title}
    ID: {page.id}
    Content:
    {page.body}
    ```
  - On fetch error: does **not** record `doc_id` in `provided_doc_ids` (allows retry), emits error status, returns `"Error: Failed to fetch document: {err}"`.

### 3.3 `get_existing_comments`
- **Description**: `"Fetch and search existing comment threads already posted on this Pull Request. File-based search can be either line-based (by specifying \"file\" and optional \"startLine\"/\"endLine\") or keyword-based (by specifying \"file\" and \"keywords\"). You can also search general PR comments by providing \"keywords\" without a \"file\". Use this tool to check if an issue has already been reported or resolved on the PR, and consider suggesting a reply to the existing thread instead of creating a duplicate comment."`
- **Parameters**: Optional `keywords: string`, `file: string`, `startLine: number`, `endLine: number`.
- **Caching**: Lazily fetches `provider.get_pr_comment_threads(...)` once per Critic session into `cached_threads: tokio::sync::Mutex<Option<Vec<ExistingPrCommentThread>>>`.
- **Filtering (`filter_existing_comment_threads`)**:
  - **When `file` is provided**: Matches `ReviewCommentType::Line` threads where normalized lowercase `thread_file.ends_with(target)` or `target.ends_with(thread_file)`.
    - If `startLine` or `endLine` is provided: `effective_start = start_line.or(end_line)`, `effective_end = end_line.or(start_line)`. Keeps threads whose `[thread_start, thread_end]` overlaps `[effective_start, effective_end]`.
    - If `keywords` is provided: splits on whitespace (lowercased) and requires **all** terms to appear in the joined thread comment bodies.
  - **When `file` is omitted and `keywords` is provided**: Searches only `ReviewCommentType::General` threads where all keyword terms match.
  - **When both are omitted**: Returns all threads (deduplicated by `thread.id`).
- **Output Format (`format_existing_comment_threads`)**:
  - Empty: `"No existing comment threads found matching the specified criteria."`
  - Non-empty: `"Found {N} relevant comment thread(s) on the Pull Request:\n\n"` followed by blocks:
    ```text
    --- Thread #{id} [{Line Comment on file:start-end | General PR Comment}]
    Status: {status} (Resolved: {YES|NO}) ---
      [Comment 1 by {author} at {published_date}]:
      {indented_content}
    --- End Thread #{id} ---
    ```

---

## 4. Resilient Streaming JSONL Parser & Tool Status Formatting

### 4.1 `parse_resilient_jsonl(buffer, on_line) -> String`
Streams incomplete chunks from `assistant.message_delta` without requiring newline boundaries or clean JSON-only prefixes:
1. Loops while `temp.find('{')` finds an opening brace, discarding any preceding prose/markdown noise.
2. Scans `}` positions inside `temp`, testing `serde_json::from_str::<serde_json::Value>(&temp[..=idx]).is_ok()`.
3. On the first valid JSON object, invokes `on_line(candidate)` and drains `..=idx` from `temp`.
4. Returns any trailing incomplete `{...` fragment for the next delta chunk.

### 4.2 Tool Status Formatting (`format_tool_start` / `format_tool_complete`)
- `report_intent` → `arguments.intent` (fallback `"Working..."`)
- `grep` → `"grep ({pattern_or_query})"` or `"grep"`
- `view` → `"view ({filename})"` or `"view"`
- `bash` | `powershell` → extracts unique executable basenames across `&&`, `||`, `;`, `|`, `\n` (skipping `ENV=val` prefixes), formatting `"{tool_name} ({names.join(\", \")})"`
- `get_existing_comments` → `"get_existing_comments ({filename}, keywords)"`
- `format_tool_complete`: returns `None` on success, `Some("Tool failed: {tool_name} - {msg}")` on failure.
