use std::collections::HashMap;
use std::path::{Component, Path, PathBuf};
use std::process::Command;

use anyhow::Context as _;
use globset::{GlobBuilder, GlobSet, GlobSetBuilder};

use crate::domain::{PhaseMode, PrDiffFile, PrReviewerDiskConfig, ReviewPhase};
use crate::infrastructure::settings::home_dir;

pub fn default_pr_reviewer_dir() -> PathBuf {
    home_dir().join(".stitch").join("pr-reviewer")
}

pub fn ensure_pr_reviewer_dirs(root_dir: &Path) -> anyhow::Result<()> {
    std::fs::create_dir_all(root_dir)
        .with_context(|| format!("failed to create {}", root_dir.display()))?;
    std::fs::create_dir_all(root_dir.join("phases"))
        .with_context(|| format!("failed to create {}", root_dir.join("phases").display()))?;
    std::fs::create_dir_all(root_dir.join("templates"))
        .with_context(|| format!("failed to create {}", root_dir.join("templates").display()))?;
    Ok(())
}

pub fn open_directory_in_os(dir: &Path) -> anyhow::Result<()> {
    std::fs::create_dir_all(dir)
        .with_context(|| format!("failed to create directory {}", dir.display()))?;

    #[cfg(target_os = "macos")]
    let mut cmd = {
        let mut c = Command::new("open");
        c.arg(dir);
        c
    };

    #[cfg(target_os = "windows")]
    let mut cmd = {
        let mut c = Command::new("explorer");
        c.arg(dir);
        c
    };

    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    let mut cmd = {
        let mut c = Command::new("xdg-open");
        c.arg(dir);
        c
    };

    cmd.spawn()
        .with_context(|| format!("failed to open directory {} in OS file manager", dir.display()))?;
    Ok(())
}

fn is_phase_markdown_file(path: &Path) -> bool {
    if !path.is_file() {
        return false;
    }
    let Some(file_name) = path.file_name().map(|n| n.to_string_lossy()) else {
        return false;
    };
    if file_name.starts_with('_') || file_name.starts_with('.') {
        return false;
    }
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("md"))
}

/// Creates a starter `config.json`, `templates/standard-phase.md`, `phases/_critic.md`, and 3 review phases
/// if `phases/` has no existing phase `.md` files (ignoring files starting with `_` or `.`). Never overwrites existing files.
pub fn create_starter_phases_in_dir(root_dir: &Path) -> anyhow::Result<Vec<String>> {
    ensure_pr_reviewer_dirs(root_dir)?;
    let phases_dir = root_dir.join("phases");
    let has_existing_md = std::fs::read_dir(&phases_dir)
        .with_context(|| format!("failed to read phases directory {}", phases_dir.display()))?
        .filter_map(Result::ok)
        .any(|entry| is_phase_markdown_file(&entry.path()));

    if has_existing_md {
        return Ok(Vec::new());
    }

    let starter_files: [(&str, &str); 6] = [
        (
            "config.json",
            r#"{
  "groups": ["Core", "Security", "Quality"]
}
"#,
        ),
        (
            "phases/_critic.md",
            "Keep actionable correctness, security, and maintainability findings. Reject stylistic nitpicks, speculative edge cases with no real impact, and comments already raised in existing PR threads.\n",
        ),
        (
            "templates/standard-phase.md",
            r#"Focus strictly on the changed code in this pull request. For each genuine issue you find:
- Explain the concrete impact or failure mode.
- Keep your feedback concise, specific, and actionable.
- Suggest a minimal fix when helpful.

<%content%>
"#,
        ),
        (
            "phases/010-correctness.md",
            r#"---
title: "Correctness & Bugs"
group: Core
attach: ["description", "story"]
template: standard-phase.md
---

Check the changed lines for:
- Logic errors, off-by-one bugs, inverted conditions, or wrong operator precedence
- Unhandled edge cases, null/empty/error paths, or swallowed errors
- Concurrency, race conditions, or state consistency bugs
- Regressions or mismatches against the PR description or linked story/ticket
"#,
        ),
        (
            "phases/020-security.md",
            r#"---
title: "Security & Data Safety"
group: Security
exclude: ["**/*.md", "**/*.txt"]
template: standard-phase.md
---

Check the changed lines for:
- Injection vulnerabilities (SQL, command, template, path traversal, XSS)
- Missing authentication, authorization, or tenant/permission checks
- Hardcoded secrets, tokens, credentials, or accidental secret logging
- Unsafe deserialization, unbounded input handling, or sensitive data exposure in errors/logs
"#,
        ),
        (
            "phases/030-maintainability.md",
            r#"---
title: "Code Quality & Maintainability"
group: Quality
exclude: ["**/*.lock", "**/*.min.js"]
template: standard-phase.md
---

Check the changed lines for:
- Overly complex control flow or duplicated logic that hurts clarity or correctness
- Unclear abstractions, misleading naming, or mismatched public contracts
- Missing resource cleanup (handles, locks, subscriptions, temp files)
- Missing or brittle tests for key behavior changes introduced in this PR
"#,
        ),
    ];

    let mut created = Vec::new();
    for (rel_path, contents) in starter_files {
        let target = root_dir.join(rel_path);
        if target.exists() {
            continue;
        }
        if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("failed to create {}", parent.display()))?;
        }
        std::fs::write(&target, contents)
            .with_context(|| format!("failed to write {}", target.display()))?;
        created.push(rel_path.to_string());
    }

    Ok(created)
}

