//! The files in each meeting's folder, for sync (see sync.rs). The
//! sync_files table lists them by hash and syncs like the meeting tables;
//! this module keeps it in step with the folders and moves the bytes. The
//! server stores each hash once, so audio is uploaded once.

use crate::sync::{bail_if_recording, client, SyncConfig};
use sha2::{Digest, Sha256};
use sqlx::SqlitePool;
use std::path::{Path, PathBuf};
use std::time::Duration;
use tokio::io::AsyncReadExt;

/// What a meeting folder holds that another machine needs. Checkpoints and
/// speakers-live.json are for recovering a recording on this machine.
const FILES: [&str; 7] =
    ["audio.mp4", "speakers.json", "captions.json", "speaker-folds.json", "own-voice.json", "metadata.json", "transcripts.json"];
/// Well under Cloudflare's 100 MB limit on request bodies.
const PART: usize = 16 * 1024 * 1024;
/// A long meeting's audio on a slow line.
const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(60 * 60);

/// `mtime` stays on this machine; NULL means the file listed is not here
/// yet (pulled, or changed elsewhere) and is downloaded.
pub(crate) const TABLE: &str = "CREATE TABLE IF NOT EXISTS sync_files (meeting_id TEXT NOT NULL, name TEXT NOT NULL,
    sha256 TEXT NOT NULL, size INTEGER NOT NULL, mtime INTEGER, PRIMARY KEY (meeting_id, name))";

fn modified_ms(meta: &std::fs::Metadata) -> i64 {
    meta.modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_millis() as i64)
}

async fn hash_file(path: PathBuf) -> anyhow::Result<String> {
    tokio::task::spawn_blocking(move || {
        let mut file = std::io::BufReader::with_capacity(1 << 20, std::fs::File::open(&path)?);
        let mut hasher = Sha256::new();
        std::io::copy(&mut file, &mut hasher)?;
        Ok(format!("{:x}", hasher.finalize()))
    })
    .await?
}

/// Brings sync_files up to date with the meeting folders: a new or changed
/// file gets its hash (only when its size or time changed, since hashing
/// audio takes a while), and a file removed here, or a meeting gone, drops
/// its rows, which the push sends as deletes.
pub(crate) async fn scan(pool: &SqlitePool) -> anyhow::Result<()> {
    let meetings: Vec<(String, String)> = sqlx::query_as(
        "SELECT id, folder_path FROM meetings
         WHERE folder_path IS NOT NULL AND folder_path != '' AND id NOT IN (SELECT meeting_id FROM sync_trash)",
    )
    .fetch_all(pool)
    .await?;
    for (meeting_id, folder) in meetings {
        for name in FILES {
            let path = Path::new(&folder).join(name);
            let listed: Option<(i64, Option<i64>)> =
                sqlx::query_as("SELECT size, mtime FROM sync_files WHERE meeting_id = ? AND name = ?")
                    .bind(&meeting_id)
                    .bind(name)
                    .fetch_optional(pool)
                    .await?;
            let meta = tokio::fs::metadata(&path).await.ok();
            match (meta, listed) {
                // A newer copy is on its way down; the one here is older.
                (_, Some((_, None))) => {}
                (None, Some(_)) => {
                    sqlx::query("DELETE FROM sync_files WHERE meeting_id = ? AND name = ?")
                        .bind(&meeting_id)
                        .bind(name)
                        .execute(pool)
                        .await?;
                }
                (None, None) => {}
                (Some(meta), listed) => {
                    let (size, mtime) = (meta.len() as i64, modified_ms(&meta));
                    if listed == Some((size, Some(mtime))) {
                        continue;
                    }
                    let sha = hash_file(path).await?;
                    sqlx::query(
                        "INSERT INTO sync_files (meeting_id, name, sha256, size, mtime) VALUES (?, ?, ?, ?, ?)
                         ON CONFLICT (meeting_id, name) DO UPDATE
                         SET sha256 = excluded.sha256, size = excluded.size, mtime = excluded.mtime",
                    )
                    .bind(&meeting_id)
                    .bind(name)
                    .bind(&sha)
                    .bind(size)
                    .bind(mtime)
                    .execute(pool)
                    .await?;
                }
            }
        }
    }
    sqlx::query("DELETE FROM sync_files WHERE meeting_id NOT IN (SELECT id FROM meetings)").execute(pool).await?;
    Ok(())
}

