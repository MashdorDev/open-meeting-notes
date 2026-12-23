use sqlx::{migrate::MigrateDatabase, Result, Sqlite, SqlitePool, Transaction};
use std::fs;
use std::path::{Path, PathBuf};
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
        remove_database_files(&importing).await;

        log::info!("Importing database from {:?} to {:?}", legacy_path, db_path);
        let result = async {
            fs::copy(legacy_path, &importing)?;
            Self::new(&importing.to_string_lossy()).await?.cleanup().await?;
            retry_while_open(|| fs::rename(&importing, db_path)).await?;
            Ok(())
        }
        .await;

        if result.is_err() {
            remove_database_files(&importing).await;
        }
        result
    }

    /// Also returns whether the newest changes were set aside (see `open_existing`).
    pub async fn new_from_app_handle(app_handle: &tauri::AppHandle) -> Result<(Self, bool)> {
        // Resolve the app's data directory
        let app_data_dir = app_handle
            .path()
            .app_data_dir()
            .expect("failed to get app data dir");
        let db_path = app_data_dir.join("meeting_minutes.sqlite");
        log::info!("Tauri DB path: {:?}", db_path);
        Self::open_existing(&db_path).await
    }

    /// Open the database. A run that did not close cleanly leaves a -wal file,
    /// which can hold meetings the main file does not have yet. If that file
    /// does not fit the main one, merely opening and closing the two makes
    /// SQLite write it into the main file and delete it, which breaks both. So
    /// such a pair is tried on a copy first. If only the main file opens, the
    /// pair is kept under a dated name, the app runs on the main file, and the
    /// result is true. If neither opens, both files stay as they are.
    async fn open_existing(db_path: &Path) -> Result<(Self, bool)> {
        let wal = with_suffix(db_path, "-wal");
        let has_wal = fs::metadata(&wal).is_ok_and(|m| m.len() > 0);
        if !has_wal || !db_path.exists() {
            return Ok((Self::new(&db_path.to_string_lossy()).await?, false));
        }

        let trial = db_path.with_extension("sqlite.checking");
        let damage = match Self::try_copy(db_path, Some(&wal), &trial).await {
            Err(e) if is_damage(&e) => e,
            result => {
                if let Err(e) = result {
                    log::warn!("Could not check the database on a copy: {}", e);
                }
                return Ok((Self::new(&db_path.to_string_lossy()).await?, false));
            }
        };
        log::warn!("The database is damaged: {}", damage);
        if let Err(e) = Self::try_copy(db_path, None, &trial).await {
            log::error!("The main file does not open without its -wal either: {}", e);
            return Err(damage);
        }

        let kept = unused_kept_path(db_path);
        let kept_wal = with_suffix(&kept, "-wal");
        // The -shm file is only an index of the -wal, and SQLite rebuilds it.
        let moved = match fs::copy(db_path, &kept) {
            Ok(_) => retry_while_open(|| fs::rename(&wal, &kept_wal)).await,
            Err(e) => Err(e),
        };
        if let Err(e) = moved {
            log::error!("Could not set the -wal aside: {}", e);
            let _ = fs::remove_file(&kept);
            return Err(damage);
        }
        log::warn!("Kept the damaged database as {:?}", kept);

        match Self::new(&db_path.to_string_lossy()).await {
            Ok(db_manager) => Ok((db_manager, true)),
            Err(e) => {
                // Put the pair back, so the next launch starts from the same files.
                for (from, to) in [(&kept_wal, wal.as_path()), (&kept, db_path)] {
                    if let Err(e) = retry_while_open(|| fs::rename(from, to)).await {
                        log::error!("Could not put {:?} back: {}", from, e);
                    }
                }
                Err(e)
            }
        }
    }

    /// Open and migrate a copy, and remove it again. The main file on its own
    /// must also be whole: with damage of its own, losing the -wal helps nobody.
    async fn try_copy(db_path: &Path, wal: Option<&Path>, trial: &Path) -> Result<()> {
        remove_database_files(trial).await;
        let result = async {
            fs::copy(db_path, trial)?;
            if let Some(wal) = wal {
                fs::copy(wal, with_suffix(trial, "-wal"))?;
            }
            let db = Self::new(&trial.to_string_lossy()).await?;
            let check = match wal {
                Some(_) => Ok("ok".to_string()),
                None => sqlx::query_scalar("PRAGMA quick_check(1)").fetch_one(db.pool()).await,
            };
            db.cleanup().await?;
            match check? {
                problem if problem != "ok" => Err(sqlx::Error::Protocol(problem)),
                _ => Ok(()),
            }
        }
        .await;
        remove_database_files(trial).await;
        result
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

fn with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(suffix);
    name.into()
}

