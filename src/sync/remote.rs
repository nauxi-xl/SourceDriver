//! Drive-side repository layout: `.sd/{repo.json,refs.json,lock.json,packs/}`.
use chrono::{DateTime, SecondsFormat, Utc};
use serde::{de::DeserializeOwned, Serialize};

use crate::core::object::{sha256_id, ObjectId};
use crate::drive::client::DriveClient;
use crate::drive::types::{
    DriveFile, GdocMode, PackIndex, PackIndexEntry, RemoteRefs, RepoMeta, FOLDER_MIME,
};
use crate::error::{SdError, SdResult};

const JSON_MIME: &str = "application/json";
pub const REPO_JSON: &str = "repo.json";
pub const REFS_JSON: &str = "refs.json";
const PACKS_DIR: &str = "packs";
const PACK_INDEX: &str = "index.json";

pub fn ts(t: DateTime<Utc>) -> String {
    t.to_rfc3339_opts(SecondsFormat::Millis, true)
}

/// Returns the single child named `name` of `parent`, `None` if absent, error if duplicated.
async fn find_unique(client: &dyn DriveClient, parent: &str, name: &str) -> SdResult<Option<DriveFile>> {
    let mut found = client.find_children(parent, Some(name)).await?;
    match found.len() {
        0 => Ok(None),
        1 => Ok(found.pop()),
        _ => Err(SdError::DuplicateDriveFiles {
            path: name.to_string(),
            file_ids: found.into_iter().map(|f| f.id).collect(),
        }),
    }
}

pub async fn find_sd_folder(client: &dyn DriveClient, repo_folder_id: &str) -> SdResult<DriveFile> {
    find_unique(client, repo_folder_id, ".sd")
        .await?
        .ok_or_else(|| SdError::Other("remote has no .sd folder; run `sd init --remote` or `sd remote link`".into()))
}

async fn read_json<T: DeserializeOwned>(
    client: &dyn DriveClient,
    parent: &str,
    name: &str,
) -> SdResult<Option<(DriveFile, T)>> {
    let Some(file) = find_unique(client, parent, name).await? else {
        return Ok(None);
    };
    let value = serde_json::from_slice(&client.download_bytes(&file.id).await?)?;
    Ok(Some((file, value)))
}

async fn write_json<T: Serialize>(
    client: &dyn DriveClient,
    parent: &str,
    name: &str,
    value: &T,
) -> SdResult<()> {
    let bytes = serde_json::to_vec_pretty(value)?;
    match find_unique(client, parent, name).await? {
        Some(f) => client.update_file_content(&f.id, &bytes, JSON_MIME).await?,
        None => client.create_file(parent, name, JSON_MIME, &bytes).await?,
    };
    Ok(())
}

pub async fn read_repo_meta(client: &dyn DriveClient, sd: &str) -> SdResult<RepoMeta> {
    read_json(client, sd, REPO_JSON)
        .await?
        .map(|(_, m)| m)
        .ok_or_else(|| SdError::Other("remote .sd/repo.json is missing".into()))
}

pub async fn write_repo_meta(client: &dyn DriveClient, sd: &str, meta: &RepoMeta) -> SdResult<()> {
    write_json(client, sd, REPO_JSON, meta).await
}

pub async fn read_refs(client: &dyn DriveClient, sd: &str) -> SdResult<RemoteRefs> {
    read_json(client, sd, REFS_JSON)
        .await?
        .map(|(_, r)| r)
        .ok_or_else(|| SdError::Other("remote .sd/refs.json is missing".into()))
}

pub async fn write_refs(client: &dyn DriveClient, sd: &str, refs: &RemoteRefs) -> SdResult<()> {
    write_json(client, sd, REFS_JSON, refs).await
}

pub async fn read_pack_index(client: &dyn DriveClient, sd: &str) -> SdResult<PackIndex> {
    let Some(packs) = find_unique(client, sd, PACKS_DIR).await? else {
        return Ok(PackIndex::default());
    };
    Ok(read_json(client, &packs.id, PACK_INDEX)
        .await?
        .map(|(_, i)| i)
        .unwrap_or_default())
}

/// Uploads `.sd/packs/<pack_id>.sdpack` and registers it (with the commits it carries) in the index.
pub async fn upload_pack(
    client: &dyn DriveClient,
    sd: &str,
    pack_bytes: &[u8],
    commits: Vec<ObjectId>,
    now: DateTime<Utc>,
) -> SdResult<String> {
    let packs = match find_unique(client, sd, PACKS_DIR).await? {
        Some(f) => f,
        None => client.create_folder(sd, PACKS_DIR).await?,
    };
    let pack_id = sha256_id(pack_bytes).to_string();
    let file = client
        .create_file(&packs.id, &format!("{pack_id}.sdpack"), "application/octet-stream", pack_bytes)
        .await?;
    let mut index = read_pack_index(client, sd).await?;
    index.packs.push(PackIndexEntry {
        pack_id: pack_id.clone(),
        file_id: file.id,
        created_at: ts(now),
        commits,
    });
    write_json(client, &packs.id, PACK_INDEX, &index).await?;
    Ok(pack_id)
}

/// Creates `.sd/{repo.json,refs.json}` under `repo_folder_id` (no-op if `.sd` already exists).
pub async fn init_layout(
    client: &dyn DriveClient,
    repo_folder_id: &str,
    repo_id: &str,
    default_branch: &str,
    gdoc_mode: GdocMode,
    now: DateTime<Utc>,
) -> SdResult<DriveFile> {
    if let Some(sd) = find_unique(client, repo_folder_id, ".sd").await? {
        return Ok(sd);
    }
    let sd = client.create_folder(repo_folder_id, ".sd").await?;
    let meta = RepoMeta {
        repo_id: repo_id.into(),
        format_version: 1,
        default_branch: default_branch.into(),
        gdoc_mode,
        created_at: ts(now),
    };
    write_json(client, &sd.id, REPO_JSON, &meta).await?;
    let refs = RemoteRefs {
        heads: Default::default(),
        live_tree_commit: None,
        updated_at: ts(now),
        updated_by: client.current_user().await?.email,
    };
    write_refs(client, &sd.id, &refs).await?;
    Ok(sd)
}

/// Finds or creates the nested folder `dir` ("a/b") under `repo_folder_id`, returning its id.
pub async fn ensure_dir(client: &dyn DriveClient, repo_folder_id: &str, dir: &str) -> SdResult<String> {
    let mut cur = repo_folder_id.to_string();
    for seg in dir.split('/').filter(|s| !s.is_empty()) {
        let kids = client.find_children(&cur, Some(seg)).await?;
        let mut folders: Vec<DriveFile> = kids.into_iter().filter(|f| f.mime_type == FOLDER_MIME).collect();
        cur = match folders.len() {
            0 => client.create_folder(&cur, seg).await?.id,
            1 => folders.remove(0).id,
            _ => {
                return Err(SdError::DuplicateDriveFiles {
                    path: seg.to_string(),
                    file_ids: folders.into_iter().map(|f| f.id).collect(),
                })
            }
        };
    }
    Ok(cur)
}
