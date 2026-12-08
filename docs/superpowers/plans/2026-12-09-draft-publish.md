# Draft / Publish Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Thay quy trình `add → commit → push` của `sd` bằng chồng bản nháp cục bộ (commit/amend/uncommit, không staging) và `sd publish` gộp nháp thành một commit trên Drive.

**Architecture:** Logic nháp là một khối `impl LocalRepo` mới trong `src/core/draft.rs`, chỉ dùng API sẵn có của `LocalRepo` (index vẫn tồn tại nhưng thành chi tiết nội bộ). "Đã xuất bản" = đi tới được từ bất kỳ `refs/remotes/drive/*`. `src/sync/publish.rs` dựng commit xuất bản rồi gọi một hàm `push_commit` tách ra từ `push.rs`, với file `.sd/PUBLISH_PENDING` để phục hồi khi gián đoạn.

**Tech Stack:** Rust 2021, clap (derive), serde/serde_json, tokio, assert_cmd + predicates (test CLI), `MockDriveClient` + `sync::test_support` (test sync).

**Spec:** `docs/superpowers/specs/2026-12-09-draft-publish-design.md`

## Global Constraints

- Không thêm dependency, OAuth scope hay Google API mới.
- `CommitSource::Publish` serialize là `"publish"`; commit cũ `"cli"`/`"drive-web"` phải đọc được như trước.
- Thông điệp commit xuất bản: `"{title}"` nếu không có mô tả, ngược lại `"{title}\n\n{description}"`. Mô tả mặc định: thông điệp dòng đầu của từng bản nháp, cũ nhất trước, mỗi dòng `- {first line}`, nối bằng `\n`.
- Bản nháp không bao giờ được upload: pack của một lần publish chỉ đi tới được từ commit xuất bản và dừng ở mọi commit trong `refs/remotes/drive/*`.
- `amend`/`uncommit` từ chối trên commit đã xuất bản. Không thao tác nào xóa hoặc ghi đè nội dung chưa commit trong thư mục làm việc.
- Giữ nguyên lock, phát hiện web drift (`WebDriftExists`), `DivergedRemote`, crash marker trong `lock.json`.
- Thông báo CLI viết tiếng Anh như phần còn lại của `sd`.
- Hàm thư viện `sync::push::push` vẫn tồn tại (test và `doctor` dùng); chỉ lệnh CLI `sd push` bị bỏ.

## Review Focus

1. **Nhánh mới tách từ `main` đã xuất bản** — `sd drafts` chỉ liệt kê commit mới của nhánh; `publish` tạo commit có cha là đầu `main` đã xuất bản (không phải commit mồ côi). Test: Task 1 `drafts_exclude_commits_published_on_other_branches`, Task 3 `publish_new_branch_parents_on_published_main`.
2. **`sd pull` tạo merge trong chồng nháp rồi publish** — commit xuất bản có đúng một cha (đầu remote mới), không lặp lại cha cũ. Test: Task 1 `frontier_drops_ancestor_candidates`, Task 3 `publish_after_pull_merge_has_single_parent`.
3. **Merge một nhánh đã xuất bản khác vào nháp** — commit xuất bản có hai cha, và pack không upload lại lịch sử nhánh kia. Test: Task 3 `publish_merge_of_published_branch_keeps_two_parents_and_small_pack`.
4. **Publish bị ngắt sau khi đã ghi `PUBLISH_PENDING`** — nháp cục bộ còn nguyên; `publish` thường từ chối; `--resume` đẩy đúng commit đã ghi và chuyển nhánh; nếu người dùng commit thêm trong lúc đó, nháp mới được đặt lên trên. Test: Task 3 `interrupted_publish_resumes_same_commit_and_replays_new_drafts`.
5. **Publish khi remote đã đi trước hoặc có web drift** — báo `DivergedRemote`/`WebDriftExists`, không để lại `PUBLISH_PENDING` khiến người dùng kẹt. Test: Task 3 `publish_rejected_by_remote_clears_pending`.

---

### Task 1: Mô hình nháp trong core

**Files:**
- Create: `src/core/draft.rs`
- Modify: `src/core/mod.rs` (thêm `pub mod draft;`)
- Modify: `src/core/object.rs:139-144` (biến thể mới)
- Modify: `src/core/repo.rs:1276` (`collect_branch_refs` → `pub(crate)`)
- Test: `#[cfg(test)] mod tests` trong `src/core/draft.rs`

