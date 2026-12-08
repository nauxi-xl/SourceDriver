# Tài liệu Thiết kế: SourceDriver (`sd`)

**Ngày tạo**: 2026-12-08  
**Trạng thái**: Đã phê duyệt (Approved)  
**Ngôn ngữ triển khai**: Rust (single compiled binary `sd`)

---

## 1. Mục tiêu & Lý do (Intent & Why)

**SourceDriver (`sd`)** là một công cụ dòng lệnh (CLI) quản lý mã nguồn và tài liệu có trải nghiệm giống Git, nhưng sử dụng **Google Drive** làm kho lưu trữ từ xa (remote) thay cho GitHub/GitLab.

Lý do cốt lõi của dự án:
- **Làm việc nhóm trong hệ sinh thái Google**: Tận dụng sẵn cơ chế phân quyền, chia sẻ thư mục, xem trước, bình luận và lưu trữ file của Google Drive mà không cần dựng hạ tầng Git server riêng.
- **Mở xem và tương tác trực tiếp trên Google Drive Web**: Mỗi repository là một thư mục trên Google Drive với cây thư mục và tập tin thực tế được giữ nguyên vẹn (không đóng gói hay mã hóa thành các file blob khó đọc), giúp cả lập trình viên lẫn thành viên không rành kỹ thuật (PM, designer, cộng tác viên) có thể mở xem, upload, sửa hoặc xóa file trực tiếp trên web Drive.
- **Không bị ràng buộc bởi định dạng nội bộ `.git`**: Giữ quy trình làm việc quen thuộc như Git (`init`, `clone`, `status`, `add`, `commit`, `branch`, `checkout`, `merge`, `push`, `pull`, `log`), nhưng thiết kế cấu trúc lưu trữ tối ưu riêng cho Google Drive API v3 và đồng bộ hai chiều với thao tác trên web.

---

## 2. Mục tiêu, Phi mục tiêu và Phản mục tiêu

### 2.1 Mục tiêu (Goals)
- Mỗi thư mục ở gốc Google Drive (`My Drive`) của người tạo repo đại diện cho một repository (đồng thời hỗ trợ thành viên nhóm tìm thấy repo qua mục `Shared with me` hoặc liên kết qua `folderId`/URL Drive).
- Cây thư mục hiển thị trực tiếp trên Drive phản ánh trạng thái sạch của nhánh mặc định (`main`), cho phép mở xem file bình thường.
- Thư mục metadata ẩn logic `.sd/` bên trong thư mục repo trên Drive lưu toàn bộ lịch sử commit và các nhánh khác.
- Hỗ trợ đồng bộ hai chiều:
  - Thành viên dùng CLI thực hiện `commit`, `branch`, `merge`, `push`, `pull`.
  - Thành viên chỉnh sửa, thêm hoặc xóa file trực tiếp trên web Drive và CLI có thể `pull` các thay đổi đó về local dưới dạng lịch sử commit nhất quán.
- Đóng gói thành một file thực thi Rust (`sd`) duy nhất, chạy ổn định trên Windows và Unix (macOS/Linux).

### 2.2 Phi mục tiêu (Non-Goals - v1)
- Tương thích định dạng nhị phân nội bộ của `.git` (không yêu cầu `git` CLI đọc được `.sd/`).
- Giao diện web riêng cho Pull Request, Code Review hay Issue Tracker.
- Cộng tác thời gian thực theo kiểu CRDT/Google Docs live cursor cho file code.
- Viết lại lịch sử đã push lên remote (`rebase`, `commit --amend` lên commit đã đẩy, `push --force` viết đè lịch sử chung).
- Hỗ trợ `submodule` hoặc server LFS tách biệt (Google Drive vốn lưu file nhị phân dung lượng lớn trực tiếp).
- Hỗ trợ Google Shared Drives (Team Drives trong Google Workspace) trong v1 — v1 tập trung vào My Drive (thư mục gốc) và Shared with me.

### 2.3 Phản mục tiêu (Anti-Goals)
- **Mất dữ liệu âm thầm**: Không bao giờ ghi đè âm thầm thay đổi từ web Drive, push song song từ hai người, hoặc push bị ngắt giữa chừng mà không cảnh báo/khôi phục.
- **Phụ thuộc vào File Revisions của Google Drive để lưu lịch sử**: Google Drive tự động xóa các phiên bản không ghim sau 30 ngày hoặc 100 bản sửa, không thể dùng làm nguồn lịch sử source control đáng tin cậy.
- **Ép người xem/đóng góp trên web phải cài CLI**: Người chỉ xem, bình luận hoặc thả file tài liệu lên Drive Web không cần biết đến `sd`.

---

## 3. Ràng buộc & Thực tế của Google Drive API v3

Thiết kế phải xử lý triệt để các đặc thù sau của Google Drive API v3:

