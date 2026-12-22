//! Syncs this machine's meetings with a sync server (sync-server/, see
//! docs/sync-server.md). A record is pushed when its hash differs from the
//! one saved after its last sync, so the meeting tables need no new columns
//! and an upstream build can still open the database. Pulled records are
//! written straight into the meeting tables.

use crate::database::repositories::meeting::MeetingsRepository;
use crate::state::AppState;
use log::{info, warn};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use sqlx::{SqliteConnection, SqlitePool};
use std::sync::Mutex;
use tauri::{AppHandle, Emitter, Manager, Runtime};
use tauri_plugin_store::StoreExt;

const STORE_FILE: &str = "sync.json";
const PUSH_BATCH: usize = 1000;
/// File records per push, each waiting on its upload.
const FILE_BATCH: usize = 20;
const PULL_PAGE: usize = 1000;
const INTERVAL: std::time::Duration = std::time::Duration::from_secs(10 * 60);
const REQUEST_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(90);
/// A meeting deleted on another machine is hidden here at once and removed
/// this long after the delete (Dor, 2026-12-02).
const TRASH_MS: i64 = 30 * 24 * 60 * 60 * 1000;

/// (kind, table, key columns, columns that stay on this machine).
type Table = (&'static str, &'static str, &'static [&'static str], &'static [&'static str]);

/// What syncs, parents first: a pulled line needs its meeting. Settings
/// tables hold API keys and never sync.
const TABLES: [Table; 7] = [
    ("meeting", "meetings", &["id"], &["folder_path"]),
    ("transcript", "transcripts", &["id"], &[]),
    ("summary", "summary_processes", &["meeting_id"], &[]),
    ("notes", "meeting_notes", &["meeting_id"], &[]),
    ("other_speakers", "meeting_other_speakers", &["meeting_id"], &[]),
    ("voice_sample", "voice_samples", &["meeting_id", "speaker_label"], &[]),
    ("file", "sync_files", &["meeting_id", "name"], &["mtime"]),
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
    pub last_pulled: usize,
    pub last_pushed: usize,
    pub last_error: Option<String>,
    pub running: bool,
}

#[derive(Debug, Clone, Copy, Serialize)]
pub struct SyncCounts {
    /// Records that changed something here.
    pub pulled: usize,
    pub pushed: usize,
}

static STATUS: Mutex<SyncStatus> =
    Mutex::new(SyncStatus { last_sync: None, last_pulled: 0, last_pushed: 0, last_error: None, running: false });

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
            let reset = async {
                ensure_tables(pool).await?;
                sqlx::query("DELETE FROM sync_state").execute(pool).await?;
                sqlx::query("DELETE FROM sync_cursor").execute(pool).await?;
                sqlx::query("DELETE FROM sync_waiting").execute(pool).await
            };
            reset.await.map_err(|e| format!("Could not reset sync state: {e}"))?;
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

pub(crate) fn client() -> reqwest::Client {
    reqwest::Client::builder().timeout(REQUEST_TIMEOUT).build().unwrap_or_default()
}

#[tauri::command]
pub async fn sync_now<R: Runtime>(app: AppHandle<R>) -> Result<SyncCounts, String> {
    run(&app).await
}

#[derive(Debug, Serialize, sqlx::FromRow)]
pub struct HiddenMeeting {
    pub id: String,
    pub title: String,
    pub created_at: String,
    /// When the other machine deleted it, in ms; removed here TRASH_MS later.
    pub deleted_at: i64,
}

/// Meetings deleted on another machine and hidden here until they are removed.
#[tauri::command]
pub async fn list_hidden_meetings(state: tauri::State<'_, AppState>) -> Result<Vec<HiddenMeeting>, String> {
    sqlx::query_as(
        "SELECT m.id, COALESCE(m.title, '') AS title, COALESCE(m.created_at, '') AS created_at, t.deleted_at
         FROM sync_trash t JOIN meetings m ON m.id = t.meeting_id ORDER BY t.deleted_at DESC",
    )
    .fetch_all(state.db_manager.pool())
    .await
    .map_err(|e| e.to_string())
}

/// Brings a hidden meeting back, and sends it to the server again on the
/// next sync, stamped now, so it is newer than the delete and the other
/// machines get it back too.
#[tauri::command]
pub async fn restore_hidden_meeting(state: tauri::State<'_, AppState>, meeting_id: String) -> Result<(), String> {
    // Holds the running flag, so the 30-day removal in a sync cannot
    // delete the meeting while it is being restored.
    {
        let mut status = STATUS.lock().unwrap_or_else(|e| e.into_inner());
        if status.running {
            return Err("A sync is running; try again in a moment".into());
        }
        status.running = true;
    }
    let result = restore(state.db_manager.pool(), &meeting_id).await;
    STATUS.lock().unwrap_or_else(|e| e.into_inner()).running = false;
    match result {
        Ok(true) => Ok(()),
        Ok(false) => Err("This meeting is no longer hidden: it was removed or came back already".into()),
        Err(e) => Err(e.to_string()),
    }
}

/// Returns false when the meeting was not hidden.
async fn restore(pool: &SqlitePool, meeting_id: &str) -> Result<bool, sqlx::Error> {
    let mut tx = pool.begin().await?;
    let deleted_at: Option<i64> = sqlx::query_scalar("SELECT deleted_at FROM sync_trash WHERE meeting_id = ?")
        .bind(meeting_id)
        .fetch_optional(&mut *tx)
        .await?;
    let Some(deleted_at) = deleted_at else {
        return Ok(false);
    };
    let mut resend = settle_skipped(&mut tx, meeting_id, deleted_at).await?;
    resend.push(("meeting", meeting_id.to_string()));
    for (kind, id) in &resend {
        // Forgetting the saved hash makes the push send it again, stamped
        // after the delete even if the deleting machine's clock ran ahead.
        forget(&mut tx, kind, id).await?;
        sqlx::query("INSERT OR REPLACE INTO sync_floor (kind, id, at) VALUES (?, ?, ?)")
            .bind(kind)
            .bind(id)
            .bind(deleted_at + 1)
            .execute(&mut *tx)
            .await?;
    }
    sqlx::query("DELETE FROM sync_trash WHERE meeting_id = ?").bind(meeting_id).execute(&mut *tx).await?;
    tx.commit().await?;
    Ok(true)
}

