# Design: Làm gọn lõi và tối ưu trải nghiệm hằng ngày cho `sd`

- **Ngày:** 2026-12-09
- **Phạm vi:** Dự án cỡ vừa (3 mảng gắn kết: Dọn lõi local không-staging, Tối ưu Drive sync, Bổ sung UX CLI hằng ngày)
- **Trạng thái:** Đã duyệt

## 1. Bối cảnh & Mục tiêu (Intent & Why)

`sd` (`sourcedriver` v0.1.0) đã định hình mô hình quản lý phiên bản theo kiểu Sapling (draft stack + publish 1 commit lên Google Drive live tree + phát hiện chỉnh sửa trên Drive Web), nhưng bên dưới vẫn còn nhiều di sản từ thiết kế ban đầu kiểu Git có staging area và một số thao tác thừa trên Drive API làm trải nghiệm sử dụng hằng ngày bị chậm và khựng.

Mục tiêu của đợt cải tiến này là làm `sd` **gọn ở phần lõi** và **mượt khi dùng hằng ngày**:
- Loại bỏ hoàn toàn phần state/code chết không còn khớp với mô hình không-staging (`.sd/index.json`, `.sd/drive_state.json`).
- Cắt bỏ các lượt quét đĩa và quét Google Drive lặp lại không cần thiết trong `status`, `publish`, `repos` và `list_subtree`.
- Lấp đủ các thao tác cơ bản đang thiếu khi dùng CLI hằng ngày (short commit hash, hoàn tác file, hủy merge, xem nội dung commit, cấu hình author/gdoc_mode, publish 1 bước `-a`, phản hồi tiến độ nhẹ).

## 2. Mục tiêu, Phi mục tiêu & Điều cần tránh

### Mục tiêu (Goals)
- Giữ nguyên mô hình workflow hiện tại (`draft + publish + branch/merge`) và giữ lệnh `sd rm`.
- Giữ **tương thích 100%** với cấu trúc `.sd/` hiện có trên Google Drive (`format_version: 1`, `repo.json`, `refs.json`, `lock.json`, `packs/`).
- Repo local cũ đã tạo trước đó (có sẵn `.sd/index.json`, `.sd/drive_state.json`) mở và chạy bình thường mà không cần migrate thủ công.
- Không thêm crate dependency nặng ngoài `Cargo.toml` hiện tại.

### Phi mục tiêu (Non-goals)
- Chưa làm đồng bộ delta qua Google Drive Changes API hay nén/GC pack trên Drive (để dành cho bài toán repo lớn sau này).
- Chưa hỗ trợ Google Shared Drives (Team Drives).
- Chưa xây dựng TUI phức tạp hay progress bar đa dòng.

### Điều cần tránh (Anti-goals)
- Làm hỏng dữ liệu working tree khi chạy `restore`, `merge --abort`, `checkout`, hay `publish -a`.
- Làm bẩn `stdout` bằng thông điệp tiến độ (mọi log tiến độ phải đi ra `stderr` để giữ `stdout` sạch cho scripting/pipe).
- Để `sd publish` âm thầm ghi đè chỉnh sửa trên Drive Web khi cắt giảm số lần quét.

## 3. Ràng buộc (Constraints)
- Ngôn ngữ: Rust (edition 2021), giữ nguyên các crate hiện có trong `Cargo.toml`.
- Tương thích đa nền tảng (Windows + Linux/macOS), giữ nguyên kiểm tra tên file hợp lệ và case-insensitive collision.
- Drive API concurrency cap hiện tại: `MAX_CONCURRENT_REQUESTS = 5`, `SYNC_CONCURRENCY = 4`, `DOWNLOAD_CONCURRENCY = 4`.

## 4. Các phương án đã cân nhắc (Approaches)

1. **Phương án 1 — Dọn sạch lõi không-staging (Đã chọn):**
   - Xóa hẳn `Index`, `.sd/index.json`, `stage_paths`, `diff_staged`, `diff_worktree` khỏi `src/core/repo.rs` và `src/core/merge.rs`. Mọi thao tác làm việc trực tiếp giữa `HEAD` tree, working tree và `merge_conflicts.json`.
   - Áp dụng đầy đủ tối ưu Drive sync (bỏ `.sd/drive_state.json`, bỏ qua `.sd` trong `list_subtree`, 1 lần quét live tree trong `publish`, song song hóa `repos`, cache `current_user`) và bổ sung bộ CLI hằng ngày.
   - *Đánh đổi:* Phải sửa sâu `repo.rs`/`merge.rs` và cập nhật lại các unit test cũ đang gọi `stage_paths`/`load_index`, nhưng codebase thật sự sạch, loại bỏ nguồn gây lệch state giữa `index` và `HEAD`, đồng thời làm `restore` và `merge --abort` đơn giản, chắc chắn hơn hẳn.
