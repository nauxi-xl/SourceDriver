# Everyday Lean `sd` Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Remove dead local/remote state (`.sd/index.json`, `.sd/drive_state.json`), eliminate redundant disk and Google Drive scans, and add everyday CLI commands (`restore`, `merge --abort`, `show`, `diff [rev]`, `config`, short commit hashes, auto Google author, `publish -a`, lightweight `stderr` progress).

**Architecture:** Refactor `src/core/` into a pure no-staging working-tree model comparing `HEAD` tree directly against disk (with `merge_conflicts.json` tracking active conflicts), cut redundant Drive live-tree scans via `fetch_packs_and_refs` + lock-scoped scan reuse + `.sd` pruning in `list_subtree`, and wire the new CLI ergonomics and task-local `stderr` progress feedback cleanly on top.

**Tech Stack:** Rust (edition 2021), `clap`, `tokio`, `futures-util`, `reqwest`, `serde`/`serde_json`, `diffy`, `ignore`, `zstd`, `tar`, `assert_cmd`, `tempfile`.

**Spec:** [2026-12-09-everyday-lean-sd-design.md](../specs/2026-12-09-everyday-lean-sd-design.md)

## Global Constraints

- Keep existing workflow (`draft + publish + branch/merge`) and keep `sd rm`.
- Maintain 100% compatibility with existing Google Drive `.sd/` layout (`format_version: 1`, `repo.json`, `refs.json`, `lock.json`, `packs/`).
- Existing local repos containing stale `.sd/index.json` or `.sd/drive_state.json` must open and run without manual migration.
- No new external crate dependencies added to `Cargo.toml`.
- Cross-platform (Windows + Linux/macOS): preserve platform path validation and case-insensitive collision detection.
- Keep Drive API concurrency caps (`MAX_CONCURRENT_REQUESTS = 5`, `SYNC_CONCURRENCY = 4`, `DOWNLOAD_CONCURRENCY = 4`).
- Never print progress messages to `stdout`; all progress output goes strictly to `stderr`.
- Never allow `sd publish` to silently overwrite uncommitted Drive Web edits.

## Review Focus

1. **Tracked file newly matched by `.sdignore` (Task 1):** A file committed in `HEAD` that later matches `.sdignore` must stay tracked in both `status()` and `commit_all()`/`amend()` until removed on disk or via `sd rm`, while untracked ignored files remain excluded.
2. **Ambiguous short hash prefix and hex-named local branch (Task 2):** A 4+ char hex prefix matching multiple commits must fail listing the ambiguous 12-char IDs; a local branch named like hex (e.g. `deadbeef`) must take precedence over commit lookup on `sd checkout` and attach `HeadState::Branch`.
3. **`sd merge --abort` with pre-existing unrelated dirty edits and untracked file at a locally-deleted `ModifyDelete` path (Task 3):** Aborting a conflicted merge must undo only merge-touched paths and delete `WriteExisting` + `.remote-conflict` sidecars without destroying unrelated uncommitted edits or permitted untracked files.
4. **`sd publish` scan count and Drive Web drift guard (Task 5):** Publishing on `main` must invoke `list_subtree` at most once (excluding `.sd/`) and fail with `SdError::WebDriftExists` (clearing `PUBLISH_PENDING`) when Drive Web edits exist; publishing on a feature branch must invoke `list_subtree` 0 times.
5. **`sd publish -a -m <title>` failure safety (Task 6):** When working tree has uncommitted edits and remote rejects (`DivergedRemote` / `WebDriftExists`), the auto-created local draft must remain safely committed; when merge conflicts are unresolved, `publish -a` must fail before creating any commit.

---

### Task 1: Clean-Slate No-Staging Local Core

**Files:**
- Modify: `src/core/repo.rs`
- Modify: `src/core/draft.rs`
- Modify: `src/core/merge.rs`
- Modify: `src/cli/local_cmds.rs`
- Modify: `src/sync/test_support.rs`
- Modify: `src/sync/push.rs` (test callers only)
- Modify: `tests/drive_sync.rs` (test helper callers only)

**Interfaces:**
- Consumes: `ObjectStore`, `Tree`, `TreeEntry`, `IgnoreMatcher`, `WorktreeChanges` (`src/core/draft.rs`)
- Produces:
  - `pub struct WorktreeStatus { pub branch: Option<String>, pub head_commit: Option<ObjectId>, pub changes: WorktreeChanges, pub conflicts: Vec<String>, pub in_merge: bool }` in `src/core/repo.rs`
  - `LocalRepo::status(&self) -> SdResult<WorktreeStatus>`
  - `LocalRepo::snapshot_worktree(&self) -> SdResult<Tree>`
  - `LocalRepo::resolve_conflicts(&self, paths: &[&Path]) -> SdResult<()>`
  - `LocalRepo::remove_paths(&self, paths: &[&Path]) -> SdResult<()>`
  - `pub(crate) fn is_path_dirty_for_transition(&self, path: &str, base_opt: Option<&TreeEntry>, will_write_to_disk: bool, deleted_paths: &HashSet<&str>) -> SdResult<bool>`
  - Removed symbols: `Index`, `IndexEntry`, `StatusReport`, `load_index`, `save_index`, `stage_paths`, `diff_worktree`, `diff_staged`