/// For a hidden meeting coming back: removes the records whose delete,
/// skipped while it was hidden, came before the meeting's own delete (a
/// line a retranscription replaced), and returns the others, which were
/// deleted with the meeting and come back with it.
async fn settle_skipped(
    conn: &mut SqliteConnection,
    meeting_id: &str,
    deleted_at: i64,
) -> Result<Vec<(&'static str, String)>, sqlx::Error> {
    let mut kept = Vec::new();
    for (kind, id) in child_records(conn, meeting_id).await? {
        let skipped: Option<i64> = sqlx::query_scalar("SELECT deleted_at FROM sync_trash_skipped WHERE kind = ? AND id = ?")
            .bind(kind)
            .bind(&id)
            .fetch_optional(&mut *conn)
            .await?;
        if skipped.is_some_and(|at| at < deleted_at) {
            if let Some(&(_, table, keys, _)) = TABLES.iter().find(|t| t.0 == kind) {
                sqlx::query(&format!("DELETE FROM \"{table}\" WHERE {} = ?", id_expr(keys))).bind(&id).execute(&mut *conn).await?;
            }
            forget(conn, kind, &id).await?;
        } else {
            sqlx::query("DELETE FROM sync_trash_skipped WHERE kind = ? AND id = ?").bind(kind).bind(&id).execute(&mut *conn).await?;
            kept.push((kind, id));
        }
    }
    Ok(kept)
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

/// Syncs now, or does nothing when sync is off.
pub(crate) async fn sync_if_set<R: Runtime>(app: &AppHandle<R>) -> Result<(), String> {
    if !load_config(app).is_set() {
        return Ok(());
    }
    run(app).await.map(|_| ())
}

async fn run<R: Runtime>(app: &AppHandle<R>) -> Result<SyncCounts, String> {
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
    let recordings = crate::audio::recording_preferences::load_recording_preferences(app)
        .await
        .map(|p| p.save_folder)
        .unwrap_or_else(|_| crate::audio::recording_preferences::get_default_recordings_folder());
    let result = match pool {
        Some(pool) => sync(&pool, &config, &recordings).await.map_err(|e| format!("{e:#}")),
        None => Err("The database is not open yet".into()),
    };
    {
        let mut status = STATUS.lock().unwrap_or_else(|e| e.into_inner());
        status.running = false;
        match &result {
            Ok(counts) => {
                info!("Sync: pulled {}, pushed {} records", counts.pulled, counts.pushed);
                status.last_sync = Some(now_ms());
                status.last_pulled = counts.pulled;
                status.last_pushed = counts.pushed;
                status.last_error = None;
            }
            // Not a failure: the next sync after the recording carries on.
            Err(e) if e.ends_with(STOPPED_FOR_RECORDING) => info!("Sync: {e}"),
            Err(e) => {
                warn!("Sync failed: {e}");
                status.last_error = Some(e.clone());
            }
        }
    }
    if let Ok(counts) = &result {
        if counts.pulled > 0 {
            let _ = app.emit("sync-pulled", counts.pulled);
        }
    }
    result
}

/// Pulls before pushing: a record changed on both sides is then skipped by
/// the pull and sent by the push, stamped now, so the newer edit wins.
/// Files come down last, so a long download does not hold up the records.
async fn sync(pool: &SqlitePool, config: &SyncConfig, recordings: &std::path::Path) -> anyhow::Result<SyncCounts> {
    bail_if_recording()?;
    ensure_tables(pool).await?;
    let purged = purge_trash(pool, now_ms()).await?;
    crate::sync_files::scan(pool).await?;
    let pulled = pull(pool, config).await?;
    let (pushed, refused) = push(pool, config).await?;
    let arrived = crate::sync_files::download(pool, config, recordings).await?;
    Ok(SyncCounts { pulled: purged + pulled + refused + arrived, pushed })
}

const STOPPED_FOR_RECORDING: &str = "stopped: a recording started";

pub(crate) fn bail_if_recording() -> anyhow::Result<()> {
    if crate::audio::recording_commands::is_recording() {
        anyhow::bail!(STOPPED_FOR_RECORDING);
    }
    Ok(())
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

/// A record as the server hands it out.
#[derive(Debug, Deserialize)]
struct Record {
    kind: String,
    id: String,
    #[serde(default)]
    body: serde_json::Value,
    updated_at: i64,
    deleted: bool,
}

#[derive(Deserialize)]
struct Accepted {
    kind: String,
    id: String,
}

#[derive(Deserialize)]
struct PushResponse {
    accepted: Vec<Accepted>,
    /// The server's newer versions of the changes it refused.
    rejected: Vec<Record>,
}

#[derive(Deserialize)]
struct PullResponse {
    records: Vec<Record>,
    next: i64,
    more: bool,
}

/// Returns how many records were sent, and how many refused ones were
/// replaced here by the server's newer version.
async fn push(pool: &SqlitePool, config: &SyncConfig) -> anyhow::Result<(usize, usize)> {
    // Records first: file batches wait on uploads, which can take hours on
    // a slow line, and are small so records go as their files land.
    let (files, records): (Vec<_>, Vec<_>) =
        changed_records(pool, now_ms()).await?.into_iter().partition(|(c, _)| c.kind == "file");
    let (mut pushed, mut replaced) = (0, 0);
    for batch in records.chunks(PUSH_BATCH).chain(files.chunks(FILE_BATCH)) {
        bail_if_recording()?;
        let files: Vec<(String, String, String)> = batch
            .iter()
            .filter(|(c, _)| c.kind == "file" && !c.deleted)
            .filter_map(|(c, _)| {
                let field = |k: &str| c.body.get(k).and_then(|v| v.as_str()).map(String::from);
                Some((field("meeting_id")?, field("name")?, field("sha256")?))
            })
            .collect();
        let unsent = crate::sync_files::upload(pool, config, &files).await?;
        let batch: Vec<&(Change, String)> = batch
            .iter()
            .filter(|(c, _)| {
                !(c.kind == "file"
                    && !c.deleted
                    && unsent.iter().any(|(m, n)| c.body["meeting_id"] == m.as_str() && c.body["name"] == n.as_str()))
            })
            .collect();
        if batch.is_empty() {
            continue;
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
        let mut tx = pool.begin().await?;
        for &(change, hash) in &batch {
            if !reply.accepted.iter().any(|a| a.kind == change.kind && a.id == change.id) {
                continue;
            }
            // Each send of a restored record goes out above the last one
            // until this clock passes the floor: an edit stamped lower
            // would be refused while the server holds the restore's stamp.
            sqlx::query("UPDATE sync_floor SET at = ? WHERE kind = ? AND id = ?")
                .bind(change.updated_at + 1)
                .bind(change.kind)
                .bind(&change.id)
                .execute(&mut *tx)
                .await?;
            if change.deleted {
                forget(&mut tx, change.kind, &change.id).await?;
            } else {
                sqlx::query("INSERT OR REPLACE INTO sync_state (kind, id, hash) VALUES (?, ?, ?)")
                    .bind(change.kind)
                    .bind(&change.id)
                    .bind(hash)
                    .execute(&mut *tx)
                    .await?;
            }
        }
        // Refused: the server holds a newer edit (another machine's clock
        // ran ahead), and it may sit below the pull cursor, so take it now.
        for record in &reply.rejected {
            if apply(&mut tx, record, true).await? {
                replaced += 1;
            }
        }
        tx.commit().await?;
        pushed += reply.accepted.len();
    }
    Ok((pushed, replaced))
}

/// Writes every record changed on the server since the last pull. Returns
/// how many changed something here.
async fn pull(pool: &SqlitePool, config: &SyncConfig) -> anyhow::Result<usize> {
    let mut applied = 0;
    loop {
        bail_if_recording()?;
        let since: i64 = sqlx::query_scalar("SELECT since FROM sync_cursor WHERE server = ?")
            .bind(&config.server_url)
            .fetch_optional(pool)
            .await?
            .unwrap_or(0);
        let response = client()
            .get(format!("{}/pull?since={since}&limit={PULL_PAGE}", config.server_url))
            .bearer_auth(&config.token)
            .send()
            .await?;
        let status = response.status();
        if !status.is_success() {
            anyhow::bail!("the server answered {status}: {}", response.text().await.unwrap_or_default());
        }
        let mut page: PullResponse =
            response.json().await.map_err(|_| anyhow::anyhow!("the server's answer is not a sync reply"))?;
        page.records.sort_by_key(|r| TABLES.iter().position(|t| t.0 == r.kind).unwrap_or(TABLES.len()));
        let mut tx = pool.begin().await?;
        for record in &page.records {
            if apply(&mut tx, record, false).await? {
                applied += 1;
            }
        }
        sqlx::query(
            "INSERT INTO sync_cursor (server, since) VALUES (?, ?) ON CONFLICT (server) DO UPDATE SET since = excluded.since",
        )
        .bind(&config.server_url)
        .bind(page.next)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        if !page.more {
            return Ok(applied + apply_waiting(pool, now_ms()).await?);
        }
    }
}

/// Applies the records that arrived before their meeting, once it is here.
/// A meeting edited after its lines were sent comes pages after them, and
/// one deleted here never comes: those are dropped TRASH_MS after they
/// arrived here (not after their change, which can be older than that).
async fn apply_waiting(pool: &SqlitePool, now: i64) -> anyhow::Result<usize> {
    let mut tx = pool.begin().await?;
    let ready: Vec<(String, String, String, i64)> = sqlx::query_as(
        "SELECT kind, id, body, updated_at FROM sync_waiting
         WHERE json_extract(body, '$.meeting_id') IN (SELECT id FROM meetings)",
    )
    .fetch_all(&mut *tx)
    .await?;
    let mut applied = 0;
    for (kind, id, body, updated_at) in ready {
        sqlx::query("DELETE FROM sync_waiting WHERE kind = ? AND id = ?").bind(&kind).bind(&id).execute(&mut *tx).await?;
        let record = Record { kind, id, body: serde_json::from_str(&body)?, updated_at, deleted: false };
        if apply(&mut tx, &record, false).await? {
            applied += 1;
        }
    }
    sqlx::query("DELETE FROM sync_waiting WHERE arrived_at <= ?").bind(now - TRASH_MS).execute(&mut *tx).await?;
    tx.commit().await?;
    Ok(applied)
}

/// The synced records of a meeting's lines, summary, notes, names and voices.
async fn child_records(conn: &mut SqliteConnection, meeting_id: &str) -> Result<Vec<(&'static str, String)>, sqlx::Error> {
    let mut records = Vec::new();
    for (kind, table, keys, _) in &TABLES[1..] {
        if table_columns(conn, table).await?.is_empty() {
            continue;
        }
        let ids: Vec<String> = sqlx::query_scalar(&format!("SELECT {} FROM \"{table}\" WHERE meeting_id = ?", id_expr(keys)))
            .bind(meeting_id)
            .fetch_all(&mut *conn)
            .await?;
        records.extend(ids.into_iter().map(|id| (*kind, id)));
    }
    Ok(records)
}

/// Writes one pulled record here and returns whether anything changed.
/// `server_wins` is for a refused push, whose record changed here too.
async fn apply(conn: &mut SqliteConnection, record: &Record, server_wins: bool) -> anyhow::Result<bool> {
    // A kind from a newer app version.
    let Some(&(kind, table, keys, local)) = TABLES.iter().find(|t| t.0 == record.kind) else {
        return Ok(false);
    };
    let columns = table_columns(conn, table).await?;
    if columns.is_empty() {
        return Ok(false);
    }
    let current = row_hash(conn, table, keys, local, &columns, &record.id).await?;
    let saved: Option<String> = sqlx::query_scalar("SELECT hash FROM sync_state WHERE kind = ? AND id = ?")
        .bind(kind)
        .bind(&record.id)
        .fetch_optional(&mut *conn)
        .await?;
    if current != saved && !server_wins {
        // Changed here since the last sync: the push that follows sends it,
        // stamped now, so it is the newer edit.
        if record.deleted && kind == "meeting" && current.is_some() {
            // It brings the meeting back on the server, whose lines that
            // delete took with it: send those again too.
            for (kind, id) in child_records(conn, &record.id).await? {
                forget(conn, kind, &id).await?;
            }
        }
        return Ok(false);
    }
    let key = id_expr(keys);
    sqlx::query("DELETE FROM sync_waiting WHERE kind = ? AND id = ?").bind(kind).bind(&record.id).execute(&mut *conn).await?;
    sqlx::query("DELETE FROM sync_trash_skipped WHERE kind = ? AND id = ?").bind(kind).bind(&record.id).execute(&mut *conn).await?;

    if record.deleted {
        if current.is_none() {
            forget(conn, kind, &record.id).await?;
            return Ok(false);
        }
        if kind == "meeting" {
            let hidden = sqlx::query("INSERT INTO sync_trash (meeting_id, deleted_at) VALUES (?, ?) ON CONFLICT DO NOTHING")
                .bind(&record.id)
                .bind(record.updated_at)
                .execute(&mut *conn)
                .await?;
            return Ok(hidden.rows_affected() > 0);
        }
        // A hidden meeting keeps its lines until it is removed.
        let in_trash: bool = sqlx::query_scalar(&format!(
            "SELECT EXISTS (SELECT 1 FROM \"{table}\" WHERE {key} = ? AND meeting_id IN (SELECT meeting_id FROM sync_trash))"
        ))
        .bind(&record.id)
        .fetch_one(&mut *conn)
        .await?;
        if in_trash {
            sqlx::query("INSERT OR REPLACE INTO sync_trash_skipped (kind, id, deleted_at) VALUES (?, ?, ?)")
                .bind(kind)
                .bind(&record.id)
                .bind(record.updated_at)
                .execute(&mut *conn)
                .await?;
            return Ok(false);
        }
        sqlx::query(&format!("DELETE FROM \"{table}\" WHERE {key} = ?")).bind(&record.id).execute(&mut *conn).await?;
        forget(conn, kind, &record.id).await?;
        return Ok(true);
    }

    let Some(body) = record.body.as_object() else {
        anyhow::bail!("{kind} {} arrived without a body", record.id);
    };
    if let Some(missing) = keys.iter().find(|k| !body.contains_key(**k)) {
        anyhow::bail!("{kind} {} arrived without {missing}", record.id);
    }
    if kind != "meeting" {
        let meeting_here: bool = sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM meetings WHERE id = json_extract(?, '$.meeting_id'))")
            .bind(record.body.to_string())
            .fetch_one(&mut *conn)
            .await?;
        if !meeting_here {
            sqlx::query("INSERT OR REPLACE INTO sync_waiting (kind, id, body, updated_at, arrived_at) VALUES (?, ?, ?, ?, ?)")
                .bind(kind)
                .bind(&record.id)
                .bind(record.body.to_string())
                .bind(record.updated_at)
                .bind(now_ms())
                .execute(&mut *conn)
                .await?;
            // Nothing of it is here, so nothing is left to push: a refused
            // delete of it is settled.
            forget(conn, kind, &record.id).await?;
            return Ok(false);
        }
    }
    // Columns only one side has are left alone.
    let fields: Vec<&str> =
        columns.iter().map(String::as_str).filter(|c| body.contains_key(*c) && !local.contains(c)).collect();
    let names = fields.iter().map(|c| format!("\"{c}\"")).collect::<Vec<_>>().join(", ");
    let values = fields.iter().map(|c| format!("json_extract(?1, '$.\"{c}\"')")).collect::<Vec<_>>().join(", ");
    let conflict = keys.iter().map(|k| format!("\"{k}\"")).collect::<Vec<_>>().join(", ");
    let updates = fields
        .iter()
        .filter(|c| !keys.contains(c))
        .map(|c| format!("\"{c}\" = excluded.\"{c}\""))
        .collect::<Vec<_>>()
        .join(", ");
    let on_conflict = if updates.is_empty() { "NOTHING".to_string() } else { format!("UPDATE SET {updates}") };
    // `WHERE true` keeps SQLite from reading ON CONFLICT as a join clause.
    sqlx::query(&format!(
        "INSERT INTO \"{table}\" ({names}) SELECT {values} WHERE true ON CONFLICT ({conflict}) DO {on_conflict}"
    ))
    .bind(record.body.to_string())
    .execute(&mut *conn)
    .await?;

    if kind == "file" && current.as_deref() != row_hash(conn, table, keys, local, &columns, &record.id).await?.as_deref() {
        // Another machine's copy: fetched after the push.
        sqlx::query(&format!("UPDATE sync_files SET mtime = NULL WHERE {key} = ?")).bind(&record.id).execute(&mut *conn).await?;
    }
    let restored = if kind == "meeting" {
        let deleted_at: Option<i64> = sqlx::query_scalar("SELECT deleted_at FROM sync_trash WHERE meeting_id = ?")
            .bind(&record.id)
            .fetch_optional(&mut *conn)
            .await?;
        if let Some(deleted_at) = deleted_at {
            // Restored on another machine.
            settle_skipped(conn, &record.id, deleted_at).await?;
            sqlx::query("DELETE FROM sync_trash WHERE meeting_id = ?").bind(&record.id).execute(&mut *conn).await?;
        }
        deleted_at.is_some()
    } else {
        false
    };
    let hash = row_hash(conn, table, keys, local, &columns, &record.id)
        .await?
        .ok_or_else(|| anyhow::anyhow!("{kind} {} was not written", record.id))?;
    sqlx::query("INSERT OR REPLACE INTO sync_state (kind, id, hash) VALUES (?, ?, ?)")
        .bind(kind)
        .bind(&record.id)
        .bind(&hash)
        .execute(&mut *conn)
        .await?;
    Ok(current.as_deref() != Some(hash.as_str()) || restored)
}

async fn forget(conn: &mut SqliteConnection, kind: &str, id: &str) -> Result<(), sqlx::Error> {
    sqlx::query("DELETE FROM sync_state WHERE kind = ? AND id = ?").bind(kind).bind(id).execute(&mut *conn).await?;
    sqlx::query("DELETE FROM sync_trash_skipped WHERE kind = ? AND id = ?").bind(kind).bind(id).execute(&mut *conn).await?;
    Ok(())
}

/// Removes the meetings deleted on another machine TRASH_MS ago. Returns
/// how many.
async fn purge_trash(pool: &SqlitePool, now: i64) -> anyhow::Result<usize> {
    let due: Vec<String> = sqlx::query_scalar("SELECT meeting_id FROM sync_trash WHERE deleted_at <= ?")
        .bind(now - TRASH_MS)
        .fetch_all(pool)
        .await?;
    for meeting_id in &due {
        // The server has these deleted already: they are forgotten here
        // rather than pushed as deletes again. Read before the delete,
        // which takes the rows with it.
        let mut records = child_records(&mut *pool.acquire().await?, meeting_id).await?;
        records.push(("meeting", meeting_id.clone()));
        MeetingsRepository::delete_meeting(pool, meeting_id).await?;
        let mut tx = pool.begin().await?;
        for (kind, id) in &records {
            forget(&mut tx, kind, id).await?;
        }
        sqlx::query("DELETE FROM sync_trash WHERE meeting_id = ?").bind(meeting_id).execute(&mut *tx).await?;
        tx.commit().await?;
        info!("Sync: removed {meeting_id}, deleted on another machine 30 days ago");
    }
    Ok(due.len())
}

/// Created on first use, not by a migration: sqlx refuses a database with a
/// migration it does not know, which would lock out an upstream build.
/// Runs when the database opens, since the meeting lists read sync_trash.
pub(crate) async fn ensure_tables(pool: &SqlitePool) -> Result<(), sqlx::Error> {
    for sql in [
        "CREATE TABLE IF NOT EXISTS sync_state (kind TEXT NOT NULL, id TEXT NOT NULL, hash TEXT NOT NULL,
         PRIMARY KEY (kind, id))",
        "CREATE TABLE IF NOT EXISTS sync_cursor (server TEXT PRIMARY KEY, since INTEGER NOT NULL)",
        "CREATE TABLE IF NOT EXISTS sync_trash (meeting_id TEXT PRIMARY KEY, deleted_at INTEGER NOT NULL)",
        // Deletes of a hidden meeting's records, kept so a restore can tell
        // the ones made before the meeting's delete.
        "CREATE TABLE IF NOT EXISTS sync_trash_skipped (kind TEXT NOT NULL, id TEXT NOT NULL, deleted_at INTEGER NOT NULL,
         PRIMARY KEY (kind, id))",
        // The earliest time a restored record may be sent with.
        "CREATE TABLE IF NOT EXISTS sync_floor (kind TEXT NOT NULL, id TEXT NOT NULL, at INTEGER NOT NULL, PRIMARY KEY (kind, id))",
        crate::sync_files::TABLE,
        "CREATE TABLE IF NOT EXISTS sync_waiting (kind TEXT NOT NULL, id TEXT NOT NULL, body TEXT NOT NULL,
         updated_at INTEGER NOT NULL, arrived_at INTEGER NOT NULL, PRIMARY KEY (kind, id))",
    ] {
        sqlx::query(sql).execute(pool).await?;
    }
    // Pulled names need their table even before this machine found any.
    crate::summary::speaker_names::ensure_table(pool).await
}

