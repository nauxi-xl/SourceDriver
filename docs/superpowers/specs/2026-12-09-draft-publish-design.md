# Tài liệu Thiết kế: Quy trình Nháp & Xuất bản (Draft / Publish) cho `sd`

**Ngày tạo**: 2026-12-09
**Trạng thái**: Chờ phê duyệt
**Liên quan**: `2026-12-08-sourcedriver-design.md` (thiết kế gốc, vẫn có hiệu lực trừ những phần được thay đổi ở đây)

---

## 1. Ý định & Lý do

Quy trình hiện tại của `sd` bám sát Git: `sd add` → `sd commit -m` → `sd push`. Người dùng phải commit rất nhiều, nhưng Google Drive Web không hiển thị được lịch sử commit (lịch sử nằm trong các file `.sdpack` của `.sd/`). Kết quả là công sức commit không mang lại giá trị cho ai xem repo trên Drive.

Mục tiêu là tối ưu trải nghiệm xoay quanh Google Drive, lấy cảm hứng từ triết lý của **Sapling (Meta)**:

- **Ở máy**: không có vùng chờ (staging). Người dùng làm việc trên một **chồng bản nháp** (draft stack) có thể sửa, gộp, bỏ thoải mái.
- **Trên Drive**: chỉ thấy các **mục xuất bản** (publish). Mỗi mục là một thay đổi có ý nghĩa với tiêu đề, mô tả và tác giả.

Đây là **dự án 1/2**. Dự án 2 (làm sau, ngoài phạm vi tài liệu này) dùng mục xuất bản để hiển thị lịch sử trên Google Workspace: một Google Sheet "Lịch sử" (mỗi lần publish một dòng) và một Google Doc cho mỗi lần publish (mô tả + diff, đồng đội bình luận để trao đổi). Bình luận chỉ để trao đổi, không chặn việc vào `main`.

## 2. Mục tiêu, Phi mục tiêu, Phản mục tiêu

### Mục tiêu
- Bỏ vùng chờ: `sd commit` ghi lại **mọi** thay đổi trong thư mục làm việc (trừ file bị `.sdignore`/ignore).
- Bản nháp (commit chưa xuất bản) có thể sửa: `amend`, gộp, gỡ bỏ.
- `sd publish` gộp toàn bộ bản nháp trên nhánh hiện tại thành **đúng một commit** rồi đẩy lên Drive.
- Lịch sử trên Drive (`refs.json` + packs) chỉ chứa commit xuất bản và commit sinh ra từ chỉnh sửa web (`drive-web`), không chứa bản nháp.
- Mỗi commit xuất bản mang tiêu đề và mô tả có cấu trúc để dự án 2 dùng lại.

### Phi mục tiêu
- Sheet/Doc trên Drive (dự án 2).
- Đẩy bản nháp lên Drive để chia sẻ hoặc sao lưu. Bản nháp chỉ sống ở máy.
- Duyệt/phê duyệt trước khi vào `main`.
- `absorb`, `split`, `undo` theo nhật ký thao tác (operation log) kiểu Sapling: để phiên bản sau.
- Dọn rác (GC) các object của bản nháp đã bị thay thế.
- Tương thích ngược với lệnh `add`/`push` cũ (chưa có người dùng ngoài, bỏ thẳng).

### Phản mục tiêu
- Bản nháp lọt lên Drive, làm lịch sử trên Drive rậm rạp trở lại.
- Viết lại lịch sử **đã xuất bản** (giữ nguyên phi mục tiêu của thiết kế gốc).
- Mất thay đổi chưa commit trong thư mục làm việc do `amend`/`uncommit`/`publish`.

## 3. Các cách đã cân nhắc

| Cách | Mô tả | Đánh đổi |
|------|-------|----------|
| **A. Nháp chỉ ở máy, publish gộp thành một** *(đã chọn)* | Nháp là commit cục bộ sửa được; publish gộp thành 1 commit trên nhánh và push. | Drive gọn nhất, tái dùng push/merge/object store. Mất nháp nếu hỏng máy; không chia sẻ được việc dở dang. |
| B. Đẩy cả nháp, nhóm theo lần publish | Giữ commit nhỏ trên Drive, thêm bản ghi nhóm. | Đổi định dạng remote; lịch sử `.sd/` vẫn rậm rạp — đúng thứ người dùng không cần. |
| C. Kiểu jj, không có lệnh commit | Thư mục làm việc tự chụp vào bản nháp mỗi lần chạy `sd`. | Ít nghi thức nhất, nhưng khó chia việc thành nhiều phần có tên; xa triết lý Sapling. |