/// Sends the bytes of each file about to be pushed, unless the server has
/// them already. Called before the file records go, so a record never
/// names a hash the server cannot hand out.
pub(crate) async fn upload(pool: &SqlitePool, config: &SyncConfig, files: &[(String, String, String)]) -> anyhow::Result<()> {
    for (meeting_id, name, sha) in files {
        bail_if_recording()?;
        let url = format!("{}/files/{sha}", config.server_url);
        let have = client().head(&url).bearer_auth(&config.token).send().await?.status();
        if have.is_success() {
            continue;
        }
        if have != reqwest::StatusCode::NOT_FOUND {
            anyhow::bail!("the server answered {have} for {name}");
        }
        let folder: Option<String> = sqlx::query_scalar("SELECT folder_path FROM meetings WHERE id = ?")
            .bind(meeting_id)
            .fetch_optional(pool)
            .await?
            .flatten();
        let Some(folder) = folder else { anyhow::bail!("{meeting_id} has no folder for {name}") };
        let mut file = tokio::fs::File::open(Path::new(&folder).join(name)).await?;
        let mut parts = 0;
        loop {
            let mut part = Vec::with_capacity(PART);
            (&mut file).take(PART as u64).read_to_end(&mut part).await?;
            // An empty file is one empty part.
            if part.is_empty() && parts > 0 {
                break;
            }
            let last = part.len() < PART;
            let response = client()
                .put(format!("{url}/parts/{parts}"))
                .bearer_auth(&config.token)
                .body(part)
                .send()
                .await?;
            if !response.status().is_success() {
                anyhow::bail!("the server answered {} for part {parts} of {name}", response.status());
            }
            parts += 1;
            if last {
                break;
            }
            bail_if_recording()?;
        }
        let response = client()
            .post(format!("{url}/finish"))
            .bearer_auth(&config.token)
            .json(&serde_json::json!({ "parts": parts }))
            .send()
            .await?;
        if !response.status().is_success() {
            // 422: the file changed while it was read. The next scan sees it.
            anyhow::bail!("the server answered {} for {name}: {}", response.status(), response.text().await.unwrap_or_default());
        }
    }
    Ok(())
}

/// Fetches every listed file that is not here yet. A meeting pulled from
/// another machine gets a folder in this machine's recordings folder.
/// Returns how many files arrived.
pub(crate) async fn download(pool: &SqlitePool, config: &SyncConfig, recordings: &Path) -> anyhow::Result<usize> {
    let wanted: Vec<(String, String, String, Option<String>, String)> = sqlx::query_as(
        "SELECT f.meeting_id, f.name, f.sha256, m.folder_path, m.title FROM sync_files f JOIN meetings m ON m.id = f.meeting_id
         WHERE f.mtime IS NULL AND m.id NOT IN (SELECT meeting_id FROM sync_trash)",
    )
    .fetch_all(pool)
    .await?;
    let mut arrived = 0;
    for (meeting_id, name, sha, folder, title) in wanted {
        bail_if_recording()?;
        let response = reqwest::Client::builder()
            .timeout(DOWNLOAD_TIMEOUT)
            .build()?
            .get(format!("{}/files/{sha}", config.server_url))
            .bearer_auth(&config.token)
            .send()
            .await?;
        if response.status() == reqwest::StatusCode::NOT_FOUND {
            // Its machine has not finished sending it; the next sync tries again.
            continue;
        }
        if !response.status().is_success() {
            anyhow::bail!("the server answered {} for {name}", response.status());
        }
        let folder = match folder.filter(|f| !f.is_empty()) {
            Some(folder) => PathBuf::from(folder),
            None => {
                let short = meeting_id.trim_start_matches("meeting-").chars().take(8).collect::<String>();
                let folder = recordings.join(format!("{}_{short}", crate::audio::audio_processing::sanitize_filename(&title)));
                tokio::fs::create_dir_all(&folder).await?;
                sqlx::query("UPDATE meetings SET folder_path = ? WHERE id = ?")
                    .bind(folder.to_string_lossy().to_string())
                    .bind(&meeting_id)
                    .execute(pool)
                    .await?;
                folder
            }
        };
        tokio::fs::create_dir_all(&folder).await?;
        let path = folder.join(&name);
        let partial = folder.join(format!("{name}.download"));
        let got = save(response, &partial).await;
        let got = match got {
            Ok(got) => got,
            Err(e) => {
                let _ = tokio::fs::remove_file(&partial).await;
                return Err(e);
            }
        };
        if got != sha {
            let _ = tokio::fs::remove_file(&partial).await;
            anyhow::bail!("{name} arrived damaged (hash {got})");
        }
        tokio::fs::rename(&partial, &path).await?;
        let meta = tokio::fs::metadata(&path).await?;
        // Only if the listing still names this copy: a pull since may have
        // listed a newer one.
        sqlx::query("UPDATE sync_files SET size = ?, mtime = ? WHERE meeting_id = ? AND name = ? AND sha256 = ?")
            .bind(meta.len() as i64)
            .bind(modified_ms(&meta))
            .bind(&meeting_id)
            .bind(&name)
            .bind(&sha)
            .execute(pool)
            .await?;
        arrived += 1;
    }
    Ok(arrived)
}