async fn table_columns(conn: &mut SqliteConnection, table: &str) -> Result<Vec<String>, sqlx::Error> {
    sqlx::query_scalar("SELECT name FROM pragma_table_info(?)").bind(table).fetch_all(conn).await
}

/// A record's id: its key columns, joined with '/'.
fn id_expr(keys: &[&str]) -> String {
    keys.iter().map(|k| format!("\"{k}\"")).collect::<Vec<_>>().join(" || '/' || ")
}

/// Selects (id, body) of a table's records, body being every column but the
/// ones that stay here. All columns, so a column an upstream merge adds
/// syncs too.
fn select_records(table: &str, keys: &[&str], local: &[&str], columns: &[String]) -> String {
    let fields = columns
        .iter()
        .filter(|c| !local.contains(&c.as_str()))
        .map(|c| format!("'{c}', \"{c}\""))
        .collect::<Vec<_>>()
        .join(", ");
    format!("SELECT {} AS id, json_object({fields}) AS body FROM \"{table}\"", id_expr(keys))
}

fn hash(body: &str) -> String {
    format!("{:x}", Sha256::digest(body.as_bytes()))
}

async fn row_hash(
    conn: &mut SqliteConnection,
    table: &str,
    keys: &[&str],
    local: &[&str],
    columns: &[String],
    id: &str,
) -> Result<Option<String>, sqlx::Error> {
    // On the key columns, not the joined id, so the primary key index is used.
    let sql = format!("{} WHERE {} = ?", select_records(table, keys, local, columns), id_expr(keys));
    let row: Option<(String, String)> = sqlx::query_as(&sql).bind(id).fetch_optional(conn).await?;
    Ok(row.map(|(_, body)| hash(&body)))
}