2. **Phương án 2 — Giữ lớp `Index` nội bộ, chỉ tối ưu bề mặt & tốc độ:**
   - Giữ `.sd/index.json` để tránh sửa các test cũ; chỉ viết đường đi thẳng `HEAD ↔ đĩa` cho `sd status` và áp dụng phần tối ưu Drive + CLI tương tự Phương án 1.
   - *Đánh đổi:* Ít đụng code cũ hơn, nhưng tiếp tục phải nuôi lớp staging thừa trong `repo.rs`/`merge.rs` và mọi lệnh mới (`restore`, `merge --abort`) vẫn phải đồng bộ thêm `index.json`.
3. **Phương án loại bỏ — Biến `drive_state.json` thành cache delta sync qua Drive Changes API:**
   - Phù hợp cho repo hàng nghìn file nhưng làm phức tạp hóa phần sync và tăng rủi ro lệch cache, đi ngược mục tiêu làm gọn cho dùng hằng ngày.

**Lý do chọn Phương án 1:** `sd` còn ở v0.1.0 với kích thước gọn, dọn dứt điểm `.sd/index.json` ngay lúc này giúp mô hình trong code khớp hoàn toàn với mô hình Sapling bên ngoài và giảm nợ kỹ thuật cho mọi tính năng sau này.

---

## 5. Thiết kế chi tiết

### 5.1. Dọn lõi Local không-staging (`src/core/`)

#### A. Xóa bỏ `.sd/index.json` và lớp staging cũ
- Xóa `Index`, `IndexEntry`, `load_index`, `save_index`, `stage_paths`, `diff_worktree`, `diff_staged`, và `StatusReport` (cấu trúc 3 tầng `staged`/`unstaged`/`untracked`) khỏi `src/core/repo.rs`.
- `LocalRepo::init()` không còn tạo `.sd/index.json` và `.sd/drive_state.json`.
- Repo cũ trên đĩa còn tồn tại `.sd/index.json` hoặc `.sd/drive_state.json` sẽ bị bỏ qua hoàn toàn khi vận hành bình thường; `sd doctor` ghi nhận chúng ở mục `notes` (không coi là lỗi), và `sd doctor --recover` sẽ dọn xóa hai file cũ này.

#### B. `status()` 1 lượt duy nhất (Single-pass)
- Thay cặp gọi kép `repo.status()` + `repo.worktree_changes()` bằng một phương thức duy nhất:
  `LocalRepo::status(&self) -> SdResult<WorktreeStatus>` trả về:
  - `branch: Option<String>`
  - `head_commit: Option<ObjectId>`
  - `changes: WorktreeChanges` (`added`, `modified`, `deleted` — đã sắp xếp)
  - `conflicts: Vec<String>`
  - `in_merge: bool` (`MERGE_HEAD` tồn tại hoặc `!conflicts.is_empty()`)
- Thuật toán 1 lượt:
  1. Đọc `HEAD` tree (nếu chưa có commit thì tree rỗng) và quét working tree 1 lần theo `IgnoreMatcher` (tôn trọng `.sdignore`, `.sd/`, `.git/`).
  2. Với mỗi entry trong `HEAD` tree:
     - Không có trên đĩa → `deleted`.
     - Có trên đĩa → kiểm tra `metadata.len() != entry.size` hoặc `executable != entry.executable` trước; nếu khác thì xếp ngay vào `modified` (không cần đọc/hash); nếu bằng thì mới đọc file tính SHA-256 so với `entry.blob`.
  3. Với mỗi file quét được trên đĩa không có trong `HEAD` tree → `added`.
- `worktree_changes()` trở thành wrapper gọi `self.status().map(|s| s.changes)` (hoặc gọi thẳng hàm nội bộ không cần load branch/conflicts), đảm bảo `sd status` chỉ quét đĩa **1 lần duy nhất**.
- Khi `in_merge == true` và không còn conflict, `sd status` hiển thị dòng nhắc đang trong quá trình merge (`All conflicts fixed; run sd commit to conclude merge, or sd merge --abort to cancel`).

