//! Sends this machine's meetings to a sync server (sync-server/, see
//! docs/sync-server.md). A record is pushed when its hash differs from the
//! one saved after its last push, so the meeting tables need no new columns
//! and an upstream build can still open the database.

use crate::state::AppState;
use log::{info, warn};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use sqlx::SqlitePool;
use std::sync::Mutex;
use tauri::{AppHandle, Manager, Runtime};
use tauri_plugin_store::StoreExt;

const STORE_FILE: &str = "sync.json";
const PUSH_BATCH: usize = 1000;
const INTERVAL: std::time::Duration = std::time::Duration::from_secs(10 * 60);
const REQUEST_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(90);

/// What syncs: (kind, table, key columns, columns that stay on this machine).
/// Settings tables hold API keys and never sync.
const TABLES: [(&str, &str, &[&str], &[&str]); 6] = [
    ("meeting", "meetings", &["id"], &["folder_path"]),
    ("transcript", "transcripts", &["id"], &[]),
    ("summary", "summary_processes", &["meeting_id"], &[]),
    ("notes", "meeting_notes", &["meeting_id"], &[]),
    ("other_speakers", "meeting_other_speakers", &["meeting_id"], &[]),
    ("voice_sample", "voice_samples", &["meeting_id", "speaker_label"], &[]),
];

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SyncConfig {
    pub server_url: String,
    pub token: String,
}

impl SyncConfig {
    fn is_set(&self) -> bool {
        !self.server_url.is_empty() && !self.token.is_empty()
    }
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct SyncStatus {
    /// Milliseconds since 1970 of the last sync that finished.
    pub last_sync: Option<i64>,
    pub last_pushed: usize,
    pub last_error: Option<String>,
    pub running: bool,
}

static STATUS: Mutex<SyncStatus> = Mutex::new(SyncStatus { last_sync: None, last_pushed: 0, last_error: None, running: false });

fn now_ms() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_millis() as i64)
}

fn load_config<R: Runtime>(app: &AppHandle<R>) -> SyncConfig {
    app.store(STORE_FILE)
        .ok()
        .and_then(|s| s.get("config"))
        .and_then(|v| serde_json::from_value(v).ok())
        .unwrap_or_default()
}

#[tauri::command]
pub fn get_sync_config<R: Runtime>(app: AppHandle<R>) -> SyncConfig {
    load_config(&app)
}

#[tauri::command]
pub fn get_sync_status() -> SyncStatus {
    STATUS.lock().unwrap_or_else(|e| e.into_inner()).clone()
}

/// Saves the server and token after checking the server accepts the token.
/// An empty URL turns sync off. A different server starts from nothing
/// sent, so it gets every meeting.
#[tauri::command]
pub async fn set_sync_config<R: Runtime>(app: AppHandle<R>, server_url: String, token: String) -> Result<(), String> {
    let config = SyncConfig { server_url: server_url.trim().trim_end_matches('/').to_string(), token: token.trim().to_string() };
    // Holds the running flag while saving: a sync running alongside would
    // keep sending to the old server and mark its records sent in the
    // reset state, so the new server would never get them.
    {
        let mut status = STATUS.lock().unwrap_or_else(|e| e.into_inner());
        if status.running {
            return Err("Wait for the running sync to finish".into());
        }
        status.running = true;
    }
    let result = save_config(&app, config).await;
    STATUS.lock().unwrap_or_else(|e| e.into_inner()).running = false;
    result
}

async fn save_config<R: Runtime>(app: &AppHandle<R>, config: SyncConfig) -> Result<(), String> {
    if !config.server_url.is_empty() {
        check_server(&config).await?;
    }
    if config.server_url != load_config(app).server_url {
        if let Some(state) = app.try_state::<AppState>() {
            let pool = state.db_manager.pool();
            ensure_tables(pool).await.map_err(|e| format!("Could not reset sync state: {e}"))?;
            sqlx::query("DELETE FROM sync_state").execute(pool).await.map_err(|e| format!("Could not reset sync state: {e}"))?;
        }
        *STATUS.lock().unwrap_or_else(|e| e.into_inner()) = SyncStatus { running: true, ..SyncStatus::default() };
    }
    let store = app.store(STORE_FILE).map_err(|e| format!("Could not open sync settings: {e}"))?;
    store.set("config", serde_json::json!(config));
    store.save().map_err(|e| format!("Could not save sync settings: {e}"))
}

async fn check_server(config: &SyncConfig) -> Result<(), String> {
    let response = client()
        .get(format!("{}/pull?limit=1", config.server_url))
        .bearer_auth(&config.token)
        .send()
        .await
        .map_err(|e| format!("Could not reach {}: {e}", config.server_url))?;
    match response.status().as_u16() {
        // A login page or another site can answer 200 too.
        200 => match response.json::<serde_json::Value>().await {
            Ok(body) if body.get("records").is_some_and(|r| r.is_array()) => Ok(()),
            _ => Err(format!("{} is not a sync server", config.server_url)),
        },
        401 => Err("The server did not accept this device token".into()),
        code => Err(format!("The server answered {code}")),
    }
}

