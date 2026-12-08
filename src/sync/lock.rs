use chrono::{DateTime, Duration, SecondsFormat, Utc};

use crate::core::object::ObjectId;
use crate::drive::client::DriveClient;
use crate::drive::types::{DriveFile, RemoteLock};
use crate::error::{SdError, SdResult};

pub const LOCK_TTL_SECS: i64 = 300;
const LOCK_NAME: &str = "lock.json";
const JSON_MIME: &str = "application/json";

/// Held cooperative lock stored as `.sd/lock.json` on Drive.
#[derive(Debug)]
pub struct LockGuard {
    file_id: String,
    lock: RemoteLock,
}

fn fmt_ts(t: DateTime<Utc>) -> String {
    t.to_rfc3339_opts(SecondsFormat::Millis, true)
}

fn is_expired(lock: &RemoteLock, now: DateTime<Utc>) -> SdResult<bool> {
    let exp = DateTime::parse_from_rfc3339(&lock.expires_at)
        .map_err(|e| SdError::Other(format!("invalid lock expires_at '{}': {e}", lock.expires_at)))?;
    Ok(now >= exp)
}

/// Lists all `lock.json` entries sorted by the deterministic race order `(created_time, file_id)`.
async fn list_locks(client: &dyn DriveClient, sd_folder_id: &str) -> SdResult<Vec<DriveFile>> {
    let mut files = client.find_children(sd_folder_id, Some(LOCK_NAME)).await?;
    files.sort_by(|a, b| {
        a.created_time
            .cmp(&b.created_time)
            .then_with(|| a.id.cmp(&b.id))
    });
    Ok(files)
}

async fn read_lock(client: &dyn DriveClient, file: &DriveFile) -> SdResult<RemoteLock> {
    Ok(serde_json::from_slice(&client.download_bytes(&file.id).await?)?)
}

/// Returns the winning (earliest) lock on Drive, its contents, and whether it has expired.
pub async fn inspect_lock(
    client: &dyn DriveClient,
    sd_folder_id: &str,
    now: DateTime<Utc>,
) -> SdResult<Option<(DriveFile, RemoteLock, bool)>> {
    let Some(file) = list_locks(client, sd_folder_id).await?.into_iter().next() else {
        return Ok(None);
    };
    let lock = read_lock(client, &file).await?;
    let expired = is_expired(&lock, now)?;
    Ok(Some((file, lock, expired)))
}

/// Deletes every `lock.json` in `.sd/`; returns how many were removed.
pub async fn force_unlock(client: &dyn DriveClient, sd_folder_id: &str) -> SdResult<usize> {
    let locks = list_locks(client, sd_folder_id).await?;
    for f in &locks {
        client.delete_file_permanent(&f.id).await?;
    }
    Ok(locks.len())
}

/// Drive has no atomic create-if-absent: after creating, re-list and let the earliest
/// `(created_time, file_id)` win. The loser deletes only its own file.
async fn verify_winner(client: &dyn DriveClient, sd_folder_id: &str, my_id: &str) -> SdResult<()> {
    let locks = list_locks(client, sd_folder_id).await?;
    let Some(winner) = locks.first() else {
        return Err(SdError::Other("lock.json vanished right after creation".into()));
    };
    if winner.id == my_id {
        return Ok(());
    }
    client.delete_file_permanent(my_id).await?;
    let lock = read_lock(client, winner).await?;
    Err(SdError::LockHeld {
        owner: lock.owner,
        expires_at: lock.expires_at,
    })
}

impl LockGuard {
    pub async fn acquire(
        client: &dyn DriveClient,
        sd_folder_id: &str,
        operation: &str,
        now: DateTime<Utc>,
    ) -> SdResult<Self> {
        for file in list_locks(client, sd_folder_id).await? {
            let lock = read_lock(client, &file).await?;
            if !is_expired(&lock, now)? {
                return Err(SdError::LockHeld {
                    owner: lock.owner,
                    expires_at: lock.expires_at,
                });
            }
            if let Some(target) = &lock.in_progress_target_commit {
                return Err(SdError::InterruptedPush {
                    owner: lock.owner.clone(),
                    target_commit: target.to_string(),
                    expires_at: lock.expires_at.clone(),
                });
            }
            client.delete_file_permanent(&file.id).await?;
        }

        let lock = RemoteLock {
            lock_id: uuid::Uuid::new_v4().to_string(),
            owner: client.current_user().await?.email,
            acquired_at: fmt_ts(now),
            expires_at: fmt_ts(now + Duration::seconds(LOCK_TTL_SECS)),
            operation: operation.to_string(),
            in_progress_target_commit: None,
        };
        let file = client
            .create_file(sd_folder_id, LOCK_NAME, JSON_MIME, &serde_json::to_vec_pretty(&lock)?)
            .await?;
        verify_winner(client, sd_folder_id, &file.id).await?;
        Ok(Self {
            file_id: file.id,
            lock,
        })
    }