#### C. Snapshot trực tiếp cho `commit_all`, `amend`, `uncommit`
- Thêm `LocalRepo::snapshot_worktree(&self) -> SdResult<Tree>`:
  - *(Đề xuất kỹ thuật / design call)* Giữ đúng ngữ nghĩa đang có của repo (`repo.rs:1798`): các file **đã được track trong `HEAD`** vẫn tiếp tục được theo dõi cho đến khi bị xóa trên đĩa hoặc chạy `sd rm`, kể cả khi người dùng mới thêm pattern khớp chúng vào `.sdignore` (nhất quán 100% với `status()` ở mục B). Các file chưa từng track sẽ bị `IgnoreMatcher` bỏ qua.
  - Quét working tree theo `IgnoreMatcher`, đồng thời kiểm tra mọi entry đang có trong `HEAD` tree trên đĩa (nếu còn tồn tại trên đĩa thì giữ và hash lại nội dung mới nhất bất kể `.sdignore`), kiểm tra đường dẫn và `detect_case_collisions`.
  - Với mỗi file: đọc nội dung, gọi `store.write_blob(&bytes)` (đã idempotent), ghi nhận `TreeEntry` (path, blob, md5, size, executable).
  - Trả về `Tree::new(entries)`.
- `commit_all(message)`:
  - Chặn nếu `merge_conflicts.json` còn phần tử (`SdError::MergeConflicts`), chặn nếu `message.trim().is_empty()`.
  - Gọi `snapshot_worktree()` → `tree_oid`.
  - Nếu không đang merge (`MERGE_HEAD` không có) và `tree_oid == head_tree_oid`, báo lỗi `"nothing to commit, working tree clean"`.
  - Tạo `Commit` với `parents = [HEAD]` (hoặc `[HEAD, MERGE_HEAD]` nếu đang merge), ghi object, cập nhật `HEAD`, xóa `MERGE_HEAD` và `merge_conflicts.json`.
- `amend(message)`:
  - Kiểm tra `rewritable_head("amend")` (chặn khi đang merge hoặc `HEAD` đã publish).
  - Gọi `snapshot_worktree()` → `tree_oid`; lỗi `"nothing to amend"` nếu `tree_oid == old.tree && message.is_none()`.
  - Ghi commit mới với `old.parents`, cập nhật `HEAD`.
- `uncommit()`:
  - Kiểm tra `rewritable_head("uncommit")`, yêu cầu có `old.parents[0]`.
  - Chỉ cập nhật `HEAD` lùi về `parent` (không cần đụng index; toàn bộ thay đổi của draft vừa bỏ tự nhiên hiện thành thay đổi chưa commit).

#### D. `materialize_tree`, `merge`, `resolve`, `rm` không dùng index
- `is_path_dirty_for_transition(path, base_opt, will_write_to_disk, deleted_paths)` so sánh trực tiếp đĩa với `base_opt` (entry trong `HEAD` tree):
  - `Some(b)`: dirty nếu file không tồn tại trên đĩa, hoặc kích thước / executable / SHA-256 khác `b`.
  - `None`: dirty nếu `will_write_to_disk` và trên đĩa có file/thư mục chưa bị xóa hoặc có file chặn đường dẫn cha.
- `materialize_tree()` và `apply_conflicted_merge()` chỉ cập nhật file trên đĩa (không chạm index).
- `sd resolve <paths...>` (`LocalRepo::resolve_conflicts(&self, paths: &[&Path])`):
  - Xóa các conflict khớp với `<paths...>` (hỗ trợ file, thư mục prefix, hoặc `.`) khỏi `merge_conflicts.json` (xóa file JSON khi rỗng).
  - Báo lỗi nếu một pathspec không khớp conflict nào đang mở.
  - Không tự xóa file sidecar `.remote-conflict` (để người dùng chủ động xóa hoặc giữ).
- `sd rm <paths...>` (`LocalRepo::remove_paths(&self, paths: &[&Path])`):
  - Chặn xóa repo root (`.`).
  - Khớp với các file tồn tại trên đĩa (tôn trọng implicit `.sd`/`.git`), hoặc path đang nằm trong `HEAD` tree / `merge_conflicts.json`.
  - Xóa file trên đĩa (dọn thư mục cha rỗng) và xóa khỏi `merge_conflicts.json` nếu có. Báo lỗi nếu pathspec không khớp gì.
