# SourceDriver (`sd`) Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Build `sd`, a Git-like team source control CLI in Rust backed by Google Drive with a live browsable/editable `main` directory tree, `.sd/` pack-based version history, and deterministic two-way sync for Drive Web edits.

**Architecture:** Custom content-addressed object engine (SHA-256 blobs, flat sorted canonical JSON trees, and commits compressed with `zstd`) paired with a pack-based Drive remote (`.sd/packs/*.sdpack`, single `.sd/refs.json`, cooperative `.sd/lock.json`) and a trait-abstracted `DriveClient` supporting both Google Drive API v3 HTTP calls and an in-memory `MockDriveClient`.

**Tech Stack:** Rust (`rustc 1.100.0`, 2021 edition), `clap` 4 (derive), `tokio` 1, `reqwest` 0.12 (rustls), `serde` / `serde_json`, `sha2`, `md-5`, `hex`, `zstd`, `tar`, `chrono`, `uuid`, `ignore`, `diffy`, `thiserror`, `anyhow`, `keyring`, `async-trait`, `base64`, `rand`, `url`, `tempfile`, `assert_cmd`, `predicates`.

**Spec:** `docs/superpowers/specs/2026-12-08-sourcedriver-design.md`

---

## Global Constraints

- **Language & binary:** Rust single compiled binary named `sd` (`rustc 1.100.0`); must work cleanly on Windows and Unix (macOS/Linux).
- **OAuth scope & flow:** MUST use `https://www.googleapis.com/auth/drive` (not `drive.file`); Desktop OAuth 2.0 loopback (`http://127.0.0.1:<random_port>`) + PKCE; user-supplied Client ID/Secret via `sd auth setup` or `SOURCEDRIVER_CLIENT_ID` / `SOURCEDRIVER_CLIENT_SECRET`; never hardcode production secrets.
- **Drive scope (v1):** `My Drive` (`'root'`) and `Shared with me` (`sharedWithMe = true`), plus direct `folderId` or Drive folder URL. No Google Shared Drives (Team Drives) in v1.
- **Internal paths:** Normalized POSIX UTF-8 relative paths (`/` separator); reject Windows-illegal chars (`< > : " | ? *`, reserved names `CON`, `PRN`, `AUX`, `NUL`, `COM1`–`COM9`, `LPT1`–`LPT9`, trailing dot or space).
- **Ignore rules:** `.sdignore` with gitignore syntax; always implicitly ignore `.sd/` and `.git/` both locally and when scanning Drive.
- **Data formats:** SHA-256 content-addressed blobs, flat sorted canonical JSON `Tree`s (with `md5` per entry), and canonical JSON `Commit`s (`source: "cli" | "drive-web"`), `zstd`-compressed locally and bundled into `tar+zstd` `.sdpack` archives remotely.
- **Concurrency & safety:** `.sd/lock.json` TTL 5 minutes with `in_progress_target_commit` crash marker; live-tree deletions use Drive Trash (`trashed: true`), never permanent delete (`files.delete` is reserved strictly for `.sd/lock.json` cleanup); in-place updates by `fileId` to preserve Drive URLs/comments/revisions; duplicate Drive filenames must error with `fileId`s, never silently overwrite.
- **API limits:** Bounded concurrency 4–6 workers, resumable upload for files > 5 MB, exponential backoff + jitter on HTTP `429` / `403` rate limits.
- **`gdoc_mode`:** Repo-wide setting in `.sd/repo.json` (`"pointer"` default or `"ignore"`; `"export"` deferred past v1); never overwrite native Google Workspace files on push.

---

## Review Focus

1. **Delete-only Drive Web edit** (no modified file to supply `modifiedTime`) -> `C_web` still builds a deterministic timestamp (parent folder `modifiedTime` / `refs.updated_at`) and identical commit hash across teammates *(pinned in Task 6)*.
2. **Concurrent `.sd/lock.json` creation race on Google Drive** (Drive allows duplicate filenames, no atomic create-if-not-exists) -> after creating `lock.json`, list all `.sd/lock.json` entries; if > 1 exist, deterministic winner = earliest `(createdTime, file_id)`, loser deletes its own lock and fails with `SdError::LockHeld` *(pinned in Task 6)*.
3. **Native Google Workspace doc in `pointer` mode during subsequent `push`** -> `sd pull` tracks `<name>.gdoc.json`, and pushing unrelated local changes NEVER uploads JSON bytes over the native Google Doc; deleting/renaming `<name>.gdoc.json` locally trashes/renames the Drive doc cleanly *(pinned in Task 5 & Task 7)*.
4. **Windows-illegal filename or case-insensitive path collision uploaded via Drive Web** (e.g. `report:final?.txt` or both `Readme.md` & `readme.md`) -> `sd pull` / `sd clone` aborts cleanly with an actionable error listing offending Drive `fileId`(s) before writing partial files *(pinned in Task 1 & Task 6)*.
5. **Dirty local working tree during `sd checkout` or `sd pull`** -> if an incoming checkout/merge touches a file with uncommitted local edits, CLI aborts cleanly without overwriting local work *(pinned in Task 3 & Task 7)*.

---

## File Structure