1. **Phạm vi quyền OAuth (`OAuth Scope`)**:
   - Bắt buộc dùng scope `https://www.googleapis.com/auth/drive` (không dùng `drive.file`). Lý do: `drive.file` chỉ cho phép ứng dụng truy cập các file do chính ứng dụng đó tạo ra, nên CLI sẽ không đọc được file do thành viên upload hoặc tạo trực tiếp trên web Drive.
2. **Khám phá thư mục được chia sẻ (`Shared with me`)**:
   - Với người tạo repo, thư mục nằm ở `'root'`. Với đồng đội được chia sẻ, thư mục xuất hiện trong `sharedWithMe = true` chứ không nằm trong `'root'` của họ (trừ khi họ tự tạo shortcut).
   - Do đó `sd repos` và `sd clone` phải truy vấn cả `'root' in parents` lẫn `sharedWithMe = true` (tìm các thư mục có chứa thư mục con `.sd/` và file `.sd/repo.json`), đồng thời hỗ trợ truyền trực tiếp `folderId` hoặc URL thư mục Google Drive.
3. **Thư mục `.sd` hiển thị trên giao diện web Drive**:
   - Google Drive không có cơ chế ẩn thư mục bắt đầu bằng dấu chấm (`.`). Vì vậy `.sd/` sẽ hiển thị như một thư mục bình thường bên trong repo trên web Drive. (Người dùng web nên tránh tự ý chỉnh sửa bên trong `.sd/`).
4. **Không có transaction nguyên tử cho nhiều file**:
   - Drive API không hỗ trợ commit nhiều file cùng lúc một cách nguyên tử. Giao thức `push` phải ghi theo thứ tự an toàn và có trạng thái đánh dấu trong `lock.json` để phát hiện và phục hồi nếu bị rớt mạng/tắt máy giữa chừng.
5. **Drive cho phép trùng tên file trong cùng thư mục**:
   - Hai file có thể cùng tên trong một thư mục trên Drive với hai `fileId` khác nhau (ví dụ hai người cùng upload qua web). CLI phải phát hiện các file trùng đường dẫn và báo lỗi/cảnh báo rõ ràng để người dùng xử lý, tuyệt đối không ghi đè ngẫu nhiên một trong hai.
6. **File gốc của Google Workspace (`application/vnd.google-apps.*`)**:
   - Google Docs, Sheets, Slides không có luồng byte thô và không có `md5Checksum`. Cần có cơ chế đại diện riêng (chi tiết tại mục 5.6).
7. **Giới hạn API & Độ trễ (Quotas & Latency)**:
   - Hạn chế gọi hàng trăm request lẻ cho từng blob/tree bằng cách gom đối tượng mới mỗi lần push vào một gói `.sdpack` và gom trạng thái nhánh vào một file `refs.json`.
   - Giới hạn đồng thời (bounded concurrency) khoảng **4–6 worker** khi upload/download cây file.
   - Dùng **resumable upload** cho file có kích thước > 5 MB.
   - Áp dụng **exponential backoff + jitter** khi gặp HTTP `429` hoặc `403` (`rateLimitExceeded` / `userRateLimitExceeded`).
8. **Tính tương thích đường dẫn đa nền tảng**:
   - Đường dẫn nội bộ trong cây commit và `index.json` luôn chuẩn hóa theo POSIX UTF-8 (`dir/sub/file.txt`, phân cách bằng `/`).
   - Khi kéo file từ Drive Web về Windows, phải kiểm tra và cảnh báo nếu tên file chứa ký tự không hợp lệ trên Windows (`< > : " | ? *` hoặc tên dành riêng như `CON`, `PRN`), đồng thời xử lý chuẩn hóa Unicode hợp lý.

---

## 4. Các hướng kiến trúc đã cân nhắc & Quyết định

### Hướng A: Engine Content-Addressable tự xây dựng bằng Rust + Drive Sync Engine *(Được chọn)*
- **Mô tả**: Tự xây dựng engine quản lý phiên bản gọn nhẹ (blobs, flat trees, commits, refs) lưu cục bộ trong `.sd/` và đóng gói delta thành `.sdpack` trong `.sd/packs/` trên Drive, kết hợp một Drive Sync Engine ánh xạ `path ↔ fileId ↔ md5Checksum`.
- **Ưu điểm**:
  - Đồng nhất một nguồn sự thật, tối ưu trực tiếp cho Drive API (cập nhật tại chỗ theo `fileId`, xử lý đổi tên/di chuyển mà không làm gãy link chia sẻ trên Drive).
  - Xử lý tự nhiên các thay đổi trực tiếp từ web Drive bằng cách đối chiếu cây thực tế với commit đã đồng bộ gần nhất.
  - Biên dịch ra 1 binary Rust duy nhất, hiệu năng cao khi hash SHA-256/MD5, nén `zstd` và chạy đồng bộ bất đồng bộ.
- **Nhược điểm**: Phải tự triển khai các logic source control cốt lõi (index, diff, 3-way merge, commit graph).

