# Thiết kế ngắn: Lưu xác thực bền vững trên Linux / WSL

**Ngày tạo:** 2026-12-14  
**Trạng thái:** Chờ phê duyệt (Proposed)

## Mục tiêu & Lý do (Intent & Why)
Khắc phục lỗi `sd` mất toàn bộ thông tin cấu hình OAuth (`client.json`) và token (`tokens.json`) sau khi khởi động lại WSL hoặc khởi động lại Windows (làm tắt WSL2). Nguyên nhân là `Cargo.toml` đang bật feature `linux-native` của crate `keyring`, vốn chỉ dùng Linux kernel `keyutils` lưu hoàn toàn trên RAM; vì `set_password` thành công trong RAM nên `KeyringTokenStore` không bao giờ fallback ghi xuống `FileTokenStore` (`~/.config/sourcedriver/`).

## Phạm vi (Goals / Non-Goals / Anti-Goals)
- **Goals:** Trên Linux / WSL (và các hệ Unix ngoài Apple), `KeyringTokenStore` lưu và đọc bền vững qua `FileTokenStore` (`$XDG_CONFIG_HOME/sourcedriver` hoặc `~/.config/sourcedriver`, quyền file `0600`). Giữ nguyên hành vi OS Keyring + fallback trên Windows và macOS/iOS.
- **Non-Goals:** Không chia sẻ/đồng bộ tự động token giữa Windows Credential Manager và filesystem của WSL; không thêm dependency D-Bus hay Secret Service daemon; không đổi định dạng `client.json` / `tokens.json` hay chữ ký public API của `KeyringTokenStore`.
- **Anti-Goals:** Không để `keyring` rơi vào `mock` store trong RAM khi bỏ `linux-native` (sẽ làm mất auth ngay giữa hai lệnh `sd`).

## Ràng buộc (Constraints)
- Trên Windows/macOS/iOS vẫn dùng `keyring` (`windows-native` / `apple-native`) như hiện tại.
- Trên Linux/WSL phải chạy được cả khi không có D-Bus Secret Service (headless/WSL/container) và biên dịch pure Rust không cần `libdbus`.

## Các hướng đã cân nhắc (Approaches)
1. **Hướng 1 (Đã chọn): Chỉ dùng `keyring` trên Windows/Apple; trên Linux/non-Apple đi thẳng qua `FileTokenStore` (`0600`)**
   - *Đánh đổi:* Không dùng GNOME Keyring/KWallet trên Linux desktop, bù lại pure Rust, không phụ thuộc C library/daemon và đảm bảo lưu bền trên WSL/Linux/container.
2. **Hướng 2: Thay `linux-native` bằng `sync-secret-service` hoặc `async-secret-service` + fallback `FileTokenStore`**
   - *Đánh đổi:* Hỗ trợ Secret Service trên Linux desktop, nhưng kéo thêm dependency D-Bus/crypto (hoặc `libdbus` hệ thống) trong khi trên WSL vẫn phải fallback xuống `FileTokenStore`.

## Thiết kế triển khai (Builder Notes)
- **[Cargo.toml](file:///G:/Projects/SourceDriver/Cargo.toml):** Chuyển `keyring` sang target-specific dependency cho `windows` / `macos` / `ios` với `features = ["apple-native", "windows-native"]` (bỏ `linux-native`).
- **[src/auth/token_store.rs](file:///G:/Projects/SourceDriver/src/auth/token_store.rs):** Giữ nguyên public struct `KeyringTokenStore`; dùng `#[cfg(any(target_os = "windows", target_os = "macos", target_os = "ios"))]` cho các nhánh gọi `keyring::Entry`, còn `#[cfg(not(...))]` thì `load_*`, `save_*`, `clear_tokens` ủy quyền trực tiếp cho `self.fallback` (`FileTokenStore`).
- **Kiểm thử:** Thêm unit test cho `KeyringTokenStore` kiểm chứng hành vi lưu/đọc/xóa qua `FileTokenStore` fallback trên non-keyring platforms (và chạy test suite hiện có trên Windows + WSL nếu có `cargo` trong WSL).