- `Cargo.toml` — Crate manifest, binary target `sd`, dependencies and dev-dependencies.
- `src/lib.rs` — Public library exports (`error`, `core`, `drive`, `sync`, `auth`, `cli`) for unit/integration tests.
- `src/main.rs` — Binary entrypoint running Tokio runtime and dispatching `cli::run()`.
- `src/error.rs` — `SdError` enum and `SdResult<T>` alias covering local VCS, sync, lock, conflict, auth, and Drive errors.
- `src/core/mod.rs` — Re-exports for core local VCS modules.
- `src/core/path.rs` — POSIX relative path normalization, Windows-illegal character/reserved-name validation, and case-collision detection.
- `src/core/ignore.rs` — `.sdignore` matcher (`ignore` crate) with implicit `.sd/` and `.git/` rules.
- `src/core/object.rs` — `ObjectId`, `BlobMeta`, `Tree`, `TreeEntry`, `Commit`, `CommitSource`, `Author`, and canonical JSON serialization.
- `src/core/store.rs` — Local `.sd/objects/` `zstd` content-addressed store, reachability walk, and `.sdpack` (`tar + zstd`) pack/unpack.
- `src/core/repo.rs` — `LocalRepo` lifecycle, `HEAD`, refs, staging `index.json`, `drive_state.json`, `status`, `commit`, `log`, `branch`, `checkout`, and `find_lca`.
- `src/core/diff.rs` — Tree-to-tree and worktree-to-index/tree diff computation and unified text diff rendering.
- `src/core/merge.rs` — Fast-forward check, LCA-based 3-way text merge (`diffy` + conflict markers), binary/modify-delete conflict handling, `.sd/MERGE_HEAD` & `.sd/merge_conflicts.json`.
- `src/drive/mod.rs` — Re-exports for Drive abstraction, types, HTTP client, and mock.
- `src/drive/types.rs` — Drive API DTOs (`DriveFile`, `DriveUser`, `DriveRole`), `.sd/repo.json` (`RepoMeta`, `GdocMode`), `RemoteRefs`, `PackIndex`, `RemoteLock`.
- `src/drive/client.rs` — `#[async_trait] pub trait DriveClient` defining all remote Drive operations.
- `src/drive/mock.rs` — In-memory `MockDriveClient` with `My Drive` + `Shared with me`, role simulation, duplicate filenames, web-edit simulation, and write failure injection.
- `src/drive/http.rs` — Real Google Drive API v3 HTTP client (`reqwest`) with bounded concurrency, >5 MB resumable upload, and 429/403 exponential backoff + jitter.
- `src/sync/mod.rs` — Re-exports for sync modules.
- `src/sync/gdoc.rs` — Native Google Workspace MIME detection and `<name>.gdoc.json` pointer parsing/serialization.
- `src/sync/lock.rs` — `LockGuard` implementing cooperative `.sd/lock.json`, duplicate-lock race tie-breaking, heartbeat, and `in_progress_target_commit`.
- `src/sync/web_drift.rs` — Drive live-tree scanner, duplicate/invalid-path detection, and deterministic `C_web` commit builder.
- `src/sync/fetch_pull.rs` — `fetch`, `pull`, and read-only `remote_status` orchestration (web drift reconciliation, Editor write-back vs Viewer local synthesis, feature-branch tracking semantics, merge/conflict integration).
- `src/sync/push.rs` — `push` orchestration (non-default branches, `main` live-tree diff application preserving `fileId` + `trashed: true`, `--resume` crash recovery).
- `src/sync/lifecycle.rs` — `parse_drive_target`, `list_remote_repos`, `init_remote`, `link_remote` (empty / existing `.sd` / non-empty Drive ingestion), `clone_repo`, `unlock_remote`, and `run_doctor`.
- `src/auth/mod.rs` — Re-exports for OAuth and token storage.
- `src/auth/token_store.rs` — `TokenStore` trait with `KeyringTokenStore` and `0600`/user-scoped `FileTokenStore` fallback.
- `src/auth/oauth.rs` — `OAuthFlow` implementing `setup_credentials`, Desktop loopback + PKCE login (`https://www.googleapis.com/auth/drive`), token refresh, logout, and status.
- `src/cli/mod.rs` — `clap` command/subcommand AST and top-level dispatch.
- `src/cli/local_cmds.rs` — Handlers for `init` (local), `status` (local), `add`, `rm`, `diff`, `commit`, `log`, `branch`, `checkout`, `merge`.
- `src/cli/remote_cmds.rs` — Handlers for `auth`, `repos`, `init --remote`, `remote link`, `clone`, `status --remote`, `fetch`, `pull`, `push`, `unlock`, `doctor`.
- `tests/local_vcs.rs` — CLI binary (`assert_cmd`) integration tests for local VCS workflows.
- `tests/drive_sync.rs` — End-to-end multi-client (`Alice`/`Bob`/`Carol`) sync scenarios over `MockDriveClient`.
- `tests/live_drive_e2e.rs` — `#[ignore]` opt-in live Google Drive sandbox smoke test.

---

### Task 1: Project Scaffold, `SdError`, Path Validation & `.sdignore` Matcher

**Files:**
- Create: `Cargo.toml`, `src/lib.rs`, `src/main.rs`, `src/error.rs`, `src/core/mod.rs`, `src/core/path.rs`, `src/core/ignore.rs`

**Interfaces:**
- Produces:
  - `src/error.rs`: `pub enum SdError` (variants including `NotARepo`, `InvalidPath { path: String, reason: String }`, `PathCollision { paths: Vec<String> }`, `DirtyWorktree { paths: Vec<String> }`, `MergeConflicts(Vec<String>)`, `LockHeld { owner: String, expires_at: String }`, `InterruptedPush { owner: String, target_commit: String, expires_at: String }`, `DuplicateDriveFiles { path: String, file_ids: Vec<String> }`, `DivergedRemote`, `WebDriftExists`, `UnrelatedHistories`, `PermissionDenied(String)`, `AuthRequired`, `DriveApi { status: u16, message: String }`, `Io(std::io::Error)`, `Json(serde_json::Error)`, `Other(String)`), `pub type SdResult<T> = Result<T, SdError>;`
  - `src/core/path.rs`:
    - `pub fn normalize_rel_path(path: &std::path::Path) -> SdResult<String>`
    - `pub fn validate_platform_path(rel_posix: &str) -> SdResult<()>`
    - `pub fn detect_case_collisions(paths: &[String]) -> Vec<(String, String)>`
  - `src/core/ignore.rs`:
    - `pub struct IgnoreMatcher`
    - `impl IgnoreMatcher { pub fn from_root(root: &std::path::Path) -> SdResult<Self>; pub fn from_patterns(patterns: &str) -> SdResult<Self>; pub fn is_ignored(&self, rel_posix: &str, is_dir: bool) -> bool; }`

- [ ] **Step 1: Create `Cargo.toml` and minimal crate skeleton so tests can compile**

Create `Cargo.toml` with package name `sourcedriver`, binary `[[bin]] name = "sd" path = "src/main.rs"`, and dependencies (`clap`, `tokio`, `reqwest`, `serde`, `serde_json`, `sha2`, `md-5`, `hex`, `zstd`, `tar`, `chrono`, `uuid`, `ignore`, `diffy`, `thiserror`, `anyhow`, `keyring`, `async-trait`, `base64`, `rand`, `url`; dev-deps `tempfile`, `assert_cmd`, `predicates`). Create stub `src/lib.rs`, `src/main.rs`, `src/error.rs`, `src/core/mod.rs`, `src/core/path.rs`, `src/core/ignore.rs`.

- [ ] **Step 2: Write the failing unit tests in `src/core/path.rs` and `src/core/ignore.rs`**

```rust
// src/core/path.rs #[cfg(test)]
#[test]
fn rejects_windows_illegal_and_reserved_names() {
    assert!(validate_platform_path("docs/report:final?.txt").is_err());
    assert!(validate_platform_path("src/CON.rs").is_err());
    assert!(validate_platform_path("dir/file. ").is_err());
    assert!(validate_platform_path("src/main.rs").is_ok());
}

#[test]
fn normalizes_separators_and_detects_case_collisions() {
    assert_eq!(normalize_rel_path(Path::new("src\\core\\mod.rs")).unwrap(), "src/core/mod.rs");
    assert!(normalize_rel_path(Path::new("../escape")).is_err());
    let cols = detect_case_collisions(&["Readme.md".into(), "readme.md".into(), "src/a.rs".into()]);
    assert_eq!(cols, vec![("Readme.md".into(), "readme.md".into())]);
}

// src/core/ignore.rs #[cfg(test)]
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
```

- [ ] **Step 3: Run tests to verify failure**

Run: `cargo test --lib core::`
Expected: FAIL (`unimplemented!()` or missing items in `path` / `ignore`).

- [ ] **Step 4: Implement `SdError`, `path.rs`, and `ignore.rs`**

Implement `SdError` using `thiserror::Error` in `src/error.rs`. Implement `normalize_rel_path`, `validate_platform_path` (rejecting empty segments, `..`, leading `/`, Windows illegal chars `<>:"|?*`, control chars `< 0x20`, trailing `.` or `' '`, and reserved stem names `CON`, `PRN`, `AUX`, `NUL`, `COM1`–`COM9`, `LPT1`–`LPT9` case-insensitively), and `detect_case_collisions` in `src/core/path.rs`. Implement `IgnoreMatcher` wrapping `ignore::gitignore::GitignoreBuilder` with explicit prefix checks for `.sd` and `.git` in `src/core/ignore.rs`.

- [ ] **Step 5: Run tests to verify pass**

Run: `cargo test --lib core::`
Expected: PASS (all unit tests in `core::path` and `core::ignore` pass).

- [ ] **Step 6: Initialize git repository and commit Task 1**