### Hướng B: Bọc quanh `git` thật (Local `.git` + Sync bundle lên Drive) *(Loại bỏ)*
- **Mô tả**: Dùng `git` thật ở máy local, khi push thì tạo git bundle đẩy vào `.sd/` trên Drive và đồng bộ cây file ra ngoài.
- **Lý do loại bỏ**: Tạo ra "hai nguồn sự thật" tách biệt (bundle `.git` và cây file mở trực tiếp trên Drive). Khi có chỉnh sửa từ web Drive song song với nhánh local, việc kéo về, giải nén bundle, tổng hợp commit giả lập rồi đẩy lại toàn bộ/từng phần bundle rất chậm và dễ lệch pha giữa người dùng.

### Hướng C: Chỉ lưu manifest nhẹ + dựa vào Google Drive File Revisions *(Loại bỏ)*
- **Mô tả**: Chỉ lưu danh sách file theo commit và dùng Revisions API của Drive để lấy bản cũ.
- **Lý do loại bỏ**: Drive tự động xóa các revision không ghim sau 30 ngày / 100 bản sửa, làm mất lịch sử source control và không hỗ trợ nhánh độc lập tốt.

---

## 5. Kiến trúc & Thiết kế Chi tiết

### 5.1 Bố cục trên Google Drive (`<RepoName>/`)

Một thư mục repo trên Google Drive có cấu trúc:

```text
<RepoName>/
├── src/                        # Cây thư mục sống của nhánh mặc định (main)
│   └── main.rs                 # Mở xem, sửa, upload, bình luận trực tiếp trên web Drive
├── README.md
└── .sd/                        # Thư mục metadata quản lý phiên bản
    ├── repo.json               # Định danh repo
    ├── refs.json               # Trạng thái các nhánh và commit đang hiển thị trên cây sống
    ├── lock.json               # Khóa hợp tác khi push hoặc đồng bộ
    └── packs/
        ├── index.json          # Danh mục các pack và mapping object -> pack_id
        └── <pack_id>.sdpack    # Gói tar + zstd chứa blobs, trees, commits mới của 1 lần push
```

Chi tiết các file metadata trên Drive:
- **`repo.json`**:
  ```json
  {
    "repo_id": "uuid-v4",
    "format_version": 1,
    "default_branch": "main",
    "gdoc_mode": "pointer",
    "created_at": "2026-12-08T13:00:00Z"
  }
  ```
  - `gdoc_mode` được đặt ở cấp repo trong `repo.json` (thay vì `config.json` cục bộ) để đảm bảo mọi thành viên trong nhóm tính ra cùng một cây `T_web` và mã commit `C_web` giống hệt nhau.
- **`refs.json`** (gom toàn bộ ref vào 1 file duy nhất để chỉ mất 1 HTTP call khi `fetch`/`status --remote`):
  ```json
  {
    "heads": {
      "main": "sha256:...",
      "feat/auth": "sha256:..."
    },
    "live_tree_commit": "sha256:...",
    "updated_at": "2026-12-08T13:30:00Z",
    "updated_by": "user@example.com"
  }
  ```
- **`lock.json`** (khóa hợp tác kèm phát hiện push bị gián đoạn):
  ```json
  {
    "lock_id": "uuid-v4",
    "owner": "user@example.com",
    "acquired_at": "2026-12-08T13:31:00Z",
    "expires_at": "2026-12-08T13:36:00Z",
    "operation": "push-main",
    "in_progress_target_commit": "sha256:..."
  }
  ```
  - Thời hạn khóa mặc định (TTL): **5 phút** (gia hạn `heartbeat` nếu push kéo dài với file lớn).
  - Trường `in_progress_target_commit` chỉ được ghi trước khi bắt đầu sửa cây thư mục sống trên Drive; nếu push kết thúc thành công, `lock.json` được xóa (hoặc đặt trống `locked: false` — *quy ước: xóa file `lock.json` sau khi hoàn tất; giữ cơ chế tạo mới bằng `fields` kiểm tra tồn tại trước khi tạo và xử lý trùng tên nếu hai client tạo cùng lúc*).
- **`packs/index.json`**: Lưu danh sách các `pack_id` (kèm `file_id`, `created_at`, `commits` chứa trong pack) để client khi `fetch` chỉ cần tải các `.sdpack` mà local còn thiếu.

### 5.2 Bố cục thư mục cục bộ (`.sd/`)

