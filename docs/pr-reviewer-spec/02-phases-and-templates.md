# 02 — On-Disk Phases, Frontmatter Parser, Templates & Glob Filtering

Source files:
- `src/features/pr_reviewer/phase_loader.rs`
- `src/features/pr_reviewer/service.rs` (`filter_phase_files`, `build_glob_set`)
- `src/features/pr_reviewer/view/state.rs` (`is_phase_model_missing`, `group_phases_for_render`)

---

## 1. Directory Layout

Configuration files live under `~/.stitch/pr-reviewer/` (or the standalone app's chosen root directory):

```text
~/.stitch/pr-reviewer/
├── config.json
├── phases/
│   ├── 010-definition-of-done.md
│   ├── 020-security.md
│   └── 030-dotnet-style.md
└── templates/
    └── standard-phase.md
```

- `ensure_pr_reviewer_dirs(root_dir)` creates `phases/` and `templates/` if missing.
- `open_directory_in_os(dir)` ensures `dir` exists and spawns `open` (macOS), `explorer` (Windows), or `xdg-open` (Linux).

---

## 2. Global Configuration (`config.json`)

Optional JSON file read by `load_config_from_dir(root_dir)`. Missing or malformed files log a warning and fall back to `PrReviewerDiskConfig::default()`.

```json
{
  "groups": ["Security", "Performance", "Style"],
  "criticInstruction": "Please do not reject comments that mention code style or formatting."
}
```

- **`groups`**: Ordered list of group names controlling display and execution priority.
- **`criticInstruction`**: Optional instructions injected into `<critic_instructions>` during the Critic pass.

---

## 3. Phase Files (`phases/*.md`) & Frontmatter Parser

Every `.md` file (case-insensitive extension) directly inside `phases/` is loaded as a `ReviewPhase` with `id = filename` (e.g., `"010-security.md"`).

### 3.1 Frontmatter Properties

| Property | Type | Description | Default |
| :--- | :--- | :--- | :--- |
| `title` | `string` | Display title of the phase | Filename (`id`) |
| `group` | `string` | Category group name | `"Ungrouped"` |
| `include` | `string \| string[]` | Glob pattern(s) that PR changed files must match | None (all diff files) |
| `exclude` | `string \| string[]` | Glob pattern(s) to ignore from matched files | None |
| `attach` | `string \| string[]` | Extra context to attach (`"description"`, `"story"`) | None |
| `model` | `string` | Copilot model ID override for this phase | None (uses review default) |
| `template` | `string` | Filename inside `templates/` to wrap the phase body | None |

### 3.2 Custom YAML Frontmatter Parser (`parse_frontmatter`)

`phase_loader.rs` implements a lightweight zero-dependency YAML frontmatter parser:
1. Strips UTF-8 BOM (`\u{feff}`) and normalizes `\r\n` to `\n`.
2. Checks if the first line trimmed equals `---`. If not (or if no closing `---` or `...` line is found), returns empty frontmatter and the trimmed full content as `body`.
3. Joins lines after the closing fence and trims as `body`.
4. Parses frontmatter lines into `HashMap<String, Vec<String>>` with **lowercased** keys:
   - Skips blank lines and lines starting with `#`.
   - Multiline YAML list items (`- value`, where `-` is followed by end-of-line or whitespace) append to `current_key`.
   - `key: value` splits on the first `:`, lowercases `key`, and parses `value`:
     - Empty, `"null"` (case-insensitive), or `"~"` → `Vec::new()`.
     - `[...]` → `parse_inline_yaml_list`, respecting single/double quotes so commas inside quoted globs (e.g., `"**/*.{ts,tsx}"`) are not split.
     - Scalar → `unquote_yaml_value` (strips matching outer `"..."` or `'...'` and trims).

---

## 4. Template Resolution & Security (`apply_template_file`)

When a phase specifies `template: <name>`:
1. **Path Traversal Guard (pre-FS)**: Rejects if `clean_name` is empty, `Path::new(clean_name).is_absolute()`, or any path component is `ParentDir` (`..`), `RootDir`, or `Prefix(_)`:
   - Error: `"Directory traversal detected in template path: {template_name}"`
2. **Existence Check**: `templates_dir.join(rel)` must exist:
   - Error: `"Template file not found: {candidate_path}"`
3. **Canonical Containment Check (post-FS)**: Canonicalizes `templates_dir` and `candidate_path` and verifies `canon_candidate.starts_with(&canon_tpl_dir)`:
   - Error: `"Directory traversal detected in template path: {template_name}"`
4. **Placeholder Check**: Template content must contain the literal `<%content%>`:
   - Error: `"Template \"{clean_name}\" is missing the required <%content%> placeholder."`
5. **Substitution**: Replaces all occurrences of `<%content%>` with the trimmed phase markdown `parsed_body`.

Any error is stored in `ReviewPhase::template_error`. If **any** enabled phase has `template_error.is_some()`, starting the review is blocked and the error is surfaced.

---

## 5. Deterministic 3-Tier Phase Sorting

`load_phases_from_dir` sorts loaded phases using a strict 3-tier comparator:
1. **Ungrouped First**: Phases with `group` empty or `"Ungrouped"` sort before all named groups.
2. **Configured Group Order, Then Alphabetical**:
   - Groups listed in `config.json` `groups` sort by their index in `groups`, and always sort before unlisted groups.
   - Groups not in `config.json` sort alphabetically (case-insensitive `to_lowercase()`, tie-broken by case-sensitive `cmp`).
3. **Filename Tie-Breaker**: Within the same group, phases sort by `id` (filename) case-insensitively, tie-broken by case-sensitive `cmp`.

---

## 6. File Glob Filtering (`filter_phase_files`)

Uses `globset::GlobBuilder` and `GlobSetBuilder`:
- Each non-empty pattern in `include` and `exclude` is compiled with `GlobBuilder::new(trimmed).literal_separator(true).build()`.
  - `literal_separator(true)` ensures `*` does not cross `/` (so `*.rs` only matches root-level files, while `**/*.rs` matches nested files), and dotfiles (e.g., `.github/workflows/ci.yml`) are matched normally.
  - Invalid globs log a warning and are skipped.
- Each `PrDiffFile::path` has `\` normalized to `/`.
- A file is eligible if:
  - `include_set` is `None` OR `include_set.is_match(normalized)` is `true`, **AND**
  - `exclude_set` is `None` OR `exclude_set.is_match(normalized)` is `false`.
- If `filter_phase_files` returns an empty `Vec`, the phase is skipped with reason `"No matching files found"`.

---

## 7. Per-Phase Model Validation

`is_phase_model_missing(phase, models, models_loading)`:
- Returns `false` if `phase.model` is `None`, or if `models_loading || models.is_empty()`.
- Otherwise returns `!models.iter().any(|m| m.id.eq_ignore_ascii_case(pm))`.
- When `true`, the phase cannot be enabled in the UI and displays `"Model not available: {model_id}"`.
