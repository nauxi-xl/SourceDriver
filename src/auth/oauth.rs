use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use chrono::{DateTime, Duration, SecondsFormat, Utc};
use rand::RngCore;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

use crate::auth::token_store::{OAuthClientConfig, StoredTokens, TokenStore};
use crate::error::{SdError, SdResult};

pub const DRIVE_SCOPE: &str = "https://www.googleapis.com/auth/drive";
const AUTH_URL: &str = "https://accounts.google.com/o/oauth2/v2/auth";
const TOKEN_URL: &str = "https://oauth2.googleapis.com/token";
const ABOUT_URL: &str = "https://www.googleapis.com/drive/v3/about?fields=user(displayName,emailAddress)";
const LOGIN_TIMEOUT_SECS: u64 = 300;
/// Refresh slightly early so a token never expires mid-request.
const EXPIRY_SKEW_SECS: i64 = 60;

/// Desktop OAuth 2.0 loopback + PKCE flow for the full Drive scope.
#[derive(Debug, Clone)]
pub struct OAuthFlow {
    client: OAuthClientConfig,
    auth_url: String,
    token_url: String,
    http: reqwest::Client,
}

#[derive(Deserialize)]
struct TokenResponse {
    access_token: String,
    refresh_token: Option<String>,
    expires_in: i64,
}

fn random_b64(bytes: usize) -> String {
    let mut buf = vec![0u8; bytes];
    rand::thread_rng().fill_bytes(&mut buf);
    URL_SAFE_NO_PAD.encode(buf)
}

impl OAuthFlow {
    pub fn new(client: OAuthClientConfig) -> Self {
        Self::with_endpoints(client, AUTH_URL.into(), TOKEN_URL.into())
    }

    pub fn with_endpoints(client: OAuthClientConfig, auth_url: String, token_url: String) -> Self {
        Self { client, auth_url, token_url, http: reqwest::Client::new() }
    }

    /// Client credentials from `SOURCEDRIVER_CLIENT_ID`/`SOURCEDRIVER_CLIENT_SECRET`, else the store.
    pub fn from_store(store: &dyn TokenStore) -> SdResult<Self> {
        let env = |k: &str| std::env::var(k).ok().filter(|v| !v.is_empty());
        if let (Some(client_id), Some(client_secret)) = (env("SOURCEDRIVER_CLIENT_ID"), env("SOURCEDRIVER_CLIENT_SECRET")) {
            return Ok(Self::new(OAuthClientConfig { client_id, client_secret }));
        }
        store
            .load_client_config()?
            .map(Self::new)
            .ok_or_else(|| SdError::Other("OAuth client not configured; run `sd auth setup`".into()))
    }

    pub fn setup_credentials(store: &dyn TokenStore, client_id: &str, client_secret: &str) -> SdResult<()> {
        if client_id.trim().is_empty() || client_secret.trim().is_empty() {
            return Err(SdError::Other("client id and secret must not be empty".into()));
        }
        store.save_client_config(&OAuthClientConfig {
            client_id: client_id.trim().into(),
            client_secret: client_secret.trim().into(),
        })
    }

    /// Reads the `client_secret_*.json` downloaded from Google Cloud Console (Desktop app).
    pub fn parse_client_json(bytes: &[u8]) -> SdResult<OAuthClientConfig> {
        let v: serde_json::Value = serde_json::from_slice(bytes)?;
        let app = v.get("installed").or_else(|| v.get("web")).unwrap_or(&v);
        match (app["client_id"].as_str(), app["client_secret"].as_str()) {
            (Some(id), Some(secret)) => Ok(OAuthClientConfig { client_id: id.into(), client_secret: secret.into() }),
            _ => Err(SdError::Other("client JSON has no client_id/client_secret".into())),
        }
    }

    pub fn logout(store: &dyn TokenStore) -> SdResult<()> {
        store.clear_tokens()
    }