```text
<LocalRepo>/
├── .sd/
│   ├── config.json             # Thông tin remote cục bộ (repo_folder_id, repo_id, user...)
│   ├── HEAD                    # "ref: refs/heads/main" hoặc commit hash khi detached
│   ├── refs/
│   │   ├── heads/<branch>      # Commit hash cục bộ của từng nhánh
│   │   └── remotes/drive/<branch> # Commit hash đã biết gần nhất từ remote
│   ├── index.json              # Staging area (các file đã `sd add`)
│   ├── MERGE_HEAD              # Tồn tại khi đang trong quá trình merge có xung đột
│   ├── merge_conflicts.json    # Danh sách file xung đột (text / binary) chưa giải quyết
│   ├── drive_state.json        # Ánh xạ path <-> Drive file_id, parent_id, md5, modified_time, size, mime_type
│   └── objects/
│       ├── blobs/<2>/<62>      # Nội dung file nén zstd, đặt tên theo SHA-256
│       ├── trees/<2>/<62>      # Tree manifest nén zstd
│       └── commits/<2>/<62>    # Commit object nén zstd
├── .sdignore                   # Quy tắc bỏ qua file theo chuẩn gitignore
└── ...                         # Working directory
```

- **`.sdignore`**: Hỗ trợ cú pháp tương tự `.gitignore` (dùng crate `ignore`). Mặc định luôn ngầm định bỏ qua `.sd/` và `.git/` (nếu có) ở cả local lẫn khi quét cây Drive.

### 5.3 Mô hình Dữ liệu (Data Model)

Mọi object đều được đánh địa chỉ theo **SHA-256** của nội dung chuẩn hóa (canonical serialization):

1. **Blob**:
   - Hash = `SHA-256(raw_bytes)`. Lưu ở local và trong `.sdpack` dưới dạng nén `zstd`.
   - Kèm tính toán và cache `md5` để đối chiếu nhanh với `md5Checksum` của Google Drive API mà không cần tải lại file.
2. **Tree (Flat Sorted Manifest)**:
   - Thay vì cây lồng nhau nhiều cấp như Git, mỗi Tree là một JSON manifest phẳng được sắp xếp theo `path` tăng dần (UTF-8 byte order):
     ```json
     {
       "version": 1,
       "entries": [
         {
           "path": "src/main.rs",
           "blob": "sha256:...",
           "md5": "d41d8cd98f00b204e9800998ecf8427e",
           "size": 1024,
           "executable": false
         }
       ]
     }
     ```
   - *Lợi ích*: Đối chiếu trực tiếp 1-1 với danh sách file từ Google Drive API cực nhanh và tránh hàng loạt request đệ quy.
   - *(Ghi chú: Cây phẳng trong v1 giả định quy mô repo phổ thông dưới ~50.000 file; mọi tree đều được nén zstd nên kích thước lưu trữ vẫn rất nhỏ).*
3. **Commit**:
   - Canonical JSON (sắp xếp key cố định) gồm:
     ```json
     {
       "version": 1,
       "tree": "sha256:...",
       "parents": ["sha256:..."],
       "author": {
         "name": "Nguyen Van A",
         "email": "a@example.com"
       },
       "timestamp": "2026-12-08T13:30:00Z",
       "message": "feat: add auth login",
       "source": "cli"
     }
     ```
   - `source` nhận một trong hai giá trị: `"cli"` hoặc `"drive-web"`.

### 5.4 Đồng bộ Hai chiều & Xử lý Sửa trực tiếp trên Web Drive

Đây là phần cốt lõi giúp SourceDriver vừa giống Git vừa làm việc mượt với web Drive:

1. **Phát hiện thay đổi trên web Drive (`fetch` / `pull` / `status --remote`)**:
   - CLI đọc `.sd/refs.json` từ Drive để biết `live_tree_commit` (commit tương ứng với lần đồng bộ cây sống hợp lệ gần nhất).
   - CLI liệt kê toàn bộ cây thư mục sống trên Drive (bỏ qua `.sd/` và các file khớp `.sdignore`), thu thập `(path, file_id, parent_id, md5Checksum, modifiedTime, size, mimeType, lastModifyingUser)`.
   - Nếu phát hiện hai file trùng `path` trong cùng thư mục trên Drive, dừng và báo rõ hai `fileId` để người dùng xử lý trùng tên trên Drive trước khi tiếp tục.
   - So sánh cây sống hiện tại trên Drive với Tree của `live_tree_commit` (dựa trên `md5Checksum` đối với file thường, hoặc metadata đối với Google Docs pointer):
     - Nếu khớp hoàn toàn: không có web edit.
     - Nếu có khác biệt (thêm, sửa, xóa hoặc đổi tên/di chuyển file trên web Drive): đánh dấu tồn tại **Drive Web Drift**.