    async fn write(&self, client: &dyn DriveClient) -> SdResult<()> {
        client
            .update_file_content(&self.file_id, &serde_json::to_vec_pretty(&self.lock)?, JSON_MIME)
            .await?;
        Ok(())
    }

    /// Records the commit a push is about to publish (crash marker) and extends the TTL.
    pub async fn set_in_progress_target(
        &mut self,
        client: &dyn DriveClient,
        commit: &ObjectId,
        now: DateTime<Utc>,
    ) -> SdResult<()> {
        self.lock.in_progress_target_commit = Some(commit.clone());
        self.heartbeat(client, now).await
    }

    pub async fn heartbeat(&mut self, client: &dyn DriveClient, now: DateTime<Utc>) -> SdResult<()> {
        self.lock.expires_at = fmt_ts(now + Duration::seconds(LOCK_TTL_SECS));
        self.write(client).await
    }

    pub async fn release(self, client: &dyn DriveClient) -> SdResult<()> {
        client.delete_file_permanent(&self.file_id).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::object::sha256_id;
    use crate::drive::mock::MockDriveClient;
    use crate::drive::types::DriveUser;

    fn user(n: &str) -> DriveUser {
        DriveUser {
            display_name: n.into(),
            email: format!("{n}@x.com"),
        }
    }

    fn raw_lock(owner: &str, expires: DateTime<Utc>, target: Option<ObjectId>) -> RemoteLock {
        RemoteLock {
            lock_id: owner.into(),
            owner: owner.into(),
            acquired_at: fmt_ts(expires - Duration::seconds(LOCK_TTL_SECS)),
            expires_at: fmt_ts(expires),
            operation: "push".into(),
            in_progress_target_commit: target,
        }
    }

    #[tokio::test] // Review Focus #2
    async fn lock_race_tie_breaker_picks_single_winner_and_loser_cleans_up() {
        let alice = MockDriveClient::new(user("alice"));
        let bob = alice.clone_as(user("bob"), crate::drive::types::DriveRole::Editor);
        let sd = alice.create_folder("root", ".sd").await.unwrap();
        let exp = Utc::now() + Duration::seconds(LOCK_TTL_SECS);
        let a = alice.simulate_raw_create_lock(&sd.id, &raw_lock("alice", exp, None)).unwrap();
        let b = alice.simulate_raw_create_lock(&sd.id, &raw_lock("bob", exp, None)).unwrap();

        match verify_winner(&bob, &sd.id, &b.id).await {
            Err(SdError::LockHeld { owner, .. }) => assert_eq!(owner, "alice"),
            other => panic!("expected LockHeld, got {other:?}"),
        }
        let left = alice.find_children(&sd.id, Some("lock.json")).await.unwrap();
        assert_eq!(left.iter().map(|f| f.id.clone()).collect::<Vec<_>>(), vec![a.id.clone()]);
        verify_winner(&alice, &sd.id, &a.id).await.unwrap();

        // Active lock blocks a new acquire; release frees it.
        assert!(matches!(
            LockGuard::acquire(&bob, &sd.id, "push", Utc::now()).await,
            Err(SdError::LockHeld { .. })
        ));
        force_unlock(&alice, &sd.id).await.unwrap();
        let g = LockGuard::acquire(&bob, &sd.id, "push", Utc::now()).await.unwrap();
        g.release(&bob).await.unwrap();
        assert!(inspect_lock(&bob, &sd.id, Utc::now()).await.unwrap().is_none());
    }

    #[tokio::test]
    async fn expired_lock_with_in_progress_target_reports_interrupted_push() {
        let alice = MockDriveClient::new(user("alice"));
        let sd = alice.create_folder("root", ".sd").await.unwrap();
        let c2 = sha256_id(b"c2");
        let past = Utc::now() - Duration::seconds(60);
        alice
            .simulate_raw_create_lock(&sd.id, &raw_lock("carol", past, Some(c2.clone())))
            .unwrap();

        let (_, _, expired) = inspect_lock(&alice, &sd.id, Utc::now()).await.unwrap().unwrap();
        assert!(expired);
        match LockGuard::acquire(&alice, &sd.id, "push", Utc::now()).await {
            Err(SdError::InterruptedPush { target_commit, .. }) => {
                assert_eq!(target_commit, c2.to_string())
            }
            other => panic!("expected InterruptedPush, got {other:?}"),
        }

        // Expired lock without a crash marker is cleaned up automatically.
        force_unlock(&alice, &sd.id).await.unwrap();
        alice.simulate_raw_create_lock(&sd.id, &raw_lock("carol", past, None)).unwrap();
        let mut g = LockGuard::acquire(&alice, &sd.id, "pull", Utc::now()).await.unwrap();
        g.set_in_progress_target(&alice, &c2, Utc::now()).await.unwrap();
        let (_, lock, expired) = inspect_lock(&alice, &sd.id, Utc::now()).await.unwrap().unwrap();
        assert!(!expired);
        assert_eq!(lock.in_progress_target_commit, Some(c2));
    }
}