pub fn load_critic_instruction_from_dir(root_dir: &Path) -> String {
    let critic_path = root_dir.join("phases").join("_critic.md");
    if critic_path.is_file() {
        match std::fs::read_to_string(&critic_path) {
            Ok(raw) => {
                let (_ignored_fm, body) = parse_frontmatter(&raw);
                return body;
            }
            Err(err) => {
                eprintln!(
                    "Warning: failed to read {}: {err}; falling back to config.json",
                    critic_path.display()
                );
            }
        }
    }
    load_config_from_dir(root_dir)
        .critic_instruction
        .unwrap_or_default()
}

pub fn load_config_from_dir(root_dir: &Path) -> PrReviewerDiskConfig {
    let config_path = root_dir.join("config.json");
    if !config_path.is_file() {
        return PrReviewerDiskConfig::default();
    }
    match std::fs::read_to_string(&config_path) {
        Ok(raw) => match serde_json::from_str::<PrReviewerDiskConfig>(&raw) {
            Ok(cfg) => cfg,
            Err(err) => {
                eprintln!(
                    "Warning: failed to parse {}: {err}; using default config",
                    config_path.display()
                );
                PrReviewerDiskConfig::default()
            }
        },
        Err(err) => {
            eprintln!(
                "Warning: failed to read {}: {err}; using default config",
                config_path.display()
            );
            PrReviewerDiskConfig::default()
        }
    }
}

pub fn parse_frontmatter(raw: &str) -> (HashMap<String, Vec<String>>, String) {
    let without_bom = raw.strip_prefix('\u{feff}').unwrap_or(raw);
    let normalized = without_bom.replace("\r\n", "\n");
    let lines: Vec<&str> = normalized.split('\n').collect();

    if lines.first().map(|l| l.trim()) != Some("---") {
        return (HashMap::new(), normalized.trim().to_string());
    }

    let Some(close_idx) = lines
        .iter()
        .enumerate()
        .skip(1)
        .find_map(|(idx, line)| {
            let trimmed = line.trim();
            (trimmed == "---" || trimmed == "...").then_some(idx)
        })
    else {
        return (HashMap::new(), normalized.trim().to_string());
    };

    let mut map: HashMap<String, Vec<String>> = HashMap::new();
    let mut current_key: Option<String> = None;

    for line in &lines[1..close_idx] {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }

        if let Some(after_dash) = trimmed.strip_prefix('-')
            && (after_dash.is_empty() || after_dash.starts_with(char::is_whitespace))
        {
            if let Some(ref key) = current_key {
                let val = unquote_yaml_value(after_dash);
                if !val.is_empty() {
                    map.entry(key.clone()).or_default().push(val);
                }
            }
            continue;
        }

        if let Some((raw_key, raw_val)) = trimmed.split_once(':') {
            let key = raw_key.trim().to_ascii_lowercase();
            if key.is_empty() {
                current_key = None;
                continue;
            }
            let val_trimmed = raw_val.trim();
            let values = if val_trimmed.is_empty()
                || val_trimmed.eq_ignore_ascii_case("null")
                || val_trimmed == "~"
            {
                Vec::new()
            } else if val_trimmed.starts_with('[') && val_trimmed.ends_with(']') {
                parse_inline_yaml_list(val_trimmed)
            } else {
                let v = unquote_yaml_value(val_trimmed);
                if v.is_empty() { Vec::new() } else { vec![v] }
            };
            map.insert(key.clone(), values);
            current_key = Some(key);
        }
    }

    let body = lines[close_idx + 1..].join("\n").trim().to_string();
    (map, body)
}

