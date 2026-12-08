use std::collections::HashMap;
use std::path::Path;

use crate::error::{SdError, SdResult};

const WINDOWS_RESERVED_STEMS: &[&str] = &[
    "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7", "COM8",
    "COM9", "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
];

/// Normalize a relative filesystem path into a canonical POSIX UTF-8 path (`/` separator)
/// and validate that it satisfies cross-platform path rules.
pub fn normalize_rel_path(path: &Path) -> SdResult<String> {
    let raw = path.to_str().ok_or_else(|| SdError::InvalidPath {
        path: path.to_string_lossy().into_owned(),
        reason: "path is not valid UTF-8".to_string(),
    })?;

    if path.is_absolute()
        || raw.starts_with('/')
        || raw.starts_with('\\')
        || has_windows_drive_prefix(raw)
    {
        return Err(SdError::InvalidPath {
            path: raw.to_string(),
            reason: "absolute paths are not allowed".to_string(),
        });
    }

    let replaced = raw.replace('\\', "/");
    let mut parts = Vec::new();
    for seg in replaced.split('/') {
        if seg.is_empty() || seg == "." {
            continue;
        }
        if seg == ".." {
            return Err(SdError::InvalidPath {
                path: raw.to_string(),
                reason: "parent directory traversal '..' is not allowed".to_string(),
            });
        }
        parts.push(seg);
    }

    if parts.is_empty() {
        return Err(SdError::InvalidPath {
            path: raw.to_string(),
            reason: "empty relative path".to_string(),
        });
    }

    let normalized = parts.join("/");
    validate_platform_path(&normalized)?;
    Ok(normalized)
}

/// Validate a normalized POSIX relative path against cross-platform (Windows + Unix) constraints.
pub fn validate_platform_path(rel_posix: &str) -> SdResult<()> {
    let err = |reason: String| SdError::InvalidPath {
        path: rel_posix.to_string(),
        reason,
    };

    if rel_posix.is_empty() {
        return Err(err("path must not be empty".to_string()));
    }
    if rel_posix.starts_with('/') {
        return Err(err("leading '/' is not allowed".to_string()));
    }
    if rel_posix.ends_with('/') {
        return Err(err("trailing '/' is not allowed".to_string()));
    }

    for seg in rel_posix.split('/') {
        if seg.is_empty() {
            return Err(err("empty path segment is not allowed".to_string()));
        }
        if seg == "." || seg == ".." {
            return Err(err(format!("segment '{seg}' is not allowed")));
        }
        if seg.ends_with('.') || seg.ends_with(' ') {
            return Err(err(format!(
                "segment '{seg}' must not end with '.' or space"
            )));
        }

        for ch in seg.chars() {
            if (ch as u32) < 0x20 {
                return Err(err(format!(
                    "control character (0x{:02x}) is not allowed in '{seg}'",
                    ch as u32
                )));
            }
            if matches!(ch, '<' | '>' | ':' | '"' | '\\' | '|' | '?' | '*') {
                return Err(err(format!(
                    "Windows-illegal character '{ch}' in segment '{seg}'"
                )));
            }
        }

        let stem = seg.split('.').next().unwrap_or("");
        let upper = stem.to_ascii_uppercase();
        if WINDOWS_RESERVED_STEMS.contains(&upper.as_str()) {
            return Err(err(format!(
                "Windows-reserved filename '{stem}' in segment '{seg}'"
            )));
        }
    }

    Ok(())
}

