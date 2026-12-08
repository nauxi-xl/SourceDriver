use std::path::Path;

use ignore::gitignore::{Gitignore, GitignoreBuilder};

use crate::error::{SdError, SdResult};

/// Matches repository-relative POSIX paths against `.sdignore` rules and implicit exclusions.
#[derive(Debug, Clone)]
pub struct IgnoreMatcher {
    matcher: Gitignore,
}

impl IgnoreMatcher {
    /// Load `.sdignore` from `root` if present; missing `.sdignore` still enforces implicit rules.
    pub fn from_root(root: &Path) -> SdResult<Self> {
        let sdignore_path = root.join(".sdignore");
        match std::fs::read_to_string(&sdignore_path) {
            Ok(contents) => Self::from_patterns(&contents),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Self::from_patterns(""),
            Err(err) => Err(SdError::Io(err)),
        }
    }

    /// Build an `IgnoreMatcher` directly from gitignore-syntax pattern text.
    pub fn from_patterns(patterns: &str) -> SdResult<Self> {
        let mut builder = GitignoreBuilder::new(Path::new(""));
        for line in patterns.lines() {
            builder
                .add_line(None, line)
                .map_err(|e| SdError::Other(format!("invalid .sdignore pattern: {e}")))?;
        }
        let matcher = builder
            .build()
            .map_err(|e| SdError::Other(format!("failed to build .sdignore matcher: {e}")))?;
        Ok(Self { matcher })
    }

    /// Return `true` if `rel_posix` should be ignored (either implicitly or by `.sdignore`).
    pub fn is_ignored(&self, rel_posix: &str, is_dir: bool) -> bool {
        let rel = rel_posix.trim_start_matches("./").trim_start_matches('/');
        if rel.is_empty() {
            return false;
        }
        if is_implicit_ignored(rel) {
            return true;
        }
        self.matcher
            .matched_path_or_any_parents(Path::new(rel), is_dir)
            .is_ignore()
    }
}

fn is_implicit_ignored(rel_posix: &str) -> bool {
    rel_posix == ".sd"
        || rel_posix.starts_with(".sd/")
        || rel_posix == ".git"
        || rel_posix.starts_with(".git/")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn implicitly_ignores_sd_and_git_and_honors_sdignore() {
        let m = IgnoreMatcher::from_patterns("*.log\ntarget/\n").unwrap();
        assert!(m.is_ignored(".sd", true));
        assert!(m.is_ignored(".sd/refs.json", false));
        assert!(m.is_ignored(".git/config", false));
        assert!(m.is_ignored("debug.log", false));
        assert!(m.is_ignored("target/debug/sd", false));
        assert!(!m.is_ignored("src/main.rs", false));
    }

    #[test]
    fn from_root_handles_missing_and_present_sdignore_and_negation() {
        let dir = tempfile::tempdir().unwrap();
        let empty = IgnoreMatcher::from_root(dir.path()).unwrap();
        assert!(empty.is_ignored(".sd/repo.json", false));
        assert!(empty.is_ignored(".git/HEAD", false));
        assert!(!empty.is_ignored("notes.txt", false));

        std::fs::write(
            dir.path().join(".sdignore"),
            "*.log\r\n!keep.log\r\n!.sd/repo.json\r\n",
        )
        .unwrap();
        let loaded = IgnoreMatcher::from_root(dir.path()).unwrap();
        assert!(loaded.is_ignored("app.log", false));
        assert!(!loaded.is_ignored("keep.log", false));
        // Implicit .sd/ and .git/ exclusions cannot be overridden by negation.
        assert!(loaded.is_ignored(".sd/repo.json", false));
        assert!(!loaded.is_ignored(".sdignore", false));
    }
}