2. **Tổng hợp Commit đồng bộ từ Web một cách tất định (Deterministic Web-Sync Commit)**:
   - Khi có Drive Web Drift (và không phải push bị gián đoạn — xem mục 5.4.3), CLI tải các file bị thêm/sửa trên web về, tính `blob` hash và dựng thành Tree mới `T_web`.
   - Để hai thành viên cùng chạy `sd pull` gần thời điểm nhau tạo ra **cùng một Commit ID** (tránh tách nhánh ảo), Commit `C_web` được tạo tất định từ dữ liệu trên Drive:
     - `parents`: `[live_tree_commit]`
     - `tree`: `T_web`
     - `timestamp`: `max(modifiedTime)` của các file đã thay đổi trên Drive (chuẩn hóa UTC RFC3339; nếu chỉ có xóa file không rõ thời điểm thì dùng `modifiedTime` của thư mục cha gần nhất hoặc `refs.updated_at`).
     - `author`: `lastModifyingUser` (`displayName`, `emailAddress`) của file có `modifiedTime` mới nhất.
     - `source`: `"drive-web"`
     - `message`: Chuỗi tóm tắt tất định được sắp xếp theo đường dẫn, ví dụ:
       `sync(drive-web): +1 ~2 -0 (added: docs/spec.md; modified: README.md, src/app.rs)`
   - **Ghi ngược lên Drive nếu có quyền Editor**:
     - Nếu tài khoản hiện tại có quyền ghi trên thư mục repo, `sd pull` sẽ lấy `lock.json`, kiểm tra lại `live_tree_commit` chưa đổi, đóng gói `C_web` + `T_web` + các blob mới thành `.sdpack`, upload lên `.sd/packs/`, cập nhật `refs.json` (`heads.main = C_web`, `live_tree_commit = C_web`), rồi nhả khóa. Nhờ đó các thành viên kéo về sau chỉ cần fast-forward sạch sẽ.
     - Nếu tài khoản chỉ có quyền Viewer (chỉ đọc), CLI vẫn tổng hợp commit `C_web` giống hệt ở local để merge/xem lịch sử mà không ghi lên Drive.

3. **Phát hiện & Phục hồi Push bị gián đoạn (Interrupted Push Recovery)**:
   - Nếu `sd fetch`/`pull`/`push` thấy `.sd/lock.json` còn tồn tại và đã hết hạn (`expires_at < now`), đồng thời `lock.json` có `in_progress_target_commit` (tức quá trình cập nhật cây sống trên Drive đã bị ngắt giữa chừng trước khi cập nhật `refs.json`):
     - CLI **không** coi phần file nửa vời trên Drive là "sửa từ web" (tránh tạo commit sai).
     - CLI báo rõ tình trạng push dở dang (ai đang push, commit đích nào, thời điểm hết hạn) và hướng dẫn phục hồi:
       - Nếu chính máy này giữ `lock_id` đó (hoặc người dùng chạy `sd push --resume` / `sd doctor --recover`): tiếp tục đồng bộ nốt cây sống tới `in_progress_target_commit` (vốn đã được upload sẵn trong `.sd/packs/`) và cập nhật `refs.json`, hoặc dùng `sd unlock --force` sau khi kiểm tra.

4. **Hành vi `sd pull` khi đang ở nhánh phụ mà web Drive có thay đổi trên `main`** *(Đề xuất của thiết kế)*:
   - Theo đúng ngữ nghĩa tracking branch của Git, pha `fetch` của `sd pull` sẽ kiểm tra Drive Web Drift trên `main`, tổng hợp `C_web` vào `refs/remotes/drive/main` (và ghi ngược `.sd/` lên Drive nếu có quyền Editor).
   - Sau đó, `sd pull` **chỉ** fast-forward hoặc 3-way merge từ nhánh remote tương ứng với nhánh hiện tại (`refs/remotes/drive/<current_branch>`) vào `<current_branch>` — **không** tự động merge `main` vào nhánh tính năng và không tự ý di chuyển con trỏ cục bộ `refs/heads/main`. Nếu muốn cập nhật thay đổi từ `main` vào nhánh tính năng, người dùng chủ động chạy `sd merge main` (hoặc `sd checkout main` rồi `sd pull`).

5. **Liên kết (`sd remote link`) với thư mục Drive đã tồn tại** *(Đề xuất của thiết kế)*:
   - Nếu thư mục Drive đích **đã có `.sd/repo.json`**: gắn remote vào thư mục đó; từ chối `push` nếu lịch sử không liên quan cho tới khi người dùng chạy `sd pull` (kèm `--allow-unrelated-histories` nếu local đã có commit riêng).
   - Nếu thư mục Drive đích **chưa có `.sd/` và đang rỗng**: khởi tạo cấu trúc `.sd/` sạch trên Drive.
   - Nếu thư mục Drive đích **chưa có `.sd/` nhưng đã có sẵn file**: khởi tạo `.sd/` trên Drive và đóng gói các file sẵn có trên Drive thành một commit khởi đầu (`source: "drive-web"`, làm `live_tree_commit` và `heads.main`), tuyệt đối không xóa/ghi đè dữ liệu sẵn có. Nếu local chưa có commit nào thì fast-forward local `main` theo commit đó; nếu local đã có commit thì yêu cầu `sd pull --allow-unrelated-histories` để hợp nhất trước khi push.

### 5.5 Giao thức Push (`sd push`)