**Interfaces:**
- Consumes (đã có): `LocalRepo::{stage_paths, commit, status, resolve_head_commit, head, read_ref, sd_dir, store, load_config, load_tree_for_commit, advance_head, read_merge_head, read_conflict_paths, find_lca, save_index}`, `Index`, `IndexEntry`, `Tree`, `format_unified_diff`.
- Produces:
  - `CommitSource::Publish` (`#[serde(rename = "publish")]`)
  - `pub struct WorktreeChanges { pub added: Vec<String>, pub modified: Vec<String>, pub deleted: Vec<String> }` + `fn is_empty(&self) -> bool`
  - trong `impl LocalRepo`:
    - `pub fn remote_tracking_heads(&self) -> SdResult<Vec<(String, ObjectId)>>` — mọi file dưới `.sd/refs/remotes/drive/`, tên nhánh dạng POSIX, sắp theo tên; rỗng nếu thư mục không có.
    - `pub fn published_commits(&self) -> SdResult<HashSet<ObjectId>>` — tổ tiên (gồm chính nó) của mọi đầu remote-tracking **có trong store**.
    - `pub fn drafts(&self) -> SdResult<Vec<(ObjectId, Commit)>>` — commit đi tới được từ HEAD mà không thuộc `published_commits`, mới nhất trước (timestamp giảm dần, giống `log`); BFS dừng ở commit đã xuất bản.
    - `pub fn public_frontier(&self) -> SdResult<Vec<ObjectId>>` — xem Step 3.
    - `pub fn worktree_changes(&self) -> SdResult<WorktreeChanges>`
    - `pub fn diff_head_worktree(&self) -> SdResult<String>`
    - `pub fn commit_all(&self, message: &str) -> SdResult<ObjectId>`
    - `pub fn amend(&self, message: Option<&str>) -> SdResult<ObjectId>`
    - `pub fn uncommit(&self) -> SdResult<ObjectId>` (trả về HEAD mới)
    - `pub fn build_publish_commit(&self, title: &str, description: Option<&str>) -> SdResult<(ObjectId, usize)>` — ghi commit vào store, **không** di chuyển ref; `usize` = số bản nháp được gộp.

- [ ] **Step 1: Viết test thất bại** trong `src/core/draft.rs` (dùng `tempfile::tempdir()` + `LocalRepo::init(dir, "main")`; "giả lập đã xuất bản" bằng `repo.write_ref("refs/remotes/drive/<b>", &oid)`):

```rust
#[test]
fn commit_all_includes_new_modified_deleted_without_add() {
    // init; write a.txt,b.txt; commit_all("c1") ok
    // modify a.txt, delete b.txt, create c.txt
    // worktree_changes() == { added: ["c.txt"], modified: ["a.txt"], deleted: ["b.txt"] }
    // commit_all("c2") ok; worktree_changes().is_empty()
    // commit_all("c3") -> Err (nothing to commit)
}

#[test]
fn amend_and_uncommit_only_touch_drafts_and_keep_worktree() {
    // c1 = commit_all; write_ref("refs/remotes/drive/main", c1)  // c1 published
    // write x.txt; c2 = commit_all("d1")
    // write y.txt; c3 = amend(None) -> parents == [c1], message "d1", tree has x.txt & y.txt
    // amend(Some("d1b")) -> message "d1b"
    // uncommit() == c1; HEAD == c1; files x.txt,y.txt still on disk;
    //   worktree_changes().added == ["x.txt","y.txt"]
    // amend(None) -> Err containing "published"; uncommit() -> Err containing "published"
}

#[test]
fn drafts_exclude_commits_published_on_other_branches() {
    // main: m1, m2 = commit_all; write_ref("refs/remotes/drive/main", m2)
    // checkout -b feat; f1, f2 = commit_all
    // drafts() ids == [f2, f1]; public_frontier() == [m2]
}

#[test]
fn frontier_drops_ancestor_candidates() {
    // main: base = commit_all; write_ref("refs/remotes/drive/main", base)
    // d1 = commit_all on main
    // checkout -b r from base (checkout base oid first, or create_branch("r", Some(&base)));
    //   r1 = commit_all on r; write_ref("refs/remotes/drive/main", r1)   // remote main moved to r1
    // checkout main; merge_commit(&repo, &r1, false, None) -> Clean(m)
    // public_frontier() == [r1]   // base is ancestor of r1, so dropped
}

#[test]
fn build_publish_commit_squashes_drafts() {
    // c0 published; d1 "first\nbody", d2 "second" as drafts
    // (oid, n) = build_publish_commit("Title", None)
    // n == 2; commit.parents == [c0]; commit.tree == tree of d2; source == Publish
    // commit.message == "Title\n\n- first\n- second"
    // HEAD still == d2
    // build_publish_commit("T", Some("desc")).message == "T\n\ndesc"
    // dirty worktree -> Err; no drafts -> Err; empty title -> Err
    // unpublished repo (no remote refs): parents == []
}
```

