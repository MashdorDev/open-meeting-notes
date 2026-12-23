use log::{error, info};
use tauri::{AppHandle, Manager};

use super::manager::DatabaseManager;
use super::repositories::setting::SettingsRepository;
use crate::state::AppState;

/// Open the database before the window can ask for anything. A first launch
/// creates it here too: when the page created it, every call the page made at
/// load ran without a database, and nothing asked again (OMN-43).
pub async fn initialize_database_on_startup(app: &AppHandle) -> Result<(), String> {
    let is_first_launch = DatabaseManager::is_first_launch(app)
        .await
        .map_err(|e| format!("Failed to check first launch status: {}", e))?;

    if is_first_launch {
        // The app still opens without a database, and the home page says
        // that it could not load.
        if let Err(e) = create_first_database(app).await {
            error!("Failed to create the database on first launch: {}", e);
        }
        return Ok(());
    }

    let db_manager = DatabaseManager::new_from_app_handle(app)
        .await
        .map_err(|e| format!("Failed to initialize database manager: {}", e))?;

    app.manage(AppState { db_manager });
    info!("Database initialized successfully");
    Ok(())
}

async fn create_first_database(app: &AppHandle) -> Result<(), String> {
    // An old backend database in the data folder is copied in, and keeps its
    // own model settings.
    let imports_legacy = app
        .path()
        .app_data_dir()
        .map_err(|e| e.to_string())?
        .join("meeting_minutes.db")
        .is_file();

    let db_manager = DatabaseManager::new_from_app_handle(app)
        .await
        .map_err(|e| e.to_string())?;

    if !imports_legacy {
        save_default_models(&db_manager).await;
    }
    app.manage(AppState { db_manager });
    info!("First launch: database created (legacy import: {})", imports_legacy);
    Ok(())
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