fn parse_inline_yaml_list(raw: &str) -> Vec<String> {
    let inner = raw
        .trim()
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(raw)
        .trim();
    if inner.is_empty() {
        return Vec::new();
    }

    let mut items = Vec::new();
    let mut current = String::new();
    let mut quote: Option<char> = None;
    let mut escaped = false;

    for ch in inner.chars() {
        if escaped {
            current.push(ch);
            escaped = false;
            continue;
        }
        if ch == '\\' && quote == Some('"') {
            current.push(ch);
            escaped = true;
            continue;
        }
        if let Some(q) = quote {
            current.push(ch);
            if ch == q {
                quote = None;
            }
            continue;
        }
        match ch {
            '"' | '\'' => {
                quote = Some(ch);
                current.push(ch);
            }
            ',' => {
                let val = unquote_yaml_value(&current);
                if !val.is_empty() {
                    items.push(val);
                }
                current.clear();
            }
            _ => current.push(ch),
        }
    }

    let tail = unquote_yaml_value(&current);
    if !tail.is_empty() {
        items.push(tail);
    }
    items
}

fn unquote_yaml_value(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.len() >= 2
        && ((trimmed.starts_with('"') && trimmed.ends_with('"'))
            || (trimmed.starts_with('\'') && trimmed.ends_with('\'')))
    {
        return trimmed[1..trimmed.len() - 1].trim().to_string();
    }
    trimmed.to_string()
}

pub fn apply_template_file(
    templates_dir: &Path,
    template_name: &str,
    parsed_body: &str,
) -> Result<String, String> {
    let clean_name = template_name.trim();
    let normalized = clean_name.replace('\\', "/");

    if clean_name.is_empty()
        || Path::new(clean_name).is_absolute()
        || normalized.starts_with('/')
        || Path::new(&normalized).components().any(|c| {
            matches!(
                c,
                Component::ParentDir | Component::RootDir | Component::Prefix(_)
            )
        })
    {
        return Err(format!(
            "Directory traversal detected in template path: {template_name}"
        ));
    }

    let candidate = templates_dir.join(&normalized);
    if !candidate.is_file() {
        return Err(format!("Template file not found: {}", candidate.display()));
    }

    let canon_tpl_dir = std::fs::canonicalize(templates_dir)
        .map_err(|_| format!("Template file not found: {}", candidate.display()))?;
    let canon_candidate = std::fs::canonicalize(&candidate)
        .map_err(|_| format!("Template file not found: {}", candidate.display()))?;

    if !canon_candidate.starts_with(&canon_tpl_dir) {
        return Err(format!(
            "Directory traversal detected in template path: {template_name}"
        ));
    }

    let content = std::fs::read_to_string(&canon_candidate)
        .map_err(|err| format!("Failed to read template \"{clean_name}\": {err}"))?;

    if !content.contains("<%content%>") {
        return Err(format!(
            "Template \"{clean_name}\" is missing the required <%content%> placeholder."
        ));
    }

    Ok(content.replace("<%content%>", parsed_body.trim()))
}