- [ ] **Step 2: Chạy test, xác nhận thất bại**

Run: `cargo test --lib core::draft`
Expected: lỗi biên dịch / FAIL vì `draft.rs` chưa có các hàm trên.

- [ ] **Step 3: Cài đặt** trong `src/core/draft.rs` (+ `CommitSource::Publish`, `collect_branch_refs` → `pub(crate)`):
  - `worktree_changes`: lấy từ `status()`: `added = staged.added ∪ untracked`, `modified = staged.modified ∪ unstaged_modified`, `deleted = staged.deleted ∪ unstaged_deleted`; bỏ path nằm trong cả `staged.added` và `unstaged_deleted`; một path không xuất hiện ở hai danh sách; mỗi danh sách sắp xếp.
  - `diff_head_worktree`: với mỗi path trong `worktree_changes`, bytes cũ = blob trong cây HEAD (rỗng nếu không có), bytes mới = file trên đĩa (rỗng nếu đã xóa) → `format_unified_diff`, theo thứ tự path.
  - `commit_all`: từ chối nếu `read_conflict_paths()` khác rỗng (`MergeConflicts`) — kiểm tra **trước** khi stage, vì `stage_paths` tự xóa trạng thái xung đột; `stage_paths(&[self.root()])`; nếu cây index bằng cây HEAD và không có `MERGE_HEAD` → `Other("nothing to commit, working tree clean")`; còn lại gọi `commit(message, None)`.
  - `amend`: từ chối khi có xung đột hoặc `MERGE_HEAD` (`"finish the merge with `sd commit` first"`), HEAD rỗng, hoặc HEAD thuộc `published_commits` (`"cannot amend a published commit"`); stage toàn bộ; nếu cây không đổi và `message` là `None` → `Other("nothing to amend")`; ghi `Commit` mới: cây của index, `parents` của HEAD cũ, message mới hoặc cũ, author từ config, timestamp hiện tại, `CommitSource::Cli`; `advance_head`.
  - `uncommit`: cùng các điều kiện từ chối như `amend` (thông báo `"cannot uncommit a published commit"`), thêm `"cannot uncommit the root commit"` khi HEAD không có cha; `advance_head(parents[0])`; ghi index = cây của `parents[0]` (dựng `Index` từ `TreeEntry`, giữ `md5/size/executable`); không đụng đĩa.
  - `public_frontier` (thuật toán không suy ra được từ chữ ký):

```text
P = published_commits(); D = set(drafts())
if HEAD is None: return []
if D is empty: return [HEAD] if HEAD in P else []
C = { p | d in D, p in parents(d), p in P }
drop c from C if exists c2 in C, c2 != c, find_lca(c, c2) == Some(c)   // c is ancestor of c2
return sorted(C)
```

  - `build_publish_commit`: từ chối nếu HEAD detached, có xung đột/`MERGE_HEAD`, `worktree_changes()` khác rỗng (`"uncommitted changes; run `sd commit` or `sd amend` first"`), `title.trim()` rỗng, hoặc `drafts()` rỗng (`"nothing to publish"`); dựng commit theo Global Constraints với `tree` = cây HEAD, `parents = public_frontier()`, `CommitSource::Publish`; `store.write_commit`.

- [ ] **Step 4: Chạy test, xác nhận qua**

Run: `cargo test --lib core::draft` → PASS. Rồi `cargo test` (toàn bộ) → PASS, không hồi quy.

- [ ] **Step 5: Commit**

```bash
git add src/core/draft.rs src/core/mod.rs src/core/object.rs src/core/repo.rs
git commit -m "feat(core): draft stack model (commit_all, amend, uncommit, publish commit)"
```

---

### Task 2: Tách `push_commit` và chặn upload nháp

**Files:**
- Modify: `src/sync/push.rs:58-186`
- Test: `#[cfg(test)] mod tests` trong `src/sync/push.rs`

