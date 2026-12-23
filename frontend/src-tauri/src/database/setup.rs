use log::{error, info};
use tauri::{AppHandle, Manager};
use tauri_plugin_dialog::{DialogExt, MessageDialogButtons, MessageDialogKind};

use super::commands::open_database_folder;
use super::manager::DatabaseManager;
use super::repositories::setting::SettingsRepository;
use crate::state::AppState;

/// Open the database before the window can ask for anything. A first launch
/// creates it here too: when the page created it, every call the page made at
/// load ran without a database, and nothing asked again (OMN-43).
/// If it cannot be opened the app still starts, and says so.
pub async fn initialize_database_on_startup(app: &AppHandle) {
    if let Err(e) = open_database(app).await {
        error!("Failed to initialize database: {}", e);
        show_message(
            app,
            MessageDialogKind::Error,
            "Your meetings could not be opened",
            "The meetings database (meeting_minutes.sqlite) could not be opened. It has not \
             been deleted, but new meetings cannot be saved until it opens.\n\n\
             Close other programs that may be using it, check that the disk has free space, \
             and restart the app. If that does not help, the file may be damaged: to start with an empty list, quit the app and move \
             the files that start with meeting_minutes.sqlite out of the folder.",
        );
    }
}

async fn open_database(app: &AppHandle) -> Result<(), String> {
    let data_dir = app.path().app_data_dir().map_err(|e| e.to_string())?;
    let kept_orphan = DatabaseManager::keep_orphan_wal(&data_dir.join("meeting_minutes.sqlite"))
        .await
        .map_err(|e| format!("Failed to keep the -wal file: {}", e))?;
    if kept_orphan {
        show_set_aside_message(app);
    }

    let is_first_launch = DatabaseManager::is_first_launch(app)
        .await
        .map_err(|e| format!("Failed to check first launch status: {}", e))?;

    if is_first_launch {
        return create_first_database(app).await;
    }

    let (db_manager, set_aside) = DatabaseManager::new_from_app_handle(app)
        .await
        .map_err(|e| format!("Failed to initialize database manager: {}", e))?;

    app.manage(AppState { db_manager });
    info!("Database initialized successfully");
    if set_aside {
        show_set_aside_message(app);
    }
    Ok(())
}

fn show_set_aside_message(app: &AppHandle) {
    show_message(
        app,
        MessageDialogKind::Warning,
        "Your newest meetings may be missing",
        "The meetings database was damaged. The app opened it without its newest changes, \
         so the last meetings or edits may be missing.\n\n\
         Nothing was deleted. The damaged files are in the data folder, with names that \
         start with meeting_minutes.sqlite.damaged. Keep them: the missing meetings may \
         still be in there.",
    );
}

async fn create_first_database(app: &AppHandle) -> Result<(), String> {
    // An old backend database in the data folder is copied in, and keeps its
    // own model settings. One that cannot be read must not stop the app.
    let data_dir = app.path().app_data_dir().map_err(|e| e.to_string())?;
    let legacy_path = data_dir.join("meeting_minutes.db");
    let import = if legacy_path.is_file() {
        let db_path = data_dir.join("meeting_minutes.sqlite");
        Some(DatabaseManager::import_legacy(&legacy_path, &db_path).await)
    } else {
        None
    };
    let imports_legacy = matches!(import, Some(Ok(())));

    let (db_manager, _) = DatabaseManager::new_from_app_handle(app)
        .await
        .map_err(|e| e.to_string())?;

    if !imports_legacy {
        save_default_models(&db_manager).await;
    }
    app.manage(AppState { db_manager });
    info!("First launch: database created (legacy import: {})", imports_legacy);

    if let Some(Err(e)) = import {
        error!("Failed to import the old database: {}", e);
        show_message(
            app,
            MessageDialogKind::Warning,
            "Your old meetings could not be imported",
            "The old meetings file (meeting_minutes.db) could not be read, so the meeting \
             list starts empty. The file has not been changed.\n\n\
             To try again, quit the app, move the files that start with \
             meeting_minutes.sqlite out of the folder, and start the app.",
        );
    }
    Ok(())
}

/// Offers the folder as a button: Windows cuts long paths in a dialog short.
/// Sent from a task, so that it opens once the event loop runs and not in the
/// middle of startup.
fn show_message(app: &AppHandle, kind: MessageDialogKind, title: &'static str, text: &'static str) {
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        app.dialog()
            .message(text)
            .title(title)
            .kind(kind)
            .buttons(MessageDialogButtons::OkCancelCustom(
                "Open folder".to_string(),
                "Close".to_string(),
            ))
            .show(move |open_folder| {
                if open_folder {
                    tauri::async_runtime::spawn(open_database_folder(app));
                }
            });
    });
}

async fn save_default_models(db_manager: &DatabaseManager) {
    let pool = db_manager.pool();
    let summary_model =
        crate::summary::summary_engine::commands::get_recommended_summary_model_for_current_system()
            .unwrap_or("qwen3.5:2b");

    // The whisper model is unused for builtin-ai but required.
    if let Err(e) =
        SettingsRepository::save_model_config(pool, "builtin-ai", summary_model, "large-v3", None)
            .await
    {
        error!("Failed to set default summary model config: {}", e);
    }

    if let Err(e) = SettingsRepository::save_transcript_config(
        pool,
        "parakeet",
        crate::config::DEFAULT_PARAKEET_MODEL,
    )
    .await
    {
        error!("Failed to set default transcription model config: {}", e);
    }
}