/// Detect case-insensitive path collisions (both at file level and directory prefix level).
/// Returns pairs `(first_path, colliding_path)` in input order.
pub fn detect_case_collisions(paths: &[String]) -> Vec<(String, String)> {
    let mut seen: HashMap<String, (String, String)> = HashMap::new();
    let mut collisions = Vec::new();

    for path in paths {
        let mut idx = 0;
        let bytes = path.as_bytes();
        while idx <= bytes.len() {
            let at_boundary = idx == bytes.len() || bytes[idx] == b'/';
            if at_boundary && idx > 0 {
                let prefix = &path[..idx];
                let lower = prefix.to_lowercase();
                if let Some((existing_prefix, first_path)) = seen.get(&lower) {
                    if existing_prefix != prefix {
                        collisions.push((first_path.clone(), path.clone()));
                        break;
                    }
                } else {
                    seen.insert(lower, (prefix.to_string(), path.clone()));
                }
            }
            idx += 1;
        }
    }

    collisions
}

fn has_windows_drive_prefix(raw: &str) -> bool {
    matches!(raw.as_bytes(), [b'A'..=b'Z' | b'a'..=b'z', b':', ..])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_windows_illegal_and_reserved_names() {
        assert!(validate_platform_path("docs/report:final?.txt").is_err());
        assert!(validate_platform_path("src/CON.rs").is_err());
        assert!(validate_platform_path("dir/file. ").is_err());
        assert!(validate_platform_path("src/main.rs").is_ok());
    }

    #[test]
    fn validates_all_platform_path_edge_cases() {
        assert!(validate_platform_path("").is_err());
        assert!(validate_platform_path("/leading/slash.txt").is_err());
        assert!(validate_platform_path("trailing/slash/").is_err());
        assert!(validate_platform_path("empty//segment.txt").is_err());
        assert!(validate_platform_path("a/../b").is_err());
        assert!(validate_platform_path("./a").is_err());
        assert!(validate_platform_path("file\x07.txt").is_err());
        assert!(validate_platform_path("a<b>c\"d\\e|f?g*h").is_err());
        assert!(validate_platform_path("trailingdot.").is_err());
        assert!(validate_platform_path("trailingspace ").is_err());
        for reserved in ["con", "PRN", "aux.txt", "Nul.tar.gz", "com1", "COM9", "lpt1.log", "LPT9"] {
            assert!(
                validate_platform_path(&format!("dir/{reserved}")).is_err(),
                "expected {reserved} to be rejected"
            );
        }
        // Hidden dotfiles and normal names must be allowed.
        assert!(validate_platform_path(".sdignore").is_ok());
        assert!(validate_platform_path("docs/console.rs").is_ok());
        assert!(validate_platform_path("com10.txt").is_ok());
    }

    #[test]
    fn normalizes_separators_and_detects_case_collisions() {
        assert_eq!(
            normalize_rel_path(Path::new("src\\core\\mod.rs")).unwrap(),
            "src/core/mod.rs"
        );
        assert!(normalize_rel_path(Path::new("../escape")).is_err());
        let cols =
            detect_case_collisions(&["Readme.md".into(), "readme.md".into(), "src/a.rs".into()]);
        assert_eq!(cols, vec![("Readme.md".into(), "readme.md".into())]);
    }

    #[test]
    fn normalizes_dots_and_rejects_absolute_and_empty_paths() {
        assert_eq!(
            normalize_rel_path(Path::new("./src/./lib.rs")).unwrap(),
            "src/lib.rs"
        );
        assert!(normalize_rel_path(Path::new("")).is_err());
        assert!(normalize_rel_path(Path::new(".")).is_err());
        assert!(normalize_rel_path(Path::new("/etc/passwd")).is_err());
        assert!(normalize_rel_path(Path::new("C:\\Windows\\System32")).is_err());
        assert!(normalize_rel_path(Path::new("src/CON.rs")).is_err());
    }

    #[test]
    fn detects_directory_level_case_collisions_without_false_positives() {
        let ok = detect_case_collisions(&["src/Foo/a.rs".into(), "src/Foo/b.rs".into()]);
        assert!(ok.is_empty());

        let cols = detect_case_collisions(&["src/Foo/a.rs".into(), "src/foo/b.rs".into()]);
        assert_eq!(
            cols,
            vec![("src/Foo/a.rs".into(), "src/foo/b.rs".into())]
        );
    }
}