**Interfaces:**
- Consumes: `LocalRepo::remote_tracking_heads` (Task 1).
- Produces: `pub async fn push_commit(repo: &LocalRepo, client: &dyn DriveClient, branch: &str, commit: &ObjectId) -> SdResult<PushResult>` — đẩy `commit` lên `branch` (không resume): kiểm tra commit có trong store, lấy lock, `push_locked(..., resuming=false, ...)`, giữ nguyên logic nhả/giữ lock theo `marker`. `push(repo, client, false)` thành: lấy nhánh + HEAD như cũ rồi gọi `push_commit`. Nhánh `resume=true` của `push` giữ nguyên.

- [ ] **Step 1: Viết test thất bại**

```rust
#[tokio::test]
async fn pack_stops_at_every_remote_tracking_head() {
    // env(); commit_files main "a"; push(main)
    // checkout -b side; commit_files "s1","s2"; push(side)   // side on Drive
    // checkout main; merge side (fast-forward or clean) ; commit_files "m"
    // r = push_commit(&env.repo, &env.alice, "main", &head).await
    // bytes = env.alice.download_bytes(<file_id of r.pack_id in remote::read_pack_index>)
    // oids = ObjectStore::new(<fresh tempdir>).unpack_archive(&bytes)   // init_dirs first
    // oids contains head and does NOT contain the s1/s2 commit ids
}
```

- [ ] **Step 2: Chạy test, xác nhận thất bại**

Run: `cargo test --lib sync::push::tests::pack_stops_at_every_remote_tracking_head`
Expected: FAIL (`push_commit` chưa có).

- [ ] **Step 3: Cài đặt** `push_commit`; trong `push_locked` đổi tập `stop` thành `remote_head_local` ∪ mọi oid từ `repo.remote_tracking_heads()` có trong store.

- [ ] **Step 4: Chạy test** — `cargo test --lib sync` → PASS.

- [ ] **Step 5: Commit**

```bash
git add src/sync/push.rs
git commit -m "refactor(sync): extract push_commit and stop packs at all remote-tracking heads"
```

---

### Task 3: `publish` và `publish --resume`

**Files:**
- Create: `src/sync/publish.rs`
- Modify: `src/sync/mod.rs` (`pub mod publish;`)
- Modify: `src/sync/lifecycle.rs:225-255` (`run_doctor`)
- Test: `#[cfg(test)] mod tests` trong `src/sync/publish.rs`

**Interfaces:**
- Consumes: `build_publish_commit`, `public_frontier` (Task 1); `push_commit` (Task 2); `push(repo, client, true)`, `fetch`, `inspect_lock`, `atomic_write`, `test_support::*`.
- Produces:
  - `#[derive(Serialize, Deserialize)] pub struct PendingPublish { pub branch: String, pub draft_head: ObjectId, pub commit: ObjectId, pub drafts_folded: usize }` ở `.sd/PUBLISH_PENDING` (JSON).
  - `pub fn read_pending(repo: &LocalRepo) -> SdResult<Option<PendingPublish>>`
  - `pub struct PublishResult { pub push: PushResult, pub drafts_folded: usize, pub branch_updated: bool }`
  - `pub async fn publish(repo: &LocalRepo, client: &dyn DriveClient, title: &str, description: Option<&str>) -> SdResult<PublishResult>`
  - `pub async fn publish_resume(repo: &LocalRepo, client: &dyn DriveClient) -> SdResult<PublishResult>` (`drafts_folded = 0`, `branch_updated = false` khi không có pending)
  - riêng tư: `fn finish(repo: &LocalRepo, pending: &PendingPublish, result: SdResult<PushResult>) -> SdResult<PublishResult>` và `fn finalize(repo: &LocalRepo, pending: &PendingPublish) -> SdResult<bool>` (trả về `branch_updated`)

- [ ] **Step 1: Viết test thất bại** (dùng `env()`, `commit_files`, `user`, `MockDriveClient::clone_as`, `expire_lock`; `commit_files` của test_support vẫn dùng `stage_paths` + `commit`, được phép):

