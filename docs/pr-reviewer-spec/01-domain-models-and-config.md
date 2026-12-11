# 01 — Domain Models, Settings, Keychain & SQLite Telemetry

Source files:
- `src/types.rs`
- `src/infrastructure/settings.rs`
- `src/infrastructure/database.rs`
- `src/features/settings/pr_reviewer.rs`
- `src/features/pr_reviewer/view/state.rs`

---

## 1. Core Domain Types (`src/types.rs`)

All JSON-serialized structs use `#[serde(rename_all = "camelCase")]` unless noted otherwise.

### 1.1 Pull Request & Git Types

```rust
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PrSearchType {
    Assigned,
    Created,
    All,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PrHostType {
    #[default]
    Azure,
    GitHub,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedPrUrl {
    pub org: String,
    pub project: String,
    pub repo_name: String,
    pub pr_number: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedRemoteUrl {
    pub org: String,
    pub project: String,
    pub repo_name: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PrMetadata {
    pub id: String,
    pub title: String,
    pub description: String,
    pub source_branch: String,
    pub target_branch: String,
    pub author: String,
    pub author_unique_name: String,
    pub repository_name: String,
    pub repository_id: Option<String>,
    pub host_type: PrHostType,
    pub url: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PrDiffStatus {
    Added,
    Deleted,
    Modified,
    Renamed,
    TypeChanged,
    #[default]
    Unknown,
}
// .label() returns: "added", "deleted", "modified", "renamed", "type_changed", "unknown"

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PrDiffFile {
    pub path: String,
    pub status: PrDiffStatus,
}

#[derive(Debug, Clone, Default)]
pub struct WorktreeCheckResult {
    pub directories: Vec<PathBuf>,
}

#[derive(Debug, Clone, Default)]
pub struct WorktreeCleanResult {
    pub removed: usize,
    pub errors: Vec<String>,
}
```

### 1.2 Review Phases & Progress

```rust
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct PrReviewerDiskConfig {
    pub groups: Vec<String>,
    pub critic_instruction: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReviewPhase {
    pub id: String,                     // Filename (e.g., "010-security.md")
    pub title: String,                  // Frontmatter `title` or filename
    pub group: String,                  // Frontmatter `group` or "Ungrouped"
    pub include: Vec<String>,           // Glob patterns
    pub exclude: Vec<String>,           // Glob patterns
    pub attach: Vec<String>,            // Supported: "description", "story"
    pub body: String,                   // Markdown body (with template applied if any)
    pub template: Option<String>,       // Template filename
    pub template_error: Option<String>, // Non-None blocks review execution
    pub model: Option<String>,          // Optional Copilot model key override
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PhaseRunStatus {
    Pending,
    Running,
    Completed,
    Skipped,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PhaseProgress {
    pub id: String,
    pub title: String,
    pub group: String,
    pub status: PhaseRunStatus,
    pub status_text: Option<String>,
    pub reason: Option<String>,
    pub comment_count: usize,
}
```

### 1.3 Review Comments & Existing PR Threads

```rust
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
```

`ReviewComment::target_line_length(&self) -> Option<usize>`:
- Returns `None` if `comment_type != ReviewCommentType::Line` or `line` is `None` / `0`.
- Finds the entry in `code_lines` where `cl.is_target && cl.line == target_line` and returns `Some(utf16_line_len(&cl.text))`.

```rust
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
```

### 1.4 Tickets, Documentation & Copilot Usage/Auth

```rust
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TicketData {
    pub id: Option<String>,
    pub title: String,
    pub description: String,
    pub acceptance_criteria: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DocPageData {
    pub id: String,
    pub title: String,
    pub body: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct KnownDoc {
    pub id: String,
    pub title: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct CopilotModelInfo {
    pub id: String,
    pub name: String,
    pub billing_multiplier: Option<f64>,
}
// .multiplier_label() formats: 0.0 -> "0x", integer fract -> "{n}x", else 2 decimals trimmed + "x", None -> "—"

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CopilotUsage {
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_read_tokens: u64,
    pub cost: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub multiplier: Option<f64>,
    pub model: Option<String>,
    pub phases: Option<Vec<PhaseUsage>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PhaseUsage {
    pub phase_title: String,
    pub model: String,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_read_tokens: u64,
    pub cost: f64,
    pub multiplier: f64,
}
```

Billing multiplier resolution:
- `lookup_model_billing_multiplier(models, model_id)`: returns `None` if `model_id` is empty or `"auto"` (case-insensitive); otherwise matches `m.id` or `m.name` case-insensitively.
- `resolve_billing_multiplier(models, model_id, reported_multiplier)`: prefers `reported_multiplier` (`Some(m)`), falls back to `lookup_model_billing_multiplier`, then `1.0`.