pub fn load_phases_from_dir(root_dir: &Path) -> anyhow::Result<Vec<ReviewPhase>> {
    ensure_pr_reviewer_dirs(root_dir)?;
    let config = load_config_from_dir(root_dir);
    let phases_dir = root_dir.join("phases");
    let templates_dir = root_dir.join("templates");

    let mut phases = Vec::new();
    for entry in std::fs::read_dir(&phases_dir)
        .with_context(|| format!("failed to read phases directory {}", phases_dir.display()))?
    {
        let entry = entry?;
        let path = entry.path();
        if !is_phase_markdown_file(&path) {
            continue;
        }

        let id = entry.file_name().to_string_lossy().to_string();
        let raw = std::fs::read_to_string(&path)
            .with_context(|| format!("failed to read phase file {}", path.display()))?;
        let (fm, parsed_body) = parse_frontmatter(&raw);

        let title = fm
            .get("title")
            .and_then(|v| v.first())
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| id.clone());

        let group = fm
            .get("group")
            .and_then(|v| v.first())
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "Ungrouped".to_string());

        let include = fm.get("include").cloned().unwrap_or_default();
        let exclude = fm.get("exclude").cloned().unwrap_or_default();
        let attach = fm.get("attach").cloned().unwrap_or_default();
        let model = fm
            .get("model")
            .and_then(|v| v.first())
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        let mode = match fm
            .get("mode")
            .and_then(|v| v.first())
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
        {
            Some(raw_mode) => match PhaseMode::parse_frontmatter(raw_mode) {
                Some(m) => m,
                None => {
                    eprintln!(
                        "Warning: unrecognized phase mode '{raw_mode}' in {}; defaulting to 'all'",
                        path.display()
                    );
                    PhaseMode::All
                }
            },
            None => PhaseMode::All,
        };
        let template = fm
            .get("template")
            .and_then(|v| v.first())
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());

        let (body, template_error) = match template.as_deref() {
            Some(tpl_name) => match apply_template_file(&templates_dir, tpl_name, &parsed_body) {
                Ok(rendered) => (rendered, None),
                Err(err) => (parsed_body, Some(err)),
            },
            None => (parsed_body, None),
        };

        phases.push(ReviewPhase {
            id,
            title,
            group,
            include,
            exclude,
            attach,
            body,
            template,
            template_error,
            model,
            mode,
        });
    }

    sort_phases(&mut phases, &config.groups);
    Ok(phases)
}

fn sort_phases(phases: &mut [ReviewPhase], configured_groups: &[String]) {
    phases.sort_by(|a, b| compare_phases(a, b, configured_groups));
}

fn group_rank(group: &str, configured_groups: &[String]) -> (u8, usize, String, String) {
    let trimmed = group.trim();
    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("Ungrouped") {
        return (0, 0, String::new(), String::new());
    }
    if let Some(pos) = configured_groups.iter().position(|g| g.trim() == trimmed) {
        return (1, pos, String::new(), String::new());
    }
    (2, usize::MAX, trimmed.to_lowercase(), trimmed.to_string())
}

fn compare_phases(
    a: &ReviewPhase,
    b: &ReviewPhase,
    configured_groups: &[String],
) -> std::cmp::Ordering {
    let ga = group_rank(&a.group, configured_groups);
    let gb = group_rank(&b.group, configured_groups);
    ga.cmp(&gb)
        .then_with(|| a.id.to_lowercase().cmp(&b.id.to_lowercase()))
        .then_with(|| a.id.cmp(&b.id))
}

#[allow(dead_code)]
pub fn build_glob_set(patterns: &[String]) -> Option<GlobSet> {
    let mut builder = GlobSetBuilder::new();
    let mut added = 0usize;

    for raw in patterns {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        match GlobBuilder::new(trimmed).literal_separator(true).build() {
            Ok(glob) => {
                builder.add(glob);
                added += 1;
            }
            Err(err) => {
                eprintln!("Warning: ignoring invalid glob pattern '{trimmed}': {err}");
            }
        }
    }

    if added == 0 {
        return None;
    }

    match builder.build() {
        Ok(set) => Some(set),
        Err(err) => {
            eprintln!("Warning: failed to build GlobSet: {err}");
            None
        }
    }
}