```bash
git init
git add Cargo.toml src/
git commit -m "chore: scaffold Rust crate with SdError, path validation, and .sdignore matcher"
```

---

### Task 2: Content-Addressable Object Model, Local Object Store & `.sdpack` Archives

**Files:**
- Create: `src/core/object.rs`, `src/core/store.rs`
- Modify: `src/core/mod.rs`

**Interfaces:**
- Consumes: `SdError`, `SdResult<T>` (Task 1)
- Produces:
  - `src/core/object.rs`:
    - `pub struct ObjectId(pub String);` (validated 64-char lowercase SHA-256 hex, `Display`, `Serialize`, `Deserialize`, `Hash`, `Eq`)
    - `pub struct BlobMeta { pub oid: ObjectId, pub md5: String, pub size: u64 }`
    - `pub struct TreeEntry { pub path: String, pub blob: ObjectId, pub md5: String, pub size: u64, pub executable: bool }`
    - `pub struct Tree { pub version: u32, pub entries: Vec<TreeEntry> }` with `Tree::new(entries: Vec<TreeEntry>) -> Tree` (sorts by `path` UTF-8 byte order) and `Tree::canonical_bytes(&self) -> SdResult<Vec<u8>>`
    - `pub struct Author { pub name: String, pub email: String }`
    - `pub enum CommitSource { Cli, DriveWeb }` (serializes `"cli"` / `"drive-web"`)
    - `pub struct Commit { pub version: u32, pub tree: ObjectId, pub parents: Vec<ObjectId>, pub author: Author, pub timestamp: String, pub message: String, pub source: CommitSource }` with `Commit::canonical_bytes(&self) -> SdResult<Vec<u8>>`
    - `pub fn sha256_id(bytes: &[u8]) -> ObjectId`
    - `pub fn md5_hex(bytes: &[u8]) -> String`
  - `src/core/store.rs`:
    - `pub struct ObjectStore`
    - `impl ObjectStore {`
      `pub fn new(sd_dir: &std::path::Path) -> Self;`
      `pub fn init_dirs(&self) -> SdResult<()>;`
      `pub fn write_blob(&self, data: &[u8]) -> SdResult<BlobMeta>;`
      `pub fn read_blob(&self, oid: &ObjectId) -> SdResult<Vec<u8>>;`
      `pub fn write_tree(&self, tree: &Tree) -> SdResult<ObjectId>;`
      `pub fn read_tree(&self, oid: &ObjectId) -> SdResult<Tree>;`
      `pub fn write_commit(&self, commit: &Commit) -> SdResult<ObjectId>;`
      `pub fn read_commit(&self, oid: &ObjectId) -> SdResult<Commit>;`
      `pub fn has_object(&self, oid: &ObjectId) -> bool;`
      `pub fn collect_reachable(&self, roots: &[ObjectId], stop_at: &std::collections::HashSet<ObjectId>) -> SdResult<Vec<ObjectId>>;`
      `pub fn pack_objects(&self, oids: &[ObjectId]) -> SdResult<Vec<u8>>;`
      `pub fn unpack_archive(&self, pack_bytes: &[u8]) -> SdResult<Vec<ObjectId>>;`
    `}`

- [ ] **Step 1: Write the failing unit tests in `src/core/object.rs` and `src/core/store.rs`**

```rust
#[test]
fn tree_canonical_serialization_is_order_independent() {
    let e1 = TreeEntry { path: "b.txt".into(), blob: sha256_id(b"b"), md5: md5_hex(b"b"), size: 1, executable: false };
    let e2 = TreeEntry { path: "a.txt".into(), blob: sha256_id(b"a"), md5: md5_hex(b"a"), size: 1, executable: false };
    let t1 = Tree::new(vec![e1.clone(), e2.clone()]);
    let t2 = Tree::new(vec![e2, e1]);
    assert_eq!(t1.canonical_bytes().unwrap(), t2.canonical_bytes().unwrap());
    assert_eq!(sha256_id(&t1.canonical_bytes().unwrap()), sha256_id(&t2.canonical_bytes().unwrap()));
}

#[test]
fn store_pack_unpack_and_incremental_reachable_roundtrip() {
    // Write commit c1 -> tree t1 -> blob b1, then c2 (parent c1) -> tree t2 -> (b1, b2)
    // collect_reachable(&[c2], &set![c1]) returns ONLY [c2, t2, b2]
    // pack_objects -> unpack_archive into second ObjectStore restores c2, t2, b2 identically
}
```

- [ ] **Step 2: Run tests to verify failure**

Run: `cargo test --lib core::object core::store`
Expected: FAIL (modules/items not defined).

- [ ] **Step 3: Implement `src/core/object.rs` and `src/core/store.rs`**

Implement canonical structs and hashing in `object.rs`. In `store.rs`, store `blobs/<2>/<62>`, `trees/<2>/<62>`, `commits/<2>/<62>` compressed with `zstd` (`zstd::stream::encode_all` / `decode_all`). Implement `.sdpack` packing as a `zstd`-compressed `tar` archive whose entry paths are `blobs/<oid>`, `trees/<oid>`, `commits/<oid>` containing raw (uncompressed) canonical bytes so tar+zstd achieves cross-object compression, and `unpack_archive` validating SHA-256 on every extracted object before storing.

- [ ] **Step 4: Run tests to verify pass**

Run: `cargo test --lib core::object core::store`
Expected: PASS

- [ ] **Step 5: Commit**

```bash
git add src/core/
git commit -m "feat(core): add content-addressed objects, zstd store, and .sdpack archives"
```

---

### Task 3: Local Repository State, Staging Index, Diff, Branches & Checkout

**Files:**
- Create: `src/core/repo.rs`, `src/core/diff.rs`
- Modify: `src/core/mod.rs`

