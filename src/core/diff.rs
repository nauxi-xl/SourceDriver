use std::borrow::Cow;
use std::cmp::Ordering;

use crate::core::object::{Tree, TreeEntry};

/// Difference between two sorted `Tree` manifests.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct TreeDiff {
    pub added: Vec<TreeEntry>,
    pub modified: Vec<(TreeEntry, TreeEntry)>,
    pub deleted: Vec<TreeEntry>,
}

impl TreeDiff {
    /// Returns `true` if there are no added, modified, or deleted entries.
    pub fn is_empty(&self) -> bool {
        self.added.is_empty() && self.modified.is_empty() && self.deleted.is_empty()
    }
}

/// Computes the diff between `old` and `new` trees via sorted two-pointer merge scan.
pub fn diff_trees(old: &Tree, new: &Tree) -> TreeDiff {
    let old_entries = sorted_entries(old);
    let new_entries = sorted_entries(new);

    let mut added = Vec::new();
    let mut modified = Vec::new();
    let mut deleted = Vec::new();

    let mut i = 0;
    let mut j = 0;

    while i < old_entries.len() && j < new_entries.len() {
        let old_e = &old_entries[i];
        let new_e = &new_entries[j];
        match old_e.path.cmp(&new_e.path) {
            Ordering::Less => {
                deleted.push(old_e.clone());
                i += 1;
            }
            Ordering::Greater => {
                added.push(new_e.clone());
                j += 1;
            }
            Ordering::Equal => {
                if old_e.blob != new_e.blob || old_e.executable != new_e.executable {
                    modified.push((old_e.clone(), new_e.clone()));
                }
                i += 1;
                j += 1;
            }
        }
    }

    while i < old_entries.len() {
        deleted.push(old_entries[i].clone());
        i += 1;
    }
    while j < new_entries.len() {
        added.push(new_entries[j].clone());
        j += 1;
    }

    TreeDiff {
        added,
        modified,
        deleted,
    }
}

/// Formats a unified diff for `path` between `old` and `new` byte slices.
pub fn format_unified_diff(path: &str, old: &[u8], new: &[u8]) -> String {
    if old == new {
        return String::new();
    }

    let is_binary = old.contains(&0)
        || new.contains(&0)
        || std::str::from_utf8(old).is_err()
        || std::str::from_utf8(new).is_err();

    if is_binary {
        return format!("--- a/{path}\n+++ b/{path}\nBinary files differ\n");
    }

    let old_str = std::str::from_utf8(old).expect("checked valid utf-8");
    let new_str = std::str::from_utf8(new).expect("checked valid utf-8");
    let patch = diffy::create_patch(old_str, new_str);
    if patch.hunks().is_empty() {
        return String::new();
    }

    let rendered = patch.to_string();
    let body = rendered
        .strip_prefix("--- original\n+++ modified\n")
        .unwrap_or(&rendered);
    format!("--- a/{path}\n+++ b/{path}\n{body}")
}

fn sorted_entries(tree: &Tree) -> Cow<'_, [TreeEntry]> {
    if tree.entries.windows(2).all(|w| w[0].path <= w[1].path) {
        Cow::Borrowed(&tree.entries)
    } else {
        let mut sorted = tree.entries.clone();
        sorted.sort_by(|a, b| a.path.cmp(&b.path));
        Cow::Owned(sorted)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::object::{md5_hex, sha256_id};

    fn entry(path: &str, data: &[u8], executable: bool) -> TreeEntry {
        TreeEntry {
            path: path.to_string(),
            blob: sha256_id(data),
            md5: md5_hex(data),
            size: data.len() as u64,
            executable,
        }
    }

    #[test]
    fn diff_trees_handles_added_modified_deleted_and_unchanged() {
        let old = Tree::new(vec![
            entry("keep.txt", b"same", false),
            entry("mod.txt", b"v1", false),
            entry("del.txt", b"gone", false),
        ]);
        let new = Tree::new(vec![
            entry("add.txt", b"new", true),
            entry("keep.txt", b"same", false),
            entry("mod.txt", b"v2", false),
        ]);

        let diff = diff_trees(&old, &new);
        assert_eq!(diff.added, vec![entry("add.txt", b"new", true)]);
        assert_eq!(
            diff.modified,
            vec![(entry("mod.txt", b"v1", false), entry("mod.txt", b"v2", false))]
        );
        assert_eq!(diff.deleted, vec![entry("del.txt", b"gone", false)]);
    }

    #[test]
    fn diff_trees_detects_executable_bit_change_and_handles_unsorted_input() {
        let old = Tree {
            version: 1,
            entries: vec![
                entry("z.sh", b"echo hi", false),
                entry("a.txt", b"1", false),
            ],
        };
        let new = Tree {
            version: 1,
            entries: vec![
                entry("z.sh", b"echo hi", true),
                entry("a.txt", b"1", false),
            ],
        };
        let diff = diff_trees(&old, &new);
        assert!(diff.added.is_empty());
        assert!(diff.deleted.is_empty());
        assert_eq!(diff.modified.len(), 1);
        assert_eq!(diff.modified[0].0.path, "z.sh");
        assert!(!diff.modified[0].0.executable);
        assert!(diff.modified[0].1.executable);
    }

    #[test]
    fn format_unified_diff_renders_text_hunks_and_binary_notice() {
        let patch = format_unified_diff("a.txt", b"line1\nline2\n", b"line1\nchanged\n");
        assert!(patch.contains("--- a/a.txt"));
        assert!(patch.contains("+++ b/a.txt"));
        assert!(patch.contains("-line2"));
        assert!(patch.contains("+changed"));

        assert_eq!(format_unified_diff("a.txt", b"same\n", b"same\n"), "");

        let bin = format_unified_diff("img.bin", b"\x00\x01\x02", b"\x00\x01\x03");
        assert!(bin.contains("Binary files differ"));
    }
}