/// Every record whose content changed since it was last synced, and every
/// synced record that is gone here (a deleted meeting, lines a
/// retranscription replaced), stamped `now`, with the new hash.
async fn changed_records(pool: &SqlitePool, now: i64) -> Result<Vec<(Change, String)>, sqlx::Error> {
    let mut conn = pool.acquire().await?;
    sqlx::query("DELETE FROM sync_floor WHERE at <= ?").bind(now).execute(&mut *conn).await?;
    let floors: std::collections::HashMap<(String, String), i64> =
        sqlx::query_as::<_, (String, String, i64)>("SELECT kind, id, at FROM sync_floor")
            .fetch_all(&mut *conn)
            .await?
            .into_iter()
            .map(|(kind, id, at)| ((kind, id), at))
            .collect();
    let stamp = |kind: &str, id: &str| floors.get(&(kind.to_string(), id.to_string())).map_or(now, |&at| at.max(now));
    let mut changes = Vec::new();
    for (kind, table, keys, local) in TABLES {
        let columns = table_columns(&mut conn, table).await?;
        if columns.is_empty() {
            continue;
        }
        // A hidden meeting is not sent: it was deleted on another machine,
        // and a new server must not get it back.
        let meeting = if kind == "meeting" { "t.id" } else { "json_extract(t.body, '$.meeting_id')" };
        let sql = format!(
            "SELECT t.id, t.body, s.hash FROM ({}) t LEFT JOIN sync_state s ON s.kind = ? AND s.id = t.id
             WHERE {meeting} NOT IN (SELECT meeting_id FROM sync_trash)",
            select_records(table, keys, local, &columns)
        );
        let rows: Vec<(String, String, Option<String>)> = sqlx::query_as(&sql).bind(kind).fetch_all(&mut *conn).await?;
        for (id, body, saved) in rows {
            let hash = hash(&body);
            if saved.as_deref() != Some(hash.as_str()) {
                let body = serde_json::from_str(&body).unwrap_or(serde_json::Value::Null);
                let updated_at = stamp(kind, &id);
                changes.push((Change { kind, id, body, updated_at, deleted: false }, hash));
            }
        }
        let gone: Vec<String> = sqlx::query_scalar(&format!(
            "SELECT id FROM sync_state WHERE kind = ? AND id NOT IN (SELECT {} FROM \"{table}\")",
            id_expr(keys)
        ))
        .bind(kind)
        .fetch_all(&mut *conn)
        .await?;
        for id in gone {
            let updated_at = stamp(kind, &id);
            changes.push((Change { kind, id, body: serde_json::Value::Null, updated_at, deleted: true }, String::new()));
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
            "PRAGMA foreign_keys = ON",
            "CREATE TABLE meetings (id TEXT PRIMARY KEY, title TEXT, created_at TEXT, updated_at TEXT, folder_path TEXT)",
            "CREATE TABLE transcripts (id TEXT PRIMARY KEY, meeting_id TEXT NOT NULL, transcript TEXT, audio_start_time REAL,
             FOREIGN KEY (meeting_id) REFERENCES meetings(id) ON DELETE CASCADE)",
            "CREATE TABLE summary_processes (meeting_id TEXT PRIMARY KEY, status TEXT)",
            "CREATE TABLE transcript_chunks (meeting_id TEXT PRIMARY KEY)",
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

    fn record(kind: &str, id: &str, body: serde_json::Value, updated_at: i64) -> Record {
        let deleted = body.is_null();
        Record { kind: kind.into(), id: id.into(), body, updated_at, deleted }
    }

    async fn apply_one(pool: &SqlitePool, record: Record) -> bool {
        let mut conn = pool.acquire().await.unwrap();
        apply(&mut conn, &record, false).await.unwrap()
    }

    #[tokio::test]
    async fn a_meeting_restored_elsewhere_keeps_the_earlier_deletes() {
        let pool = pool().await;
        let meeting = serde_json::json!({ "id": "meeting-9", "title": "Hub MVP", "created_at": "a", "updated_at": "b" });
        assert!(apply_one(&pool, record("meeting", "meeting-9", meeting.clone(), 5)).await);
        for line in ["t-old", "t-kept"] {
            let body = serde_json::json!({ "id": line, "meeting_id": "meeting-9", "transcript": line, "audio_start_time": 0 });
            assert!(apply_one(&pool, record("transcript", line, body, 5)).await);
        }
        assert!(apply_one(&pool, record("meeting", "meeting-9", serde_json::Value::Null, 600)).await);
        apply_one(&pool, record("transcript", "t-old", serde_json::Value::Null, 550)).await;
        apply_one(&pool, record("transcript", "t-kept", serde_json::Value::Null, 600)).await;

        assert!(apply_one(&pool, record("meeting", "meeting-9", meeting, 601)).await);
        let lines: Vec<String> = sqlx::query_scalar("SELECT id FROM transcripts WHERE meeting_id = 'meeting-9'").fetch_all(&pool).await.unwrap();
        assert_eq!(lines, vec!["t-kept".to_string()]);
        let skipped: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM sync_trash_skipped").fetch_one(&pool).await.unwrap();
        assert_eq!(skipped, 0);
    }

    #[tokio::test]
    async fn a_restored_meeting_is_sent_again_newer_than_the_delete() {
        let pool = pool().await;
        let meeting = serde_json::json!({ "id": "meeting-9", "title": "Hub MVP", "created_at": "a", "updated_at": "b" });
        assert!(apply_one(&pool, record("meeting", "meeting-9", meeting, 5)).await);
        for line in ["t-old", "t-kept"] {
            let body = serde_json::json!({ "id": line, "meeting_id": "meeting-9", "transcript": line, "audio_start_time": 0 });
            assert!(apply_one(&pool, record("transcript", line, body, 5)).await);
        }
        // The other machine: a retranscription replaced t-old, then the
        // meeting was deleted, which deletes its lines with it.
        assert!(apply_one(&pool, record("meeting", "meeting-9", serde_json::Value::Null, 600)).await);
        apply_one(&pool, record("transcript", "t-old", serde_json::Value::Null, 550)).await;
        apply_one(&pool, record("transcript", "t-kept", serde_json::Value::Null, 600)).await;
        let ours = |changes: Vec<(Change, String)>| -> Vec<Change> {
            changes.into_iter().map(|c| c.0).filter(|c| ["meeting-9", "t-old", "t-kept"].contains(&c.id.as_str())).collect()
        };
        assert!(ours(changed_records(&pool, 7).await.unwrap()).is_empty(), "hidden, so not sent");

        assert!(restore(&pool, "meeting-9").await.unwrap());
        assert!(!restore(&pool, "meeting-9").await.unwrap(), "not hidden any more");
        let lines: Vec<String> = sqlx::query_scalar("SELECT id FROM transcripts WHERE meeting_id = 'meeting-9'").fetch_all(&pool).await.unwrap();
        assert_eq!(lines, vec!["t-kept".to_string()], "the earlier delete stands");
        // This machine's clock is behind the delete: sent after it anyway.
        let mut sent: Vec<_> = ours(changed_records(&pool, 8).await.unwrap()).into_iter().map(|c| (c.id, c.updated_at, c.deleted)).collect();
        sent.sort();
        assert_eq!(sent, vec![("meeting-9".to_string(), 601, false), ("t-kept".to_string(), 601, false)]);
        assert_eq!(ours(changed_records(&pool, 900).await.unwrap()).iter().map(|c| c.updated_at).max(), Some(900));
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

    #[tokio::test]
    async fn a_pulled_meeting_is_written_and_not_sent_back() {
        let pool = pool().await;
        mark_sent(&pool, &changed_records(&pool, 1).await.unwrap()).await;
        let meeting = serde_json::json!({ "id": "meeting-2", "title": "Hub MVP", "created_at": "c", "updated_at": "u", "extra": 1 });
        assert!(apply_one(&pool, record("meeting", "meeting-2", meeting.clone(), 5)).await);
        let line = serde_json::json!({ "id": "t-1", "meeting_id": "meeting-2", "transcript": "hello", "audio_start_time": 1.5 });
        assert!(apply_one(&pool, record("transcript", "t-1", line, 5)).await);
        let sample = serde_json::json!({ "meeting_id": "meeting-2", "speaker_label": "Speaker 1", "name": "Ben", "segments": 3, "embedding": "[0.2]" });
        assert!(apply_one(&pool, record("voice_sample", "meeting-2/Speaker 1", sample, 5)).await);

        let (title, folder): (String, Option<String>) =
            sqlx::query_as("SELECT title, folder_path FROM meetings WHERE id = 'meeting-2'").fetch_one(&pool).await.unwrap();
        assert_eq!((title.as_str(), folder), ("Hub MVP", None));
        let start: f64 = sqlx::query_scalar("SELECT audio_start_time FROM transcripts WHERE id = 't-1'").fetch_one(&pool).await.unwrap();
        assert_eq!(start, 1.5);
        assert!(changed_records(&pool, 6).await.unwrap().is_empty());
        // The same record again changes nothing.
        assert!(!apply_one(&pool, record("meeting", "meeting-2", meeting, 5)).await);
    }

    #[tokio::test]
    async fn an_edit_made_here_since_the_last_sync_is_kept() {
        let pool = pool().await;
        mark_sent(&pool, &changed_records(&pool, 1).await.unwrap()).await;
        sqlx::query("UPDATE meetings SET title = 'Mine'").execute(&pool).await.unwrap();
        let theirs = serde_json::json!({ "id": "meeting-1", "title": "Theirs", "created_at": "a", "updated_at": "b" });
        assert!(!apply_one(&pool, record("meeting", "meeting-1", theirs.clone(), 5)).await);
        let title: String = sqlx::query_scalar("SELECT title FROM meetings").fetch_one(&pool).await.unwrap();
        assert_eq!(title, "Mine");

        // Unless the server refused it for a newer edit.
        let mut conn = pool.acquire().await.unwrap();
        assert!(apply(&mut conn, &record("meeting", "meeting-1", theirs, 5), true).await.unwrap());
        drop(conn);
        let title: String = sqlx::query_scalar("SELECT title FROM meetings").fetch_one(&pool).await.unwrap();
        assert_eq!(title, "Theirs");
        assert!(changed_records(&pool, 6).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_meeting_deleted_elsewhere_is_hidden_then_removed_after_30_days() {
        let pool = pool().await;
        sqlx::query("INSERT INTO transcripts VALUES ('t-1', 'meeting-1', 'hi', 0)").execute(&pool).await.unwrap();
        mark_sent(&pool, &changed_records(&pool, 1).await.unwrap()).await;

        assert!(apply_one(&pool, record("meeting", "meeting-1", serde_json::Value::Null, 100)).await);
        // Its lines stay until the meeting goes.
        assert!(!apply_one(&pool, record("transcript", "t-1", serde_json::Value::Null, 100)).await);
        let lines: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM transcripts").fetch_one(&pool).await.unwrap();
        assert_eq!(lines, 1);
        assert!(changed_records(&pool, 101).await.unwrap().is_empty());

        assert_eq!(purge_trash(&pool, 100 + TRASH_MS - 1).await.unwrap(), 0);
        assert_eq!(purge_trash(&pool, 100 + TRASH_MS).await.unwrap(), 1);
        let meetings: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM meetings").fetch_one(&pool).await.unwrap();
        assert_eq!(meetings, 0);
        // Not pushed as deletes again.
        assert!(changed_records(&pool, 102).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_hidden_meeting_edited_elsewhere_comes_back() {
        let pool = pool().await;
        mark_sent(&pool, &changed_records(&pool, 1).await.unwrap()).await;
        assert!(apply_one(&pool, record("meeting", "meeting-1", serde_json::Value::Null, 100)).await);
        let edited = serde_json::json!({ "id": "meeting-1", "title": "Kept", "created_at": "a", "updated_at": "c" });
        assert!(apply_one(&pool, record("meeting", "meeting-1", edited, 200)).await);
        let hidden: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM sync_trash").fetch_one(&pool).await.unwrap();
        assert_eq!(hidden, 0);
    }

    #[tokio::test]
    async fn a_line_that_arrives_before_its_meeting_waits_for_it() {
        let pool = pool().await;
        let line = serde_json::json!({ "id": "t-9", "meeting_id": "meeting-9", "transcript": "early", "audio_start_time": 0 });
        assert!(!apply_one(&pool, record("transcript", "t-9", line, 5)).await);
        assert_eq!(apply_waiting(&pool, 6).await.unwrap(), 0);

        let meeting = serde_json::json!({ "id": "meeting-9", "title": "Renamed", "created_at": "a", "updated_at": "b" });
        assert!(apply_one(&pool, record("meeting", "meeting-9", meeting, 7)).await);
        assert_eq!(apply_waiting(&pool, 8).await.unwrap(), 1);
        let text: String = sqlx::query_scalar("SELECT transcript FROM transcripts WHERE id = 't-9'").fetch_one(&pool).await.unwrap();
        assert_eq!(text, "early");
        let waiting: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM sync_waiting").fetch_one(&pool).await.unwrap();
        assert_eq!(waiting, 0);
    }

    #[tokio::test]
    async fn an_old_line_is_kept_until_its_meeting_comes() {
        let pool = pool().await;
        let line = serde_json::json!({ "id": "t-9", "meeting_id": "meeting-9", "transcript": "old" });
        apply_one(&pool, record("transcript", "t-9", line, 1)).await;
        let meeting = serde_json::json!({ "id": "meeting-9", "title": "Renamed", "created_at": "a", "updated_at": "b" });
        apply_one(&pool, record("meeting", "meeting-9", meeting, 2)).await;
        assert_eq!(apply_waiting(&pool, now_ms()).await.unwrap(), 1);
    }

    #[tokio::test]
    async fn a_line_for_a_meeting_that_never_comes_is_dropped_after_30_days() {
        let pool = pool().await;
        let line = serde_json::json!({ "id": "t-9", "meeting_id": "meeting-gone", "transcript": "x" });
        apply_one(&pool, record("transcript", "t-9", line, 5)).await;
        assert_eq!(apply_waiting(&pool, now_ms() + TRASH_MS).await.unwrap(), 0);
        let waiting: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM sync_waiting").fetch_one(&pool).await.unwrap();
        assert_eq!(waiting, 0);
    }

    #[tokio::test]
    async fn a_meeting_renamed_here_and_deleted_elsewhere_sends_its_lines_again() {
        let pool = pool().await;
        sqlx::query("INSERT INTO transcripts VALUES ('t-1', 'meeting-1', 'hi', 0)").execute(&pool).await.unwrap();
        mark_sent(&pool, &changed_records(&pool, 1).await.unwrap()).await;
        sqlx::query("UPDATE meetings SET title = 'Mine'").execute(&pool).await.unwrap();
        assert!(!apply_one(&pool, record("meeting", "meeting-1", serde_json::Value::Null, 5)).await);
        let sent = changed_records(&pool, 6).await.unwrap();
        let mut ids: Vec<_> = sent.iter().map(|(c, _)| c.id.as_str()).collect();
        ids.sort();
        assert_eq!(ids, ["meeting-1", "meeting-1/Speaker 2", "t-1"]);
    }

    #[tokio::test]
    async fn a_hidden_meeting_is_not_sent_to_a_new_server() {
        let pool = pool().await;
        mark_sent(&pool, &changed_records(&pool, 1).await.unwrap()).await;
        apply_one(&pool, record("meeting", "meeting-1", serde_json::Value::Null, 5)).await;
        sqlx::query("DELETE FROM sync_state").execute(&pool).await.unwrap();
        assert!(changed_records(&pool, 6).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_file_changed_elsewhere_is_marked_for_download() {
        let pool = pool().await;
        sqlx::query("INSERT INTO sync_files VALUES ('meeting-1', 'speakers.json', 'aaa', 3, 100)").execute(&pool).await.unwrap();
        mark_sent(&pool, &changed_records(&pool, 1).await.unwrap()).await;
        let same = serde_json::json!({ "meeting_id": "meeting-1", "name": "speakers.json", "sha256": "aaa", "size": 3 });
        assert!(!apply_one(&pool, record("file", "meeting-1/speakers.json", same, 5)).await);
        let mtime: Option<i64> = sqlx::query_scalar("SELECT mtime FROM sync_files").fetch_one(&pool).await.unwrap();
        assert_eq!(mtime, Some(100));

        let newer = serde_json::json!({ "meeting_id": "meeting-1", "name": "speakers.json", "sha256": "bbb", "size": 4 });
        assert!(apply_one(&pool, record("file", "meeting-1/speakers.json", newer, 6)).await);
        let (sha, mtime): (String, Option<i64>) = sqlx::query_as("SELECT sha256, mtime FROM sync_files").fetch_one(&pool).await.unwrap();
        assert_eq!((sha.as_str(), mtime), ("bbb", None));
        // Fetching it is not a change to send back.
        assert!(changed_records(&pool, 7).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_line_deleted_elsewhere_goes() {
        let pool = pool().await;
        sqlx::query("INSERT INTO transcripts VALUES ('t-1', 'meeting-1', 'hi', 0)").execute(&pool).await.unwrap();
        mark_sent(&pool, &changed_records(&pool, 1).await.unwrap()).await;
        assert!(apply_one(&pool, record("transcript", "t-1", serde_json::Value::Null, 100)).await);
        let lines: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM transcripts").fetch_one(&pool).await.unwrap();
        assert_eq!(lines, 0);
        assert!(changed_records(&pool, 101).await.unwrap().is_empty());
    }
}