#[allow(dead_code)]
pub fn filter_phase_files(phase: &ReviewPhase, diff_files: &[PrDiffFile]) -> Vec<PrDiffFile> {
    let include_set = build_glob_set(&phase.include);
    let exclude_set = build_glob_set(&phase.exclude);

    diff_files
        .iter()
        .filter(|file| {
            let normalized = file.path.replace('\\', "/");
            let included = include_set
                .as_ref()
                .is_none_or(|set| set.is_match(&normalized));
            let excluded = exclude_set
                .as_ref()
                .is_some_and(|set| set.is_match(&normalized));
            included && !excluded
        })
        .cloned()
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::PrDiffStatus;
    use chrono::Utc;

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "stitch_review_phase_loader_{name}_{}",
            Utc::now().timestamp_nanos_opt().unwrap_or(0)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn frontmatter_parses_inline_quoted_globs_multiline_bom_and_crlf() {
        let raw = "\u{feff}---\r\n\
# comment line\r\n\
title: \"Security Audit\"\r\n\
group: Security\r\n\
include: [\"**/*.{ts,tsx}\", 'src/*.rs']\r\n\
exclude:\r\n\
  - \"**/target/**\"\r\n\
  - '*.lock'\r\n\
attach: [description, story]\r\n\
model: null\r\n\
---\r\n\
Review body here.\r\n";

        let (fm, body) = parse_frontmatter(raw);
        assert_eq!(fm.get("title").unwrap(), &vec!["Security Audit".to_string()]);
        assert_eq!(fm.get("group").unwrap(), &vec!["Security".to_string()]);
        assert_eq!(
            fm.get("include").unwrap(),
            &vec!["**/*.{ts,tsx}".to_string(), "src/*.rs".to_string()]
        );
        assert_eq!(
            fm.get("exclude").unwrap(),
            &vec!["**/target/**".to_string(), "*.lock".to_string()]
        );
        assert_eq!(
            fm.get("attach").unwrap(),
            &vec!["description".to_string(), "story".to_string()]
        );
        assert!(fm.get("model").unwrap().is_empty());
        assert_eq!(body, "Review body here.");

        let (no_fm, plain_body) = parse_frontmatter("Just markdown");
        assert!(no_fm.is_empty());
        assert_eq!(plain_body, "Just markdown");
    }

    #[test]
    fn template_engine_blocks_traversal_missing_file_and_missing_placeholder() {
        let dir = temp_dir("tpl");
        let tpl_dir = dir.join("templates");
        std::fs::create_dir_all(&tpl_dir).unwrap();
        std::fs::write(dir.join("outside.md"), "<%content%>").unwrap();
        std::fs::write(tpl_dir.join("valid.md"), "HEADER\n<%content%>\nFOOTER").unwrap();
        std::fs::write(tpl_dir.join("no-placeholder.md"), "HEADER ONLY").unwrap();

        assert!(
            apply_template_file(&tpl_dir, "../outside.md", "body")
                .unwrap_err()
                .contains("Directory traversal detected")
        );
        assert!(
            apply_template_file(&tpl_dir, "..\\outside.md", "body")
                .unwrap_err()
                .contains("Directory traversal detected")
        );
        assert!(
            apply_template_file(&tpl_dir, "/etc/passwd", "body")
                .unwrap_err()
                .contains("Directory traversal detected")
        );
        assert!(
            apply_template_file(&tpl_dir, "missing.md", "body")
                .unwrap_err()
                .contains("Template file not found")
        );
        assert!(
            apply_template_file(&tpl_dir, "no-placeholder.md", "body")
                .unwrap_err()
                .contains("missing the required <%content%> placeholder")
        );

        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(dir.join("outside.md"), tpl_dir.join("link.md")).unwrap();
            assert!(
                apply_template_file(&tpl_dir, "link.md", "body")
                    .unwrap_err()
                    .contains("Directory traversal detected")
            );
        }

        let rendered = apply_template_file(&tpl_dir, "valid.md", "  My phase  ").unwrap();
        assert_eq!(rendered, "HEADER\nMy phase\nFOOTER");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn loads_and_sorts_phases_using_three_tier_comparator() {
        let dir = temp_dir("sort");
        ensure_pr_reviewer_dirs(&dir).unwrap();
        std::fs::write(
            dir.join("config.json"),
            r#"{"groups": ["Security", "Performance"]}"#,
        )
        .unwrap();

        let phases_dir = dir.join("phases");
        std::fs::write(phases_dir.join("040-zeta.md"), "---\ngroup: Zeta\n---\nZ").unwrap();
        std::fs::write(phases_dir.join("030-alpha.md"), "---\ngroup: Alpha\n---\nA").unwrap();
        std::fs::write(phases_dir.join("020-perf.md"), "---\ngroup: Performance\n---\nP").unwrap();
        std::fs::write(phases_dir.join("010-sec-b.md"), "---\ngroup: Security\n---\nSB").unwrap();
        std::fs::write(phases_dir.join("005-sec-a.md"), "---\ngroup: Security\n---\nSA").unwrap();
        std::fs::write(phases_dir.join("050-ungrouped.md"), "No frontmatter").unwrap();
        std::fs::write(phases_dir.join("ignored.txt"), "Not markdown").unwrap();
        std::fs::write(phases_dir.join("_critic.md"), "Critic prompt").unwrap();
        std::fs::write(phases_dir.join("_helper.md"), "Helper prompt").unwrap();
        std::fs::write(phases_dir.join(".hidden.md"), "Hidden prompt").unwrap();
        std::fs::write(phases_dir.join(".DS_Store"), "Junk").unwrap();

        let loaded = load_phases_from_dir(&dir).unwrap();
        let ids: Vec<&str> = loaded.iter().map(|p| p.id.as_str()).collect();
        assert_eq!(
            ids,
            vec![
                "050-ungrouped.md",
                "005-sec-a.md",
                "010-sec-b.md",
                "020-perf.md",
                "030-alpha.md",
                "040-zeta.md",
            ]
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn globset_filters_with_literal_separator_and_windows_paths() {
        let phase = ReviewPhase {
            id: "010.md".into(),
            include: vec!["*.rs".into(), "src/**/*.rs".into(), ".github/**/*.yml".into()],
            exclude: vec!["src/generated/**".into(), "[invalid".into()],
            ..Default::default()
        };

        let files = vec![
            PrDiffFile {
                path: "build.rs".into(),
                status: PrDiffStatus::Modified,
            },
            PrDiffFile {
                path: "other/nested.rs".into(),
                status: PrDiffStatus::Added,
            },
            PrDiffFile {
                path: "src\\api\\handler.rs".into(),
                status: PrDiffStatus::Modified,
            },
            PrDiffFile {
                path: "src/generated/schema.rs".into(),
                status: PrDiffStatus::Added,
            },
            PrDiffFile {
                path: ".github/workflows/ci.yml".into(),
                status: PrDiffStatus::Modified,
            },
        ];

        let filtered = filter_phase_files(&phase, &files);
        let paths: Vec<&str> = filtered.iter().map(|f| f.path.as_str()).collect();
        assert_eq!(
            paths,
            vec![
                "build.rs",
                "src\\api\\handler.rs",
                ".github/workflows/ci.yml",
            ]
        );
    }

    #[test]
    fn creates_starter_phases_when_empty_and_preserves_existing() {
        let dir = temp_dir("starter");
        let created = create_starter_phases_in_dir(&dir).unwrap();
        assert_eq!(created.len(), 6);
        assert!(dir.join("config.json").is_file());
        assert!(dir.join("phases/_critic.md").is_file());
        assert!(dir.join("templates/standard-phase.md").is_file());
        assert!(dir.join("phases/010-correctness.md").is_file());
        assert!(dir.join("phases/020-security.md").is_file());
        assert!(dir.join("phases/030-maintainability.md").is_file());

        let loaded = load_phases_from_dir(&dir).unwrap();
        let ids: Vec<&str> = loaded.iter().map(|p| p.id.as_str()).collect();
        assert_eq!(
            ids,
            vec![
                "010-correctness.md",
                "020-security.md",
                "030-maintainability.md",
            ]
        );
        assert!(loaded.iter().all(|p| p.template_error.is_none()));
        assert!(
            load_critic_instruction_from_dir(&dir).contains("Keep actionable correctness")
        );

        // Calling again when phases exist is a no-op
        let second = create_starter_phases_in_dir(&dir).unwrap();
        assert!(second.is_empty());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn creates_starter_phases_when_only_underscored_or_dot_files_exist() {
        let dir = temp_dir("starter_with_critic");
        ensure_pr_reviewer_dirs(&dir).unwrap();
        let custom_critic = "Custom critic instructions";
        std::fs::write(dir.join("phases/_critic.md"), custom_critic).unwrap();
        std::fs::write(dir.join("phases/.hidden.md"), "Hidden").unwrap();

        let created = create_starter_phases_in_dir(&dir).unwrap();
        assert_eq!(created.len(), 5);
        assert!(!created.contains(&"phases/_critic.md".to_string()));
        assert_eq!(
            std::fs::read_to_string(dir.join("phases/_critic.md")).unwrap(),
            custom_critic
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn load_critic_instruction_prefers_file_ignores_frontmatter_and_falls_back_to_config() {
        let dir = temp_dir("critic");
        ensure_pr_reviewer_dirs(&dir).unwrap();

        // Neither _critic.md nor config.json criticInstruction -> empty string
        assert_eq!(load_critic_instruction_from_dir(&dir), "");

        // Missing _critic.md -> falls back to config.json
        std::fs::write(
            dir.join("config.json"),
            r#"{"criticInstruction": "From config.json"}"#,
        )
        .unwrap();
        assert_eq!(load_critic_instruction_from_dir(&dir), "From config.json");

        // Present _critic.md overrides config.json and ignores frontmatter (e.g. template)
        std::fs::write(
            dir.join("phases/_critic.md"),
            "\u{feff}---\r\ntemplate: nonexistent.md\r\ntitle: Ignored\r\n---\r\nLine 1\r\n\r\n---\r\n\r\nLine 2\r\n",
        )
        .unwrap();
        assert_eq!(
            load_critic_instruction_from_dir(&dir),
            "Line 1\n\n---\n\nLine 2"
        );

        // Empty or frontmatter-only _critic.md still overrides config.json (does not fall back)
        std::fs::write(
            dir.join("phases/_critic.md"),
            "---\ntemplate: missing.md\n---\n   \n",
        )
        .unwrap();
        assert_eq!(load_critic_instruction_from_dir(&dir), "");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn loads_phase_mode_frontmatter_and_defaults_invalid_or_missing_to_all() {
        let dir = temp_dir("mode");
        let phases_dir = dir.join("phases");
        std::fs::create_dir_all(&phases_dir).unwrap();

        std::fs::write(
            phases_dir.join("010-default.md"),
            "---\ntitle: Default\n---\nBody",
        )
        .unwrap();
        std::fs::write(
            phases_dir.join("020-auto.md"),
            "---\ntitle: Auto\nmode: auto\n---\nBody",
        )
        .unwrap();
        std::fs::write(
            phases_dir.join("030-manual.md"),
            "---\ntitle: Manual\nmode: MANUAL\n---\nBody",
        )
        .unwrap();
        std::fs::write(
            phases_dir.join("040-all.md"),
            "---\ntitle: All\nmode: all\n---\nBody",
        )
        .unwrap();
        std::fs::write(
            phases_dir.join("050-invalid.md"),
            "---\ntitle: Invalid\nmode: bogus\n---\nBody",
        )
        .unwrap();

        let loaded = load_phases_from_dir(&dir).unwrap();
        let modes: Vec<(&str, PhaseMode)> =
            loaded.iter().map(|p| (p.id.as_str(), p.mode)).collect();
        assert_eq!(
            modes,
            vec![
                ("010-default.md", PhaseMode::All),
                ("020-auto.md", PhaseMode::Auto),
                ("030-manual.md", PhaseMode::Manual),
                ("040-all.md", PhaseMode::All),
                ("050-invalid.md", PhaseMode::All),
            ]
        );

        let _ = std::fs::remove_dir_all(&dir);
    }
}
