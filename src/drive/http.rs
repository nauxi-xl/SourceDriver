use std::time::Duration;

use async_trait::async_trait;
use futures_util::{stream, StreamExt};
use rand::Rng;
use reqwest::{Method, RequestBuilder, Response};
use serde::Deserialize;
use serde_json::{json, Value};
use tokio::sync::{OnceCell, Semaphore};

use crate::drive::client::DriveClient;
use crate::drive::types::{DriveFile, DriveRole, DriveUser, FOLDER_MIME};
use crate::error::{SdError, SdResult};

const API_BASE: &str = "https://www.googleapis.com/drive/v3";
const UPLOAD_BASE: &str = "https://www.googleapis.com/upload/drive/v3";
const RESUMABLE_THRESHOLD_BYTES: usize = 5 * 1024 * 1024;
/// Resumable chunks must be multiples of 256 KiB.
const DEFAULT_CHUNK_BYTES: usize = 8 * 1024 * 1024;
const MAX_CONCURRENT_REQUESTS: usize = 5;
const MAX_RETRIES: u32 = 6;
const FILE_FIELDS: &str = "id,name,parents,mimeType,md5Checksum,modifiedTime,createdTime,size,trashed,webViewLink,lastModifyingUser(displayName,emailAddress)";

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct GUser {
    display_name: Option<String>,
    email_address: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct GFile {
    id: String,
    name: String,
    #[serde(default)]
    parents: Vec<String>,
    mime_type: String,
    md5_checksum: Option<String>,
    #[serde(default)]
    modified_time: String,
    #[serde(default)]
    created_time: String,
    size: Option<String>,
    #[serde(default)]
    trashed: bool,
    web_view_link: Option<String>,
    last_modifying_user: Option<GUser>,
}

impl From<GFile> for DriveFile {
    fn from(g: GFile) -> Self {
        DriveFile {
            id: g.id,
            name: g.name,
            parents: g.parents,
            mime_type: g.mime_type,
            md5_checksum: g.md5_checksum,
            modified_time: g.modified_time,
            created_time: g.created_time,
            size: g.size.and_then(|s| s.parse().ok()).unwrap_or(0),
            trashed: g.trashed,
            web_view_link: g.web_view_link,
            last_modifying_user: g.last_modifying_user.map(|u| DriveUser {
                display_name: u.display_name.unwrap_or_default(),
                email: u.email_address.unwrap_or_default(),
            }),
        }
    }
}

/// Google Drive API v3 client (My Drive + Shared with me; no Shared Drives).
pub struct HttpDriveClient {
    http: reqwest::Client,
    api_base: String,
    upload_base: String,
    token: String,
    sem: Semaphore,
    backoff_base: Duration,
    chunk_bytes: usize,
    cached_user: OnceCell<DriveUser>,
}

fn net_err(e: reqwest::Error) -> SdError {
    SdError::Other(format!("network error talking to Google Drive: {e}"))
}

fn map_error(status: u16, body: &str) -> SdError {
    let message = serde_json::from_str::<Value>(body)
        .ok()
        .and_then(|v| v["error"]["message"].as_str().map(String::from))
        .unwrap_or_else(|| body.to_string());
    match status {
        401 => SdError::AuthRequired,
        403 => SdError::PermissionDenied(message),
        _ => SdError::DriveApi { status, message },
    }
}

fn escape_q(s: &str) -> String {
    s.replace('\\', "\\\\").replace('\'', "\\'")
}

impl HttpDriveClient {
    pub fn new(access_token: String) -> Self {
        Self::with_base_urls(API_BASE.into(), UPLOAD_BASE.into(), access_token)
    }

    pub fn with_base_urls(api_base: String, upload_base: String, access_token: String) -> Self {
        Self {
            // 308 is Drive's "resume incomplete" answer, never a redirect.
            http: reqwest::Client::builder().redirect(reqwest::redirect::Policy::none()).build().expect("reqwest client"),
            api_base,
            upload_base,
            token: access_token,
            sem: Semaphore::new(MAX_CONCURRENT_REQUESTS),
            backoff_base: Duration::from_millis(500),
            chunk_bytes: DEFAULT_CHUNK_BYTES,
            cached_user: OnceCell::new(),
        }
    }

    pub fn with_backoff(mut self, base: Duration) -> Self {
        self.backoff_base = base;
        self
    }

    pub fn with_chunk_bytes(mut self, bytes: usize) -> Self {
        self.chunk_bytes = bytes;
        self
    }

    /// Sends a request under the concurrency cap, retrying 429/403-rate-limit/5xx with exponential backoff + jitter.
    async fn send(&self, build: impl Fn() -> RequestBuilder) -> SdResult<Response> {
        let _permit = self.sem.acquire().await.map_err(|e| SdError::Other(e.to_string()))?;
        let mut attempt = 0u32;
        loop {
            let resp = build().bearer_auth(&self.token).send().await.map_err(net_err)?;
            let status = resp.status();
            if status.is_success() || status.as_u16() == 308 {
                return Ok(resp);
            }
            let code = status.as_u16();
            let body = resp.text().await.unwrap_or_default();
            let retryable = code == 429 || (code == 403 && body.contains("ateLimitExceeded")) || matches!(code, 500 | 502 | 503 | 504);
            if retryable && attempt < MAX_RETRIES {
                let exp = self.backoff_base * 2u32.pow(attempt.min(5));
                let jitter_ms = rand::thread_rng().gen_range(0..=self.backoff_base.as_millis().max(1) as u64);
                tokio::time::sleep(exp + Duration::from_millis(jitter_ms)).await;
                attempt += 1;
                continue;
            }
            return Err(map_error(code, &body));
        }
    }

    async fn file_from(resp: Response) -> SdResult<DriveFile> {
        Ok(resp.json::<GFile>().await.map_err(net_err)?.into())
    }

    fn files_url(&self, id: &str) -> String {
        format!("{}/files/{id}", self.api_base)
    }

    async fn list(&self, q: &str) -> SdResult<Vec<DriveFile>> {
        let url = format!("{}/files", self.api_base);
        let fields = format!("nextPageToken,files({FILE_FIELDS})");
        let mut out = Vec::new();
        let mut page: Option<String> = None;
        loop {
            let resp = self
                .send(|| {
                    let mut r = self.http.get(&url).query(&[("q", q), ("fields", fields.as_str()), ("pageSize", "1000")]);
                    if let Some(p) = &page {
                        r = r.query(&[("pageToken", p.as_str())]);
                    }
                    r
                })
                .await?;
            let v: Value = resp.json().await.map_err(net_err)?;
            for f in v["files"].as_array().cloned().unwrap_or_default() {
                out.push(serde_json::from_value::<GFile>(f)?.into());
            }
            match v["nextPageToken"].as_str() {
                Some(t) => page = Some(t.to_string()),
                None => break,
            }
        }
        out.sort_by(|a: &DriveFile, b| a.name.cmp(&b.name).then_with(|| a.id.cmp(&b.id)));
        Ok(out)
    }

    /// Multipart (<= 5 MB) or resumable (> 5 MB) upload of `content` with JSON `meta`.
    async fn upload(&self, method: Method, path: &str, meta: Value, mime: &str, content: &[u8]) -> SdResult<DriveFile> {
        let base = format!("{}{path}", self.upload_base);
        if content.len() <= RESUMABLE_THRESHOLD_BYTES {
            let boundary = format!("sd{:016x}", rand::thread_rng().gen::<u64>());
            let mut body = format!("--{boundary}\r\nContent-Type: application/json; charset=UTF-8\r\n\r\n{meta}\r\n--{boundary}\r\nContent-Type: {mime}\r\n\r\n").into_bytes();
            body.extend_from_slice(content);
            body.extend_from_slice(format!("\r\n--{boundary}--").as_bytes());
            let resp = self
                .send(|| {
                    self.http
                        .request(method.clone(), &base)
                        .query(&[("uploadType", "multipart"), ("fields", FILE_FIELDS)])
                        .header("Content-Type", format!("multipart/related; boundary={boundary}"))
                        .body(body.clone())
                })
                .await?;
            return Self::file_from(resp).await;
        }

        let start = self
            .send(|| {
                self.http
                    .request(method.clone(), &base)
                    .query(&[("uploadType", "resumable"), ("fields", FILE_FIELDS)])
                    .header("X-Upload-Content-Type", mime)
                    .header("X-Upload-Content-Length", content.len())
                    .json(&meta)
            })
            .await?;
        let session = start
            .headers()
            .get("location")
            .and_then(|v| v.to_str().ok())
            .ok_or_else(|| SdError::Other("resumable upload: missing session Location header".into()))?
            .to_string();

        let total = content.len();
        let mut offset = 0usize;
        loop {
            let end = (offset + self.chunk_bytes).min(total);
            let resp = self
                .send(|| {
                    self.http
                        .put(&session)
                        .header("Content-Range", format!("bytes {offset}-{}/{total}", end - 1))
                        .body(content[offset..end].to_vec())
                })
                .await?;
            if resp.status().as_u16() != 308 {
                return Self::file_from(resp).await;
            }
            // Resume from what the server confirms it has.
            offset = resp
                .headers()
                .get("range")
                .and_then(|v| v.to_str().ok())
                .and_then(|r| r.rsplit('-').next())
                .and_then(|n| n.parse::<usize>().ok())
                .map(|last| last + 1)
                .unwrap_or(end);
            if offset >= total {
                return Err(SdError::Other("resumable upload: server acknowledged all bytes without completing".into()));
            }
        }
    }
}

#[async_trait]
impl DriveClient for HttpDriveClient {
    async fn current_user(&self) -> SdResult<DriveUser> {
        self.cached_user
            .get_or_try_init(|| async {
                let url = format!("{}/about", self.api_base);
                let v: Value = self
                    .send(|| self.http.get(&url).query(&[("fields", "user(displayName,emailAddress)")]))
                    .await?
                    .json()
                    .await
                    .map_err(net_err)?;
                Ok(DriveUser {
                    display_name: v["user"]["displayName"].as_str().unwrap_or_default().into(),
                    email: v["user"]["emailAddress"].as_str().unwrap_or_default().into(),
                })
            })
            .await
            .cloned()
    }

    async fn get_role(&self, folder_id: &str) -> SdResult<DriveRole> {
        let url = self.files_url(folder_id);
        let v: Value = self
            .send(|| self.http.get(&url).query(&[("fields", "capabilities(canAddChildren)")]))
            .await?
            .json()
            .await
            .map_err(net_err)?;
        Ok(if v["capabilities"]["canAddChildren"].as_bool().unwrap_or(false) { DriveRole::Editor } else { DriveRole::Viewer })
    }

    async fn list_root_and_shared_folders(&self) -> SdResult<Vec<DriveFile>> {
        self.list(&format!("mimeType = '{FOLDER_MIME}' and trashed = false and ('root' in parents or sharedWithMe = true)")).await
    }

    async fn find_children(&self, parent_id: &str, name_filter: Option<&str>) -> SdResult<Vec<DriveFile>> {
        let mut q = format!("'{}' in parents and trashed = false", escape_q(parent_id));
        if let Some(n) = name_filter {
            q.push_str(&format!(" and name = '{}'", escape_q(n)));
        }
        self.list(&q).await
    }

    async fn list_subtree(&self, root_folder_id: &str) -> SdResult<Vec<DriveFile>> {
        let mut all = Vec::new();
        let mut level = vec![root_folder_id.to_string()];
        while !level.is_empty() {
            let listings: Vec<SdResult<(String, Vec<DriveFile>)>> = stream::iter(std::mem::take(&mut level))
                .map(|id| async move {
                    let children = self.find_children(&id, None).await?;
                    Ok((id, children))
                })
                .buffered(MAX_CONCURRENT_REQUESTS)
                .collect()
                .await;
            for l in listings {
                let (parent_id, children) = l?;
                let at_root = parent_id == root_folder_id;
                for f in children {
                    if at_root && f.mime_type == FOLDER_MIME && f.name == ".sd" {
                        continue;
                    }
                    if f.mime_type == FOLDER_MIME {
                        level.push(f.id.clone());
                    }
                    all.push(f);
                }
            }
        }
        Ok(all)
    }

    async fn get_file_meta(&self, file_id: &str) -> SdResult<DriveFile> {
        let url = self.files_url(file_id);
        Self::file_from(self.send(|| self.http.get(&url).query(&[("fields", FILE_FIELDS)])).await?).await
    }

    async fn download_bytes(&self, file_id: &str) -> SdResult<Vec<u8>> {
        let url = self.files_url(file_id);
        let resp = self.send(|| self.http.get(&url).query(&[("alt", "media")])).await?;
        Ok(resp.bytes().await.map_err(net_err)?.to_vec())
    }

    async fn create_folder(&self, parent_id: &str, name: &str) -> SdResult<DriveFile> {
        let url = format!("{}/files", self.api_base);
        let body = json!({"name": name, "mimeType": FOLDER_MIME, "parents": [parent_id]});
        Self::file_from(self.send(|| self.http.post(&url).query(&[("fields", FILE_FIELDS)]).json(&body)).await?).await
    }

    async fn create_file(&self, parent_id: &str, name: &str, mime_type: &str, content: &[u8]) -> SdResult<DriveFile> {
        let meta = json!({"name": name, "parents": [parent_id], "mimeType": mime_type});
        self.upload(Method::POST, "/files", meta, mime_type, content).await
    }

    async fn update_file_content(&self, file_id: &str, content: &[u8], mime_type: &str) -> SdResult<DriveFile> {
        self.upload(Method::PATCH, &format!("/files/{file_id}"), json!({"mimeType": mime_type}), mime_type, content).await
    }

    async fn move_or_rename(&self, file_id: &str, new_name: Option<&str>, add_parent: Option<&str>, remove_parent: Option<&str>) -> SdResult<DriveFile> {
        let url = self.files_url(file_id);
        let body = match new_name {
            Some(n) => json!({"name": n}),
            None => json!({}),
        };
        let mut query = vec![("fields", FILE_FIELDS)];
        if let Some(a) = add_parent {
            query.push(("addParents", a));
        }
        if let Some(r) = remove_parent {
            query.push(("removeParents", r));
        }
        Self::file_from(self.send(|| self.http.patch(&url).query(&query).json(&body)).await?).await
    }

    async fn trash_file(&self, file_id: &str) -> SdResult<()> {
        let url = self.files_url(file_id);
        self.send(|| self.http.patch(&url).query(&[("fields", "id")]).json(&json!({"trashed": true}))).await?;
        Ok(())
    }

    async fn delete_file_permanent(&self, file_id: &str) -> SdResult<()> {
        let url = self.files_url(file_id);
        self.send(|| self.http.delete(&url)).await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    use super::*;

    #[derive(Debug, Clone)]
    struct Req {
        method: String,
        target: String,
        headers: String,
        body: Vec<u8>,
    }

    type Handler = Arc<dyn Fn(&Req, usize) -> (u16, Vec<(String, String)>, String) + Send + Sync>;

    async fn serve(make: impl FnOnce(String) -> Handler) -> (String, Arc<Mutex<Vec<Req>>>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let handler = make(base.clone());
        let log: Arc<Mutex<Vec<Req>>> = Arc::default();
        let l2 = log.clone();
        tokio::spawn(async move {
            loop {
                let (mut sock, _) = listener.accept().await.unwrap();
                let (handler, log) = (handler.clone(), l2.clone());
                tokio::spawn(async move {
                    let mut buf = Vec::new();
                    let mut tmp = [0u8; 65536];
                    let head_end = loop {
                        let n = sock.read(&mut tmp).await.unwrap();
                        buf.extend_from_slice(&tmp[..n]);
                        if let Some(p) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                            break p + 4;
                        }
                    };
                    let head = String::from_utf8_lossy(&buf[..head_end]).to_string();
                    let len = head
                        .lines()
                        .find_map(|l| l.to_ascii_lowercase().strip_prefix("content-length:").map(|v| v.trim().parse::<usize>().unwrap()))
                        .unwrap_or(0);
                    while buf.len() < head_end + len {
                        let n = sock.read(&mut tmp).await.unwrap();
                        buf.extend_from_slice(&tmp[..n]);
                    }
                    let mut first = head.lines().next().unwrap().split_whitespace();
                    let req = Req {
                        method: first.next().unwrap().into(),
                        target: first.next().unwrap().into(),
                        headers: head.clone(),
                        body: buf[head_end..head_end + len].to_vec(),
                    };
                    let idx = {
                        let mut g = log.lock().unwrap();
                        g.push(req.clone());
                        g.len()
                    };
                    let (status, headers, body) = handler(&req, idx);
                    let mut out = format!("HTTP/1.1 {status} X\r\nContent-Length: {}\r\nConnection: close\r\n", body.len());
                    for (k, v) in headers {
                        out.push_str(&format!("{k}: {v}\r\n"));
                    }
                    out.push_str("\r\n");
                    out.push_str(&body);
                    sock.write_all(out.as_bytes()).await.unwrap();
                });
            }
        });
        (base, log)
    }

    fn file_json(id: &str) -> String {
        format!(r#"{{"id":"{id}","name":"n","mimeType":"text/plain","size":"3","modifiedTime":"2026-01-01T00:00:00.000Z","createdTime":"2026-01-01T00:00:00.000Z","parents":["p"]}}"#)
    }

    #[tokio::test]
    async fn http_drive_client_retries_429_uses_resumable_over_5mb_and_patches_trashed() {
        let (base, log) = serve(|base| {
            Arc::new(move |req: &Req, _| {
                let path = req.target.split('?').next().unwrap();
                match (req.method.as_str(), path) {
                    ("GET", "/drive/v3/files/f1") => (200, vec![], file_json("f1")),
                    ("PATCH", "/drive/v3/files/f1") => (200, vec![], r#"{"id":"f1"}"#.into()),
                    ("POST", "/upload/drive/v3/files") => (200, vec![("Location".into(), format!("{base}/upload/session1"))], String::new()),
                    ("PUT", "/upload/session1") if req.headers.contains("bytes 0-") => (308, vec![("Range".into(), "bytes=0-4194303".into())], String::new()),
                    ("PUT", "/upload/session1") => (200, vec![], file_json("big")),
                    _ => (404, vec![], "{}".into()),
                }
            })
        })
        .await;

        // 429 handling: wrap the first GET by using a second server that fails once.
        let hits = Arc::new(Mutex::new(0));
        let h2 = hits.clone();
        let (rl_base, _) = serve(move |_| {
            Arc::new(move |_, _| {
                let mut n = h2.lock().unwrap();
                *n += 1;
                if *n == 1 {
                    (429, vec![], r#"{"error":{"message":"slow down"}}"#.into())
                } else {
                    (200, vec![], file_json("f1"))
                }
            })
        })
        .await;
        let rl = HttpDriveClient::with_base_urls(format!("{rl_base}/drive/v3"), format!("{rl_base}/upload/drive/v3"), "t".into()).with_backoff(Duration::from_millis(1));
        assert_eq!(rl.get_file_meta("f1").await.unwrap().id, "f1");
        assert_eq!(*hits.lock().unwrap(), 2, "retried once after 429");

        let c = HttpDriveClient::with_base_urls(format!("{base}/drive/v3"), format!("{base}/upload/drive/v3"), "t".into())
            .with_backoff(Duration::from_millis(1))
            .with_chunk_bytes(4 * 1024 * 1024);
        let meta = c.get_file_meta("f1").await.unwrap();
        assert_eq!((meta.size, meta.parents.clone()), (3, vec!["p".to_string()]));

        c.trash_file("f1").await.unwrap();
        let patch = log.lock().unwrap().iter().find(|r| r.method == "PATCH").cloned().unwrap();
        assert!(String::from_utf8_lossy(&patch.body).contains(r#""trashed":true"#));

        let big = vec![7u8; 6 * 1024 * 1024];
        let f = c.create_file("p", "big.bin", "application/octet-stream", &big).await.unwrap();
        assert_eq!(f.id, "big");
        let log = log.lock().unwrap();
        let puts: Vec<&Req> = log.iter().filter(|r| r.method == "PUT").collect();
        assert_eq!(puts.len(), 2);
        assert!(puts[0].headers.contains("bytes 0-4194303/6291456"));
        assert!(puts[1].headers.contains("bytes 4194304-6291455/6291456"));
        assert_eq!(puts[0].body.len() + puts[1].body.len(), big.len());
        assert!(log.iter().any(|r| r.target.contains("uploadType=resumable")));
    }

    #[tokio::test]
    async fn small_upload_is_multipart_and_403_maps_to_permission_denied() {
        let (base, log) = serve(|_| {
            Arc::new(|req: &Req, _| match req.method.as_str() {
                "POST" => (200, vec![], file_json("new")),
                _ => (403, vec![], r#"{"error":{"message":"no access","errors":[{"reason":"insufficientFilePermissions"}]}}"#.into()),
            })
        })
        .await;
        let c = HttpDriveClient::with_base_urls(format!("{base}/drive/v3"), format!("{base}/upload/drive/v3"), "t".into());
        assert_eq!(c.create_file("p", "a.txt", "text/plain", b"abc").await.unwrap().id, "new");
        let req = log.lock().unwrap()[0].clone();
        assert!(req.target.contains("uploadType=multipart") && req.headers.to_ascii_lowercase().contains("multipart/related"));
        assert!(String::from_utf8_lossy(&req.body).contains("abc"));
        assert!(matches!(c.get_file_meta("x").await, Err(SdError::PermissionDenied(_))));
    }

    #[tokio::test]
    async fn current_user_is_cached_across_calls() {
        let (base, log) = serve(|_| {
            Arc::new(|req: &Req, _| {
                let path = req.target.split('?').next().unwrap();
                match (req.method.as_str(), path) {
                    ("GET", "/drive/v3/about") => (
                        200,
                        vec![],
                        r#"{"user":{"displayName":"Alice","emailAddress":"alice@example.com"}}"#.into(),
                    ),
                    _ => (404, vec![], "{}".into()),
                }
            })
        })
        .await;
        let c = HttpDriveClient::with_base_urls(
            format!("{base}/drive/v3"),
            format!("{base}/upload/drive/v3"),
            "t".into(),
        );
        let u1 = c.current_user().await.unwrap();
        let u2 = c.current_user().await.unwrap();
        assert_eq!(u1, u2);
        assert_eq!(u1.email, "alice@example.com");
        assert_eq!(log.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn list_subtree_skips_sd_folder() {
        let (base, log) = serve(|_| {
            Arc::new(|req: &Req, _| {
                let path = req.target.split('?').next().unwrap();
                if req.method == "GET" && path == "/drive/v3/files" {
                    if req.target.contains("repo_root") {
                        return (
                            200,
                            vec![],
                            r#"{"files":[
                                {"id":"sd_dir","name":".sd","mimeType":"application/vnd.google-apps.folder","parents":["repo_root"]},
                                {"id":"docs_dir","name":"docs","mimeType":"application/vnd.google-apps.folder","parents":["repo_root"]},
                                {"id":"f_readme","name":"README.md","mimeType":"text/plain","size":"2","parents":["repo_root"]}
                            ]}"#.into(),
                        );
                    }
                    if req.target.contains("docs_dir") {
                        return (
                            200,
                            vec![],
                            r#"{"files":[
                                {"id":"f_guide","name":"guide.md","mimeType":"text/plain","size":"5","parents":["docs_dir"]}
                            ]}"#.into(),
                        );
                    }
                    if req.target.contains("sd_dir") {
                        return (
                            200,
                            vec![],
                            r#"{"files":[
                                {"id":"f_repo_json","name":"repo.json","mimeType":"application/json","size":"10","parents":["sd_dir"]}
                            ]}"#.into(),
                        );
                    }
                }
                (404, vec![], "{}".into())
            })
        })
        .await;
        let c = HttpDriveClient::with_base_urls(
            format!("{base}/drive/v3"),
            format!("{base}/upload/drive/v3"),
            "t".into(),
        );
        let items = c.list_subtree("repo_root").await.unwrap();
        let names: Vec<&str> = items.iter().map(|f| f.name.as_str()).collect();
        assert!(!names.contains(&".sd"), "got {names:?}");
        assert!(!names.contains(&"repo.json"), "got {names:?}");
        assert_eq!(names, vec!["README.md", "docs", "guide.md"]);
        assert!(
            !log.lock().unwrap().iter().any(|r| r.target.contains("sd_dir")),
            "must never query .sd folder children"
        );
    }
}