    /// Returns `(authorization_url, state, code_verifier)`.
    pub fn build_pkce_auth_url(&self, redirect_uri: &str) -> SdResult<(String, String, String)> {
        let verifier = random_b64(48);
        let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()));
        let state = random_b64(16);
        let url = url::Url::parse_with_params(
            &self.auth_url,
            &[
                ("client_id", self.client.client_id.as_str()),
                ("redirect_uri", redirect_uri),
                ("response_type", "code"),
                ("scope", DRIVE_SCOPE),
                ("code_challenge", challenge.as_str()),
                ("code_challenge_method", "S256"),
                ("state", state.as_str()),
                ("access_type", "offline"),
                ("prompt", "consent"),
            ],
        )
        .map_err(|e| SdError::Other(format!("bad auth url: {e}")))?;
        Ok((url.into(), state, verifier))
    }

    async fn token_request(&self, form: &[(&str, &str)], old_refresh: Option<&str>) -> SdResult<StoredTokens> {
        let resp = self
            .http
            .post(&self.token_url)
            .form(form)
            .send()
            .await
            .map_err(|e| SdError::Other(format!("token request failed: {e}")))?;
        let status = resp.status();
        let body = resp.text().await.unwrap_or_default();
        if !status.is_success() {
            return Err(if status.as_u16() == 400 || status.as_u16() == 401 {
                SdError::AuthRequired
            } else {
                SdError::DriveApi { status: status.as_u16(), message: body }
            });
        }
        let t: TokenResponse = serde_json::from_str(&body)?;
        Ok(StoredTokens {
            access_token: t.access_token,
            refresh_token: t.refresh_token.or_else(|| old_refresh.map(String::from)),
            expires_at: (Utc::now() + Duration::seconds(t.expires_in)).to_rfc3339_opts(SecondsFormat::Secs, true),
            account_email: None,
            account_name: None,
        })
    }

    pub async fn exchange_code(&self, code: &str, verifier: &str, redirect_uri: &str) -> SdResult<StoredTokens> {
        self.token_request(
            &[
                ("code", code),
                ("client_id", &self.client.client_id),
                ("client_secret", &self.client.client_secret),
                ("redirect_uri", redirect_uri),
                ("grant_type", "authorization_code"),
                ("code_verifier", verifier),
            ],
            None,
        )
        .await
    }

    async fn refresh(&self, refresh_token: &str) -> SdResult<StoredTokens> {
        self.token_request(
            &[
                ("refresh_token", refresh_token),
                ("client_id", &self.client.client_id),
                ("client_secret", &self.client.client_secret),
                ("grant_type", "refresh_token"),
            ],
            Some(refresh_token),
        )
        .await
    }

    /// Opens a loopback listener, waits for the browser redirect, exchanges the code and stores tokens.
    pub async fn login_loopback(&self, store: &dyn TokenStore) -> SdResult<StoredTokens> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let redirect = format!("http://127.0.0.1:{}", listener.local_addr()?.port());
        let (url, state, verifier) = self.build_pkce_auth_url(&redirect)?;
        eprintln!("Opening your browser to sign in. If it does not open, visit:\n\n{url}\n");
        open_browser(&url);

        let code = tokio::time::timeout(std::time::Duration::from_secs(LOGIN_TIMEOUT_SECS), wait_for_code(&listener, &state))
            .await
            .map_err(|_| SdError::Other("timed out waiting for the browser sign-in".into()))??;

        let mut tokens = self.exchange_code(&code, &verifier, &redirect).await?;
        let (name, email) = self.fetch_user_info(&tokens.access_token).await;
        tokens.account_name = name;
        tokens.account_email = email;
        store.save_tokens(&tokens)?;
        Ok(tokens)
    }

    async fn fetch_user_info(&self, access_token: &str) -> (Option<String>, Option<String>) {
        let Ok(resp) = self.http.get(ABOUT_URL).bearer_auth(access_token).send().await else {
            return (None, None);
        };
        let Ok(v) = resp.json::<serde_json::Value>().await else {
            return (None, None);
        };
        let non_empty = |s: Option<&str>| s.map(str::trim).filter(|s| !s.is_empty()).map(String::from);
        (
            non_empty(v["user"]["displayName"].as_str()),
            non_empty(v["user"]["emailAddress"].as_str()),
        )
    }

    /// Returns a non-expired access token, refreshing and persisting it when needed.
    pub async fn valid_access_token(&self, store: &dyn TokenStore) -> SdResult<String> {
        let tokens = store.load_tokens()?.ok_or(SdError::AuthRequired)?;
        let exp = DateTime::parse_from_rfc3339(&tokens.expires_at).map_err(|_| SdError::AuthRequired)?;
        if exp.with_timezone(&Utc) - Duration::seconds(EXPIRY_SKEW_SECS) > Utc::now() {
            return Ok(tokens.access_token);
        }
        let refresh = tokens.refresh_token.clone().ok_or(SdError::AuthRequired)?;
        let mut fresh = self.refresh(&refresh).await?;
        fresh.account_email = tokens.account_email;
        fresh.account_name = tokens.account_name;
        store.save_tokens(&fresh)?;
        Ok(fresh.access_token)
    }
}

