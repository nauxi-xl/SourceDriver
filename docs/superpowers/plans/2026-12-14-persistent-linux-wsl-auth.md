# Persistent Linux / WSL Auth Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Persist `sd` OAuth client credentials (`client.json`) and tokens (`tokens.json`) on disk via `FileTokenStore` (`0600`) on Linux / WSL so auth survives WSL and Windows restarts, while preserving OS keyring + fallback on Windows and Apple platforms.

**Architecture:** Scope the `keyring` dependency in `Cargo.toml` to `windows`, `macos`, and `ios` targets only (removing `linux-native` / `linux-keyutils`). In `src/auth/token_store.rs`, keep the `KeyringTokenStore` type and `TokenStore` trait unchanged, gating OS keyring access with `#[cfg(any(target_os = "windows", target_os = "macos", target_os = "ios"))]` and delegating directly to `self.fallback` (`FileTokenStore`) on all other targets so `keyring`'s in-memory `mock` store is never used.

**Tech Stack:** Rust (2021 edition), `keyring` 3 (`windows-native`, `apple-native`), `serde_json`, `tempfile`.

**Spec:** [2026-12-14-persistent-linux-wsl-auth-design.md](file:///G:/Projects/SourceDriver/docs/superpowers/specs/2026-12-14-persistent-linux-wsl-auth-design.md)

## Global Constraints

- Keep `keyring` (`windows-native` / `apple-native`) active on `windows`, `macos`, and `ios` with `FileTokenStore` fallback unchanged.
- Do not enable `linux-native` (`keyutils`), `sync-secret-service`, or `async-secret-service` on Linux/WSL; compile pure Rust without `libdbus` or Secret Service daemon requirements.
- Never let `KeyringTokenStore` fall back to `keyring`'s in-memory `mock` store on non-Windows/non-Apple targets.
- Preserve `KeyringTokenStore::new(FileTokenStore)` and `TokenStore` public signatures and `client.json` / `tokens.json` JSON formats (`0600` on Unix).
- Use `sd` (not `git`) for any VCS inspection/commit steps.

## Review Focus

- Calling `KeyringTokenStore::save_client_config`, `save_tokens`, `load_client_config`, `load_tokens`, and `clear_tokens` on Linux/WSL writes/reads/deletes files in `FileTokenStore` directly (`client.json`, `tokens.json`) with `0600` permissions rather than an in-memory store.
- Missing `client.json` or `tokens.json` returns `Ok(None)`, while malformed JSON in `FileTokenStore` surfaces `SdError::Json` instead of silently returning `None`.
- `Cargo.toml` compiles and passes tests on both Windows (`windows-native` enabled) and Linux/WSL (`keyring` omitted, pure `FileTokenStore` delegation).
- Existing callers (`remote_cmds::store`, `local_cmds::init`, `tests/live_drive_e2e.rs`) compile and behave identically without signature changes.
- Re-instantiating `KeyringTokenStore::new(FileTokenStore::new(dir))` across separate instances (simulating a new process/WSL restart) still reads previously saved credentials and tokens from `dir`.

---

### Task 1: Scope `keyring` to Windows/Apple and delegate Linux/WSL to `FileTokenStore`

**Files:**
- Modify: `Cargo.toml:23-45`
- Modify: `src/auth/token_store.rs:110-185`

**Interfaces:**
- Consumes: `FileTokenStore` (`load_client_config`, `save_client_config`, `load_tokens`, `save_tokens`, `clear_tokens`) in `src/auth/token_store.rs:89-108`
- Produces: `pub struct KeyringTokenStore` (`KeyringTokenStore::new(fallback: FileTokenStore) -> Self`, `impl TokenStore for KeyringTokenStore`) with identical public API and persistent file-backed behavior on non-Windows/non-Apple targets.

- [ ] **Step 1: Write the failing unit tests in `src/auth/token_store.rs`**

Add unit tests in `src/auth/token_store.rs` `#[cfg(test)] mod tests`:
- `keyring_token_store_persists_across_instances_on_non_keyring_targets` (gated with `#[cfg(not(any(target_os = "windows", target_os = "macos", target_os = "ios")))]`): creates `tempdir`, constructs `KeyringTokenStore::new(FileTokenStore::new(dir.path()))`, saves `OAuthClientConfig` and `StoredTokens`, asserts `dir.path().join("client.json")` and `dir.path().join("tokens.json")` exist on disk with `0o600` permissions on Unix, creates a *fresh* `KeyringTokenStore::new(FileTokenStore::new(dir.path()))`, asserts `load_client_config()` and `load_tokens()` return the saved structs, calls `clear_tokens()`, and asserts `load_tokens()` returns `None` while `load_client_config()` remains `Some(...)`.
- `file_token_store_returns_none_when_missing_and_errors_on_corrupt_json`: creates `tempdir`, asserts `load_client_config()` / `load_tokens()` are `Ok(None)`, writes invalid JSON to `tokens.json`, and asserts `KeyringTokenStore::new(FileTokenStore::new(dir.path())).load_tokens()` (on non-keyring targets, and `FileTokenStore::load_tokens()` on all targets) returns `Err(SdError::Json(_))`.

- [ ] **Step 2: Run tests to verify the current behavior/baseline**

Run on Windows: `cargo test --lib auth::token_store`
Run on Linux/WSL (if toolchain available): `wsl -e bash -lc "cd /mnt/g/Projects/SourceDriver && cargo test --lib auth::token_store"`
Expected: On Linux/WSL before the fix, `dir.path().join("client.json")` and `dir.path().join("tokens.json")` do NOT exist because `keyutils` intercepted `save_*` in RAM, causing the new persistence test to FAIL.

- [ ] **Step 3: Scope `keyring` in `Cargo.toml` to `windows`, `macos`, `ios`**

In `Cargo.toml`:
- Remove `keyring = { version = "3", features = ["apple-native", "windows-native", "linux-native"] }` from `[dependencies]`.
- Add target-specific dependency:
```toml
[target.'cfg(any(target_os = "windows", target_os = "macos", target_os = "ios"))'.dependencies]
keyring = { version = "3", features = ["apple-native", "windows-native"] }
```

- [ ] **Step 4: Gate `KeyringTokenStore` keyring calls in `src/auth/token_store.rs`**

In `src/auth/token_store.rs`:
- Update doc comment on `KeyringTokenStore` to note that OS keyring is used on Windows/Apple platforms with `FileTokenStore` fallback, while other platforms (e.g. Linux/WSL) use `FileTokenStore` directly for persistence across restarts.
- Gate `KeyringTokenStore::get` and `KeyringTokenStore::put` (or an internal `#[cfg(...)]` helper module/impl) with `#[cfg(any(target_os = "windows", target_os = "macos", target_os = "ios"))]`.
- In `impl TokenStore for KeyringTokenStore`:
  - On `#[cfg(any(target_os = "windows", target_os = "macos", target_os = "ios"))]`: preserve existing `self.get(...)` / `self.put(...)` + `delete_credential()` + `self.fallback` delegation.
  - On `#[cfg(not(any(target_os = "windows", target_os = "macos", target_os = "ios")))]`: delegate `load_client_config`, `save_client_config`, `load_tokens`, `save_tokens`, and `clear_tokens` directly to `self.fallback`.

- [ ] **Step 5: Run tests on Windows and WSL/Linux to verify**

Run on Windows: `cargo test`
Run on Linux/WSL (if `cargo` is installed in WSL): `wsl -e bash -lc "cd /mnt/g/Projects/SourceDriver && cargo test --lib auth"` (or `cargo check --tests` / `cargo test`).
Expected: All unit & integration tests compile cleanly and pass on Windows, and the new `KeyringTokenStore` disk-persistence test passes on Linux/WSL without `linux-keyutils` or `libdbus`.

- [ ] **Step 6: Verify repository state**

Run `.\target\debug\sd.exe status` (or `cargo run -- status`) to confirm only intended files (`Cargo.toml`, `Cargo.lock` if updated, `src/auth/token_store.rs`, spec & plan docs) were touched by our edits. (Do not run `sd commit` or `sd publish` without checking the pre-existing dirty working tree with the user.)