```rust
#[tokio::test] async fn publish_squashes_drafts_into_one_drive_commit() {
    // commit_files a; push(main) baseline; c0 = head
    // commit_files d1, d2, d3
    // r = publish(.., "Feature X", None)
    // r.drafts_folded == 3; r.branch_updated
    // remote refs.json heads["main"] == r.push.commit == local refs/heads/main == refs/remotes/drive/main
    // read_commit(r.push.commit).parents == [c0]; source == Publish
    // repo.drafts() is empty; read_pending is None
    // unpacked pack of r.push.pack_id (same method as Task 2 test) does not contain d1..d3 ids
    // Drive live tree has the d3 file contents
}
#[tokio::test] async fn publish_new_branch_parents_on_published_main() {
    // main published at m; checkout -b feat; commit f1; publish
    // remote heads["feat"] parents == [m]
}
#[tokio::test] async fn publish_after_pull_merge_has_single_parent() {
    // alice publishes p1; bob clones, alice publishes p2; bob commits b1, pull (merge) ,
    // bob publish -> parents == [p2]
}
#[tokio::test] async fn publish_merge_of_published_branch_keeps_two_parents_and_small_pack() {
    // main published m; feat published f; checkout main; merge feat (clean, not ff:
    //   main also has a draft) ; publish -> parents == sorted([m, f]);
    //   new pack holds exactly the publish commit + its new tree/blobs
}
#[tokio::test] async fn interrupted_publish_resumes_same_commit_and_replays_new_drafts() {
    // drafts d1,d2; write PUBLISH_PENDING by calling build_publish_commit + write file
    //   directly (simulate crash before push)
    // publish(..) -> Err containing "--resume"
    // commit_files d3 (user keeps working)
    // r = publish_resume(..) -> r.push.commit == pending.commit; r.branch_updated
    // local main: head commit message "d3", its parent == pending.commit, tree unchanged
    // read_pending is None
}
#[tokio::test] async fn publish_rejected_by_remote_clears_pending() {
    // bob publishes first; alice (behind, with a draft) publish -> Err(DivergedRemote); read_pending None
    // after alice pulls: web edit on the Drive live tree (as in push.rs web-drift tests);
    //   fetch turns it into a drive-web commit, so publish -> Err(DivergedRemote); read_pending None
    // finish(): call it directly with a pending + Err(WebDriftExists) -> pending cleared;
    //   with Err(LockHeld{..}) -> pending kept
}
```

- [ ] **Step 2: Chạy test, xác nhận thất bại**

Run: `cargo test --lib sync::publish`
Expected: lỗi biên dịch (module chưa có).

- [ ] **Step 3: Cài đặt** `src/sync/publish.rs`:
  - `publish`: (1) có pending → `Other("an interrupted publish is pending; run `sd publish --resume`")`; (2) HEAD phải là nhánh `B`; (3) `fetch`; (4) nếu `refs/remotes/drive/B` có, có trong store, và `find_lca(remote, head) != Some(remote)` → `DivergedRemote`; (5) `build_publish_commit`; (6) ghi pending; (7) `push_commit(B, commit)`; (8) xử lý kết quả bằng `finish`.
  - `publish_resume`: không có pending → `push(repo, client, true)`, bọc thành `PublishResult`. Có pending: nếu lock hiện tại có `in_progress_target_commit == pending.commit` → `push(repo, client, true)`, ngược lại `push_commit(pending.branch, pending.commit)`; rồi `finish`.
  - `finish(repo, pending, result)`: lỗi `DivergedRemote` | `WebDriftExists` → xóa pending, trả lỗi; lỗi khác → giữ pending, trả lỗi. Thành công → `finalize`, xóa pending.
  - `finalize` (thuật toán): đọc `refs/heads/B` = `h`. Nếu `h == draft_head` → ghi ref = `commit`, `branch_updated = true`. Ngược lại đi theo cha đầu tiên từ `h` đến `draft_head`; nếu gặp commit merge hoặc không tới được `draft_head` → không đổi nhánh, `branch_updated = false`. Nếu tới được: dựng lại từng commit từ dưới lên, giữ nguyên mọi trường trừ `parents[0]` (commit thấp nhất trỏ tới `commit`, các commit sau trỏ tới bản dựng lại liền dưới), ghi ref = commit trên cùng mới, `branch_updated = true`. Không đụng thư mục làm việc hay index (cây không đổi).
  - `run_doctor`: nếu `read_pending` có → với `recover` gọi `publish_resume` và thêm note `"recovered interrupted publish of {commit} on '{branch}'"`, ngược lại thêm issue `"interrupted publish of {commit} on '{branch}'; run `sd publish --resume`"`. Đổi chữ `sd push --resume` trong issue hiện có thành `sd publish --resume`.

- [ ] **Step 4: Chạy test** — `cargo test --lib sync` → PASS; `cargo test` → PASS.

- [ ] **Step 5: Commit**

```bash
git add src/sync/publish.rs src/sync/mod.rs src/sync/lifecycle.rs
git commit -m "feat(sync): sd publish squashes drafts into one Drive commit, with resume"
```

---

### Task 4: Lệnh CLI