**Interfaces:**
- Consumes: `SdError`, `SdResult`, `path::*`, `IgnoreMatcher`, `object::*`, `ObjectStore` (Tasks 1–2)
- Produces:
  - `src/core/diff.rs`:
    - `pub struct TreeDiff { pub added: Vec<TreeEntry>, pub modified: Vec<(TreeEntry, TreeEntry)>, pub deleted: Vec<TreeEntry> }`
    - `pub fn diff_trees(old: &Tree, new: &Tree) -> TreeDiff`
    - `pub fn format_unified_diff(path: &str, old: &[u8], new: &[u8]) -> String`
  - `src/core/repo.rs`:
    - `pub struct LocalConfig { pub repo_id: Option<String>, pub repo_folder_id: Option<String>, pub default_branch: String, pub author_name: String, pub author_email: String }`
    - `pub struct IndexEntry { pub path: String, pub blob: ObjectId, pub md5: String, pub size: u64, pub executable: bool }`
    - `pub struct Index { pub entries: BTreeMap<String, IndexEntry> }`
    - `pub struct DriveEntryState { pub file_id: String, pub parent_id: String, pub md5: Option<String>, pub modified_time: String, pub size: u64, pub mime_type: String, pub is_folder: bool }`
    - `pub struct DriveState { pub last_synced_commit: Option<ObjectId>, pub entries: BTreeMap<String, DriveEntryState> }`
    - `pub enum HeadState { Branch(String), Detached(ObjectId) }`
    - `pub struct StatusReport { pub branch: Option<String>, pub head_commit: Option<ObjectId>, pub staged: TreeDiff, pub unstaged_modified: Vec<String>, pub unstaged_deleted: Vec<String>, pub untracked: Vec<String>, pub conflicts: Vec<String> }`
    - `pub struct LocalRepo` with methods: `init(root: &Path, default_branch: &str) -> SdResult<Self>`, `open(start: &Path) -> SdResult<Self>`, `root(&self) -> &Path`, `sd_dir(&self) -> &Path`, `store(&self) -> &ObjectStore`, `load_config(&self) -> SdResult<LocalConfig>`, `save_config(&self, &LocalConfig) -> SdResult<()>`, `load_index(&self) -> SdResult<Index>`, `save_index(&self, &Index) -> SdResult<()>`, `load_drive_state(&self) -> SdResult<DriveState>`, `save_drive_state(&self, &DriveState) -> SdResult<()>`, `ignore_matcher(&self) -> SdResult<IgnoreMatcher>`, `head(&self) -> SdResult<HeadState>`, `set_head(&self, &HeadState) -> SdResult<()>`, `resolve_head_commit(&self) -> SdResult<Option<ObjectId>>`, `read_ref(&self, ref_rel_path: &str) -> SdResult<Option<ObjectId>>`, `write_ref(&self, ref_rel_path: &str, oid: &ObjectId) -> SdResult<()>`, `delete_branch(&self, name: &str) -> SdResult<()>`, `list_branches(&self) -> SdResult<Vec<(String, ObjectId, bool)>>`, `create_branch(&self, name: &str, target: Option<&ObjectId>) -> SdResult<ObjectId>`, `stage_paths(&self, paths: &[&Path]) -> SdResult<()>`, `remove_paths(&self, paths: &[&Path], cached_only: bool) -> SdResult<()>`, `status(&self) -> SdResult<StatusReport>`, `diff_worktree(&self) -> SdResult<String>`, `diff_staged(&self) -> SdResult<String>`, `commit(&self, message: &str, parents_override: Option<Vec<ObjectId>>) -> SdResult<ObjectId>`, `log(&self, max_count: usize) -> SdResult<Vec<(ObjectId, Commit)>>`, `checkout(&self, target: &str, create_branch: bool) -> SdResult<ObjectId>`, `find_lca(&self, a: &ObjectId, b: &ObjectId) -> SdResult<Option<ObjectId>>`, `materialize_tree(&self, target_tree: &Tree, base_tree: Option<&Tree>) -> SdResult<()>`

- [ ] **Step 1: Write the failing tests in `src/core/diff.rs` and `src/core/repo.rs`**

```rust
#[test]
fn local_workflow_init_add_commit_branch_diff_log_and_lca() {
    // init -> write file a.txt -> stage_paths -> commit c1 -> create_branch feat -> checkout feat
    // -> modify a.txt + add b.txt -> commit c2 -> checkout main -> modify c.txt -> commit c3
    // assert find_lca(c2, c3) == Some(c1) and diff_trees shows expected added/modified/deleted
}

#[test] // Review Focus #5
fn checkout_aborts_when_dirty_worktree_conflicts_with_target() {
    // c1 has a.txt = "v1"; branch feat changes a.txt = "v2"
    // on main, edit a.txt = "dirty" without committing
    // assert matches!(repo.checkout("feat", false), Err(SdError::DirtyWorktree { .. }))
    // assert std::fs::read_to_string(root.join("a.txt")).unwrap() == "dirty"
}
```

- [ ] **Step 2: Run tests to verify failure**

Run: `cargo test --lib core::diff core::repo`
Expected: FAIL

- [ ] **Step 3: Implement `src/core/diff.rs` and `src/core/repo.rs`**

Implement `diff_trees` (sorted two-pointer merge scan over `Tree.entries`) and `format_unified_diff` (using `diffy::create_patch`) in `diff.rs`. Implement `LocalRepo` in `repo.rs` including `checkout` safety check (verifying any file differing between current `HEAD` tree and target tree has no uncommitted worktree or staged edits before touching disk, returning `SdError::DirtyWorktree`) and BFS `find_lca` over commit parent links.

- [ ] **Step 4: Run tests to verify pass**

Run: `cargo test --lib core::diff core::repo`
Expected: PASS

- [ ] **Step 5: Commit**

```bash
git add src/core/
git commit -m "feat(core): add LocalRepo, staging index, diff, branches, safe checkout, and LCA"
```

---

### Task 4: 3-Way Merge Engine (Text & Binary/Modify-Delete Conflicts)

**Files:**
- Create: `src/core/merge.rs`
- Modify: `src/core/mod.rs`, `src/core/repo.rs` (block `commit` if unresolved `.sd/merge_conflicts.json` remain; complete merge commit using `.sd/MERGE_HEAD` when resolved)

**Interfaces:**
- Consumes: `SdError`, `SdResult`, `object::*`, `ObjectStore`, `LocalRepo` (Tasks 1–3)
- Produces:
  - `src/core/merge.rs`:
    - `pub enum ConflictKind { Text, Binary, ModifyDelete }`
    - `pub struct MergeConflict { pub path: String, pub kind: ConflictKind, pub remote_copy_path: Option<String> }`
    - `pub enum MergeOutcome { FastForward(ObjectId), Clean(ObjectId), Conflicted(Vec<MergeConflict>) }`
    - `pub fn is_binary(bytes: &[u8]) -> bool`
    - `pub fn three_way_text_merge(base: &str, local: &str, remote: &str) -> (String, bool)` (returns `(merged_text, has_conflict)` with exact markers `<<<<<<< LOCAL`, `=======`, `>>>>>>> REMOTE`)
    - `pub fn merge_commit(repo: &LocalRepo, target_commit: &ObjectId, allow_unrelated: bool, author_override: Option<Author>) -> SdResult<MergeOutcome>`

- [ ] **Step 1: Write the failing unit tests in `src/core/merge.rs`**

```rust
#[test]
fn fast_forward_and_clean_three_way_text_merge() {
    // Test fast-forward when local == LCA, and non-overlapping edits on same file merge cleanly into 2-parent commit
}

#[test]
fn text_conflict_writes_standard_markers_and_blocks_commit_until_resolved() {
    // Overlapping edit on line 2 -> MergeOutcome::Conflicted
    // Working file contains "<<<<<<< LOCAL", "=======", ">>>>>>> REMOTE"
    // repo.commit(...) fails with SdError::MergeConflicts
    // After resolving file + repo.stage_paths(...) -> repo.commit("merge") creates 2-parent commit & clears MERGE_HEAD
}

#[test]
fn binary_and_modify_delete_conflicts_write_remote_conflict_sidecar() {
    // Binary conflict (contains 0x00) keeps local bytes at original path and writes <name>.remote-conflict
    // Modify/delete conflict writes .remote-conflict or keeps local + records in .sd/merge_conflicts.json
}
```

- [ ] **Step 2: Run tests to verify failure**

Run: `cargo test --lib core::merge`
Expected: FAIL

- [ ] **Step 3: Implement `src/core/merge.rs` and conflict guards in `src/core/repo.rs`**

Implement `is_binary` (null byte or invalid UTF-8), `three_way_text_merge` (using `diffy::merge` and formatting any conflict hunks with `<<<<<<< LOCAL`, `=======`, `>>>>>>> REMOTE`), and `merge_commit` (checking dirty worktree against touched paths, handling fast-forward, unrelated-histories guard unless `allow_unrelated`, persisting `.sd/MERGE_HEAD` + `.sd/merge_conflicts.json` on conflicts). Update `LocalRepo::stage_paths` to clear a resolved path from `merge_conflicts.json`, and `LocalRepo::commit` to reject while `merge_conflicts.json` is non-empty and automatically attach `MERGE_HEAD` as second parent when resolved.