- [ ] **Step 1: Write failing tests for no-staging core behavior and Review Focus #1**

Add tests in `src/core/repo.rs` (`mod tests`):
- `status_single_pass_and_stale_index_ignored`: initializes repo, writes a stale `.sd/index.json` containing garbage/extra entry, creates/edits/deletes files, verifies `LocalRepo::init` does NOT create `.sd/index.json`, `repo.status()` reports exact `WorktreeStatus { changes: WorktreeChanges { added, modified, deleted }, in_merge: false, .. }` ignoring stale `index.json`.
- `tracked_file_newly_ignored_stays_tracked_in_status_and_commit_all` *(Review Focus #1)*: commits `keep.log` and `sub/nested.log`, writes `.sdignore` containing `*.log\n`, modifies both tracked `.log` files, writes untracked `ignored.log`, verifies `repo.status().changes.modified` contains both tracked `.log` files and `added` excludes `ignored.log`, then runs `repo.commit_all("update")` and asserts both tracked `.log` blobs updated in the new commit tree while `ignored.log` is absent.
- `resolve_conflicts_clears_matching_and_errors_on_unknown`: creates conflicted merge, verifies `repo.resolve_conflicts(&[Path::new("nonexistent.txt")])` errors, verifies `repo.resolve_conflicts(&[Path::new("f.txt")])` clears only `f.txt` from `merge_conflicts.json` without deleting any `.remote-conflict` sidecar, and `status().in_merge` stays `true` until `commit_all`.

- [ ] **Step 2: Run tests to verify they fail**

Run: `cargo test --offline status_single_pass_and_stale_index_ignored`
Expected: FAIL (compile error: `resolve_conflicts` / `WorktreeStatus` not defined yet).

- [ ] **Step 3: Refactor `src/core/repo.rs`, `src/core/draft.rs`, `src/core/merge.rs`, `src/cli/local_cmds.rs`**

1. In `src/core/repo.rs`:
   - Remove `Index`, `IndexEntry`, `StatusReport`, `load_index`, `save_index`, `stage_paths`, `diff_worktree`, `diff_staged`, and the `save_index(&Index::default())` call in `LocalRepo::init()`.
   - Add `WorktreeStatus` and implement single-pass `LocalRepo::status(&self) -> SdResult<WorktreeStatus>`: load `HEAD` tree + `IgnoreMatcher`, scan working tree once; for each `HEAD` entry check `!disk_path.is_file()` → `deleted`, else check `fs::metadata(&disk_path)?.len() != entry.size || is_file_executable(&disk_path, entry.executable) != entry.executable` before falling back to reading bytes and checking `sha256_id(&bytes) != entry.blob` → `modified`; any scanned file not in `HEAD` tree → `added`; set `in_merge = self.read_merge_head()?.is_some() || !conflicts.is_empty()`.
   - Implement `LocalRepo::snapshot_worktree(&self) -> SdResult<Tree>`: scan working tree via `IgnoreMatcher`, union with existing on-disk paths from `HEAD` tree (preserving tracked-but-ignored files), validate platform paths and `detect_case_collisions`, write blobs via `store.write_blob`, return sorted `Tree`.
   - Implement `LocalRepo::resolve_conflicts(&self, paths: &[&Path]) -> SdResult<()>`: match file/dir prefix/`.` against `read_conflict_paths()`, error if any pathspec matches no unresolved conflict, call `clear_resolved_conflicts(&resolved)`.
   - Update `LocalRepo::remove_paths(&self, paths: &[&Path]) -> SdResult<()>` (drop unused `cached_only: bool`): reject `.`, match against on-disk files (excluding implicit `.sd`/`.git`), `HEAD` tree paths, and conflict paths; delete matched disk files + `prune_empty_parents`, clear matched conflicts, error if a pathspec matched nothing.
   - Update `is_path_dirty_for_transition` and `materialize_tree` to compare disk directly against `base_opt` (removing all `index` references).
   - Update `LocalRepo::commit` (or fold into `commit_all` in `draft.rs` keeping `commit_with_tree` internal if needed) so `commit_all` uses `snapshot_worktree()`.
2. In `src/core/draft.rs`:
   - `worktree_changes()` returns `self.status().map(|s| s.changes)`.
   - `commit_all`, `amend`, `uncommit` use `snapshot_worktree()` directly; remove `stage_all`, `index_tree_oid`, `index_from_tree`.
3. In `src/core/merge.rs`:
   - Remove `load_index`/`save_index`/`IndexEntry` usage from `ensure_worktree_clean_for_plan` and `apply_conflicted_merge`; pass `local_map.get(p).copied()` directly to `is_path_dirty_for_transition`.
4. In `src/cli/local_cmds.rs`:
   - `status()` calls `repo.status()?` once (uses `s.changes`, `s.conflicts`, and prints merge-ready prompt when `s.in_merge && s.conflicts.is_empty()`).
   - `resolve()` calls `open()?.resolve_conflicts(&as_refs(paths))`.
   - `rm()` calls `open()?.remove_paths(&as_refs(paths))`.
5. Update existing unit/integration tests in `src/core/repo.rs`, `src/core/merge.rs`, `src/sync/test_support.rs`, `src/sync/push.rs`, `tests/drive_sync.rs` to replace `stage_paths` + `commit` with `commit_all` and `resolve_conflicts`.

- [ ] **Step 4: Run full test suite to verify everything passes**

Run: `cargo test --offline`
Expected: PASS (all unit and integration tests pass).

- [ ] **Step 5: Commit**

```bash
git add src/core/repo.rs src/core/draft.rs src/core/merge.rs src/cli/local_cmds.rs src/sync/test_support.rs src/sync/push.rs tests/drive_sync.rs
git commit -m "refactor(core): remove staging index and make status single-pass"
```

---

### Task 2: Short Commit Hash & Revision Resolution

**Files:**
- Modify: `src/core/store.rs`
- Modify: `src/core/repo.rs`
- Test: `tests/local_vcs.rs`

**Interfaces:**
- Consumes: `ObjectStore`, `LocalRepo::read_ref`, `LocalRepo::resolve_head_commit`
- Produces:
  - `ObjectStore::resolve_commit_prefix(&self, prefix: &str) -> SdResult<ObjectId>`
  - `LocalRepo::resolve_revision(&self, spec: &str) -> SdResult<ObjectId>`
  - Updated `LocalRepo::checkout(&self, target: &str, create_branch: bool) -> SdResult<ObjectId>`

- [ ] **Step 1: Write failing tests for short hash prefix, ambiguity, and revision precedence (Review Focus #2)**

Add tests:
- In `src/core/store.rs`: `resolve_commit_prefix_handles_short_full_uppercase_short_reject_and_ambiguity` — tests 4-char, 7-char, uppercase hex, 64-char full match, `<4` char rejection, unknown prefix error, and synthetic 2-commit prefix collision returning an ambiguity error containing both 12-char prefixes.
- In `src/core/repo.rs`: `resolve_revision_and_checkout_precedence` *(Review Focus #2)* — tests `HEAD`, `refs/heads/<name>`, `refs/remotes/drive/main` (`drive/main`), short commit hash, and verifies a local branch literally named `deadbeef` wins over commit lookup on `checkout("deadbeef", false)` attaching `HeadState::Branch("deadbeef")`.
- In `tests/local_vcs.rs`: extend CLI test to run `sd log --oneline`, extract a 7-char commit hash, and run `sd checkout <7-char>` succeeding in detached HEAD.

- [ ] **Step 2: Run tests to verify they fail**

Run: `cargo test --offline resolve_commit_prefix`
Expected: FAIL (`resolve_commit_prefix` not defined).

- [ ] **Step 3: Implement `resolve_commit_prefix`, `resolve_revision`, and update `checkout`**

- `ObjectStore::resolve_commit_prefix(&self, prefix: &str) -> SdResult<ObjectId>`: lowercase input, validate `4 <= len <= 64` and all hex digits (`0-9a-f`); if `len == 64` verify commit file exists and return `ObjectId::parse(&lower)`; else scan `<objects_dir>/commits/<lower[0..2]>/` for filenames starting with `&lower[2..]`, collect matching full 64-char `ObjectId`s sorted: 0 → not-found error, 1 → `Ok(oid)`, >1 → error listing `&id.as_str()[..12]` joined by `, `.
- `LocalRepo::resolve_revision(&self, spec: &str) -> SdResult<ObjectId>`: check `"HEAD"` → `resolve_head_commit()`, else `read_ref(&format!("refs/heads/{spec}"))` (only when valid ref path), else `read_ref(&format!("refs/remotes/{spec}"))`, else `store.resolve_commit_prefix(spec)`.
- In `LocalRepo::checkout`: check `refs/heads/{target}` first (`HeadState::Branch`), else `self.resolve_revision(target)` (`HeadState::Detached`).

- [ ] **Step 4: Run tests to verify they pass**

Run: `cargo test --offline`
Expected: PASS.

- [ ] **Step 5: Commit**

```bash
git add src/core/store.rs src/core/repo.rs tests/local_vcs.rs
git commit -m "feat(core): add short commit hash and revision resolution"
```

---

### Task 3: `sd restore` and `sd merge --abort`

**Files:**
- Modify: `src/core/repo.rs`
- Modify: `src/core/merge.rs`
- Modify: `src/cli/mod.rs`
- Modify: `src/cli/local_cmds.rs`
- Test: `tests/local_vcs.rs`

**Interfaces:**
- Consumes: `LocalRepo::load_tree_for_commit`, `LocalRepo::read_merge_head`, `LocalRepo::read_conflict_paths`, `build_merge_plan` (`src/core/merge.rs`)
- Produces:
  - `LocalRepo::restore_paths(&self, paths: &[&Path], all: bool) -> SdResult<()>`
  - `pub fn merge_abort(repo: &LocalRepo) -> SdResult<()>` in `src/core/merge.rs`
  - CLI: `sd restore [--all] [paths...]` and `sd merge --abort`

- [ ] **Step 1: Write failing tests for `restore` and scoped `merge_abort` (Review Focus #3)**

Add tests:
- In `src/core/repo.rs`: `restore_paths_recovers_modified_and_deleted_keeps_untracked_and_blocks_during_merge` — edits `a.txt`, deletes `dir/b.txt`, creates untracked `new.txt`; tests single path restore, `--all` restore (restoring `dir/b.txt` + exec bit while keeping `new.txt`), unknown pathspec error, and refusal when `MERGE_HEAD` exists.
- In `src/core/merge.rs`: `merge_abort_restores_only_merge_touched_paths_and_preserves_unrelated_edits_and_untracked` *(Review Focus #3)*:
  - Sets up a conflicted merge that has: (a) a text conflict, (b) a binary conflict with `.remote-conflict` sidecar, (c) a `WriteExisting` remote-only file, (d) a `DeleteLocal` file, (e) a pre-existing unrelated dirty edit on a `HEAD` file untouched by merge, and (f) an untracked file sitting at a locally-deleted `ModifyDelete` path.
  - Calls `merge_abort(&repo)` and asserts: `MERGE_HEAD` and `merge_conflicts.json` are gone, `.remote-conflict` sidecars and `WriteExisting` file are deleted, text/binary/`DeleteLocal` files match `HEAD`, AND both the unrelated dirty edit and the untracked file at the deleted path remain intact.
  - Also tests `merge_abort` erroring with `"no merge in progress"` when clean, and handling orphan `merge_conflicts.json` without `MERGE_HEAD`.
- In `tests/local_vcs.rs`: CLI test exercising `sd restore <file>`, `sd restore --all`, and `sd merge --abort` after conflict.

- [ ] **Step 2: Run tests to verify they fail**

Run: `cargo test --offline merge_abort`
Expected: FAIL (`merge_abort` / `restore_paths` not defined).

- [ ] **Step 3: Implement `restore_paths`, `merge_abort`, and CLI wiring**

- `LocalRepo::restore_paths(&self, paths: &[&Path], all: bool) -> SdResult<()>`:
  - Error if `read_merge_head()?.is_some() || !read_conflict_paths()?.is_empty()` suggesting `sd merge --abort`.
  - Load `HEAD` tree; if `all` select all entries, else resolve each input path (`.` selects all; file or directory prefix matches `HEAD` entries, erroring if any pathspec matches nothing in `HEAD`).
  - For each selected `TreeEntry`, read blob from `store`, create parent dirs if needed, write bytes to disk, call `set_file_executable`.
- `merge::merge_abort(repo: &LocalRepo) -> SdResult<()>`:
  - Read `MERGE_HEAD` and `merge_conflicts.json`; if neither exists return `Err(SdError::Other("no merge in progress".into()))`.
  - Parse `Vec<MergeConflict>` from `merge_conflicts.json` (if present) and remove every `remote_copy_path` file from disk + `prune_empty_parents`.
  - Load `head_tree = repo.load_tree_for_commit(repo.resolve_head_commit()?.as_ref())?` into a map.
  - If `Some(merge_head) = merge_head`: compute `lca = repo.find_lca(&local_oid, &merge_head)?`, load `base_tree` (or empty tree for unrelated histories) and `target_tree`, run `build_merge_plan(repo, &base_tree, &head_tree, &target_tree)?`:
    - `PathAction::WriteExisting(e)` → remove disk file if present + `prune_empty_parents`.
    - `PathAction::WriteMergedText { path, .. } | ConflictText { path, .. } | ConflictBinary { path, .. } | DeleteLocal(path)` → restore from `head_tree` if present (else remove if absent from `head_tree`).
  - Else (orphan `merge_conflicts.json` without `MERGE_HEAD`): for each conflict path, restore from `head_tree` if present or remove if absent.
  - Call `repo.clear_merge_state()?`.
- In `src/cli/mod.rs` & `src/cli/local_cmds.rs`:
  - Add `Cmd::Restore { #[arg(long, conflicts_with = "paths")] all: bool, #[arg(required_unless_present = "all")] paths: Vec<PathBuf> }`.
  - Update `Cmd::Merge { #[arg(required_unless_present = "abort")] branch: Option<String>, #[arg(long = "allow-unrelated-histories", conflicts_with = "abort")] allow_unrelated: bool, #[arg(long, conflicts_with = "branch")] abort: bool }`.

- [ ] **Step 4: Run tests to verify they pass**

Run: `cargo test --offline`
Expected: PASS.

- [ ] **Step 5: Commit**

```bash
git add src/core/repo.rs src/core/merge.rs src/cli/mod.rs src/cli/local_cmds.rs tests/local_vcs.rs
git commit -m "feat(cli): add sd restore and sd merge --abort"
```

---

### Task 4: `sd show [rev]` and `sd diff [rev]`

**Files:**
- Modify: `src/core/draft.rs`
- Modify: `src/cli/mod.rs`
- Modify: `src/cli/local_cmds.rs`
- Test: `tests/local_vcs.rs`

**Interfaces:**
- Consumes: `LocalRepo::resolve_revision`, `diff_trees`, `format_unified_diff`, `LocalRepo::published_commits`
- Produces:
  - `LocalRepo::diff_tree_worktree(&self, base_tree: &Tree) -> SdResult<String>`
  - `LocalRepo::diff_commit_first_parent(&self, oid: &ObjectId) -> SdResult<String>`
  - CLI: `sd show [rev]` and `sd diff [rev]`

- [ ] **Step 1: Write failing tests for `show` and `diff [rev]`**

Add tests in `tests/local_vcs.rs`:
- `cli_show_and_diff_with_revisions`: creates root commit (`a.txt`), second draft (`a.txt` edit + `b.txt`), branch + merge commit, then asserts:
  - `sd show` (default `HEAD`) prints `commit `, `Merge: `, `Author:`, `Date:`, message, and diff.
  - `sd show <7-char-root-hash>` prints root commit diff (`+...`).
  - `sd diff <7-char-root-hash>` shows cumulative diff between root commit and current working tree.
  - `sd diff` (no args) preserves existing `HEAD`-vs-worktree behavior.

- [ ] **Step 2: Run test to verify it fails**

Run: `cargo test --offline cli_show_and_diff_with_revisions`
Expected: FAIL (`show` subcommand / `diff <rev>` arg not accepted).

- [ ] **Step 3: Implement core diff helpers and CLI commands**

- In `src/core/draft.rs`:
  - Generalize `diff_head_worktree` via `pub fn diff_tree_worktree(&self, base_tree: &Tree) -> SdResult<String>` (scanning disk files + `base_tree` entries once and formatting sorted unified diffs).
  - Add `pub fn diff_commit_first_parent(&self, oid: &ObjectId) -> SdResult<String>`: read `commit`, load `parent_tree = load_tree_for_commit(commit.parents.first())`, load `commit_tree`, run `diff_trees(&parent_tree, &commit_tree)` and format sorted `format_unified_diff` output for added/modified/deleted entries.
- In `src/cli/mod.rs` & `src/cli/local_cmds.rs`:
  - Add `Cmd::Show { rev: Option<String> }` and update `Cmd::Diff { rev: Option<String> }`.
  - `local_cmds::show(rev: Option<&str>)`: resolve `rev.unwrap_or("HEAD")`, print `commit <oid>[tag]`, optional `Merge: <p0_7> <p1_7>` when `parents.len() > 1`, `Author`, `Date`, indented message, and `diff_commit_first_parent(&oid)`.
  - `local_cmds::diff(rev: Option<&str>)`: when `Some(r)` resolve revision and call `diff_tree_worktree(&tree)`; when `None` call `diff_head_worktree()`.

- [ ] **Step 4: Run tests to verify they pass**

Run: `cargo test --offline`
Expected: PASS.

- [ ] **Step 5: Commit**

```bash
git add src/core/draft.rs src/cli/mod.rs src/cli/local_cmds.rs tests/local_vcs.rs
git commit -m "feat(cli): add sd show and revision support for sd diff"
```

---

### Task 5: Drive Sync Optimization & Dead-Weight Removal

**Files:**
- Modify: `src/core/repo.rs`
- Modify: `src/drive/http.rs`
- Modify: `src/drive/mock.rs`
- Modify: `src/sync/fetch_pull.rs`
- Modify: `src/sync/push.rs`
- Modify: `src/sync/publish.rs`
- Modify: `src/sync/lifecycle.rs`

**Interfaces:**
- Consumes: `DriveClient`, `DriveScanResult` (`src/sync/web_drift.rs`), `LocalRepo`
- Produces:
  - `pub(crate) async fn fetch_packs_and_refs(repo: &LocalRepo, client: &dyn DriveClient) -> SdResult<(String, RepoMeta, RemoteRefs, Vec<String>)>` in `src/sync/fetch_pull.rs`
  - `HttpDriveClient` with cached `current_user()` (`tokio::sync::OnceCell<DriveUser>`)
  - `list_subtree` skipping direct `.sd` child folder in both `HttpDriveClient` and `MockDriveClient`
  - Removed symbols: `DriveEntryState`, `DriveState`, `load_drive_state`, `save_drive_state`

- [ ] **Step 1: Write failing tests for scan counts, `.sd` pruning, `current_user` cache, and `doctor` cleanup (Review Focus #4)**

Add tests:
- In `src/drive/mock.rs`: add a lightweight `subtree_list_count(&self) -> usize` counter (incremented inside `list_subtree`) so sync tests can assert exact Drive scan counts.
- In `src/sync/publish.rs`:
  - `publish_scans_live_tree_once_on_default_and_zero_on_feature_branch` *(Review Focus #4)*: verifies `publish` on `main` increments `subtree_list_count()` by exactly `1`, and `publish` on `feat` increments `subtree_list_count()` by `0`.
  - Update `publish_rejected_by_remote_clears_pending` *(Review Focus #4)*: asserts `publish` returns `Err(SdError::WebDriftExists)` (and clears `PUBLISH_PENDING`) when Drive Web edits exist, with `subtree_list_count()` incremented by `1`.
- In `src/drive/http.rs`:
  - `current_user_is_cached_across_calls`: serves `/about` on local mock server, calls `client.current_user()` twice, asserts server received exactly 1 request.
  - `list_subtree_skips_sd_folder`: verifies `list_subtree` does not list `.sd` or query its children.
- In `src/sync/lifecycle.rs`:
  - `doctor_notes_and_recovers_stale_local_files`: writes stale `.sd/index.json` and `.sd/drive_state.json`, verifies `run_doctor(..., false)` reports `ok == true` with notes mentioning them, and `run_doctor(..., true)` removes both files.

- [ ] **Step 2: Run tests to verify they fail**

Run: `cargo test --offline publish_scans_live_tree_once_on_default_and_zero_on_feature_branch`
Expected: FAIL (`subtree_list_count` not defined / scan count is 4).

- [ ] **Step 3: Implement Drive sync optimizations and dead-weight removal**

1. `src/core/repo.rs`: remove `DriveEntryState`, `DriveState`, `load_drive_state`, `save_drive_state`, and `save_drive_state` call in `LocalRepo::init`.
2. `src/drive/http.rs` & `src/drive/mock.rs`:
   - In `list_subtree(root_folder_id)`: skip any direct child of `root_folder_id` where `f.mime_type == FOLDER_MIME && f.name == ".sd"` (neither push to `all` nor enqueue into next BFS level).
   - In `HttpDriveClient`: add `cached_user: tokio::sync::OnceCell<DriveUser>` and populate via `get_or_try_init` in `current_user()`.
3. `src/sync/fetch_pull.rs`: extract `pub(crate) async fn fetch_packs_and_refs(repo, client)` containing the `InterruptedPush` lock check, `read_repo_meta`, `read_refs`, pack downloads, and `refs/remotes/drive/*` updates; have `fetch()` call `fetch_packs_and_refs()` then `detect_and_build_web_commit()`.
4. `src/sync/publish.rs` & `src/sync/push.rs`:
   - `publish()` calls `fetch_packs_and_refs()` instead of full `fetch()`.
   - In `push_locked()`: when `is_default`, call `scan_live_tree` once under lock; if `!resuming` check `classify_changes` and return `SdError::WebDriftExists` on drift; pass `&scan` directly into `sync_live_tree(repo, client, folder, gdoc_mode, &scan, &tree)`. Remove `save_drive_state()` call and function.
5. `src/sync/lifecycle.rs`:
   - Parallelize `list_remote_repos` folder inspection using `futures_util::stream::iter(folders).map(...).buffer_unordered(5).collect().await`, sorting output deterministically by `(name, folder_id)`.
   - In `run_doctor`: check for stale `.sd/index.json` and `.sd/drive_state.json`; record in `notes` (not `issues`), and remove them when `recover == true`.

- [ ] **Step 4: Run tests to verify they pass**

Run: `cargo test --offline`
Expected: PASS.

- [ ] **Step 5: Commit**

```bash
git add src/core/repo.rs src/drive/http.rs src/drive/mock.rs src/sync/fetch_pull.rs src/sync/push.rs src/sync/publish.rs src/sync/lifecycle.rs
git commit -m "perf(sync): drop drive_state, skip .sd subtree, single-scan publish, parallelize repos"
```

---

### Task 6: Auto Google Author, `sd config`, and `sd publish -a`

**Files:**
- Modify: `src/auth/token_store.rs`
- Modify: `src/auth/oauth.rs`
- Modify: `src/core/repo.rs`
- Modify: `src/sync/remote.rs`
- Modify: `src/sync/lifecycle.rs`
- Modify: `src/sync/publish.rs`
- Modify: `src/cli/mod.rs`
- Modify: `src/cli/local_cmds.rs`
- Modify: `src/cli/remote_cmds.rs`
- Test: `tests/local_vcs.rs`

**Interfaces:**
- Consumes: `TokenStore`, `LockGuard`, `LocalRepo::commit_all`, `publish::publish`
- Produces:
  - `StoredTokens.account_name: Option<String>` (`#[serde(default)]`)
  - `LocalRepo::init_with_author(root: &Path, default_branch: &str, author_fallback: Option<(Option<String>, Option<String>)>) -> SdResult<Self>`
  - `remote::write_repo_meta(client: &dyn DriveClient, sd: &str, meta: &RepoMeta) -> SdResult<()>`
  - `lifecycle::set_remote_gdoc_mode(repo: &LocalRepo, client: &dyn DriveClient, mode: GdocMode) -> SdResult<()>`
  - `lifecycle::get_remote_gdoc_mode(repo: &LocalRepo, client: &dyn DriveClient) -> SdResult<GdocMode>`
  - `publish::publish_with_all(repo, client, title, description, auto_commit: bool) -> SdResult<PublishResult>`
  - CLI: `sd config [list | get <key> | set <key> <value>]` and `sd publish -a -m <title>`

- [ ] **Step 1: Write failing tests for Google author, `sd config`, and `publish -a` (Review Focus #5)**

Add tests:
- In `src/auth/token_store.rs`: `stored_tokens_deserializes_legacy_json_without_account_name` — deserializes old JSON missing `account_name`, asserts `account_name == None`.
- In `src/core/repo.rs`: `init_with_author_uses_env_over_fallback` — tests `init_with_author(..., Some((Some("Alice"), Some("alice@gmail.com"))))` populates config when env vars are unset.
- In `src/sync/lifecycle.rs`: `set_and_get_remote_gdoc_mode_enforces_editor_role` — Editor toggles `GdocMode::Ignore` and reads it back; Viewer fails with `SdError::PermissionDenied`.
- In `src/sync/publish.rs`: `publish_all_auto_commits_and_preserves_draft_on_rejection_and_blocks_conflicts` *(Review Focus #5)*:
  - Dirty worktree + `auto_commit = true` succeeds and publishes in 1 step.
  - Clean worktree + existing draft + `auto_commit = true` publishes existing draft without error.
  - Dirty worktree + Drive Web drift + `auto_commit = true` returns `Err(SdError::WebDriftExists)` AND leaves the new local draft safely committed (`repo.worktree_changes().is_empty()` and `repo.drafts().len() == 1`).
  - Unresolved merge conflict + `auto_commit = true` fails with `SdError::MergeConflicts` without creating a commit.
- In `tests/local_vcs.rs`: CLI tests for `sd config`, `sd config get author.name`, `sd config set author.name "Bob"`, `sd config set author.email "bob@example.com"`, and rejecting empty values or unknown keys.

- [ ] **Step 2: Run tests to verify they fail**

Run: `cargo test --offline publish_all_auto_commits`
Expected: FAIL (`publish_with_all` not defined).

- [ ] **Step 3: Implement auto author, `sd config`, and `sd publish -a`**

1. `src/auth/token_store.rs` & `src/auth/oauth.rs`:
   - Add `#[serde(default)] pub account_name: Option<String>` to `StoredTokens`.
   - Change `ABOUT_URL` to `https://www.googleapis.com/drive/v3/about?fields=user(displayName,emailAddress)`; update `fetch_email` → `fetch_user_info` returning `(Option<String>, Option<String>)`; persist both on `login_loopback` and preserve `account_name` on `valid_access_token` refresh.
2. `src/core/repo.rs` & `src/sync/lifecycle.rs` & `src/cli/local_cmds.rs`:
   - Add `LocalRepo::init_with_author(root, default_branch, author_fallback)` checking `SD_AUTHOR_*`/`GIT_AUTHOR_*` env vars first, then `author_fallback`, then OS username / `"user@sourcedriver.local"`. Keep `LocalRepo::init` delegating with `None`.
   - In `cli/local_cmds::init`, read `StoredTokens` best-effort from `KeyringTokenStore` (ignoring errors if unconfigured) and pass `(account_name, account_email)` as fallback.
   - In `lifecycle::clone_repo`, fetch `client.current_user().await.ok()` and pass `(display_name, email)` as fallback to `LocalRepo::init_with_author`.
3. `src/sync/remote.rs` & `src/sync/lifecycle.rs`:
   - Add `pub async fn write_repo_meta(client, sd, meta)` using `write_json`.
   - Add `get_remote_gdoc_mode` and `set_remote_gdoc_mode` (verify `client.get_role(&folder) == DriveRole::Editor`, acquire `LockGuard::acquire(client, &sd.id, "config", Utc::now())`, update `meta.gdoc_mode`, write, release lock).
4. `src/sync/publish.rs` & `src/core/draft.rs`:
   - Add `publish_with_all(repo, client, title, description, auto_commit)`: if `auto_commit` and `!repo.worktree_changes()?.is_empty()`, verify no unresolved conflicts / active merge (else return error), check `title.trim()` non-empty, call `repo.commit_all(title)?`, then proceed to `publish(...)`.
   - Update dirty-worktree error message in `build_publish_commit` and `publish_published_head` to: `"uncommitted changes; run \`sd commit\`, \`sd amend\`, or \`sd publish -a -m <title>\`"`.
5. `src/cli/mod.rs`, `src/cli/local_cmds.rs`, `src/cli/remote_cmds.rs`:
   - Add `ConfigCmd { List, Get { key: String }, Set { key: String, value: String } }` under `Cmd::Config { #[command(subcommand)] action: Option<ConfigCmd> }` (default `List`).
   - Add `#[arg(short = 'a', long, conflicts_with = "resume")] all: bool` to `Cmd::Publish`.

- [ ] **Step 4: Run tests to verify they pass**

Run: `cargo test --offline`
Expected: PASS.

- [ ] **Step 5: Commit**

```bash
git add src/auth/token_store.rs src/auth/oauth.rs src/core/repo.rs src/core/draft.rs src/sync/remote.rs src/sync/lifecycle.rs src/sync/publish.rs src/cli/mod.rs src/cli/local_cmds.rs src/cli/remote_cmds.rs tests/local_vcs.rs
git commit -m "feat(cli): add auto Google author, sd config, and sd publish -a"
```

---

### Task 7: Lightweight `stderr` Progress Feedback

**Files:**
- Create: `src/sync/progress.rs`
- Modify: `src/sync/mod.rs`
- Modify: `src/sync/fetch_pull.rs`
- Modify: `src/sync/push.rs`
- Modify: `src/sync/lifecycle.rs`
- Modify: `src/cli/remote_cmds.rs`

**Interfaces:**
- Consumes: `tokio::task_local!`
- Produces:
  - `pub type ProgressFn = Arc<dyn Fn(&str) + Send + Sync>;` in `src/sync/progress.rs`
  - `pub async fn with_progress<F: Future>(cb: ProgressFn, fut: F) -> F::Output`
  - `pub async fn with_stderr_progress<F: Future>(fut: F) -> F::Output`
  - `pub fn report(msg: &str)` (no-op when no scope active)

- [ ] **Step 1: Write failing test for progress reporting and silent default**

Add unit test in `src/sync/progress.rs` (and a sync test in `src/sync/publish.rs`):
- `progress_reports_inside_scope_and_is_noop_outside`: verifies `report("a")` outside scope does not panic, and inside `with_progress` captures messages in order.
- `publish_emits_progress_milestones_without_touching_stdout`: runs `publish` inside `with_progress` collecting into `Arc<Mutex<Vec<String>>>`, asserts milestones include scanning/uploading/syncing phases.

- [ ] **Step 2: Run test to verify it fails**

Run: `cargo test --offline progress_reports_inside_scope`
Expected: FAIL (`progress` module not defined).

- [ ] **Step 3: Implement `src/sync/progress.rs` and instrument network commands**

- Create `src/sync/progress.rs` using `tokio::task_local! { static PROGRESS: ProgressFn; }`; `report(msg)` calls `let _ = PROGRESS.try_with(|cb| cb(msg));`; `with_stderr_progress(fut)` attaches `Arc::new(|msg| eprintln!("{msg}"))`.
- Call `progress::report(...)` at key network boundaries:
  - `lifecycle::list_remote_repos`: `"Scanning Drive folders..."`
  - `lifecycle::clone_repo`: `"Resolving repository..."`, `"Pulling repository..."`
  - `fetch_pull::fetch_packs_and_refs`: `"Checking remote history..."`, `"Downloading {n} pack(s)..."` (when `n > 0`)
  - `fetch_pull::fetch` / `remote_status`: `"Scanning Google Drive..."`
  - `push::push_locked`: `"Uploading pack..."`, `"Syncing live tree ({c} created, {u} updated, {m} moved, {t} trashed)..."`
- In `src/cli/remote_cmds.rs`: wrap network command bodies (`repos`, `clone`, `status_remote`, `fetch`, `pull`, `publish`, `doctor`) in `progress::with_stderr_progress(...)`.

- [ ] **Step 4: Run full test suite & clippy/check**

Run: `cargo test --offline`
Expected: PASS (all unit and integration tests pass, `stdout` assertions in `tests/local_vcs.rs` unaffected).

- [ ] **Step 5: Commit**

```bash
git add src/sync/progress.rs src/sync/mod.rs src/sync/fetch_pull.rs src/sync/push.rs src/sync/lifecycle.rs src/cli/remote_cmds.rs
git commit -m "feat(cli): add lightweight stderr progress feedback for network commands"
```
