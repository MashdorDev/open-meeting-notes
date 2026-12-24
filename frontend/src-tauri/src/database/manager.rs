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
            close_pool(&pool).await;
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
    /// result is true. If neither opens, or the copy cannot be made, both files
    /// stay as they are.
    async fn open_existing(db_path: &Path) -> Result<(Self, bool)> {
        let wal = with_suffix(db_path, "-wal");
        let has_wal = fs::metadata(&wal).is_ok_and(|m| m.len() > 0);
        if !has_wal {
            return Ok((Self::new(&db_path.to_string_lossy()).await?, false));
        }

        let trial = db_path.with_extension("sqlite.checking");
        let Err(problem) = Self::try_copy(db_path, Some(&wal), &trial).await else {
            return Ok((Self::new(&db_path.to_string_lossy()).await?, false));
        };
        log::warn!("The database and its -wal failed the check: {}", problem);
        let opens = matches!(problem, sqlx::Error::Protocol(_));
        if !opens && !is_damage(&problem) {
            return Err(problem);
        }
        if let Err(e) = Self::try_copy(db_path, None, &trial).await {
            log::error!("The main file failed the check without its -wal too: {}", e);
            if opens && (matches!(e, sqlx::Error::Protocol(_)) || is_damage(&e)) {
                return Ok((Self::new(&db_path.to_string_lossy()).await?, false));
            }
            return Err(problem);
        }

        let kept = move_wal_aside(db_path).await?;
        let kept_wal = with_suffix(&kept, "-wal");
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

    /// Open, migrate and check a copy, and remove it again. A copy that opens
    /// but has damaged pages gives `Error::Protocol`.
    async fn try_copy(db_path: &Path, wal: Option<&Path>, trial: &Path) -> Result<()> {
        remove_database_files(trial).await;
        let result = async {
            fs::copy(db_path, trial)?;
            if let Some(wal) = wal {
                fs::copy(wal, with_suffix(trial, "-wal"))?;
            }
            let db = Self::new(&trial.to_string_lossy()).await?;
            let check: Result<String> =
                sqlx::query_scalar("PRAGMA quick_check(1)").fetch_one(db.pool()).await;
            db.cleanup().await?;
            match check {
                Ok(answer) if answer == "ok" => Ok(()),
                Ok(problem) => Err(sqlx::Error::Protocol(problem)),
                Err(e) if is_damage(&e) => Err(sqlx::Error::Protocol(e.to_string())),
                Err(e) => Err(e),
            }
        }
        .await;
        remove_database_files(trial).await;
        result
    }

    /// SQLite deletes a -wal that has no main file, or an empty one, so keep it
    /// under a dated name before anything opens or replaces the main file.
    pub async fn keep_orphan_wal(db_path: &Path) -> Result<bool> {
        let size = |path: &Path| fs::metadata(path).map_or(0, |m| m.len());
        if size(db_path) > 0 || size(&with_suffix(db_path, "-wal")) == 0 {
            return Ok(false);
        }
        move_wal_aside(db_path).await?;
        Ok(true)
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
        close_pool(&self.pool).await;
        log::info!("Database connection pool closed");

        Ok(())
    }
}