- [ ] **Step 4: Run tests to verify pass**

Run: `cargo test --lib core::merge core::repo`
Expected: PASS

- [ ] **Step 5: Commit**

```bash
git add src/core/
git commit -m "feat(core): add 3-way text/binary merge engine and conflict lifecycle"
```

---

### Task 5: `DriveClient` Trait, Google Workspace Pointer Logic & `MockDriveClient`

**Files:**
- Create: `src/drive/mod.rs`, `src/drive/types.rs`, `src/drive/client.rs`, `src/drive/mock.rs`, `src/sync/mod.rs`, `src/sync/gdoc.rs`
- Modify: `src/lib.rs`

**Interfaces:**
- Consumes: `SdError`, `SdResult`, `ObjectId` (Tasks 1–2)
- Produces:
  - `src/drive/types.rs`:
    - `pub const GOOGLE_APPS_MIME_PREFIX: &str = "application/vnd.google-apps.";`
    - `pub const FOLDER_MIME: &str = "application/vnd.google-apps.folder";`
    - `pub enum DriveRole { Editor, Viewer }`
    - `pub enum GdocMode { Pointer, Ignore }` (serializes `"pointer"` / `"ignore"`)
    - `pub struct DriveUser { pub display_name: String, pub email: String }`
    - `pub struct DriveFile { pub id: String, pub name: String, pub parents: Vec<String>, pub mime_type: String, pub md5_checksum: Option<String>, pub modified_time: String, pub created_time: String, pub size: u64, pub trashed: bool, pub web_view_link: Option<String>, pub last_modifying_user: Option<DriveUser> }`
    - `pub struct RepoMeta { pub repo_id: String, pub format_version: u32, pub default_branch: String, pub gdoc_mode: GdocMode, pub created_at: String }`
    - `pub struct RemoteRefs { pub heads: BTreeMap<String, ObjectId>, pub live_tree_commit: Option<ObjectId>, pub updated_at: String, pub updated_by: String }`
    - `pub struct PackIndexEntry { pub pack_id: String, pub file_id: String, pub created_at: String, pub commits: Vec<ObjectId> }`
    - `pub struct PackIndex { pub packs: Vec<PackIndexEntry> }`
    - `pub struct RemoteLock { pub lock_id: String, pub owner: String, pub acquired_at: String, pub expires_at: String, pub operation: String, pub in_progress_target_commit: Option<ObjectId> }`
  - `src/drive/client.rs`:
    - `#[async_trait] pub trait DriveClient: Send + Sync` with methods:
      `current_user(&self) -> SdResult<DriveUser>`,
      `get_role(&self, folder_id: &str) -> SdResult<DriveRole>`,
      `list_root_and_shared_folders(&self) -> SdResult<Vec<DriveFile>>`,
      `find_children(&self, parent_id: &str, name_filter: Option<&str>) -> SdResult<Vec<DriveFile>>`,
      `list_subtree(&self, root_folder_id: &str) -> SdResult<Vec<DriveFile>>`,
      `get_file_meta(&self, file_id: &str) -> SdResult<DriveFile>`,
      `download_bytes(&self, file_id: &str) -> SdResult<Vec<u8>>`,
      `create_folder(&self, parent_id: &str, name: &str) -> SdResult<DriveFile>`,
      `create_file(&self, parent_id: &str, name: &str, mime_type: &str, content: &[u8]) -> SdResult<DriveFile>`,
      `update_file_content(&self, file_id: &str, content: &[u8], mime_type: &str) -> SdResult<DriveFile>`,
      `move_or_rename(&self, file_id: &str, new_name: Option<&str>, add_parent: Option<&str>, remove_parent: Option<&str>) -> SdResult<DriveFile>`,
      `trash_file(&self, file_id: &str) -> SdResult<()>`,
      `delete_file_permanent(&self, file_id: &str) -> SdResult<()>` *(strictly for `.sd/lock.json` cleanup)*
  - `src/drive/mock.rs`: `pub struct MockDriveClient` with `new(user: DriveUser)`, `clone_as(&self, user: DriveUser, role: DriveRole) -> Self`, `set_role`, `simulate_web_upload`, `simulate_web_edit`, `simulate_web_delete`, `simulate_duplicate_file`, `simulate_raw_create_lock`, `fail_after_n_writes(Option<usize>)`, `write_count() -> usize`.
  - `src/sync/gdoc.rs`:
    - `pub struct GdocPointer { pub file_id: String, pub name: String, pub mime_type: String, pub web_view_link: Option<String>, pub modified_time: String, pub version: u32 }`
    - `pub fn is_native_google_workspace(mime_type: &str) -> bool` (true when starting with `application/vnd.google-apps.` and != folder)
    - `pub fn pointer_filename(drive_name: &str) -> String` (`format!("{drive_name}.gdoc.json")`)
    - `pub fn to_pointer_bytes(file: &DriveFile) -> SdResult<Vec<u8>>`
    - `pub fn parse_pointer_bytes(bytes: &[u8]) -> SdResult<GdocPointer>`

- [ ] **Step 1: Write the failing unit tests in `src/drive/mock.rs` and `src/sync/gdoc.rs`**

```rust
#[tokio::test]
async fn mock_drive_preserves_file_id_on_update_tracks_duplicates_and_enforces_viewer_role() {
    // create_file -> update_file_content keeps identical file.id & updates md5_checksum
    // simulate_duplicate_file -> find_children returns both DriveFiles
    // trash_file hides from find_children/list_subtree; viewer clone_as rejects create/update/trash with PermissionDenied
}

#[test] // Review Focus #3 prep
fn gdoc_pointer_canonical_roundtrip_and_mime_detection() {
    assert!(is_native_google_workspace("application/vnd.google-apps.document"));
    assert!(!is_native_google_workspace("application/vnd.google-apps.folder"));
    assert_eq!(pointer_filename("Spec"), "Spec.gdoc.json");
    // to_pointer_bytes -> parse_pointer_bytes roundtrip preserves file_id and web_view_link
}
```

- [ ] **Step 2: Run tests to verify failure**

Run: `cargo test --lib drive:: sync::gdoc`
Expected: FAIL

- [ ] **Step 3: Implement `drive/{mod,types,client,mock}.rs` and `sync/{mod,gdoc}.rs`**

Implement `DriveClient`, all DTOs, `MockDriveClient` (using `Arc<Mutex<MockState>>` so `clone_as` shares one remote Drive across Alice/Bob/Carol), and `gdoc.rs` (canonical JSON formatting for `GdocPointer` so two clients generate identical pointer bytes).

- [ ] **Step 4: Run tests to verify pass**

Run: `cargo test --lib drive:: sync::gdoc`
Expected: PASS

- [ ] **Step 5: Commit**

```bash
git add src/lib.rs src/drive/ src/sync/
git commit -m "feat(drive): add DriveClient trait, DTOs, Google Doc pointer logic, and MockDriveClient"
```

---

### Task 6: Cooperative Locking, Interrupted-Push Detection & Deterministic `C_web` Drift Engine

**Files:**
- Create: `src/sync/lock.rs`, `src/sync/web_drift.rs`
- Modify: `src/sync/mod.rs`