fn client() -> reqwest::Client {
    reqwest::Client::builder().timeout(REQUEST_TIMEOUT).build().unwrap_or_default()
}

/// Syncs now and returns how many records were sent.
#[tauri::command]
pub async fn sync_now<R: Runtime>(app: AppHandle<R>) -> Result<usize, String> {
    run(&app).await
}

/// Syncs every INTERVAL while sync is set up and nothing is recording.
pub fn spawn_loop<R: Runtime>(app: AppHandle<R>) {
    tauri::async_runtime::spawn(async move {
        loop {
            tokio::time::sleep(INTERVAL).await;
            if load_config(&app).is_set() && !crate::audio::recording_commands::is_recording() {
                let _ = run(&app).await;
            }
        }
    });
}

async fn run<R: Runtime>(app: &AppHandle<R>) -> Result<usize, String> {
    let config = load_config(app);
    if !config.is_set() {
        return Err("Sync is not set up".into());
    }
    {
        let mut status = STATUS.lock().unwrap_or_else(|e| e.into_inner());
        if status.running {
            return Err("A sync is already running".into());
        }
        status.running = true;
    }
    let pool = app.try_state::<AppState>().map(|s| s.db_manager.pool().clone());
    let result = match pool {
        Some(pool) => push(&pool, &config).await.map_err(|e| format!("{e:#}")),
        None => Err("The database is not open yet".into()),
    };
    let mut status = STATUS.lock().unwrap_or_else(|e| e.into_inner());
    status.running = false;
    match &result {
        Ok(pushed) => {
            info!("Sync: pushed {pushed} records");
            status.last_sync = Some(now_ms());
            status.last_pushed = *pushed;
            status.last_error = None;
        }
        Err(e) => {
            warn!("Sync failed: {e}");
            status.last_error = Some(e.clone());
        }
    }
    result
}

#[derive(Debug, Serialize)]
struct Change {
    kind: &'static str,
    id: String,
    /// Null for a delete.
    body: serde_json::Value,
    updated_at: i64,
    deleted: bool,
}

#[derive(Deserialize)]
struct PushResponse {
    accepted: Vec<serde_json::Value>,
    rejected: Vec<serde_json::Value>,
}

async fn push(pool: &SqlitePool, config: &SyncConfig) -> anyhow::Result<usize> {
    ensure_tables(pool).await?;
    let changes = changed_records(pool, now_ms()).await?;
    let mut pushed = 0;
    for batch in changes.chunks(PUSH_BATCH) {
        if crate::audio::recording_commands::is_recording() {
            anyhow::bail!("stopped: a recording started");
        }
        let response = client()
            .post(format!("{}/push", config.server_url))
            .bearer_auth(&config.token)
            .json(&serde_json::json!({ "changes": batch.iter().map(|(c, _)| c).collect::<Vec<_>>() }))
            .send()
            .await?;
        let status = response.status();
        if !status.is_success() {
            anyhow::bail!("the server answered {status}: {}", response.text().await.unwrap_or_default());
        }
        // Only the server's own answer counts as delivered.
        let reply: PushResponse =
            response.json().await.map_err(|_| anyhow::anyhow!("the server's answer is not a sync reply"))?;
        let answered = reply.accepted.len() + reply.rejected.len();
        if answered != batch.len() {
            anyhow::bail!("the server answered for {answered} of {} changes", batch.len());
        }
        // A refused change means the server has a newer version. It is
        // marked sent too: pulling brings the newer one here.
        let mut tx = pool.begin().await?;
        for (change, hash) in batch {
            let query = if change.deleted {
                sqlx::query("DELETE FROM sync_state WHERE kind = ? AND id = ?").bind(change.kind).bind(&change.id)
            } else {
                sqlx::query("INSERT OR REPLACE INTO sync_state (kind, id, hash) VALUES (?, ?, ?)")
                    .bind(change.kind)
                    .bind(&change.id)
                    .bind(hash)
            };
            query.execute(&mut *tx).await?;
        }
        tx.commit().await?;
        pushed += batch.len();
    }
    Ok(pushed)
}

/// Created on first use, not by a migration: sqlx refuses a database with a
/// migration it does not know, which would lock out an upstream build.
async fn ensure_tables(pool: &SqlitePool) -> Result<(), sqlx::Error> {
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS sync_state (kind TEXT NOT NULL, id TEXT NOT NULL, hash TEXT NOT NULL,
         PRIMARY KEY (kind, id))",
    )
    .execute(pool)
    .await?;
    Ok(())
}

