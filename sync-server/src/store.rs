//! The server's database: device tokens and synced records. A record is
//! opaque JSON to the server; it only decides which version wins and hands
//! changes out in the order it accepted them.

use anyhow::Result;
use rand::RngCore;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions};
use sqlx::SqlitePool;
use std::path::Path;

/// What the app syncs. Anything else is refused, so a typo in a client
/// cannot fill the database with records nobody reads.
pub const KINDS: [&str; 7] = ["meeting", "transcript", "summary", "notes", "other_speakers", "voice_sample", "file"];

/// A record as a client sends it.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Change {
    pub kind: String,
    pub id: String,
    /// The record's fields; null for a delete.
    pub body: serde_json::Value,
    /// When the change was made, in milliseconds since 1970 (UTC).
    pub updated_at: i64,
    #[serde(default)]
    pub deleted: bool,
}

/// A record as the server holds it.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Record {
    #[serde(flatten)]
    pub change: Change,
    /// The device that made the change.
    pub device: String,
    /// The server's order of accepted changes.
    pub seq: i64,
}

pub async fn open(data_dir: &Path) -> Result<SqlitePool> {
    std::fs::create_dir_all(data_dir)?;
    let options = SqliteConnectOptions::new()
        .filename(data_dir.join("sync.sqlite"))
        .create_if_missing(true)
        .journal_mode(SqliteJournalMode::Wal);
    // One writer: seq is taken inside the writing transaction.
    let pool = SqlitePoolOptions::new().max_connections(4).connect_with(options).await?;
    for statement in [
        "CREATE TABLE IF NOT EXISTS devices (
            token_hash TEXT PRIMARY KEY, name TEXT NOT NULL UNIQUE, created_at INTEGER NOT NULL)",
        "CREATE TABLE IF NOT EXISTS records (
            kind TEXT NOT NULL, id TEXT NOT NULL, body TEXT NOT NULL, updated_at INTEGER NOT NULL,
            deleted INTEGER NOT NULL, device TEXT NOT NULL, seq INTEGER NOT NULL UNIQUE,
            PRIMARY KEY (kind, id))",
    ] {
        sqlx::query(statement).execute(&pool).await?;
    }
    Ok(pool)
}

fn hash_token(token: &str) -> String {
    hex::encode(Sha256::digest(token.as_bytes()))
}

/// Creates a device and returns its token, shown once: only its hash is kept.
pub async fn add_device(pool: &SqlitePool, name: &str, now: i64) -> Result<String> {
    let mut bytes = [0u8; 32];
    rand::thread_rng().fill_bytes(&mut bytes);
    let token = hex::encode(bytes);
    sqlx::query("INSERT INTO devices (token_hash, name, created_at) VALUES (?, ?, ?)")
        .bind(hash_token(&token))
        .bind(name)
        .bind(now)
        .execute(pool)
        .await?;
    Ok(token)
}

pub async fn remove_device(pool: &SqlitePool, name: &str) -> Result<bool> {
    Ok(sqlx::query("DELETE FROM devices WHERE name = ?").bind(name).execute(pool).await?.rows_affected() > 0)
}

pub async fn list_devices(pool: &SqlitePool) -> Result<Vec<(String, i64)>> {
    Ok(sqlx::query_as("SELECT name, created_at FROM devices ORDER BY name").fetch_all(pool).await?)
}

/// The device a token belongs to.
pub async fn device_for_token(pool: &SqlitePool, token: &str) -> Result<Option<String>> {
    Ok(sqlx::query_scalar("SELECT name FROM devices WHERE token_hash = ?")
        .bind(hash_token(token))
        .fetch_optional(pool)
        .await?)
}

pub enum Outcome {
    Accepted(i64),
    /// The server's newer version, which the client should take.
    Rejected(Record),
}

/// Stores a push's changes in one transaction (one disk sync, and all or
/// nothing), each unless the server already has a newer version: the last
/// edit wins, and on the same millisecond the larger device name, so every
/// machine settles on the same version.
pub async fn apply_all(pool: &SqlitePool, changes: &[Change], device: &str) -> Result<Vec<Outcome>> {
    // seq is the next number after the largest: two pushes at once must not
    // read the same one. One server process, so a lock here is enough.
    static WRITE: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    let _write = WRITE.lock().await;
    let mut tx = pool.begin().await?;
    let mut outcomes = Vec::with_capacity(changes.len());
    for change in changes {
        outcomes.push(apply(&mut tx, change, device).await?);
    }
    tx.commit().await?;
    Ok(outcomes)
}

async fn apply(tx: &mut sqlx::SqliteConnection, change: &Change, device: &str) -> Result<Outcome> {
    let current: Option<(String, i64, bool, String, i64)> =
        sqlx::query_as("SELECT body, updated_at, deleted, device, seq FROM records WHERE kind = ? AND id = ?")
            .bind(&change.kind)
            .bind(&change.id)
            .fetch_optional(&mut *tx)
            .await?;
    if let Some((body, updated_at, deleted, current_device, seq)) = current {
        if (updated_at, current_device.as_str()) >= (change.updated_at, device) {
            return Ok(Outcome::Rejected(Record {
                change: Change {
                    kind: change.kind.clone(),
                    id: change.id.clone(),
                    body: serde_json::from_str(&body)?,
                    updated_at,
                    deleted,
                },
                device: current_device,
                seq,
            }));
        }
    }
    let seq: i64 = sqlx::query_scalar("SELECT COALESCE(MAX(seq), 0) + 1 FROM records").fetch_one(&mut *tx).await?;
    sqlx::query(
        "INSERT INTO records (kind, id, body, updated_at, deleted, device, seq) VALUES (?, ?, ?, ?, ?, ?, ?)
         ON CONFLICT (kind, id) DO UPDATE SET body = excluded.body, updated_at = excluded.updated_at,
             deleted = excluded.deleted, device = excluded.device, seq = excluded.seq",
    )
    .bind(&change.kind)
    .bind(&change.id)
    .bind(if change.deleted { "null".to_string() } else { change.body.to_string() })
    .bind(change.updated_at)
    .bind(change.deleted)
    .bind(device)
    .bind(seq)
    .execute(&mut *tx)
    .await?;
    Ok(Outcome::Accepted(seq))
}

/// Records changed after `since`, in the order they were accepted.
pub async fn changes_since(pool: &SqlitePool, since: i64, limit: i64) -> Result<Vec<Record>> {
    let rows: Vec<(String, String, String, i64, bool, String, i64)> = sqlx::query_as(
        "SELECT kind, id, body, updated_at, deleted, device, seq FROM records WHERE seq > ? ORDER BY seq LIMIT ?",
    )
    .bind(since)
    .bind(limit)
    .fetch_all(pool)
    .await?;
    rows.into_iter()
        .map(|(kind, id, body, updated_at, deleted, device, seq)| {
            Ok(Record { change: Change { kind, id, body: serde_json::from_str(&body)?, updated_at, deleted }, device, seq })
        })
        .collect()
}