**Files:**
- Modify: `src/cli/mod.rs:43-180` (enum `Cmd` + dispatch)
- Modify: `src/cli/local_cmds.rs`
- Modify: `src/cli/remote_cmds.rs:152-160` (`push` → `publish`)
- Test: `tests/local_vcs.rs` (cập nhật 2 test hiện có + 1 test mới)

**Interfaces:**
- Consumes: Task 1 (`commit_all, amend, uncommit, drafts, worktree_changes, diff_head_worktree, published_commits`), Task 3 (`publish, publish_resume, read_pending`), `stage_paths` (cho `resolve`), `remove_paths(paths, false)`.
- Produces (bề mặt CLI, đúng theo spec §5):
  - `Commit { #[arg(short='m', long)] message: String }` → `commit_all`
  - `Amend { #[arg(short='m', long)] message: Option<String> }`
  - `Uncommit`
  - `Drafts`
  - `Publish { #[arg(short='m', long, required_unless_present="resume")] message: Option<String>, #[arg(long)] description: Option<String>, #[arg(long)] resume: bool }`
  - `Resolve { #[arg(required = true)] paths: Vec<PathBuf> }` → `stage_paths`
  - `Rm { #[arg(required = true)] paths: Vec<PathBuf> }` (bỏ `--cached`)
  - `Diff` (bỏ `--staged`) → `diff_head_worktree`
  - Bỏ `Add`, `Push`.

- [ ] **Step 1: Cập nhật / viết test thất bại** trong `tests/local_vcs.rs`:
  - Trong hai test hiện có: xóa mọi `sd add ...`; `diff --staged` → `diff`; bước gỡ xung đột dùng `sd resolve f.txt`; thông báo trong `status` khi xung đột chứa `"sd resolve"`.
  - Test mới:

```rust
#[test]
fn cli_draft_workflow_commit_amend_uncommit_drafts() {
    // init; write a.txt; status stdout contains "new file:   a.txt"
    // commit -m one; status contains "clean" and "1 draft"
    // write b.txt; amend  -> success; drafts stdout contains "one" exactly once
    // amend -m uno; log --oneline contains "uno" and "[draft]"
    // uncommit; status contains "a.txt" and "b.txt" as new files; drafts stdout contains "no drafts"
    // add  -> failure (unknown subcommand); push -> failure
    // publish -m x  -> failure code 1 (repo not linked to Drive)
}
```

- [ ] **Step 2: Chạy test, xác nhận thất bại**

Run: `cargo test --test local_vcs`
Expected: FAIL (lệnh `amend`/`uncommit`/`drafts`/`resolve` chưa có).

- [ ] **Step 3: Cài đặt**
  - `status`: dòng nhánh như cũ; xung đột → `"Unmerged paths (fix, `sd resolve <path>`, then `sd commit`):"`; `worktree_changes` khác rỗng → `"Changes (will be included in the next `sd commit`):"` với tiền tố `new file:` / `modified:` / `deleted:` như hiện tại; khi sạch → `"nothing to commit, working tree clean"`; cuối cùng, nếu `drafts().len() = n > 0` → `"{n} draft(s) not published; run `sd publish -m <title>`"`.
  - `drafts`: mỗi bản nháp một dòng `"{oid7} {first line}"` mới nhất trước, rồi `"public base: {oid7}"` cho từng mục của `public_frontier()` (hoặc `"public base: (none)"`); không có nháp → `"no drafts"`.
  - `log`: tag `[drive-web]` như cũ, thêm `[publish]` cho `CommitSource::Publish` và `[draft]` cho commit không thuộc `published_commits()` (tính một lần).
  - `amend`/`uncommit`/`commit`: in `"[{oid7}] {first line}"` giống `commit` hiện tại.
  - `publish` (async, trong `remote_cmds.rs` thay `push`): gọi `publish` hoặc `publish_resume`; in `"Published {n} draft(s) as {oid7} to {branch} (live tree: {c} created, {u} updated, {m} moved, {t} trashed)"`; nếu `!branch_updated` thêm cảnh báo `"warning: local branch moved during publish; run `sd pull` to sync it"`.

- [ ] **Step 4: Chạy test** — `cargo test` → PASS; `cargo clippy --all-targets -- -D warnings` → không cảnh báo.

- [ ] **Step 5: Commit**

```bash
git add src/cli tests/local_vcs.rs
git commit -m "feat(cli): replace add/push with commit-all, amend, uncommit, drafts, resolve, publish"
```