/// Every record whose content changed since it was last pushed, and every
/// pushed record that is gone here (a deleted meeting, lines a
/// retranscription replaced), stamped `now`, with the new hash.
async fn changed_records(pool: &SqlitePool, now: i64) -> Result<Vec<(Change, String)>, sqlx::Error> {
    let mut changes = Vec::new();
    for (kind, table, keys, local) in TABLES {
        // All columns, so a column an upstream merge adds syncs too.
        let columns: Vec<String> = sqlx::query_scalar("SELECT name FROM pragma_table_info(?)")
            .bind(table)
            .fetch_all(pool)
            .await?;
        if columns.is_empty() {
            continue;
        }
        let fields = columns
            .iter()
            .filter(|c| !local.contains(&c.as_str()))
            .map(|c| format!("'{c}', \"{c}\""))
            .collect::<Vec<_>>()
            .join(", ");
        let id = keys.iter().map(|k| format!("\"{k}\"")).collect::<Vec<_>>().join(" || '/' || ");
        let sql = format!(
            "SELECT t.id, t.body, s.hash FROM (SELECT {id} AS id, json_object({fields}) AS body FROM \"{table}\") t
             LEFT JOIN sync_state s ON s.kind = ? AND s.id = t.id"
        );
        let rows: Vec<(String, String, Option<String>)> = sqlx::query_as(&sql).bind(kind).fetch_all(pool).await?;
        for (id, body, saved) in rows {
            let hash = format!("{:x}", Sha256::digest(body.as_bytes()));
            if saved.as_deref() != Some(hash.as_str()) {
                let body = serde_json::from_str(&body).unwrap_or(serde_json::Value::Null);
                changes.push((Change { kind, id, body, updated_at: now, deleted: false }, hash));
            }
        }
        let gone: Vec<String> = sqlx::query_scalar(&format!(
            "SELECT id FROM sync_state WHERE kind = ? AND id NOT IN (SELECT {id} FROM \"{table}\")"
        ))
        .bind(kind)
        .fetch_all(pool)
        .await?;
        for id in gone {
            changes.push((Change { kind, id, body: serde_json::Value::Null, updated_at: now, deleted: true }, String::new()));
        }
    }
    Ok(changes)
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn pool() -> SqlitePool {
        let pool = sqlx::sqlite::SqlitePoolOptions::new().max_connections(1).connect("sqlite::memory:").await.unwrap();
        for sql in [
            "CREATE TABLE meetings (id TEXT PRIMARY KEY, title TEXT, created_at TEXT, updated_at TEXT, folder_path TEXT)",
            "CREATE TABLE voice_samples (meeting_id TEXT, speaker_label TEXT, name TEXT, segments INTEGER, embedding TEXT,
             PRIMARY KEY (meeting_id, speaker_label))",
            "INSERT INTO meetings VALUES ('meeting-1', 'Standup', 'a', 'b', 'C:/Users/Dor/Music/x')",
            "INSERT INTO voice_samples VALUES ('meeting-1', 'Speaker 2', 'Gus', 4, '[0.1]')",
        ] {
            sqlx::query(sql).execute(&pool).await.unwrap();
        }
        ensure_tables(&pool).await.unwrap();
        pool
    }

    async fn mark_sent(pool: &SqlitePool, changes: &[(Change, String)]) {
        for (c, hash) in changes {
            sqlx::query("INSERT OR REPLACE INTO sync_state VALUES (?, ?, ?)").bind(c.kind).bind(&c.id).bind(hash).execute(pool).await.unwrap();
        }
    }

    #[tokio::test]
    async fn new_and_edited_records_are_sent_once_and_the_folder_stays_here() {
        let pool = pool().await;
        let first = changed_records(&pool, 7).await.unwrap();
        let ids: Vec<_> = first.iter().map(|(c, _)| (c.kind, c.id.as_str())).collect();
        assert_eq!(ids, [("meeting", "meeting-1"), ("voice_sample", "meeting-1/Speaker 2")]);
        assert_eq!(first[0].0.body["title"], "Standup");
        assert!(first[0].0.body.get("folder_path").is_none());
        assert_eq!(first[0].0.updated_at, 7);

        mark_sent(&pool, &first).await;
        assert!(changed_records(&pool, 8).await.unwrap().is_empty());

        sqlx::query("UPDATE meetings SET title = 'Retro'").execute(&pool).await.unwrap();
        let edited = changed_records(&pool, 9).await.unwrap();
        assert_eq!(edited.len(), 1);
        assert_eq!(edited[0].0.body["title"], "Retro");

        mark_sent(&pool, &edited).await;
        sqlx::query("DELETE FROM voice_samples").execute(&pool).await.unwrap();
        let gone = changed_records(&pool, 10).await.unwrap();
        let gone: Vec<_> = gone.iter().map(|(c, _)| (c.kind, c.id.as_str(), c.deleted)).collect();
        assert_eq!(gone, [("voice_sample", "meeting-1/Speaker 2", true)]);
    }
}