- Cập nhật các unit test cũ trong `src/core/repo.rs`, `src/core/merge.rs`, `src/sync/test_support.rs` từ `stage_paths` + `commit` sang `commit_all`.

---

### 5.2. Tối ưu Google Drive Sync (`src/drive/`, `src/sync/`)

#### A. Bỏ `.sd/drive_state.json`
- Xóa `DriveEntryState`, `DriveState`, `load_drive_state`, `save_drive_state` khỏi `src/core/repo.rs` và bỏ lời gọi `save_drive_state` ở cuối `push_locked()` trong `src/sync/push.rs` (tiết kiệm 1 lần quét toàn cây Drive sau mỗi `publish`).

#### B. Bỏ qua `.sd` ngay trong `list_subtree`
- Trong `HttpDriveClient::list_subtree(root_folder_id)` (`src/drive/http.rs`) và `MockDriveClient::list_subtree(root_folder_id)` (`src/drive/mock.rs`): khi duyệt con trực tiếp của `root_folder_id`, bỏ qua hoàn toàn thư mục con có `name == ".sd"` (không thêm vào danh sách trả về và không đệ quy vào `.sd/` hay `.sd/packs/`).

#### C. Giảm `sd publish` từ 4 lần quét Drive xuống 1 lần
- Tách hàm nội bộ `fetch_packs_and_refs(repo, client)` trong `src/sync/fetch_pull.rs`: chỉ kiểm tra lock `InterruptedPush`, tải các `.sdpack` còn thiếu và cập nhật `refs/remotes/drive/*` (không quét live tree).
  - `fetch()` (dùng cho `sd fetch`, `sd pull`) vẫn gọi `fetch_packs_and_refs()` rồi chạy `detect_and_build_web_commit()` như cũ.
- `publish()` (`src/sync/publish.rs`):
  - Gọi `fetch_packs_and_refs()` thay vì `fetch()` đầy đủ để phát hiện `DivergedRemote` sớm trước khi ghi `PUBLISH_PENDING`.
  - Trong `push_locked()` (`src/sync/push.rs`):
    - Nếu `is_default`: thực hiện **đúng 1 lần** `scan_live_tree()` dưới lock.
      - Nếu `!resuming`: kiểm tra `classify_changes(&scan.entries, &tree_map(base.as_ref()))`; nếu có thay đổi web thì trả về `SdError::WebDriftExists` (đồng thời `finish()` tự xóa `PUBLISH_PENDING` và nhả lock).
      - Sau khi upload pack, truyền thẳng `&scan` vào `sync_live_tree(..., &scan, &tree)` thay vì quét lại lần nữa.
    - Nếu không phải `default_branch` (ví dụ feature branch): **0 lần** `scan_live_tree()`.
- *Thay đổi hành vi nhỏ có chủ đích:* Khi có chỉnh sửa Drive Web chưa pull mà người dùng chạy `sd publish` trên `main`, lệnh sẽ trả về `SdError::WebDriftExists` ngay (nhanh hơn và thông báo chính xác hơn) thay vì âm thầm tạo `C_web` trong bước `fetch` rồi báo `DivergedRemote`. Cập nhật test `publish_rejected_by_remote_clears_pending` tương ứng.

#### D. Song song hóa `sd repos` & Cache `current_user()`
- Trong `lifecycle::list_remote_repos` (`src/sync/lifecycle.rs`): duyệt kiểm tra `.sd/repo.json` cho các thư mục gốc/shared song song bằng `futures_util::stream::iter(...).map(...).buffer_unordered(5)`.
- Trong `HttpDriveClient` (`src/drive/http.rs`): thêm field `cached_user: tokio::sync::OnceCell<DriveUser>` để `/about` chỉ gọi tối đa 1 lần trong suốt vòng đời client.

---

### 5.3. Cải tiến CLI & UX hằng ngày (`src/cli/`, `src/core/`, `src/auth/`)