OAuth & Copilot auth types:
- `CopilotAuthSource`: `GitHubOAuth` (`"GitHub Sign-In (Keychain)"`), `ImplicitCli` (`"CLI (gh / copilot)"`).
- `GitHubOAuthToken`: `access_token`, `token_type`, `scope`, `expires_at: Option<DateTime<Utc>>`, `refresh_token`, `refresh_token_expires_at: Option<DateTime<Utc>>`.
  - `needs_refresh(now)`: `expires_at.is_some_and(|exp| now + Duration::minutes(5) >= exp)`.
  - `can_refresh(now)`: non-empty `refresh_token` and `refresh_token_expires_at.is_none_or(|exp| exp > now)`.
  - `has_scope(required)`: splits `scope` on `,` or whitespace.
- `CopilotAuthInfo`: `is_authenticated`, `auth_source`, `login`, `auth_type`, `host`, `status_message`, `cli_version`, `protocol_version`.
- `CopilotAuthStatus`: `Checking`, `Connected(CopilotAuthInfo)`, `Disconnected { info, error }`.
- `GitHubLoginState`: `Idle`, `RequestingCode`, `AwaitingAuthorization { user_code, verification_uri, expires_at, copied }`, `Verifying`, `Failed(String)`.

---

## 2. Parallelism Calculation Formulas

Implemented in `src/types.rs`:
- `system_cpu_count()`: `std::thread::available_parallelism().map(|n| n.get()).unwrap_or(1)`.
- `max_parallelism_limit(cpu_count)`: `if cpu_count < 4 { 1 } else { cpu_count - 2 }`.
- `default_parallelism(cpu_count)`: `if cpu_count < 4 { 1 } else { (cpu_count / 2).clamp(1, cpu_count - 2) }`.
- `resolve_effective_parallelism(preferred, settings_limit, cpu_count)`:
  - If `cpu_count < 4`, always returns `1`.
  - Otherwise checks `preferred.or(settings_limit)`: if in `1..=max_parallelism_limit(cpu_count)`, returns it; else returns `default_parallelism(cpu_count)`.

---

## 3. Application Settings, Personas & Keychain (`src/infrastructure/settings.rs`)

### 3.1 `AppSettings` Fields Relevant to PR Reviewer

```rust
pub struct AppSettings {
    pub connectors: ConnectorsConfig,
    pub sources: SourcesConfig,             // issues: "azureDevOps"|"github"|"", code: "azureDevOps"|"github"|"", docs: "atlassian"|""
    pub copilot_model: String,              // defaults to "auto"
    pub theme: ThemeMode,                   // Auto | Light | Dark
    pub git_worktree_enabled: bool,
    pub git_worktree_base_dir: Option<PathBuf>,
    pub max_parallelism: Option<usize>,
    pub pr_reviewer: PrReviewerSettingsConfig,
    pub repo_paths: HashMap<String, PathBuf>,      // repository_name -> local repo root path
    pub author_personas: HashMap<String, String>,  // pr_author_key -> persona name
}

pub struct PrReviewerSettingsConfig {
    pub personas: Vec<ReviewPersona>,
    pub critic_enabled: bool,               // defaults to true
}

pub struct ReviewPersona {
    pub name: String,
    #[serde(alias = "content")]
    pub guidelines: String,
}
```

Connector configs (all secrets marked `#[serde(skip)]` so they are **never** written to `settings.json`):
- `AtlassianConfig { url, username, #[serde(skip)] token: Option<String> }`
- `AzureDevOpsConfig { org, project, #[serde(skip)] pat: Option<String> }`
- `GitHubConfig { owner, #[serde(skip)] token: Option<String> }`

`ConnectorsConfig` readiness checks:
- `is_azure_configured()`: non-empty `azure_dev_ops.org` and non-empty `azure_dev_ops.pat`.
- `is_atlassian_configured()`: non-empty `atlassian.url` and non-empty `atlassian.token`.
- `is_github_configured()`: non-empty `github.token`.

### 3.2 Persona Validation (`src/features/settings/pr_reviewer.rs`)

- `MAX_PERSONAS = 5`
- `MAX_PERSONA_NAME_LEN = 20` (character count)
- `MAX_PERSONA_GUIDELINES_LEN = 160` (character count)
- `validate_personas(personas)`:
  - Rejects `personas.len() > 5`.
  - Trims `name`; rejects empty names.
  - Rejects `"none"` (case-insensitive) as reserved.
  - Rejects `name.chars().count() > 20`.
  - Rejects case-insensitive duplicate names.
  - Replaces `\r` and `\n` in `guidelines` with `" "` and trims; rejects empty or `> 160` characters.