/// Writes the response to `path` and returns its hash.
async fn save(mut response: reqwest::Response, path: &Path) -> anyhow::Result<String> {
    use tokio::io::AsyncWriteExt;
    let mut out = tokio::fs::File::create(path).await?;
    let mut hasher = Sha256::new();
    while let Some(chunk) = response.chunk().await? {
        hasher.update(&chunk);
        out.write_all(&chunk).await?;
    }
    out.flush().await?;
    Ok(format!("{:x}", hasher.finalize()))
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn setup() -> (SqlitePool, tempfile::TempDir) {
        let pool = sqlx::sqlite::SqlitePoolOptions::new().max_connections(1).connect("sqlite::memory:").await.unwrap();
        sqlx::query("CREATE TABLE meetings (id TEXT PRIMARY KEY, title TEXT, folder_path TEXT)").execute(&pool).await.unwrap();
        crate::sync::ensure_tables(&pool).await.unwrap();
        let dir = tempfile::tempdir().unwrap();
        sqlx::query("INSERT INTO meetings VALUES ('m1', 'Standup', ?)")
            .bind(dir.path().to_string_lossy().to_string())
            .execute(&pool)
            .await
            .unwrap();
        (pool, dir)
    }

    async fn listed(pool: &SqlitePool) -> Vec<(String, String, Option<i64>)> {
        sqlx::query_as("SELECT name, sha256, mtime FROM sync_files ORDER BY name").fetch_all(pool).await.unwrap()
    }

    #[tokio::test]
    async fn files_in_a_meeting_folder_are_listed_by_hash_and_dropped_when_removed() {
        let (pool, dir) = setup().await;
        std::fs::write(dir.path().join("speakers.json"), b"{}").unwrap();
        std::fs::write(dir.path().join("speakers-live.json"), b"{}").unwrap();
        scan(&pool).await.unwrap();
        let files = listed(&pool).await;
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].0, "speakers.json");
        assert_eq!(files[0].1, format!("{:x}", Sha256::digest(b"{}")));

        std::fs::remove_file(dir.path().join("speakers.json")).unwrap();
        scan(&pool).await.unwrap();
        assert!(listed(&pool).await.is_empty());
    }

    #[tokio::test]
    async fn a_file_waiting_to_come_down_is_not_replaced_by_the_older_copy_here() {
        let (pool, dir) = setup().await;
        std::fs::write(dir.path().join("speakers.json"), b"old").unwrap();
        sqlx::query("INSERT INTO sync_files VALUES ('m1', 'speakers.json', 'newer', 5, NULL)").execute(&pool).await.unwrap();
        scan(&pool).await.unwrap();
        assert_eq!(listed(&pool).await, [("speakers.json".to_string(), "newer".to_string(), None)]);
    }

    #[tokio::test]
    async fn a_deleted_meeting_drops_its_files() {
        let (pool, _dir) = setup().await;
        sqlx::query("INSERT INTO sync_files VALUES ('gone', 'audio.mp4', 'x', 1, 1)").execute(&pool).await.unwrap();
        scan(&pool).await.unwrap();
        assert!(listed(&pool).await.is_empty());
    }
}