#### A. Short Commit Hash & Revision Resolution
- Thêm `ObjectStore::resolve_commit_prefix(&self, prefix: &str) -> SdResult<ObjectId>`:
  - Chuẩn hóa lowercase; chấp nhận độ dài từ 4 đến 64 ký tự hex (`0-9a-f`).
  - Nếu đủ 64 ký tự: kiểm tra file commit tồn tại trực tiếp.
  - Nếu 4..64 ký tự: duyệt thư mục `.sd/objects/commits/<prefix[0..2]>/`, lọc các file khớp tiền tố `prefix[2..]`.
  - `0` kết quả → lỗi không tìm thấy; `1` kết quả → trả về `ObjectId`; `>1` kết quả → lỗi nhập nhằng kèm danh sách các hash trùng (rút gọn 12 ký tự).
- Thêm `LocalRepo::resolve_revision(&self, spec: &str) -> SdResult<ObjectId>` theo thứ tự ưu tiên:
  1. `"HEAD"` → `resolve_head_commit()`
  2. Nhánh local `refs/heads/<spec>`
  3. Remote tracking ref `refs/remotes/<spec>` (ví dụ `drive/main`)
  4. `store.resolve_commit_prefix(spec)`
- Áp dụng cho `sd checkout <target>` (ưu tiên kiểm tra nhánh local trước để gắn `HeadState::Branch`, nếu không phải nhánh thì resolve revision để `HeadState::Detached`), `sd show [rev]`, và `sd diff [rev]`.

#### B. `sd restore [--all] [paths...]`
- CLI: `sd restore --all` hoặc `sd restore <paths...>` (`--all` xung đột với `<paths>`).
- Chặn khi đang trong trạng thái merge (`MERGE_HEAD` tồn tại hoặc còn conflicts), hướng dẫn dùng `sd merge --abort`.
- Khôi phục các file bị sửa hoặc bị xóa về đúng nội dung và quyền executable trong `HEAD` tree (tạo lại thư mục cha nếu đã bị xóa).
- Không xóa file untracked/mới thêm (`--all` chỉ khôi phục file đã được track trong `HEAD`).
- Báo lỗi nếu pathspec truyền vào không khớp bất kỳ file nào trong `HEAD`.

#### C. `sd merge --abort`
- Cập nhật `Cmd::Merge`: `branch: Option<String>`, `--allow-unrelated-histories` (xung đột `--abort`), `--abort: bool` (yêu cầu có `branch` hoặc `--abort`).
- Hành vi `LocalRepo::merge_abort(&self)` *(đề xuất kỹ thuật / design call để giữ nguyên các bất biến an toàn worktree của `merge.rs`)*:
  - Kiểm tra có `MERGE_HEAD` hoặc `merge_conflicts.json`; nếu không có → báo lỗi `"no merge in progress"`.
  - Đọc `merge_conflicts.json` (nếu có) và xóa mọi file sidecar trong `remote_copy_path` (dọn thư mục cha rỗng).
  - Nếu có `MERGE_HEAD`: tính lại 3-way merge plan qua `find_lca(HEAD, MERGE_HEAD)` + `build_merge_plan` để khoanh vùng chính xác các đường dẫn thực sự bị merge chạm tới (bảo toàn nguyên vẹn file untracked và các sửa đổi chưa commit ở file không liên quan đến merge):
    - Các path thuộc nhóm `WriteExisting` (file chỉ có ở `target_tree` và được merge ghi mới ra đĩa) → xóa khỏi đĩa và dọn thư mục cha rỗng.
    - Các path thuộc nhóm bị merge ghi đè hoặc xóa (`WriteMergedText`, `ConflictText`, `ConflictBinary`, `DeleteLocal`) → khôi phục lại đúng nội dung và quyền executable từ `HEAD` tree (nếu có trong `HEAD`).
  - Trường hợp ngoại lệ chỉ còn `merge_conflicts.json` mà thiếu `MERGE_HEAD` → xóa sidecar (nếu có) và khôi phục các path nằm trong `merge_conflicts.json` về trạng thái `HEAD` tree (hoặc xóa nếu không có trong `HEAD`).
  - Cuối cùng xóa `MERGE_HEAD` và `merge_conflicts.json`.

#### D. `sd show [rev]` và `sd diff [rev]`
- `sd show [rev]` (mặc định `HEAD`):
  - Resolve commit, in header: `commit <oid> [tag]` (`[draft]`/`[publish]`/`[drive-web]`), dòng `Merge: <p0> <p1>` nếu nhiều hơn 1 parent, `Author`, `Date`, nội dung `message`.
  - In unified diff giữa `parents[0]` tree (hoặc tree rỗng nếu là root commit) và tree của commit đó, dùng lại `diff_trees` + `format_unified_diff`.
