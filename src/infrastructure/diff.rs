use sha2::{Digest, Sha256};
use similar::TextDiff;

use crate::domain::{PrChangedFile, PrDiffStatus};

const BINARY_CHECK_BYTES: usize = 8192;

pub fn is_likely_binary(content: &str) -> bool {
    let bytes = content.as_bytes();
    let sample = &bytes[..bytes.len().min(BINARY_CHECK_BYTES)];
    sample.contains(&0)
}

#[allow(dead_code)]
pub fn compute_content_fingerprint(parts: &[&str]) -> String {
    let mut hasher = Sha256::new();
    for (i, part) in parts.iter().enumerate() {
        if i > 0 {
            hasher.update([0xff]);
        }
        hasher.update((part.len() as u64).to_le_bytes());
        hasher.update(part.as_bytes());
    }
    let digest = hasher.finalize();
    let mut hex = String::with_capacity(digest.len() * 2);
    for b in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut hex, "{b:02x}");
    }
    hex
}

fn normalize_path(path: &str) -> String {
    path.trim()
        .replace('\\', "/")
        .trim_start_matches('/')
        .to_string()
}

pub fn build_full_context_unified_diff(
    path: &str,
    previous_path: Option<&str>,
    status: PrDiffStatus,
    original: Option<&str>,
    modified: Option<&str>,
) -> String {
    let norm_new = normalize_path(path);
    let norm_old = previous_path
        .map(normalize_path)
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| norm_new.clone());

    let orig_text = match status {
        PrDiffStatus::Added => "",
        _ => original.unwrap_or(""),
    };
    let mod_text = match status {
        PrDiffStatus::Deleted => "",
        _ => modified.unwrap_or(""),
    };

    let (header_from, header_to) = match status {
        PrDiffStatus::Added => ("/dev/null".to_string(), format!("b/{norm_new}")),
        PrDiffStatus::Deleted => (format!("a/{norm_old}"), "/dev/null".to_string()),
        _ => (format!("a/{norm_old}"), format!("b/{norm_new}")),
    };

    let mut out = String::new();
    out.push_str(&format!("diff --git a/{norm_old} b/{norm_new}\n"));
    match status {
        PrDiffStatus::Added => out.push_str("new file mode 100644\n"),
        PrDiffStatus::Deleted => out.push_str("deleted file mode 100644\n"),
        PrDiffStatus::Renamed if norm_old != norm_new => {
            out.push_str("similarity index 100%\n");
            out.push_str(&format!("rename from {norm_old}\n"));
            out.push_str(&format!("rename to {norm_new}\n"));
        }
        _ => {}
    }

    let diff = TextDiff::from_lines(orig_text, mod_text);
    let full_radius = orig_text
        .lines()
        .count()
        .max(mod_text.lines().count())
        .saturating_add(1);
    let mut unified = diff.unified_diff();
    unified.context_radius(full_radius).header(&header_from, &header_to);
    let body = unified.to_string();

    if body.is_empty() {
        out.push_str(&format!("--- {header_from}\n+++ {header_to}\n"));
    } else {
        out.push_str(&body);
        if !out.ends_with('\n') {
            out.push('\n');
        }
    }

    out
}

pub fn wrap_patch_as_git_diff(file: &PrChangedFile) -> String {
    let norm_new = normalize_path(&file.path);
    let norm_old = file
        .previous_path
        .as_deref()
        .map(normalize_path)
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| norm_new.clone());

    let (header_from, header_to) = match file.status {
        PrDiffStatus::Added => ("/dev/null".to_string(), format!("b/{norm_new}")),
        PrDiffStatus::Deleted => (format!("a/{norm_old}"), "/dev/null".to_string()),
        _ => (format!("a/{norm_old}"), format!("b/{norm_new}")),
    };

    let mut out = String::new();
    out.push_str(&format!("diff --git a/{norm_old} b/{norm_new}\n"));
    match file.status {
        PrDiffStatus::Added => out.push_str("new file mode 100644\n"),
        PrDiffStatus::Deleted => out.push_str("deleted file mode 100644\n"),
        PrDiffStatus::Renamed if norm_old != norm_new => {
            out.push_str(&format!("rename from {norm_old}\n"));
            out.push_str(&format!("rename to {norm_new}\n"));
        }
        _ => {}
    }
    out.push_str(&format!("--- {header_from}\n+++ {header_to}\n"));

    if let Some(ref patch) = file.patch {
        let trimmed = patch.trim_end_matches('\r');
        if !trimmed.is_empty() {
            out.push_str(trimmed);
            if !out.ends_with('\n') {
                out.push('\n');
            }
        }
    }

    out
}