/// A name for today's damaged files that no earlier set has.
fn unused_kept_path(db_path: &Path) -> PathBuf {
    let today = chrono::Local::now().format(".damaged-%Y-%m-%d").to_string();
    let mut kept = with_suffix(db_path, &today);
    let mut n = 2;
    while kept.exists() || with_suffix(&kept, "-wal").exists() {
        kept = with_suffix(db_path, &format!("{}-{}", today, n));
        n += 1;
    }
    kept
}

/// SQLITE_CORRUPT or SQLITE_NOTADB, also when a migration ran into it. A
/// locked file or a failing migration is not damage.
fn is_damage(error: &sqlx::Error) -> bool {
    use sqlx::migrate::MigrateError;
    match error {
        sqlx::Error::Migrate(e) => match e.as_ref() {
            MigrateError::Execute(e) | MigrateError::ExecuteMigration(e, _) => is_damage(e),
            _ => false,
        },
        sqlx::Error::Database(e) => e
            .code()
            .and_then(|code| code.parse::<i32>().ok())
            .is_some_and(|code| matches!(code & 0xff, 11 | 26)),
        _ => false,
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

/// Removes a temporary copy of the database.
async fn remove_database_files(db_path: &Path) {
    for suffix in ["", "-wal", "-shm", "-journal"] {
        let path = with_suffix(db_path, suffix);
        match retry_while_open(|| fs::remove_file(&path)).await {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                log::warn!("Could not remove {:?}: {}", path, e)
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

    /// A restored older main file next to the -wal of the newer one, which
    /// holds the meeting 'm2'.
    async fn write_mismatched_pair(db_path: &Path) {
        let dir = tempfile::tempdir().unwrap();
        let newer = dir.path().join("newer.sqlite");
        write_old_database(&newer).await;
        fs::copy(&newer, db_path).unwrap();
        copy_open_wal(&newer, db_path).await;
    }

    /// What a crash leaves: a -wal that holds the meeting 'm2', and its main file.
    async fn write_matching_pair(db_path: &Path) {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("source.sqlite");
        write_old_database(&source).await;
        DatabaseManager::new(&source.to_string_lossy()).await.unwrap().cleanup().await.unwrap();
        fs::copy(&source, db_path).unwrap();
        copy_open_wal(&source, db_path).await;
    }

    /// Adds the meeting 'm2' to `source`, and gives `db_path` the -wal that
    /// holds it.
    async fn copy_open_wal(source: &Path, db_path: &Path) {
        let source_path = source.to_string_lossy().to_string();
        DatabaseManager::new(&source_path).await.unwrap().cleanup().await.unwrap();
        let pool = SqlitePool::connect(&source_path).await.unwrap();
        sqlx::raw_sql(
            "INSERT INTO meetings (id, title, created_at, updated_at)
                 VALUES ('m2', 'Paint colours', '2025-01-02', '2025-01-02');
             CREATE TABLE extra (id TEXT);",
        )
        .execute(&pool)
        .await
        .unwrap();
        fs::copy(with_suffix(source, "-wal"), with_suffix(db_path, "-wal")).unwrap();
        pool.close().await;
    }

    /// The connection lets go of its files a moment after it is closed.
    async fn close(db: DatabaseManager, db_path: &Path) {
        db.cleanup().await.unwrap();
        for suffix in ["-wal", "-shm"] {
            let path = with_suffix(db_path, suffix);
            retry_while_open(|| match path.exists() {
                true => Err(std::io::ErrorKind::PermissionDenied.into()),
                false => Ok(()),
            })
            .await
            .unwrap();
        }
    }

    async fn meeting_ids(db: &DatabaseManager) -> Vec<String> {
        sqlx::query_scalar("SELECT id FROM meetings ORDER BY id").fetch_all(db.pool()).await.unwrap()
    }

    #[tokio::test]
    async fn a_wal_that_does_not_fit_is_kept_and_the_main_file_opens() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("meeting_minutes.sqlite");
        let wal = with_suffix(&db_path, "-wal");
        let mut expected = vec!["meeting_minutes.sqlite".to_string()];
        let mut sets = Vec::new();

        // The second damage on the same day must not replace the first set.
        for suffix in ["", "-2"] {
            write_mismatched_pair(&db_path).await;
            let kept = unused_kept_path(&db_path);
            assert!(kept.to_string_lossy().ends_with(&format!(
                "{}{}",
                chrono::Local::now().format("sqlite.damaged-%Y-%m-%d"),
                suffix
            )));
            sets.push((kept, fs::read(&db_path).unwrap(), fs::read(&wal).unwrap()));

            let (db, set_aside) = DatabaseManager::open_existing(&db_path).await.unwrap();
            assert!(set_aside);
            assert_eq!(meeting_ids(&db).await, ["m1"]);
            close(db, &db_path).await;
        }

        for (kept, main_bytes, wal_bytes) in &sets {
            let kept_wal = with_suffix(kept, "-wal");
            assert!(fs::read(kept).unwrap() == *main_bytes);
            assert!(fs::read(&kept_wal).unwrap() == *wal_bytes);
            for path in [kept, &kept_wal] {
                expected.push(path.file_name().unwrap().to_string_lossy().to_string());
            }
        }
        expected.sort();
        assert_eq!(files_in(dir.path()), expected);

        let (db, set_aside) = DatabaseManager::open_existing(&db_path).await.unwrap();
        assert!(!set_aside);
        close(db, &db_path).await;
    }

    #[tokio::test]
    async fn a_damaged_main_file_and_its_wal_stay_untouched() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("meeting_minutes.sqlite");
        // Damaged after the first page or from the start. The last case opens
        // without its -wal, but its meetings cannot be read.
        for (fits, damaged_from) in [(true, 4096), (true, 0), (false, 4096)] {
            if fits {
                write_matching_pair(&db_path).await;
            } else {
                write_mismatched_pair(&db_path).await;
            }
            let mut main_bytes = fs::read(&db_path).unwrap();
            main_bytes[damaged_from..].fill(0xff);
            fs::write(&db_path, &main_bytes).unwrap();
            let wal = with_suffix(&db_path, "-wal");
            let wal_bytes = fs::read(&wal).unwrap();

            assert!(DatabaseManager::open_existing(&db_path).await.is_err());

            assert_eq!(files_in(dir.path()), ["meeting_minutes.sqlite", "meeting_minutes.sqlite-wal"]);
            assert!(fs::read(&db_path).unwrap() == main_bytes);
            assert!(fs::read(&wal).unwrap() == wal_bytes);
        }
    }

    #[tokio::test]
    async fn a_good_wal_left_by_a_crash_is_read() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("meeting_minutes.sqlite");
        write_matching_pair(&db_path).await;

        let (db, set_aside) = DatabaseManager::open_existing(&db_path).await.unwrap();
        assert!(!set_aside);
        assert_eq!(meeting_ids(&db).await, ["m1", "m2"]);
        close(db, &db_path).await;
        assert_eq!(files_in(dir.path()), ["meeting_minutes.sqlite"]);
    }

    #[tokio::test]
    async fn a_locked_database_is_not_set_aside() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("meeting_minutes.sqlite");
        let path = db_path.to_string_lossy().to_string();
        write_old_database(&db_path).await;
        DatabaseManager::new(&path).await.unwrap().cleanup().await.unwrap();
        let other = SqlitePool::connect(&path).await.unwrap();
        let mut lock = other.acquire().await.unwrap();
        sqlx::raw_sql(
            "PRAGMA locking_mode = EXCLUSIVE;
             UPDATE meetings SET title = 'Roof';",
        )
        .execute(&mut *lock)
        .await
        .unwrap();

        let error = DatabaseManager::open_existing(&db_path).await.err().unwrap();
        assert!(!is_damage(&error), "{error}");
        assert!(files_in(dir.path()).iter().all(|name| !name.contains("damaged")));
        drop(lock);
        other.close().await;
    }
}