- **Push nhánh phụ (khác `default_branch`, ví dụ `feat/login`)**:
  1. Lấy `lock.json` (nếu đang có lock hợp lệ của người khác -> báo lỗi và chờ/thử lại).
  2. Tải `refs.json` kiểm tra fast-forward: `remote.heads[branch]` phải là tổ tiên của `local.heads[branch]` (nếu tụt hậu -> yêu cầu `sd pull` trước).
  3. Đóng gói các commit, tree, blob mới chưa có trên remote thành `<pack_id>.sdpack`, upload lên `.sd/packs/` và cập nhật `packs/index.json`.
  4. Cập nhật `refs.json` (`heads[branch] = local_commit`). Không chạm vào cây thư mục sống trên Drive.
  5. Xóa `lock.json`.

- **Push nhánh mặc định (`main`)**:
  1. Lấy `lock.json`.
  2. Tải `refs.json` **và** kiểm tra cây thư mục sống trên Drive:
     - Nếu `remote.heads.main` đã tiến xa hơn `refs/remotes/drive/main`: từ chối push, yêu cầu `sd pull`.
     - Nếu cây sống trên Drive có thay đổi từ web chưa được commit vào `live_tree_commit`: từ chối push, yêu cầu `sd pull` để kéo và hợp nhất thay đổi web trước.
  3. Đóng gói và upload `.sdpack` + cập nhật `packs/index.json`.
  4. Cập nhật `lock.json` ghi thêm `in_progress_target_commit = local_commit` (mở rộng TTL nếu cần).
  5. Áp dụng phần chênh lệch (diff) giữa `live_tree_commit` và `local_commit` lên cây thư mục sống của Drive:
     - **File sửa đổi**: Cập nhật nội dung tại chỗ theo `fileId` (`files.update` media upload) — giữ nguyên URL Drive, quyền chia sẻ, bình luận và revision của file.
     - **File đổi tên / di chuyển**: Dùng `files.update` với `name` và `addParents`/`removeParents` theo `fileId`.
     - **File mới**: Tạo thư mục cha còn thiếu (nếu chưa có) và upload file mới, lưu lại `fileId` vào `drive_state.json`.
     - **File bị xóa**: Chuyển vào Thùng rác Drive (`files.update` với `trashed: true`) thay vì xóa vĩnh viễn (`files.delete`), giúp an toàn tối đa cho dữ liệu nhóm.
  6. Cập nhật `refs.json` (`heads.main = local_commit`, `live_tree_commit = local_commit`).
  7. Xóa `lock.json`.

### 5.6 Xử lý File gốc của Google Workspace (Docs / Sheets / Slides) *(Đề xuất của thiết kế)*

Vì người dùng có thể tạo hoặc chia sẻ file Google Docs / Sheets / Slides trực tiếp trong thư mục repo trên Drive Web:
- **Chế độ mặc định (`pointer`)**: Mỗi file Google Workspace trên Drive được biểu diễn ở local dưới dạng một file con trỏ JSON nhẹ có tên `<TenFile>.gdoc.json` (chứa `file_id`, `name`, `mime_type`, `web_view_link`, `modified_time`, `version`).
  - Commit ghi nhận sự tồn tại, đổi tên, di chuyển hoặc cập nhật timestamp của tài liệu Google đó và người dùng có thể mở thẳng link từ local.
  - Khi `push`, CLI không bao giờ ghi đè nội dung nhị phân lên file Google Workspace gốc (chỉ hỗ trợ đổi tên/di chuyển/trash nếu file `.gdoc.json` bị đổi tên/di chuyển/xóa ở local, hoặc tạo cảnh báo nếu sửa tay file JSON).
- **Tùy chọn cấu hình repo-wide** (trong `.sd/repo.json` -> `gdoc_mode`):
  - `pointer` *(mặc định)*: theo dõi như mô tả trên.
  - `ignore`: bỏ qua hoàn toàn các file Google Workspace gốc khi đồng bộ và khi dựng cây `T_web`.
  - *(Ghi chú thiết kế: chế độ tự động `export` sang `.docx`/`.xlsx`/`.pdf`/`.md` để đọc offline được dời sang sau v1 để giữ phạm vi v1 gọn và rõ ràng).*

### 5.7 Merge & Xử lý Xung đột (Merge & Conflicts)

- Khi `sd merge <branch>` hoặc `sd pull` phát hiện nhánh local và remote đã phân kỳ (diverged):
  1. Tìm tổ tiên chung gần nhất (**LCA - Lowest Common Ancestor**) trong đồ thị commit.
  2. Nếu là fast-forward: cập nhật ref và cây làm việc trực tiếp.
  3. Nếu cần 3-way merge:
     - **File văn bản (UTF-8 không chứa byte null)**: Thực hiện merge theo dòng (line-level 3-way merge). Nếu trùng vùng sửa đổi, ghi dấu xung đột chuẩn:
       ```text
       <<<<<<< LOCAL
       ...
       =======
       ...
       >>>>>>> REMOTE
       ```
     - **File nhị phân (binary) hoặc xung đột xóa/sửa (modify/delete)**: Giữ bản local tại đường dẫn gốc, ghi bản từ remote ra file `<name>.remote-conflict` (hoặc tạo file nếu một bên xóa, kèm thông báo rõ), và lưu trạng thái vào `.sd/merge_conflicts.json` + `.sd/MERGE_HEAD`.
  4. Chặn `sd commit` / `sd push` cho tới khi người dùng sửa xong các file xung đột, xóa các file `.remote-conflict` phụ nếu không cần, chạy `sd add <file>` (để đánh dấu đã giải quyết) và `sd commit`.