pub fn split_file_lines(content: Option<&str>) -> Vec<String> {
    match content {
        Some(text) if !text.is_empty() => text.lines().map(ToString::to_string).collect(),
        _ => Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui_kit::component::diff::{DiffFile, DiffFileStatus};

    #[test]
    fn builds_parseable_full_context_diff_for_modified_file() {
        let orig = "line 1\nline 2\nline 3\nline 4\nline 5\nline 6\nline 7\nline 8\nline 9\nline 10\n";
        let modi = "line 1\nline 2\nline 3\nline 4\nline FIVE\nline 6\nline 7\nline 8\nline 9\nline 10\n";
        let patch = build_full_context_unified_diff(
            "src/lib.rs",
            None,
            PrDiffStatus::Modified,
            Some(orig),
            Some(modi),
        );
        let files = DiffFile::parse(&patch).expect("DiffFile::parse should succeed");
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].status(), DiffFileStatus::Modified);
        assert_eq!(files[0].path().as_ref(), "src/lib.rs");
        assert_eq!(files[0].additions(), 1);
        assert_eq!(files[0].deletions(), 1);
        assert!(patch.contains(" line 1\n"));
        assert!(patch.contains(" line 10\n"));
    }

    #[test]
    fn builds_parseable_diff_for_added_deleted_renamed_and_empty() {
        let added = build_full_context_unified_diff(
            "src/new.rs",
            None,
            PrDiffStatus::Added,
            None,
            Some("fn hello() {}\n"),
        );
        let parsed = DiffFile::parse(&added).unwrap();
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].status(), DiffFileStatus::Added);
        assert_eq!(parsed[0].additions(), 1);

        let deleted = build_full_context_unified_diff(
            "src/old.rs",
            None,
            PrDiffStatus::Deleted,
            Some("fn gone() {}\n"),
            None,
        );
        let parsed = DiffFile::parse(&deleted).unwrap();
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].status(), DiffFileStatus::Deleted);
        assert_eq!(parsed[0].deletions(), 1);

        let renamed = build_full_context_unified_diff(
            "src/new_name.rs",
            Some("src/old_name.rs"),
            PrDiffStatus::Renamed,
            Some("pub const A: i32 = 1;\n"),
            Some("pub const A: i32 = 2;\n"),
        );
        let parsed = DiffFile::parse(&renamed).unwrap();
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].status(), DiffFileStatus::Renamed);

        let empty = build_full_context_unified_diff(
            "src/empty.rs",
            None,
            PrDiffStatus::Modified,
            Some(""),
            Some(""),
        );
        let parsed = DiffFile::parse(&empty).unwrap();
        assert_eq!(parsed.len(), 1);
    }

    #[test]
    fn wraps_github_bare_patch_for_diff_file_parse() {
        let file = PrChangedFile {
            path: "src/app.ts".into(),
            previous_path: None,
            status: PrDiffStatus::Modified,
            additions: Some(1),
            deletions: Some(1),
            fingerprint: Some("abc".into()),
            patch: Some("@@ -1,3 +1,3 @@\n const a = 1;\n-const b = 2;\n+const b = 3;\n const c = 4;".into()),
            is_binary: false,
        };
        let wrapped = wrap_patch_as_git_diff(&file);
        let parsed = DiffFile::parse(&wrapped).unwrap();
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].path().as_ref(), "src/app.ts");
        assert_eq!(parsed[0].additions(), 1);
        assert_eq!(parsed[0].deletions(), 1);
    }

    #[test]
    fn binary_detection_and_fingerprint_work() {
        assert!(is_likely_binary("hello\0world"));
        assert!(!is_likely_binary("hello world\n"));
        assert_eq!(
            compute_content_fingerprint(&["a", "b"]),
            compute_content_fingerprint(&["a", "b"])
        );
        assert_ne!(
            compute_content_fingerprint(&["a", "b"]),
            compute_content_fingerprint(&["ab", ""])
        );
    }
}