Người dùng chọn **A**.

## 4. Mô hình

- **Đã xuất bản (published)**: một commit là đã xuất bản nếu đi tới được từ **bất kỳ** `refs/remotes/drive/*` nào (đã có sẵn, cập nhật bởi `fetch`/`push`). Nhờ vậy nhánh mới tách từ `main` đã xuất bản không coi lịch sử của `main` là bản nháp. *(Quyết định của tôi, theo builder check.)*
- **Bản nháp** của nhánh `B`: các commit đi tới được từ `refs/heads/B` nhưng chưa xuất bản. Không cần lưu trữ mới; đây là phép tính trên đồ thị commit (đã có `ancestors`). `amend`/`uncommit` chỉ được phép trên bản nháp.
- **Biên công khai (public frontier)** của `B`: các commit đã xuất bản mà bản nháp trỏ trực tiếp tới làm cha (tức các tổ tiên đã xuất bản "gần nhất", không cái nào là tổ tiên của cái khác). Thường chỉ có một (đầu `refs/remotes/drive/B`); có hai khi bản nháp chứa một merge với nhánh đã xuất bản khác (ví dụ merge `feature` vào `main`).
- **Commit xuất bản**: `parents = biên công khai` (rỗng nếu repo chưa có gì xuất bản), `tree = cây của đầu chồng nháp`, nguồn `CommitSource::Publish` (giá trị mới, serialize `"publish"`). Commit cũ nguồn `cli` vẫn đọc được. Giữ nhiều cha khi merge giúp các lần merge sau giữa hai nhánh tìm đúng tổ tiên chung, và lịch sử trên Drive vẫn cho thấy `feature` đã vào `main`. *(Quyết định của tôi; dự án 2 cần hiển thị được commit xuất bản có hai cha như "merge".)*
- Thông điệp commit xuất bản: dòng đầu là tiêu đề, phần còn lại là mô tả (quy ước giống Git). Dự án 2 tách theo quy ước này.

## 5. Lệnh CLI

| Lệnh | Hành vi |
|------|---------|
| `sd status` | Hiện thay đổi của thư mục làm việc so với HEAD (sửa/xóa/mới — file mới hiện là "sẽ được commit", không còn "untracked"), danh sách xung đột, và số bản nháp chưa xuất bản. Không còn mục "staged". |
| `sd commit -m <msg>` | Tạo bản nháp mới từ toàn bộ thư mục làm việc. Báo "không có gì thay đổi" nếu cây không đổi. |
| `sd amend [-m <msg>]` | Gộp thay đổi hiện tại vào bản nháp trên cùng (thay thế commit đó, giữ cha). Không có `-m` thì giữ thông điệp cũ. Từ chối nếu HEAD không phải bản nháp (tức đã xuất bản). |
| `sd uncommit` | Bỏ bản nháp trên cùng: nhánh lùi về cha, thư mục làm việc **giữ nguyên** (thay đổi quay lại thành chưa commit). Từ chối nếu HEAD đã xuất bản. |
| `sd drafts` | Liệt kê chồng nháp của nhánh hiện tại, từ trên xuống, kèm mốc công khai — bản "smartlog" tối giản. |
| `sd publish -m <tiêu đề> [--description <mô tả>]` | Xem §6. Không có `--description` thì mô tả mặc định là danh sách thông điệp các bản nháp. |
| `sd publish --resume` | Thay `sd push --resume`: hoàn tất lần publish bị gián đoạn ghi trong `lock.json`. |
| `sd resolve <paths...>` | Thay vai trò "đánh dấu đã gỡ xung đột" của `sd add`. |
| `sd rm <paths>` | Xóa file khỏi thư mục làm việc (tương đương xóa tay). Bỏ `--cached`. |
| `sd diff` | Diff thư mục làm việc so với HEAD. Bỏ `--staged`. |
| `sd log` | Giữ nguyên; đánh dấu commit nào là nháp, xuất bản hay `drive-web`. |