### 5.8 Xác thực & Bảo mật (Authentication)

- **Luồng đăng nhập**: OAuth 2.0 Desktop Loopback (`http://127.0.0.1:<random_port>`) kết hợp **PKCE** qua lệnh `sd auth login`. Mở trình duyệt mặc định để người dùng đăng nhập tài khoản Google và cấp quyền `https://www.googleapis.com/auth/drive`.
- **Thông tin ứng dụng Google Cloud OAuth**:
  - Người dùng (hoặc team) cấu hình OAuth Client ID / Client Secret (Desktop App) của chính họ qua `sd auth setup` (hoặc biến môi trường `SOURCEDRIVER_CLIENT_ID` / `SOURCEDRIVER_CLIENT_SECRET`, hoặc file config). *(Ghi chú: không hardcode secret production dùng chung vào mã nguồn mở)*.
- **Lưu trữ token**: Lưu Refresh Token / Access Token trong OS Keyring (Windows Credential Manager / macOS Keychain / Linux Secret Service) thông qua crate `keyring`; nếu môi trường headless không có keyring, fallback về file cấu hình với quyền hạn chế (`0600` trên Unix; user-scoped ACL trên Windows trong `%APPDATA%\sourcedriver\`).

### 5.9 Tập lệnh CLI (Command Surface)

| Nhóm lệnh | Lệnh | Mô tả |
| :--- | :--- | :--- |
| **Xác thực & Khám phá** | `sd auth setup` | Thiết lập Google OAuth Client ID/Secret |
| | `sd auth login \| logout \| status` | Đăng nhập, đăng xuất, xem tài khoản đang kết nối |
| | `sd repos` | Liệt kê các repo khả dụng trên Drive (cả `My Drive` root và `Shared with me`) |
| **Khởi tạo & Nhân bản** | `sd init [name] [--remote]` | Đánh dấu thư mục hiện tại là repo `sd`; `--remote` tạo luôn thư mục repo ở gốc Drive |
| | `sd remote link <name\|id\|url>` | Gắn repo local với thư mục Drive (tự khởi tạo `.sd/` và commit nền `drive-web` nếu thư mục đã có file sẵn) |
| | `sd clone <name\|id\|url> [dir]` | Tải repo từ Drive (kèm toàn bộ `.sdpack` lịch sử) về thư mục local |
| **Thao tác Local** | `sd status [--remote]` | Xem file thay đổi ở local; `--remote` kiểm tra thêm có commit mới hoặc web edit trên Drive không |
| | `sd add <path... \| .>` | Đưa thay đổi vào staging (`index.json`) và đánh dấu giải quyết xung đột |
| | `sd rm <path...>` | Bỏ theo dõi / xóa file khỏi staging |
| | `sd diff [--staged]` | Xem khác biệt giữa working tree, staging và commit hiện tại |
| | `sd commit -m "<msg>"` | Tạo commit mới trong kho đối tượng cục bộ |
| | `sd log [--oneline] [-n N]` | Xem lịch sử commit (hiển thị nhãn `[drive-web]` cho commit đồng bộ từ web) |
| **Nhánh & Hợp nhất** | `sd branch [name] [-d name]` | Liệt kê, tạo hoặc xóa nhánh |
| | `sd checkout [-b] <branch\|commit>` | Chuyển nhánh (hoặc tạo nhánh mới với `-b`) |
| | `sd merge <branch>` | Hợp nhất nhánh vào nhánh hiện tại |
| **Đồng bộ Drive** | `sd fetch` | Tải `refs.json`, `.sdpack` mới và phát hiện web edit (chưa đổi working tree) |
| | `sd pull [--allow-unrelated-histories]` | Fetch + cập nhật `remotes/drive/main` nếu có web edit + fast-forward/merge nhánh remote tương ứng vào nhánh hiện tại |
| | `sd push [--resume]` | Đẩy commit lên Drive (nhánh `main` cập nhật cả cây sống trên Drive; `--resume` nối tiếp push bị ngắt) |
| **Bảo trì** | `sd unlock [--force]` | Kiểm tra và gỡ `lock.json` hết hạn (hoặc ép gỡ bằng `--force` khi cần thiết) |
| | `sd doctor` | Kiểm tra tính toàn vẹn kho local, kết nối Drive, phát hiện file trùng tên trên Drive và push gián đoạn |

### 5.10 Chiến lược Kiểm thử & Xác minh

1. **Unit Tests**:
   - Kiểm tra content-addressable store (SHA-256, nén/giải nén `zstd`, đọc/ghi `.sdpack`), canonical serialization, flat tree diff, `.sdignore`, 3-way text merge và trình dựng `drive-web` commit tất định.
2. **Integration Tests với Mock Drive Server (`DriveClient` trait)**:
   - Trừu tượng hóa mọi giao tiếp Google Drive API qua một trait `DriveClient`.
   - Xây dựng `MockDriveClient` trong bộ nhớ mô phỏng đầy đủ: `fileId`, cấu trúc cha-con, `md5Checksum`, `modifiedTime`, file trùng tên, chỉnh sửa/upload trực tiếp từ "web", mất mạng giữa chừng khi push (`in_progress_target_commit`), tranh chấp `lock.json`, và phân quyền Editor vs Viewer.
   - Chạy các kịch bản đa client (Alice & Bob cùng push, Carol sửa file trên web Drive, Alice pull rồi Bob pull) để chứng minh tính tất định và không mất dữ liệu.
3. **Live E2E Tests (Opt-in)**:
   - Bộ test gắn cờ `#[ignore]` chạy thủ công với biến môi trường trỏ tới một thư mục sandbox trên Google Drive thật để kiểm chứng OAuth, resumable upload, `trashed: true`, và tốc độ/backoff thực tế với Google Drive API v3.

---

## 6. Các quyết định thiết kế đã chủ động chọn (Designer Calls)

Dưới đây là các điểm thiết kế đã được chốt mặc định trong tài liệu để bạn rà soát và có thể điều chỉnh nếu muốn:

1. **Đóng gói `.sdpack` + một file `refs.json`** trên Drive thay vì đẩy từng file blob/tree rời rạc, nhằm giảm tối đa số lượng HTTP request lên Google Drive API.
2. **Khóa hợp tác `lock.json` (TTL 5 phút) + trường `in_progress_target_commit`** để tránh hai người cùng ghi đè cây thư mục sống trên Drive và nhận diện chính xác push bị đứt giữa chừng.
3. **Xóa mềm trên Drive (`trashed: true`)** khi một file bị xóa ở commit `main` và được push lên, thay vì xóa vĩnh viễn ngay.
4. **Commit đồng bộ web tất định + tự động ghi ngược nếu có quyền Editor**: Khi `sd pull` phát hiện thay đổi trên web Drive, mọi máy tạo ra cùng một commit hash dựa trên `modifiedTime`/`lastModifyingUser` của Drive; người có quyền Editor sẽ đẩy gói commit đó lên `.sd/` để các máy khác chỉ việc fast-forward.
5. **File Google Workspace (Docs/Sheets/Slides) mặc định lưu dạng con trỏ `.gdoc.json`** (`gdoc_mode` nằm trong `.sd/repo.json` để đảm bảo mọi thành viên dựng cùng commit hash; v1 chỉ hỗ trợ `pointer` và `ignore`, dời tính năng `export` offline sang sau v1).
6. **Xác thực OAuth Desktop Loopback + PKCE với scope `drive` đầy đủ**, người dùng tự khai báo Google Cloud OAuth Client ID/Secret qua `sd auth setup` (không nhúng secret dùng chung).
7. **Chấp nhận `.sd/` hiển thị trên web Drive** như một thư mục con bình thường bên trong thư mục repo (do giới hạn hiển thị của Google Drive).
8. **`sd pull` trên nhánh phụ chỉ merge nhánh remote tương ứng** (`remotes/drive/<branch>`), còn web edit trên `main` chỉ cập nhật `remotes/drive/main` để giữ đúng hành vi chuẩn của Git.
9. **`sd remote link` vào thư mục Drive đã có file sẵn** sẽ ingest các file đó thành commit `drive-web` khởi đầu thay vì ghi đè hoặc từ chối liên kết.
10. **Phạm vi Drive v1 giới hạn ở `My Drive` (gốc) và `Shared with me`** (hỗ trợ Google Workspace Shared Drives / Team Drives được dời sang sau v1).

---

## 7. Phần dành cho Builder quyết định khi lập kế hoạch chi tiết

- Lựa chọn cụ thể các Rust crates và phiên bản tương thích (`clap`, `tokio`, `reqwest`, `serde`, `serde_json`, `sha2`, `md-5`, `zstd`, `tar`, `similar`/`diffy`, `ignore`, `keyring`, `oauth2`, v.v.).
- Tổ chức module nội bộ trong workspace/crate Rust (`cli`, `core`, `drive`, `sync`, `auth`, `merge`).
- Định dạng chi tiết giao diện terminal (progress bar, màu sắc diff/status, bảng lỗi) và các hằng số tinh chỉnh (kích thước chunk resumable upload, số lượng worker cụ thể, thời gian backoff/retry).
