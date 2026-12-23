use sqlx::{migrate::MigrateDatabase, Result, Sqlite, SqlitePool, Transaction};
use std::fs;
use std::path::Path;
use tauri::Manager;

#[derive(Clone)]
pub struct DatabaseManager {
    pool: SqlitePool,
}

impl DatabaseManager {
    pub async fn new(tauri_db_path: &str) -> Result<Self> {
        if let Some(parent_dir) = Path::new(tauri_db_path).parent() {
            if !parent_dir.exists() {
                fs::create_dir_all(parent_dir).map_err(|e| sqlx::Error::Io(e))?;
            }
        }

        if !Path::new(tauri_db_path).exists() {
            log::info!("Creating database at {}", tauri_db_path);
            Sqlite::create_database(tauri_db_path).await?;
        }

        let pool = SqlitePool::connect(tauri_db_path).await?;
        if let Err(e) = Self::prepare_schema(&pool).await {
            // Windows cannot delete the file while the pool holds it open.
            pool.close().await;
            return Err(e);
        }
        Ok(DatabaseManager { pool })
    }

    async fn prepare_schema(pool: &SqlitePool) -> Result<()> {
        sqlx::migrate!("./migrations").run(pool).await?;
        ensure_transcripts_column(pool, "speaker_label", "TEXT").await?;
        ensure_transcripts_column(pool, "speaker_name", "TEXT").await?;
        ensure_transcripts_column(pool, "speaker_name_pinned", "INTEGER").await?;
        ensure_transcripts_column(pool, "words", "TEXT").await?;
        ensure_transcripts_column(pool, "live_text", "TEXT").await?;
        ensure_transcripts_column(pool, "live_words", "TEXT").await?;
        ensure_voice_samples_table(pool).await?;
        crate::sync::ensure_tables(pool).await?;
        // Meeting pages, the stop pass and the home list all filter
        // transcripts by meeting and sort by start time; without this each
        // scanned the whole table (home list 36 ms -> 2.7 ms on 4,667 lines).
        // Not a migration: a recorded version would stop older builds that
        // share this database from starting.
        sqlx::query(
            "CREATE INDEX IF NOT EXISTS idx_transcripts_meeting_start ON transcripts(meeting_id, audio_start_time)",
        )
        .execute(pool)
        .await?;

        Ok(())
    }

    /// Copy the old backend database in as the app's database. The copy gets
    /// its final name only once it opens and migrates: a broken one left under
    /// that name stopped every later launch (OMN-44). Runs only while the app
    /// has no database of its own; the old file is only read.
    pub async fn import_legacy(legacy_path: &Path, db_path: &Path) -> Result<()> {
        let importing = db_path.with_extension("sqlite.importing");
        remove_import_files(&importing).await;

        log::info!("Importing database from {:?} to {:?}", legacy_path, db_path);
        let result = async {
            fs::copy(legacy_path, &importing)?;
            Self::new(&importing.to_string_lossy()).await?.cleanup().await?;
            retry_while_open(|| fs::rename(&importing, db_path)).await?;
            Ok(())
        }
        .await;

        if result.is_err() {
            remove_import_files(&importing).await;
        }
        result
    }

    pub async fn new_from_app_handle(app_handle: &tauri::AppHandle) -> Result<Self> {
        // Resolve the app's data directory
        let app_data_dir = app_handle
            .path()
            .app_data_dir()
            .expect("failed to get app data dir");
        if !app_data_dir.exists() {
            fs::create_dir_all(&app_data_dir).map_err(|e| sqlx::Error::Io(e))?;
        }

        // Define database paths
        let tauri_db_path = app_data_dir
            .join("meeting_minutes.sqlite")
            .to_string_lossy()
            .to_string();

        // WAL file paths for defensive cleanup
        let wal_path = app_data_dir.join("meeting_minutes.sqlite-wal");
        let shm_path = app_data_dir.join("meeting_minutes.sqlite-shm");

        log::info!("Tauri DB path: {}", tauri_db_path);

        // Try to open database with defensive WAL handling
        match Self::new(&tauri_db_path).await {
            Ok(db_manager) => {
                log::info!("Database opened successfully");
                Ok(db_manager)
            }
            Err(e) => {
                // Check if error is due to corrupted WAL file
                let error_msg = e.to_string();
                if error_msg.contains("malformed") || error_msg.contains("corrupt") {
                    log::warn!("Database appears corrupted, likely due to orphaned WAL file. Attempting recovery...");
                    log::warn!("Error details: {}", error_msg);

                    // Delete potentially corrupted WAL/SHM files
                    if wal_path.exists() {
                        match fs::remove_file(&wal_path) {
                            Ok(_) => log::info!("Removed orphaned WAL file: {:?}", wal_path),
                            Err(e) => log::warn!("Failed to remove WAL file: {}", e),
                        }
                    }
                    if shm_path.exists() {
                        match fs::remove_file(&shm_path) {
                            Ok(_) => log::info!("Removed orphaned SHM file: {:?}", shm_path),
                            Err(e) => log::warn!("Failed to remove SHM file: {}", e),
                        }
                    }

                    // Retry connection without WAL files
                    log::info!("Retrying database connection after WAL cleanup...");
                    match Self::new(&tauri_db_path).await {
                        Ok(db_manager) => {
                            log::info!("Database opened successfully after WAL recovery");
                            Ok(db_manager)
                        }
                        Err(retry_err) => {
                            log::error!("Database connection failed even after WAL cleanup: {}", retry_err);
                            Err(retry_err)
                        }
                    }
                } else {
                    // Not a WAL-related error, propagate original error
                    log::error!("Database connection failed: {}", error_msg);
                    Err(e)
                }
            }
        }
    }