/// In sqlx 0.8.6 `close()` can return while a connection is still on its way
/// back to the pool. That one then stays open, with its -wal and -shm files,
/// for as long as the pool exists. Closing again takes it. The tries are
/// limited because `close()` can also return while a connection is in use.
async fn close_pool(pool: &SqlitePool) {
    pool.close().await;
    for _ in 0..200 {
        if pool.size() == 0 {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        pool.close().await;
    }
    log::warn!("{} database connections are still open", pool.size());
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

/// Moves the -wal to a dated name, next to a copy of the main file it belongs
/// to. The -shm file is only an index of the -wal, and SQLite rebuilds it.
async fn move_wal_aside(db_path: &Path) -> std::io::Result<PathBuf> {
    let kept = unused_kept_path(db_path);
    if db_path.exists() {
        fs::copy(db_path, &kept)?;
    }
    let (wal, kept_wal) = (with_suffix(db_path, "-wal"), with_suffix(&kept, "-wal"));
    if let Err(e) = retry_while_open(|| fs::rename(&wal, &kept_wal)).await {
        let _ = fs::remove_file(&kept);
        return Err(e);
    }
    log::warn!("Kept the damaged database as {:?}", kept);
    Ok(kept)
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
    use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions};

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

    /// Which main file lies next to the -wal: its own, or an older one that
    /// was put back.
    #[derive(PartialEq)]
    enum Main {
        Own,
        Older,
        OldestSchema,
    }

    /// Gives `db_path` a main file and a -wal that holds the meeting 'm2'.
    async fn write_pair(db_path: &Path, main: Main) {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("source.sqlite");
        let source_path = source.to_string_lossy().to_string();
        write_old_database(&source).await;
        if main == Main::OldestSchema {
            fs::copy(&source, db_path).unwrap();
        }
        close(DatabaseManager::new(&source_path).await.unwrap(), &source).await;
        if main == Main::Older {
            fs::copy(&source, db_path).unwrap();
        }
        let db = DatabaseManager::new(&source_path).await.unwrap();
        sqlx::raw_sql(
            "WITH RECURSIVE n(i) AS (SELECT 100 UNION ALL SELECT i + 1 FROM n WHERE i < 400)
             INSERT INTO meetings (id, title, created_at, updated_at)
             SELECT 'later' || i, 'Garden plan', '2025-01-01', '2025-01-01' FROM n;",
        )
        .execute(db.pool())
        .await
        .unwrap();
        close(db, &source).await;
        if main == Main::Own {
            fs::copy(&source, db_path).unwrap();
        }
        let pool = SqlitePool::connect(&source_path).await.unwrap();
        sqlx::raw_sql(
            "INSERT INTO meetings (id, title, created_at, updated_at)
                 VALUES ('m2', 'Paint colours', '2025-01-02', '2025-01-02');
             CREATE TABLE extra (id TEXT);",
        )
        .execute(&pool)
        .await
        .unwrap();
        fs::copy(with_suffix(&source, "-wal"), with_suffix(db_path, "-wal")).unwrap();
        pool.close().await;
    }

    async fn meeting_ids(db: &DatabaseManager) -> Vec<String> {
        sqlx::query_scalar("SELECT id FROM meetings ORDER BY id").fetch_all(db.pool()).await.unwrap()
    }

    /// The connection lets go of its files a moment after it is closed.
    async fn close(db: DatabaseManager, db_path: &Path) {
        db.cleanup().await.unwrap();
        let wal = with_suffix(db_path, "-wal");
        let shm = with_suffix(db_path, "-shm");
        retry_while_open(|| match wal.exists() || shm.exists() {
            true => Err(std::io::ErrorKind::PermissionDenied.into()),
            false => Ok(()),
        })
        .await
        .unwrap();
    }

    /// sqlx hands a connection back in a task of its own. One that is still on
    /// its way back when the pool closes must be closed too.
    #[tokio::test]
    async fn cleanup_closes_a_connection_on_its_way_back() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("meeting_minutes.sqlite");
        let options = SqliteConnectOptions::new()
            .filename(&db_path)
            .create_if_missing(true)
            .journal_mode(SqliteJournalMode::Wal);
        let pool = SqlitePoolOptions::new()
            .after_release(|_, _| {
                Box::pin(async {
                    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
                    Ok(true)
                })
            })
            .connect_with(options)
            .await
            .unwrap();
        sqlx::query("CREATE TABLE plants (id TEXT)").execute(&pool).await.unwrap();
        tokio::task::yield_now().await;

        let db = DatabaseManager { pool };
        db.cleanup().await.unwrap();
        assert_eq!(db.pool().size(), 0);
        assert_eq!(files_in(dir.path()), ["meeting_minutes.sqlite"]);
    }

    #[tokio::test]
    async fn a_wal_that_does_not_fit_is_kept_and_the_main_file_opens() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("meeting_minutes.sqlite");
        let wal = with_suffix(&db_path, "-wal");
        let mut kept_files = Vec::new();

        // The second one opens, but its pages do not belong together. It must
        // not replace the set kept earlier that day.
        for main in [Main::OldestSchema, Main::Older] {
            write_pair(&db_path, main).await;
            let kept = unused_kept_path(&db_path);
            kept_files.push((with_suffix(&kept, "-wal"), fs::read(&wal).unwrap()));
            kept_files.push((kept, fs::read(&db_path).unwrap()));

            let (db, set_aside) = DatabaseManager::open_existing(&db_path).await.unwrap();
            assert!(set_aside);
            assert_eq!(meeting_ids(&db).await, ["m1"]);
            close(db, &db_path).await;
        }

        assert_eq!(files_in(dir.path()).len(), 5);
        for (path, bytes) in &kept_files {
            assert!(fs::read(path).unwrap() == *bytes);
        }
        let (_db, set_aside) = DatabaseManager::open_existing(&db_path).await.unwrap();
        assert!(!set_aside);
    }

    #[tokio::test]
    async fn a_pair_that_cannot_be_opened_or_copied_stays_untouched() {
        // Damaged after the first page, damaged from the start, and whole but
        // with something in the way of the copy.
        for damaged_from in [Some(4096), Some(0), None] {
            let dir = tempfile::tempdir().unwrap();
            let db_path = dir.path().join("meeting_minutes.sqlite");
            let wal = with_suffix(&db_path, "-wal");
            write_pair(&db_path, Main::Own).await;
            let mut main_bytes = fs::read(&db_path).unwrap();
            match damaged_from {
                Some(start) => main_bytes[start..].fill(0xff),
                None => fs::create_dir(db_path.with_extension("sqlite.checking")).unwrap(),
            }
            fs::write(&db_path, &main_bytes).unwrap();
            let (files, wal_bytes) = (files_in(dir.path()), fs::read(&wal).unwrap());

            assert!(DatabaseManager::open_existing(&db_path).await.is_err());

            assert_eq!(files_in(dir.path()), files);
            assert!(fs::read(&db_path).unwrap() == main_bytes);
            assert!(fs::read(&wal).unwrap() == wal_bytes);
        }
    }

    #[tokio::test]
    async fn a_wal_without_a_main_file_is_kept() {
        for empty_main_file in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let db_path = dir.path().join("meeting_minutes.sqlite");
            if empty_main_file {
                fs::write(&db_path, "").unwrap();
            }
            fs::write(with_suffix(&db_path, "-wal"), "pages").unwrap();
            let kept_wal = with_suffix(&unused_kept_path(&db_path), "-wal");

            assert!(DatabaseManager::keep_orphan_wal(&db_path).await.unwrap());
            assert!(!DatabaseManager::keep_orphan_wal(&db_path).await.unwrap());
            assert_eq!(fs::read(&kept_wal).unwrap(), b"pages");
        }
    }

    #[tokio::test]
    async fn a_good_wal_left_by_a_crash_is_read() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("meeting_minutes.sqlite");
        write_pair(&db_path, Main::Own).await;

        let (db, set_aside) = DatabaseManager::open_existing(&db_path).await.unwrap();
        assert!(!set_aside);
        assert!(meeting_ids(&db).await.ends_with(&["m1".into(), "m2".into()]));
        close(db, &db_path).await;
        assert_eq!(files_in(dir.path()), ["meeting_minutes.sqlite"]);
    }

    #[tokio::test]
    async fn a_locked_database_is_not_set_aside() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("meeting_minutes.sqlite");
        write_pair(&db_path, Main::Own).await;
        let other = SqlitePool::connect(&db_path.to_string_lossy()).await.unwrap();
        let mut lock = other.acquire().await.unwrap();
        sqlx::raw_sql("BEGIN IMMEDIATE; UPDATE meetings SET title = 'Roof';")
            .execute(&mut *lock)
            .await
            .unwrap();

        if let Ok((_, set_aside)) = DatabaseManager::open_existing(&db_path).await {
            assert!(!set_aside);
        }
        assert!(files_in(dir.path()).iter().all(|name| !name.contains("damaged")));
    }
}
