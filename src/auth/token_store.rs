use std::path::{Path, PathBuf};

use serde::{de::DeserializeOwned, Deserialize, Serialize};

use crate::error::{SdError, SdResult};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OAuthClientConfig {
    pub client_id: String,
    pub client_secret: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoredTokens {
    pub access_token: String,
    pub refresh_token: Option<String>,
    /// RFC 3339 expiry of `access_token`.
    pub expires_at: String,
    pub account_email: Option<String>,
    #[serde(default)]
    pub account_name: Option<String>,
}

pub trait TokenStore: Send + Sync {
    fn load_client_config(&self) -> SdResult<Option<OAuthClientConfig>>;
    fn save_client_config(&self, cfg: &OAuthClientConfig) -> SdResult<()>;
    fn load_tokens(&self) -> SdResult<Option<StoredTokens>>;
    fn save_tokens(&self, tokens: &StoredTokens) -> SdResult<()>;
    fn clear_tokens(&self) -> SdResult<()>;
}

const CLIENT_FILE: &str = "client.json";
const TOKENS_FILE: &str = "tokens.json";

/// JSON files in a user-scoped config directory (`0600` on Unix).
#[derive(Debug, Clone)]
pub struct FileTokenStore {
    dir: PathBuf,
}

impl FileTokenStore {
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        Self { dir: dir.into() }
    }

    /// `%APPDATA%\sourcedriver` on Windows, `$XDG_CONFIG_HOME/sourcedriver` (or `~/.config/sourcedriver`) elsewhere.
    pub fn default_dir() -> SdResult<PathBuf> {
        let var = |k: &str| std::env::var_os(k).filter(|v| !v.is_empty()).map(PathBuf::from);
        let base = if cfg!(windows) {
            var("APPDATA")
        } else {
            var("XDG_CONFIG_HOME").or_else(|| var("HOME").map(|h| h.join(".config")))
        };
        base.map(|b| b.join("sourcedriver"))
            .ok_or_else(|| SdError::Other("cannot locate a user config directory".into()))
    }

    pub fn with_default_dir() -> SdResult<Self> {
        Ok(Self::new(Self::default_dir()?))
    }

    fn read<T: DeserializeOwned>(&self, name: &str) -> SdResult<Option<T>> {
        match std::fs::read(self.dir.join(name)) {
            Ok(b) => Ok(Some(serde_json::from_slice(&b)?)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    fn write<T: Serialize>(&self, name: &str, value: &T) -> SdResult<()> {
        std::fs::create_dir_all(&self.dir)?;
        let path = self.dir.join(name);
        std::fs::write(&path, serde_json::to_vec_pretty(value)?)?;
        restrict(&path)
    }
}

#[cfg(unix)]
fn restrict(path: &Path) -> SdResult<()> {
    use std::os::unix::fs::PermissionsExt;
    Ok(std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?)
}

#[cfg(not(unix))]
fn restrict(_: &Path) -> SdResult<()> {
    Ok(()) // %APPDATA% is already user-scoped
}

impl TokenStore for FileTokenStore {
    fn load_client_config(&self) -> SdResult<Option<OAuthClientConfig>> {
        self.read(CLIENT_FILE)
    }
    fn save_client_config(&self, cfg: &OAuthClientConfig) -> SdResult<()> {
        self.write(CLIENT_FILE, cfg)
    }
    fn load_tokens(&self) -> SdResult<Option<StoredTokens>> {
        self.read(TOKENS_FILE)
    }
    fn save_tokens(&self, tokens: &StoredTokens) -> SdResult<()> {
        self.write(TOKENS_FILE, tokens)
    }
    fn clear_tokens(&self) -> SdResult<()> {
        match std::fs::remove_file(self.dir.join(TOKENS_FILE)) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e.into()),
            _ => Ok(()),
        }
    }
}

/// OS keyring storage that falls back to `FileTokenStore` whenever the keyring is unavailable.
#[derive(Debug, Clone)]
pub struct KeyringTokenStore {
    fallback: FileTokenStore,
}

impl KeyringTokenStore {
    pub fn new(fallback: FileTokenStore) -> Self {
        Self { fallback }
    }

    fn get<T: DeserializeOwned>(&self, key: &str) -> Option<T> {
        let secret = keyring::Entry::new("sourcedriver", key).ok()?.get_password().ok()?;
        serde_json::from_str(&secret).ok()
    }

    fn put<T: Serialize>(&self, key: &str, value: &T) -> bool {
        let Ok(json) = serde_json::to_string(value) else { return false };
        keyring::Entry::new("sourcedriver", key)
            .and_then(|e| e.set_password(&json))
            .is_ok()
    }
}

impl TokenStore for KeyringTokenStore {
    fn load_client_config(&self) -> SdResult<Option<OAuthClientConfig>> {
        match self.get(CLIENT_FILE) {
            Some(c) => Ok(Some(c)),
            None => self.fallback.load_client_config(),
        }
    }
    fn save_client_config(&self, cfg: &OAuthClientConfig) -> SdResult<()> {
        if self.put(CLIENT_FILE, cfg) {
            Ok(())
        } else {
            self.fallback.save_client_config(cfg)
        }
    }
    fn load_tokens(&self) -> SdResult<Option<StoredTokens>> {
        match self.get(TOKENS_FILE) {
            Some(t) => Ok(Some(t)),
            None => self.fallback.load_tokens(),
        }
    }
    fn save_tokens(&self, tokens: &StoredTokens) -> SdResult<()> {
        if self.put(TOKENS_FILE, tokens) {
            Ok(())
        } else {
            self.fallback.save_tokens(tokens)
        }
    }
    fn clear_tokens(&self) -> SdResult<()> {
        if let Ok(e) = keyring::Entry::new("sourcedriver", TOKENS_FILE) {
            let _ = e.delete_credential();
        }
        self.fallback.clear_tokens()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stored_tokens_deserializes_legacy_json_without_account_name() {
        let json = r#"{
            "access_token": "tok",
            "refresh_token": "ref",
            "expires_at": "2099-01-01T00:00:00Z",
            "account_email": "alice@gmail.com"
        }"#;
        let tokens: StoredTokens = serde_json::from_str(json).unwrap();
        assert_eq!(tokens.account_email.as_deref(), Some("alice@gmail.com"));
        assert_eq!(tokens.account_name, None);
    }
}
