//! Shared Windows path identity helpers.
//!
//! Destructive filesystem operations, folder comparison, folder snapshots and
//! archive bookkeeping all need the same rules: ignore trailing separators,
//! resolve existing paths before deciding case sensitivity, and never let a
//! drive-relative or parent component escape a relative root.

use crate::names;
use std::fs;
use std::path::{Component, Path};

/// Trim trailing directory separators while preserving a drive root such as
/// `C:\` and verbatim roots such as `\\?\C:\`.
pub fn trim_trailing_separators(path: &Path) -> String {
    let text = path.to_string_lossy().into_owned();
    if text.len() > 3 {
        text.trim_end_matches(['\\', '/']).to_owned()
    } else {
        text
    }
}

/// Whether two paths name the same object. Existing paths are resolved with
/// `canonicalize` so case-sensitive NTFS siblings remain distinct while
/// drive-letter or folder casing differences still compare equal. Missing
/// paths fall back to the ordinal Windows case-insensitive rule.
pub fn same_path(first: &Path, second: &Path) -> bool {
    if first == second {
        return true;
    }
    let first_text = trim_trailing_separators(first);
    let second_text = trim_trailing_separators(second);
    if first_text == second_text {
        return true;
    }
    if !names::equals_ignore_case(&first_text, &second_text) {
        return false;
    }
    match (fs::canonicalize(first), fs::canonicalize(second)) {
        (Ok(canonical_first), Ok(canonical_second)) => canonical_first == canonical_second,
        _ => true,
    }
}

/// Whether `candidate` is equal to or nested inside `root`. Uses canonical
/// existing paths (exact-case comparison) when both can be resolved; otherwise
/// falls back to the historical case-insensitive lexical check.
pub fn is_within(root: &Path, candidate: &Path) -> bool {
    let (root_text, candidate_text, exact_case) =
        match (fs::canonicalize(root), fs::canonicalize(candidate)) {
            (Ok(canonical_root), Ok(canonical_candidate)) => (
                trim_trailing_separators(&canonical_root),
                trim_trailing_separators(&canonical_candidate),
                true,
            ),
            _ => (
                trim_trailing_separators(root),
                trim_trailing_separators(candidate),
                false,
            ),
        };
    let root_trimmed = root_text.trim_end_matches(['\\', '/']);
    if exact_case {
        candidate_text == root_trimmed
            || candidate_text.starts_with(&format!("{root_trimmed}\\"))
            || candidate_text.starts_with(&format!("{root_trimmed}/"))
    } else {
        let lower_root = root_trimmed.to_lowercase();
        let lower_candidate = candidate_text.to_lowercase();
        lower_candidate == lower_root
            || lower_candidate.starts_with(&format!("{lower_root}\\"))
            || lower_candidate.starts_with(&format!("{lower_root}/"))
    }
}

/// Validate a comparison-relative path and return it with Windows separators.
/// Only ordinary `Normal` components are accepted: absolute paths, drive
/// prefixes (`C:foo`), `.` and `..` are rejected.
pub fn safe_relative(value: &str) -> Option<String> {
    let relative = value.replace('/', "\\");
    let path = Path::new(&relative);
    if path.is_absolute()
        || !path
            .components()
            .all(|component| matches!(component, Component::Normal(_)))
        || relative
            .split('\\')
            .any(|part| part.is_empty() || part == "." || part == "..")
    {
        None
    } else {
        Some(relative)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trailing_separators_and_case_insensitive_fallback_match() {
        let root = std::env::temp_dir().join(format!("ndr-path-id-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("Sub")).unwrap();
        assert!(same_path(&root, &root));
        assert!(same_path(&root.join("Sub"), &root.join("sub")));
        assert!(is_within(&root, &root.join("Sub")));
        assert!(!is_within(&root.join("Sub"), &root));
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn safe_relative_rejects_escape_and_drive_relative_forms() {
        assert_eq!(safe_relative("a/b/c.txt").as_deref(), Some("a\\b\\c.txt"));
        for bad in [
            "",
            ".",
            "..",
            "../x",
            "a/../b",
            "a//b",
            "/root/x",
            "\\\\server\\share\\x",
            "C:foo",
            "C:\\foo",
            "C:/foo",
            "a/./b",
        ] {
            assert_eq!(safe_relative(bad), None, "{bad:?}");
        }
    }
}