/// Best-effort; the URL is always printed as a fallback.
fn open_browser(url: &str) {
    use std::process::{Command, Stdio};
    let cmd = if cfg!(windows) {
        // rundll32 passes the URL through untouched (cmd's `start` would split it on `&`).
        Command::new("rundll32").args(["url.dll,FileProtocolHandler", url]).stdout(Stdio::null()).stderr(Stdio::null()).spawn()
    } else if cfg!(target_os = "macos") {
        Command::new("open").arg(url).stdout(Stdio::null()).stderr(Stdio::null()).spawn()
    } else {
        Command::new("xdg-open").arg(url).stdout(Stdio::null()).stderr(Stdio::null()).spawn()
    };
    let _ = cmd;
}

async fn wait_for_code(listener: &TcpListener, state: &str) -> SdResult<String> {
    loop {
        let (mut sock, _) = listener.accept().await?;
        let mut buf = vec![0u8; 8192];
        let n = sock.read(&mut buf).await?;
        let req = String::from_utf8_lossy(&buf[..n]);
        let target = req.lines().next().and_then(|l| l.split_whitespace().nth(1)).unwrap_or("/");
        let parsed = url::Url::parse(&format!("http://127.0.0.1{target}"));
        let params: Vec<(String, String)> = parsed
            .map(|u| u.query_pairs().map(|(k, v)| (k.into_owned(), v.into_owned())).collect())
            .unwrap_or_default();
        let get = |k: &str| params.iter().find(|(n, _)| n == k).map(|(_, v)| v.clone());

        let outcome = if let Some(err) = get("error") {
            Some(Err(SdError::Other(format!("authorization failed: {err}"))))
        } else if let (Some(code), Some(s)) = (get("code"), get("state")) {
            Some(if s == state { Ok(code) } else { Err(SdError::Other("OAuth state mismatch".into())) })
        } else {
            None // e.g. /favicon.ico: keep waiting
        };
        let msg = if matches!(outcome, Some(Ok(_))) { "Signed in. You can close this tab." } else { "Waiting for sign-in..." };
        let html = format!("<html><body>{msg}</body></html>");
        let _ = sock
            .write_all(format!("HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{html}", html.len()).as_bytes())
            .await;
        if let Some(r) = outcome {
            return r;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::token_store::FileTokenStore;

    #[test]
    fn file_token_store_and_pkce_url_use_full_drive_scope() {
        let dir = tempfile::tempdir().unwrap();
        let store = FileTokenStore::new(dir.path().join("sd"));
        assert!(store.load_client_config().unwrap().is_none());
        OAuthFlow::setup_credentials(&store, "id", "secret").unwrap();
        let cfg = store.load_client_config().unwrap().unwrap();
        assert_eq!((cfg.client_id.as_str(), cfg.client_secret.as_str()), ("id", "secret"));

        let t = StoredTokens {
            access_token: "a".into(),
            refresh_token: Some("r".into()),
            expires_at: "2099-01-01T00:00:00Z".into(),
            account_email: None,
            account_name: None,
        };
        store.save_tokens(&t).unwrap();
        assert_eq!(store.load_tokens().unwrap(), Some(t));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(dir.path().join("sd/tokens.json")).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        OAuthFlow::logout(&store).unwrap();
        assert!(store.load_tokens().unwrap().is_none());

        let flow = OAuthFlow::new(cfg);
        let (url, state, verifier) = flow.build_pkce_auth_url("http://127.0.0.1:5555").unwrap();
        let q: std::collections::HashMap<_, _> = url::Url::parse(&url).unwrap().query_pairs().into_owned().collect();
        assert_eq!(q["scope"], DRIVE_SCOPE);
        assert_eq!(q["code_challenge_method"], "S256");
        assert_eq!(q["state"], state);
        assert_eq!(q["code_challenge"], URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes())));
        assert_eq!(q["redirect_uri"], "http://127.0.0.1:5555");
    }

    #[test]
    fn parse_client_json_accepts_installed_and_rejects_missing_fields() {
        let cfg = OAuthFlow::parse_client_json(br#"{"installed":{"client_id":"cid.apps.googleusercontent.com","client_secret":"sec","redirect_uris":["http://localhost"]}}"#).unwrap();
        assert_eq!((cfg.client_id.as_str(), cfg.client_secret.as_str()), ("cid.apps.googleusercontent.com", "sec"));
        assert!(OAuthFlow::parse_client_json(br#"{"installed":{"client_id":"x"}}"#).is_err());
    }

    #[tokio::test]
    async fn valid_access_token_uses_unexpired_token_and_requires_login_otherwise() {
        let dir = tempfile::tempdir().unwrap();
        let store = FileTokenStore::new(dir.path());
        let flow = OAuthFlow::new(OAuthClientConfig { client_id: "i".into(), client_secret: "s".into() });
        assert!(matches!(flow.valid_access_token(&store).await, Err(SdError::AuthRequired)));
        store
            .save_tokens(&StoredTokens {
                access_token: "tok".into(),
                refresh_token: None,
                expires_at: "2099-01-01T00:00:00Z".into(),
                account_email: None,
                account_name: None,
            })
            .unwrap();
        assert_eq!(flow.valid_access_token(&store).await.unwrap(), "tok");
        store
            .save_tokens(&StoredTokens {
                access_token: "old".into(),
                refresh_token: None,
                expires_at: "2000-01-01T00:00:00Z".into(),
                account_email: None,
                account_name: None,
            })
            .unwrap();
        assert!(matches!(flow.valid_access_token(&store).await, Err(SdError::AuthRequired)));
    }

    #[tokio::test]
    async fn valid_access_token_refresh_preserves_account_name_and_email() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 1024];
            let _ = sock.read(&mut buf).await;
            let body = r#"{"access_token":"new_tok","expires_in":3600}"#;
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = sock.write_all(resp.as_bytes()).await;
        });

        let dir = tempfile::tempdir().unwrap();
        let store = FileTokenStore::new(dir.path());
        store
            .save_tokens(&StoredTokens {
                access_token: "old".into(),
                refresh_token: Some("ref".into()),
                expires_at: "2000-01-01T00:00:00Z".into(),
                account_email: Some("alice@gmail.com".into()),
                account_name: Some("Alice".into()),
            })
            .unwrap();
        let flow = OAuthFlow::with_endpoints(
            OAuthClientConfig { client_id: "i".into(), client_secret: "s".into() },
            AUTH_URL.into(),
            format!("http://{addr}/token"),
        );
        assert_eq!(flow.valid_access_token(&store).await.unwrap(), "new_tok");
        let saved = store.load_tokens().unwrap().unwrap();
        assert_eq!(saved.account_email.as_deref(), Some("alice@gmail.com"));
        assert_eq!(saved.account_name.as_deref(), Some("Alice"));
    }
}