**Interfaces:**
- Consumes: `SdError`, `SdResult`, `IgnoreMatcher`, `validate_platform_path`, `detect_case_collisions`, `object::*`, `DriveClient`, `drive::types::*`, `sync::gdoc::*` (Tasks 1–2, 5)
- Produces:
  - `src/sync/lock.rs`:
    - `pub const LOCK_TTL_SECS: i64 = 300;`
    - `pub struct LockGuard` with `acquire(client: &dyn DriveClient, sd_folder_id: &str, operation: &str, now: chrono::DateTime<chrono::Utc>) -> SdResult<Self>`, `set_in_progress_target(&mut self, client: &dyn DriveClient, commit: &ObjectId, now: chrono::DateTime<chrono::Utc>) -> SdResult<()>`, `heartbeat(&mut self, client: &dyn DriveClient, now: chrono::DateTime<chrono::Utc>) -> SdResult<()>`, `release(self, client: &dyn DriveClient) -> SdResult<()>`, `inspect_lock(client: &dyn DriveClient, sd_folder_id: &str, now: chrono::DateTime<chrono::Utc>) -> SdResult<Option<(DriveFile, RemoteLock, bool)>>`, `force_unlock(client: &dyn DriveClient, sd_folder_id: &str) -> SdResult<usize>`
  - `src/sync/web_drift.rs`:
    - `pub struct ScannedEntry { pub path: String, pub drive_file: DriveFile, pub is_gdoc_pointer: bool, pub expected_md5: Option<String>, pub pointer_bytes: Option<Vec<u8>> }`
    - `pub struct DriveScanResult { pub entries: BTreeMap<String, ScannedEntry>, pub parent_folder_mtime: String }`
    - `pub struct WebDriftReport { pub web_commit: Commit, pub web_commit_id: ObjectId, pub new_tree: Tree, pub new_tree_id: ObjectId, pub downloaded_blobs: Vec<(ObjectId, Vec<u8>)>, pub added: Vec<String>, pub modified: Vec<String>, pub deleted: Vec<String>, pub scanned_entries: BTreeMap<String, ScannedEntry> }`
    - `pub async fn scan_live_tree(client: &dyn DriveClient, repo_folder_id: &str, ignore: &IgnoreMatcher, gdoc_mode: GdocMode) -> SdResult<DriveScanResult>`
    - `pub async fn detect_and_build_web_commit(client: &dyn DriveClient, repo_folder_id: &str, base_commit: Option<&ObjectId>, base_tree: Option<&Tree>, refs_updated_at: &str, ignore: &IgnoreMatcher, gdoc_mode: GdocMode) -> SdResult<Option<WebDriftReport>>`

- [ ] **Step 1: Write the failing tests in `src/sync/lock.rs` and `src/sync/web_drift.rs`**

```rust
#[tokio::test] // Review Focus #2
async fn lock_race_tie_breaker_picks_single_winner_and_loser_cleans_up() {
    // Pre-insert two lock.json files with distinct (created_time, id) or run concurrent acquire
    // Assert deterministic winner succeeds and loser deletes only its own file_id and returns Err(SdError::LockHeld { .. })
}

#[tokio::test]
async fn expired_lock_with_in_progress_target_reports_interrupted_push() {
    // Expired lock with in_progress_target_commit = Some(c2) -> inspect_lock / acquire returns InterruptedPush
}

#[tokio::test] // Review Focus #1 & #4
async fn deterministic_web_commit_for_delete_only_edit_and_invalid_path_rejection() {
    // Delete-only web edit (no modified file) -> Alice and Bob get identical C_web ObjectId using parent mtime / refs.updated_at
    // Duplicate Drive filenames -> Err(SdError::DuplicateDriveFiles { .. })
    // Windows-illegal filename "bad:name?.txt" or case collision "A.txt"/"a.txt" -> Err(SdError::InvalidPath / PathCollision)
}
```

- [ ] **Step 2: Run tests to verify failure**

Run: `cargo test --lib sync::lock sync::web_drift`
Expected: FAIL

- [ ] **Step 3: Implement `src/sync/lock.rs` and `src/sync/web_drift.rs`**

In `lock.rs`, `acquire` checks existing `lock.json` entries (rejecting active locks with `LockHeld`, or any expired lock carrying `in_progress_target_commit` with `InterruptedPush`, and auto-deleting expired clean locks), creates `lock.json`, then immediately re-lists `.sd/lock.json` entries and breaks ties by `(created_time, file_id)` (loser calls `delete_file_permanent` on its own `file_id` and returns `LockHeld`). In `web_drift.rs`, `scan_live_tree` checks duplicates, Windows-illegal paths, case collisions, and `gdoc_mode`; `detect_and_build_web_commit` compares scanned entries against `base_tree`, downloads only added/modified files (bounded concurrency 4–6), builds canonical `T_web` and deterministic `C_web` (`sync(drive-web): +A ~M -D (...)`).

- [ ] **Step 4: Run tests to verify pass**

Run: `cargo test --lib sync::lock sync::web_drift`
Expected: PASS

- [ ] **Step 5: Commit**

```bash
git add src/sync/
git commit -m "feat(sync): add cooperative lock with race tie-breaker and deterministic C_web drift builder"
```

---

### Task 7: Two-Way Sync — `fetch`, `pull` & `push` (With Live-Tree Sync & `--resume`)

**Files:**
- Create: `src/sync/fetch_pull.rs`, `src/sync/push.rs`
- Modify: `src/sync/mod.rs`

**Interfaces:**
- Consumes: `LocalRepo`, `merge_commit`, `MergeOutcome`, `DriveClient`, `drive::types::*`, `LockGuard`, `detect_and_build_web_commit`, `scan_live_tree`, `is_native_google_workspace` (Tasks 3–6)
- Produces:
  - `src/sync/fetch_pull.rs`:
    - `pub struct FetchResult { pub refs: RemoteRefs, pub fetched_packs: Vec<String>, pub web_drift: Option<ObjectId>, pub wrote_web_commit_to_drive: bool }`
    - `pub struct RemoteStatusSummary { pub ahead_local: usize, pub behind_remote: usize, pub web_added: Vec<String>, pub web_modified: Vec<String>, pub web_deleted: Vec<String>, pub active_lock: Option<RemoteLock> }`
    - `pub enum PullOutcome { UpToDate, FastForward(ObjectId), Merged(ObjectId), Conflicted(Vec<crate::core::merge::MergeConflict>) }`
    - `pub struct PullResult { pub fetch: FetchResult, pub outcome: PullOutcome }`
    - `pub async fn remote_status(repo: &LocalRepo, client: &dyn DriveClient) -> SdResult<RemoteStatusSummary>` *(read-only: inspects `refs.json`, `lock.json`, and live-tree metadata without downloading blobs or writing `.sd/`)*
    - `pub async fn fetch(repo: &LocalRepo, client: &dyn DriveClient) -> SdResult<FetchResult>`
    - `pub async fn pull(repo: &LocalRepo, client: &dyn DriveClient, allow_unrelated: bool) -> SdResult<PullResult>`
  - `src/sync/push.rs`:
    - `pub struct PushResult { pub branch: String, pub commit: ObjectId, pub pack_id: Option<String>, pub live_files_updated: usize, pub live_files_created: usize, pub live_files_moved: usize, pub live_files_trashed: usize }`
    - `pub async fn push(repo: &LocalRepo, client: &dyn DriveClient, resume: bool) -> SdResult<PushResult>`

- [ ] **Step 1: Write the failing tests in `src/sync/fetch_pull.rs` and `src/sync/push.rs`**