- `sd diff [rev]`:
  - Không có đối số: giữ nguyên hành vi cũ (unified diff giữa `HEAD` và working tree).
  - Có `[rev]`: unified diff giữa tree của commit `<rev>` và working tree hiện tại.

#### E. Tự động điền Author từ Google & `sd config`
- Mở rộng `StoredTokens` (`src/auth/token_store.rs`) thêm `#[serde(default)] pub account_name: Option<String>` (tương thích ngược hoàn toàn với `tokens.json` cũ).
- Trong `OAuthFlow::login_loopback` (`src/auth/oauth.rs`), đổi `ABOUT_URL` thành `user(displayName,emailAddress)` để lưu cả `account_name` và `account_email`.
- Khi `sd init` hoặc `sd clone` khởi tạo `.sd/config.json`:
  - Thứ tự ưu tiên author: biến môi trường (`SD_AUTHOR_NAME`/`SD_AUTHOR_EMAIL`, `GIT_AUTHOR_*`) → thông tin tài khoản Google trong `StoredTokens` (không cần gọi mạng thêm; riêng `clone` nếu `StoredTokens` chưa có tên thì có thể lấy từ `client.current_user()`) → fallback OS username / `user@sourcedriver.local`.
- Thêm lệnh `sd config`:
  - `sd config` / `sd config list`: in cấu hình local (`author.name`, `author.email`, `default_branch`, `remote.folder_id`).
  - `sd config get <key>`: hỗ trợ `author.name`, `author.email`, `default_branch`, và `gdoc_mode` (đọc từ remote `.sd/repo.json` nếu đã link).
  - `sd config set <key> <value>`:
    - `author.name`, `author.email`: kiểm tra không rỗng, lưu vào `.sd/config.json`.
    - `gdoc_mode`: chấp nhận `pointer` hoặc `ignore`; yêu cầu repo đã link và user có quyền Editor; cập nhật `.sd/repo.json` dưới `LockGuard::acquire(..., "config", ...)`.

#### F. `sd publish -a -m <title>`
- Thêm flag `-a` / `--all` vào `Cmd::Publish` (xung đột với `--resume`).
- Khi truyền `-a`: nếu working tree có thay đổi chưa commit (và không có conflict hay merge đang dở), tự động gọi `repo.commit_all(title)` trước khi chạy `publish`.
- Nếu bước `publish` bị remote từ chối (`DivergedRemote`, `WebDriftExists`, `LockHeld`), draft mới tạo vẫn an toàn trên nhánh local để người dùng `sd pull` rồi publish lại (không mất thay đổi).
- Khi không truyền `-a` và working tree có thay đổi, giữ nguyên hành vi chặn an toàn nhưng gợi ý thêm: `run sd commit, sd amend, or sd publish -a -m <title>`.

#### G. Phản hồi tiến độ nhẹ ra `stderr`
- Tạo cơ chế báo tiến độ đơn giản (ví dụ `pub type ProgressFn = Arc<dyn Fn(&str) + Send + Sync>` hoặc helper nhỏ ghi ra `stderr` chỉ khi CLI chạy tương tác/được bật, mặc định no-op trong library/tests để không làm ồn output test).
- In các mốc ngắn gọn trên `stderr` cho lệnh gọi mạng (`sd repos`, `sd clone`, `sd fetch`, `sd pull`, `sd publish`, `sd status --remote`, `sd doctor`), ví dụ:
  - `Scanning Google Drive...`
  - `Downloading 2 pack(s)...`
  - `Syncing live tree (3 created, 1 updated, 0 moved, 1 trashed)...`
- Không ghi bất kỳ dòng tiến độ nào ra `stdout`.

---

## 6. Phần để lại cho bước lập kế hoạch & triển khai (Left to the builder)
- Chi tiết chia nhỏ từng commit/task và thứ tự refactor các test cũ sau khi gỡ `Index`.
- Định dạng chính xác từng câu thông báo lỗi/tiến độ (miễn rõ ràng, nhất quán với phong cách CLI hiện có của `sd`).
- Cách thiết kế nội bộ của callback progress (truyền tham số optional hay struct `SyncOptions` nhẹ) sao cho gọn nhất mà không làm cồng kềnh chữ ký hàm sync.