Bị bỏ: `sd add`, `sd push`. `branch`, `checkout`, `merge`, `fetch`, `pull` giữ nguyên ngữ nghĩa (merge/pull tạo commit merge cục bộ — chúng là bản nháp, sẽ bị gộp khi publish).

## 6. Luồng `sd publish`

1. Yêu cầu HEAD là một nhánh; không có xung đột chưa gỡ.
2. Nếu thư mục làm việc có thay đổi chưa commit: **từ chối** với gợi ý `sd commit`/`sd amend` (quyết định của tôi: publish không tự commit để người dùng biết chính xác cái gì được xuất bản).
3. `fetch` (đã có; phát hiện cả chỉnh sửa web và tạo commit `drive-web`).
4. Nếu `refs/remotes/drive/B` sau fetch tồn tại mà **không** là tổ tiên của HEAD: từ chối, yêu cầu `sd pull` trước (giống `DivergedRemote` hiện tại).
5. Nếu không có bản nháp nào: báo "không có gì để xuất bản".
6. Tạo commit xuất bản (§4), ghi object vào store.
7. Ghi `.sd/PUBLISH_PENDING` (nhánh, đầu chồng nháp cũ, commit xuất bản) **trước khi** push.
8. Chạy luồng push hiện có với commit đó (lock, pack, cập nhật `refs.json`, đồng bộ cây file sống cho nhánh mặc định, crash marker trong `lock.json`).
9. Thành công: `refs/heads/B` và `refs/remotes/drive/B` trỏ tới commit xuất bản, xóa `PUBLISH_PENDING`. Bản nháp cũ không còn được tham chiếu (giữ trong store, không GC).

**Gián đoạn và `--resume`** *(quyết định của tôi, theo builder check)*: nhánh cục bộ chỉ di chuyển khi thành công, nên nếu gián đoạn, bản nháp vẫn nguyên. Khi có `PUBLISH_PENDING`:
- `sd publish --resume` (và `sd doctor` khi tự phục hồi) đẩy lại **đúng** commit xuất bản đã ghi, cho mọi nhánh (không chỉ nhánh mặc định), rồi chuyển `refs/heads/B` sang commit đó nếu đầu nhánh vẫn là đầu chồng nháp đã ghi; nếu người dùng đã commit thêm sau đó, các bản nháp mới được đặt lại lên trên commit xuất bản (cùng cây gốc nên không xung đột).
- `sd publish` thường từ chối và gợi ý `--resume`, để không tạo một commit xuất bản thứ hai khác hash.

Pack chỉ gồm commit xuất bản + tree/blob mà Drive chưa có (dừng ở các commit trong biên công khai); blob trung gian chỉ xuất hiện trong bản nháp không được upload.

## 7. Thay đổi trong code (để định hướng, builder tự chi tiết)

- `src/core/repo.rs`: bỏ API staging công khai; `commit` lấy cây từ quét thư mục làm việc (chỉ mục `index.json` có thể giữ làm bộ nhớ đệm stat). Thêm `amend`, `uncommit`, `drafts`, `build_publish_commit`.
- `src/core/object.rs`: thêm `CommitSource::Publish`.
- `src/sync/push.rs`: tách phần push theo commit cho trước để `publish` gọi; tính pack theo commit xuất bản.
- `src/cli/`: thêm/bỏ lệnh theo §5; `resolve` thay phần gỡ xung đột của `add`.
- Test: cập nhật `tests/local_vcs.rs`, `tests/drive_sync.rs` và các test trong `src/sync` đang dùng `add`/`commit`/`push`; thêm test cho amend/uncommit/publish (gộp nhiều nháp, nháp chứa merge, remote đã đi trước, publish bị gián đoạn rồi `--resume`).

## 8. Ràng buộc

- Giữ mọi bảo đảm an toàn của thiết kế gốc: lock, phát hiện web drift, `--resume`, không ghi đè âm thầm.
- Drive Web chỉ thấy commit xuất bản; dự án 2 dựa vào điều này.
- Không thêm OAuth scope hay API mới.

## 9. Để lại cho builder / quyết định của tôi

- Chi tiết định dạng hiển thị của `status`, `drafts`, `log`.
- Có giữ `index.json` làm bộ nhớ đệm hay bỏ hẳn.
- Thông báo lỗi cụ thể.