```rust
#[tokio::test] // Review Focus #3 & #5
async fn push_main_updates_in_place_trashes_deletes_and_never_overwrites_native_gdocs() {
    // Initial push creates files on MockDrive; native Google Doc present & pulled as .gdoc.json
    // Second push modifies a.txt (verifies same file_id preserved), deletes b.txt (verifies trashed=true),
    // and leaves native Google Doc untouched; deleting foo.gdoc.json locally trashes the native Google Doc.
}

#[tokio::test]
async fn interrupted_push_recovery_via_resume() {
    // fail_after_n_writes triggers mid-push failure after lock sets in_progress_target_commit
    // fetch returns Err(SdError::InterruptedPush { .. })
    // push(&repo, &client, true) completes live-tree sync and clears lock.json
}

#[tokio::test]
async fn pull_on_feature_branch_reconciles_remote_main_without_merging_main_into_feature() {
    // Checked out on feat/auth; Carol edits README.md on Drive Web
    // pull updates remotes/drive/main with C_web, merges only remotes/drive/feat/auth, leaves refs/heads/main untouched
}

#[tokio::test]
async fn viewer_pull_synthesizes_identical_web_commit_locally_without_drive_writes() {
    // Viewer role pull produces same ObjectId C_web as Editor role without calling Drive write APIs
}
```

- [ ] **Step 2: Run tests to verify failure**

Run: `cargo test --lib sync::fetch_pull sync::push`
Expected: FAIL

- [ ] **Step 3: Implement `src/sync/fetch_pull.rs` and `src/sync/push.rs`**

In `fetch_pull.rs`: `remote_status` performs a read-only check comparing local tracking refs, `refs.json`, `inspect_lock`, and `scan_live_tree` metadata against `live_tree_commit` without writing to Drive or downloading blobs. `fetch` checks `inspect_lock` for `InterruptedPush`, downloads missing `.sdpack`s from `packs/index.json`, updates `refs/remotes/drive/*`, runs `detect_and_build_web_commit` using `gdoc_mode` from `.sd/repo.json`; if drift exists, persists blobs/tree/commit locally and, if `get_role == Editor`, acquires `LockGuard`, verifies `live_tree_commit` unchanged, uploads delta `.sdpack`, advances `refs.json` (`heads[default_branch]` & `live_tree_commit`), and releases lock. `pull` runs `fetch`, then merges `refs/remotes/drive/<current_branch>` into `<current_branch>` via `merge_commit`.
In `push.rs`: handles non-default branches (pack + `refs.json` only) and `default_branch` (`main`: verify no remote divergence and no unpulled web drift, upload `.sdpack`, record `in_progress_target_commit` in `LockGuard`, apply live-tree diff with bounded concurrency 4–6 using `update_file_content` by `file_id`, `move_or_rename` for renames/moves detected via matching `blob`/hash or `drive_state`, `create_file` for new files, `trash_file` for deletes, skip writing bytes to native Google Docs, update `refs.json`, release lock, update `drive_state.json`). When `resume = true`, validate lock ownership/expired `in_progress_target_commit` and finish remaining live-tree mutations toward that target commit.

- [ ] **Step 4: Run tests to verify pass**

Run: `cargo test --lib sync::fetch_pull sync::push`
Expected: PASS

- [ ] **Step 5: Commit**

```bash
git add src/sync/
git commit -m "feat(sync): implement two-way fetch, pull, push with live-tree sync and crash recovery"
```

---

### Task 8: Repo Lifecycle — `init --remote`, `remote link`, `clone`, `repos`, `unlock`, `doctor`

**Files:**
- Create: `src/sync/lifecycle.rs`
- Modify: `src/sync/mod.rs`

**Interfaces:**
- Consumes: `LocalRepo`, `DriveClient`, `drive::types::*`, `LockGuard`, `fetch`, `detect_and_build_web_commit`, `scan_live_tree` (Tasks 3, 5–7)
- Produces:
  - `src/sync/lifecycle.rs`:
    - `pub enum DriveTarget { FolderId(String), Name(String) }`
    - `pub struct RemoteRepoSummary { pub name: String, pub folder_id: String, pub repo_id: String, pub shared: bool }`
    - `pub struct DoctorReport { pub ok: bool, pub issues: Vec<String>, pub notes: Vec<String> }`
    - `pub fn parse_drive_target(input: &str) -> DriveTarget`
    - `pub async fn list_remote_repos(client: &dyn DriveClient) -> SdResult<Vec<RemoteRepoSummary>>`
    - `pub async fn init_remote(repo: &LocalRepo, client: &dyn DriveClient, folder_name: &str) -> SdResult<String>`
    - `pub async fn link_remote(repo: &LocalRepo, client: &dyn DriveClient, target: &str) -> SdResult<String>`
    - `pub async fn clone_repo(client: &dyn DriveClient, target: &str, dest_dir: &Path) -> SdResult<LocalRepo>`
    - `pub async fn unlock_remote(repo: &LocalRepo, client: &dyn DriveClient, force: bool) -> SdResult<usize>`
    - `pub async fn run_doctor(repo: &LocalRepo, client: Option<&dyn DriveClient>, recover: bool) -> SdResult<DoctorReport>`

- [ ] **Step 1: Write the failing tests in `src/sync/lifecycle.rs`**

```rust
#[tokio::test]
async fn list_repos_finds_root_and_shared_repos_and_clone_works_by_url_id_or_name() {
    // Assert list_remote_repos returns both My Drive root repo and sharedWithMe repo, skips plain folders
    // Assert parse_drive_target parses "https://drive.google.com/drive/folders/abc123?usp=sharing" -> FolderId("abc123")
    // Assert clone_repo materializes full working tree and commit history
}

#[tokio::test]
async fn link_remote_handles_empty_existing_sd_and_non_empty_drive_folder_safely() {
    // Case 1: Empty Drive folder -> creates .sd/repo.json & refs.json
    // Case 2: Drive folder already has .sd/ -> links without overwriting
    // Case 3: Non-empty Drive folder without .sd/ -> creates initial drive-web baseline commit without deleting Drive files;
    //         empty local repo fast-forwards; local repo with commits keeps unrelated histories until pull --allow-unrelated-histories
}
```

- [ ] **Step 2: Run tests to verify failure**

Run: `cargo test --lib sync::lifecycle`
Expected: FAIL

- [ ] **Step 3: Implement `src/sync/lifecycle.rs`**

Implement `parse_drive_target` (extracting folder ID from Google Drive URLs or raw Drive IDs vs repo name lookup), `list_remote_repos` (scanning `'root'` and `sharedWithMe` folders for `.sd/repo.json`), `init_remote`, `link_remote` (all 3 cases cleanly), `clone_repo`, `unlock_remote`, and `run_doctor` (local object integrity check + Drive duplicate filenames / interrupted push check + optional `--recover` delegating to `push(..., true)`).

- [ ] **Step 4: Run tests to verify pass**

Run: `cargo test --lib sync::lifecycle`
Expected: PASS

- [ ] **Step 5: Commit**

```bash
git add src/sync/
git commit -m "feat(sync): add remote lifecycle commands (init --remote, link, clone, repos, unlock, doctor)"
```

---

### Task 9: OAuth 2.0 Authentication & Google Drive API v3 HTTP Client

**Files:**
- Create: `src/auth/mod.rs`, `src/auth/token_store.rs`, `src/auth/oauth.rs`, `src/drive/http.rs`, `tests/live_drive_e2e.rs`
- Modify: `src/lib.rs`, `src/drive/mod.rs`