    /// Check if this is the first launch (sqlite database doesn't exist yet)
    pub async fn is_first_launch(app_handle: &tauri::AppHandle) -> Result<bool> {
        let app_data_dir = app_handle
            .path()
            .app_data_dir()
            .expect("failed to get app data dir");

        let tauri_db_path = app_data_dir.join("meeting_minutes.sqlite");

        Ok(!tauri_db_path.exists())
    }

    pub fn pool(&self) -> &SqlitePool {
        &self.pool
    }

    pub async fn with_transaction<T, F, Fut>(&self, f: F) -> Result<T>
    where
        F: FnOnce(&mut Transaction<'_, Sqlite>) -> Fut,
        Fut: std::future::Future<Output = Result<T>>,
    {
        let mut tx = self.pool.begin().await?;
        let result = f(&mut tx).await;

        match result {
            Ok(val) => {
                tx.commit().await?;
                Ok(val)
            }
            Err(err) => {
                tx.rollback().await?;
                Err(err)
            }
        }
    }

    /// Cleanup database connection and checkpoint WAL
    /// This should be called on application shutdown to ensure:
    /// - All WAL changes are written to the main database file
    /// - The .wal and .shm files are deleted
    /// - Connection pool is gracefully closed
    pub async fn cleanup(&self) -> Result<()> {
        log::info!("Starting database cleanup...");

        // Force checkpoint of WAL to main database file and remove WAL file
        // TRUNCATE mode: checkpoints all pages AND deletes the WAL file
        match sqlx::query("PRAGMA wal_checkpoint(TRUNCATE)")
            .execute(&self.pool)
            .await
        {
            Ok(_) => log::info!("WAL checkpoint completed successfully"),
            Err(e) => log::warn!("WAL checkpoint failed (non-fatal): {}", e),
        }

        // Close the connection pool gracefully
        self.pool.close().await;
        log::info!("Database connection pool closed");

        Ok(())
    }
}

/// A closed connection lets go of its file a moment later, and until then
/// Windows refuses to rename or delete it. Tries for up to two seconds.
async fn retry_while_open(action: impl Fn() -> std::io::Result<()>) -> std::io::Result<()> {
    for _ in 0..40 {
        match action() {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                tokio::time::sleep(std::time::Duration::from_millis(50)).await
            }
            result => return result,
        }
    }
    action()
}

/// Removes the unfinished copy of an import.
async fn remove_import_files(importing: &Path) {
    for suffix in ["", "-wal", "-shm", "-journal"] {
        let path = format!("{}{}", importing.to_string_lossy(), suffix);
        match retry_while_open(|| fs::remove_file(&path)).await {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                log::warn!("Could not remove {}: {}", path, e)
            }
            _ => {}
        }
    }
}