### 3.3 Author-to-Persona Memory & Remembered Repo Paths (`src/features/pr_reviewer/view/state.rs`)

- `pr_author_key(pr: &PrMetadata) -> String`: uses `pr.author_unique_name.trim()` if non-empty, else `pr.author.trim()`.
- When a PR is selected, `author_personas` is checked by exact `author_key`, then case-insensitive fallback. If the remembered persona still exists in `personas` (or is `"None"`), it is auto-selected; otherwise defaults to `"None"`. Changing the persona dropdown while a PR is selected persists the mapping to `settings.author_personas`.
- `lookup_remembered_repo_path(settings, repo_name)`: checks `settings.repo_paths` by exact `repo_name`, then case-insensitive fallback. Updated whenever checkout succeeds (`verified.path`).

### 3.4 Persistence & OS Keychain (`SettingsStore`)

- Path: `directories::ProjectDirs::from("com", "stitch", "Stitch").data_local_dir().join("settings.json")` (with fallback to `$HOME/.stitch/settings.json`; a standalone app should use its own app identifier).
- `trim_settings(&mut settings)` runs on load and before save (sets empty `copilot_model` to `"auto"`, collapses newlines in persona guidelines, converts whitespace-only secrets/paths to `None`).
- Atomic save: serializes pretty JSON to `settings.json.tmp` and renames over `settings.json`.
- OS Keychain (`keyring::Entry::new(KEYCHAIN_SERVICE, key)`):
  - Service name in `stitch-rs`: `"stitch-rs"`
  - Keys: `"github_oauth_token"` (JSON-serialized `GitHubOAuthToken`), `"azure_pat"`, `"github_token"`, `"confluence_token"`.
  - Empty/whitespace values delete the credential (`delete_credential()`, ignoring `NoEntry`).

---

## 4. SQLite Usage Telemetry (`src/infrastructure/database.rs`)

`UsageDatabase` opens `<data_local_dir>/history.db` via raw `libsqlite3-sys` FFI (`SQLITE_OPEN_READWRITE | SQLITE_OPEN_CREATE | SQLITE_OPEN_FULLMUTEX` guarded by a `std::sync::Mutex`) with:
- `PRAGMA busy_timeout = 5000;`
- `PRAGMA journal_mode = WAL;`
- `PRAGMA foreign_keys = ON;`

### Schema

```sql
CREATE TABLE IF NOT EXISTS usage_sessions (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  tool_name TEXT NOT NULL,
  context_reference TEXT,
  timestamp INTEGER NOT NULL,
  ai_output TEXT,
  pushed TEXT
);

CREATE TABLE IF NOT EXISTS llm_usages (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  session_id INTEGER NOT NULL,
  label TEXT NOT NULL,
  model TEXT NOT NULL,
  input_tokens INTEGER NOT NULL,
  output_tokens INTEGER NOT NULL,
  cache_read_tokens INTEGER NOT NULL,
  cost REAL NOT NULL,
  multiplier REAL,
  FOREIGN KEY(session_id) REFERENCES usage_sessions(id) ON DELETE CASCADE
);

CREATE INDEX IF NOT EXISTS idx_usage_sessions_timestamp ON usage_sessions(timestamp DESC);
CREATE INDEX IF NOT EXISTS idx_llm_usages_session_id ON llm_usages(session_id);
```

### PR Reviewer Telemetry Behavior

- On review completion (or Critic completion / Critic failure fallback), logs a `usage_sessions` row:
  - `tool_name`: `"PR Reviewer"`
  - `context_reference`: `Some("PR - {pr_id}")`
  - `ai_output`: `Some("{count} comment(s)")` (for Critic runs, `count` is non-rejected comments)
  - `llm_usages`: if `usage.phases` is non-empty, inserts one row per phase (`phase.phase_title`, `phase.model`, tokens, `cost`, `Some(phase.multiplier)`), including `"Critic"` when Critic ran; otherwise inserts a single row with `default_label = "PR Review"`.
- On posting a PR comment: `increment_pushed_comment_count(session_id)` parses `^(\d+)\s+PR\s+comment` from `usage_sessions.pushed`, increments by 1, and writes `"{next} PR comment(s)"`.
- Retention: `prune_expired_sessions()` deletes `usage_sessions` older than 30 days (`30 * 24 * 60 * 60 * 1000` ms), cascading to `llm_usages`.