**Interfaces:**
- Consumes: `SdError`, `SdResult`, `DriveClient`, `drive::types::*` (Tasks 1, 5)
- Produces:
  - `src/auth/token_store.rs`:
    - `pub struct OAuthClientConfig { pub client_id: String, pub client_secret: String }`
    - `pub struct StoredTokens { pub access_token: String, pub refresh_token: Option<String>, pub expires_at: String, pub account_email: Option<String> }`
    - `pub trait TokenStore: Send + Sync { fn load_client_config(&self) -> SdResult<Option<OAuthClientConfig>>; fn save_client_config(&self, cfg: &OAuthClientConfig) -> SdResult<()>; fn load_tokens(&self) -> SdResult<Option<StoredTokens>>; fn save_tokens(&self, tokens: &StoredTokens) -> SdResult<()>; fn clear_tokens(&self) -> SdResult<()>; }`
    - `pub struct FileTokenStore` (uses `%APPDATA%\sourcedriver` / `$XDG_CONFIG_HOME/sourcedriver`, chmod `0600` on Unix) & `pub struct KeyringTokenStore` (OS keyring with automatic `FileTokenStore` fallback)
  - `src/auth/oauth.rs`:
    - `pub const DRIVE_SCOPE: &str = "https://www.googleapis.com/auth/drive";`
    - `pub struct OAuthFlow` with `build_pkce_auth_url(...) -> (String, String, String)`, `exchange_code(...)`, `login_loopback(&self, store: &dyn TokenStore) -> SdResult<StoredTokens>`, `valid_access_token(&self, store: &dyn TokenStore) -> SdResult<String>`
  - `src/drive/http.rs`:
    - `pub struct HttpDriveClient` with `new(access_token: String) -> Self`, `with_base_urls(api_base: String, upload_base: String, access_token: String) -> Self`, `const RESUMABLE_THRESHOLD_BYTES: usize = 5 * 1024 * 1024;`, implementing `DriveClient` (bounded concurrency via `tokio::sync::Semaphore::new(5)`, exponential backoff + jitter on HTTP `429`/`403` rateLimitExceeded, resumable upload for payloads > 5 MB, multipart upload for <= 5 MB, `trashed: true` soft delete).

- [ ] **Step 1: Write the failing unit & mock-HTTP tests in `src/auth/` and `src/drive/http.rs`**

```rust
#[test]
fn file_token_store_and_pkce_url_use_full_drive_scope() {
    // Assert FileTokenStore saves/loads client config + tokens
    // Assert build_pkce_auth_url includes scope=https://www.googleapis.com/auth/drive and code_challenge_method=S256
}

#[tokio::test]
async fn http_drive_client_retries_429_uses_resumable_over_5mb_and_patches_trashed() {
    // Local tokio::net::TcpListener returning:
    // 1) 429 then 200 on GET file meta -> succeeds after retry
    // 2) PATCH /drive/v3/files/{id} body contains {"trashed":true}
    // 3) POST /upload/drive/v3/files?uploadType=resumable for 6 MB payload -> PUT chunks -> 200 DriveFile
}
```

- [ ] **Step 2: Run tests to verify failure**

Run: `cargo test --lib auth:: drive::http`
Expected: FAIL

- [ ] **Step 3: Implement `src/auth/*`, `src/drive/http.rs`, and `tests/live_drive_e2e.rs`**

Implement `FileTokenStore`, `KeyringTokenStore`, `OAuthFlow` (respecting `SOURCEDRIVER_CLIENT_ID` / `SOURCEDRIVER_CLIENT_SECRET` env overrides and Desktop loopback TCP listener), `HttpDriveClient` (`DriveClient` impl with retry/backoff, resumable upload chunking, and pagination via `nextPageToken`), and an opt-in `#[ignore]` smoke test in `tests/live_drive_e2e.rs` gated by `SOURCEDRIVER_E2E_FOLDER_ID`.

- [ ] **Step 4: Run tests to verify pass**

Run: `cargo test --lib auth:: drive::http`
Expected: PASS

- [ ] **Step 5: Commit**

```bash
git add src/lib.rs src/auth/ src/drive/ tests/live_drive_e2e.rs
git commit -m "feat(auth,drive): add OAuth2 PKCE loopback auth and Google Drive v3 HTTP client"
```

---

### Task 10: CLI Command Wiring (`sd`) & Full Integration Test Suites

**Files:**
- Create: `src/cli/mod.rs`, `src/cli/local_cmds.rs`, `src/cli/remote_cmds.rs`, `tests/local_vcs.rs`, `tests/drive_sync.rs`
- Modify: `src/lib.rs`, `src/main.rs`

**Interfaces:**
- Consumes: All `core::*`, `drive::*`, `sync::*` (including `remote_status` for `sd status --remote`), `auth::*` interfaces (Tasks 1–9)
- Produces:
  - `src/cli/mod.rs`: `pub async fn run() -> SdResult<()>` parsing every subcommand from spec Section 5.9:
    `auth (setup | login | logout | status)`, `repos`, `init [name] [--remote]`, `remote link <target>`, `clone <target> [dir]`, `status [--remote]`, `add <paths...>`, `rm <paths...> [--cached]`, `diff [--staged]`, `commit -m <msg>`, `log [--oneline] [-n <N>]`, `branch [name] [-d <name>]`, `checkout [-b] <target>`, `merge <branch> [--allow-unrelated-histories]`, `fetch`, `pull [--allow-unrelated-histories]`, `push [--resume]`, `unlock [--force]`, `doctor [--recover]`.

- [ ] **Step 1: Write the failing integration tests in `tests/local_vcs.rs` and `tests/drive_sync.rs`**

```rust
// tests/local_vcs.rs (runs compiled `sd` binary via assert_cmd)
#[test]
fn cli_local_init_add_commit_branch_checkout_merge_log_diff() {
    // Execute `sd init`, `sd add .`, `sd commit -m "init"`, `sd branch feat`, `sd checkout feat`,
    // `sd status`, `sd diff`, `sd merge feat`, `sd log --oneline` and assert exit codes and output.
}

// tests/drive_sync.rs (multi-client Alice/Bob/Carol over MockDriveClient)
#[tokio::test]
async fn end_to_end_team_collaboration_with_web_edits_conflicts_and_gdocs() {
    // Alice init_remote + pushes main; Bob clones; Carol uploads doc.txt & creates Google Doc on Drive Web;
    // Alice pulls (writes C_web to Drive) -> Bob pulls (fast-forwards same C_web) ->
    // Both edit same file -> 3-way merge conflict markers -> resolve & push.
}
```

- [ ] **Step 2: Run integration tests to verify failure**

Run: `cargo test --tests`
Expected: FAIL (CLI subcommands not wired).

- [ ] **Step 3: Implement `src/cli/*` and `src/main.rs`**

Wire all `clap` subcommands and human-readable output (including `[drive-web]` tag in `sd log`, remote drift summary in `sd status --remote`, and concise actionable error formatting in `main.rs` returning exit code `1` on `SdError`).

- [ ] **Step 4: Run complete test suite and binary check**

Run: `cargo test && cargo run -- --help`
Expected: All unit tests and integration tests (`tests/local_vcs.rs`, `tests/drive_sync.rs`) PASS (`tests/live_drive_e2e.rs` cleanly skipped as `ignored`); `sd --help` lists all subcommands from spec Section 5.9.

- [ ] **Step 5: Commit**

```bash
git add src/ tests/
git commit -m "feat(cli): wire all sd commands and add local + multi-client Drive sync integration tests"
```