/// Adds a nullable column to `transcripts`: `speaker_label` (which voice on
/// the other side spoke a line), `speaker_name` (the name Dor gave that line
/// or voice, kept apart from the automatic label so the two can be compared)
/// and `speaker_name_pinned` (1 when the name was given to that line alone,
/// so naming the whole voice leaves it), `words` (JSON word times for
/// read-along), `live_text` (the live pass's text of a line the stop pass
/// rewrote, so it can be restored) and `live_words` (the live word times of
/// that line, NULL when the live pass had none). Added here rather than as
/// migrations: an applied migration that a build does not know makes that
/// build refuse to open the database. Only ever called with literals.
async fn ensure_transcripts_column(pool: &SqlitePool, column: &str, sql_type: &str) -> Result<()> {
    let exists: bool = sqlx::query_scalar(
        "SELECT COUNT(*) > 0 FROM pragma_table_info('transcripts') WHERE name = ?",
    )
    .bind(column)
    .fetch_one(pool)
    .await?;
    if !exists {
        sqlx::query(&format!("ALTER TABLE transcripts ADD COLUMN {} {}", column, sql_type))
            .execute(pool)
            .await?;
    }
    Ok(())
}

/// The voice behind each named speaker, one row per meeting and label: what
/// voice profiles are built from. Created here, not as a migration, for the
/// reason given at ensure_transcripts_column.
pub(crate) async fn ensure_voice_samples_table(pool: &SqlitePool) -> Result<()> {
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS voice_samples (
            meeting_id TEXT NOT NULL,
            speaker_label TEXT NOT NULL,
            name TEXT NOT NULL,
            segments INTEGER NOT NULL,
            embedding TEXT NOT NULL,
            PRIMARY KEY (meeting_id, speaker_label)
        )",
    )
    .execute(pool)
    .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn files_in(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(dir)
            .unwrap()
            .map(|f| f.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        names
    }

    async fn assert_import_fails_cleanly(old_file: &[u8]) {
        let dir = tempfile::tempdir().unwrap();
        let legacy = dir.path().join("meeting_minutes.db");
        let db_path = dir.path().join("meeting_minutes.sqlite");
        fs::write(&legacy, old_file).unwrap();

        assert!(DatabaseManager::import_legacy(&legacy, &db_path).await.is_err());

        assert_eq!(files_in(dir.path()), ["meeting_minutes.db"]);
        assert!(fs::read(&legacy).unwrap() == old_file);

        // This launch and the next one both open.
        for _ in 0..2 {
            let db = DatabaseManager::new(&db_path.to_string_lossy()).await.unwrap();
            db.cleanup().await.unwrap();
        }
    }

    /// An old database with one meeting in it.
    async fn write_old_database(path: &Path) {
        let path = path.to_string_lossy().to_string();
        Sqlite::create_database(&path).await.unwrap();
        let pool = SqlitePool::connect(&path).await.unwrap();
        sqlx::raw_sql(
            "CREATE TABLE meetings (id TEXT PRIMARY KEY, title TEXT NOT NULL,
                 created_at TEXT NOT NULL, updated_at TEXT NOT NULL);
             INSERT INTO meetings VALUES ('m1', 'Garden plan', '2025-01-01', '2025-01-01');",
        )
        .execute(&pool)
        .await
        .unwrap();
        pool.close().await;
    }

    #[tokio::test]
    async fn an_old_file_that_is_not_a_database_leaves_nothing_behind() {
        assert_import_fails_cleanly(&b"not a database ".repeat(1000)).await;
    }

    #[tokio::test]
    async fn an_old_database_cut_short_leaves_nothing_behind() {
        let dir = tempfile::tempdir().unwrap();
        let whole = dir.path().join("whole.db");
        write_old_database(&whole).await;
        assert_import_fails_cleanly(&fs::read(&whole).unwrap()[..5000]).await;
    }

    #[tokio::test]
    async fn a_valid_old_database_is_imported_and_kept() {
        let dir = tempfile::tempdir().unwrap();
        let legacy = dir.path().join("meeting_minutes.db");
        let db_path = dir.path().join("meeting_minutes.sqlite");
        write_old_database(&legacy).await;
        let before = fs::read(&legacy).unwrap();
        // What a launch stopped halfway through an import leaves.
        fs::write(dir.path().join("meeting_minutes.sqlite.importing"), "half").unwrap();

        DatabaseManager::import_legacy(&legacy, &db_path).await.unwrap();
        assert_eq!(files_in(dir.path()), ["meeting_minutes.db", "meeting_minutes.sqlite"]);

        let db = DatabaseManager::new(&db_path.to_string_lossy()).await.unwrap();
        let title: String =
            sqlx::query_scalar("SELECT title FROM meetings").fetch_one(db.pool()).await.unwrap();
        assert_eq!(title, "Garden plan");
        db.cleanup().await.unwrap();
        assert!(fs::read(&legacy).unwrap() == before);
    }
}
