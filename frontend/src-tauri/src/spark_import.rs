// Import meeting transcripts recorded by Spark (Readdle) through its `spark` CLI.
//
// Spark gives text only: a summary, notes and a transcript whose lines start
// with an offset (`MM:SS` or `HH:MM:SS`) and carry no speaker labels. Each
// Spark meeting becomes a meeting whose id is derived from the Spark id, so a
// second import of the same meeting opens the first one instead of copying it,
// and two devices that import it end up with one meeting after sync.

use std::collections::HashSet;

use anyhow::{anyhow, Context, Result};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Manager, Runtime};

use crate::state::AppState;

const PAGE_SIZE: u32 = 20;

#[derive(Debug, Deserialize)]
struct SparkMeetingList {
    meetings: Vec<SparkMeetingRow>,
    page: SparkPage,
}

#[derive(Debug, Deserialize)]
struct SparkMeetingRow {
    id: i64,
    title: String,
    date: DateTime<Utc>,
    duration_seconds: f64,
}

#[derive(Debug, Deserialize)]
struct SparkPage {
    page: u32,
    total_pages: u32,
    total_count: u32,
}

#[derive(Debug, Serialize)]
pub struct SparkMeetingSummary {
    pub id: i64,
    pub title: String,
    pub date: DateTime<Utc>,
    pub duration_seconds: f64,
    /// Our meeting id when this Spark meeting was imported before.
    pub meeting_id: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct SparkMeetingPage {
    pub meetings: Vec<SparkMeetingSummary>,
    pub page: u32,
    pub total_pages: u32,
    pub total_count: u32,
}

// Sync names a meeting's folder on other devices from the first 8 characters
// after "meeting-", so the Spark id goes first.
fn meeting_id_for(spark_id: i64) -> String {
    format!("meeting-{spark_id}-spark")
}

/// An app opened from the Dock gets launchd's PATH, which leaves out where
/// command line tools are usually installed, so ask the user's login shell.
/// Only a hit is kept: Spark's CLI may be turned on while the app is open.
#[cfg(target_os = "macos")]
fn spark_program() -> std::ffi::OsString {
    static PROGRAM: std::sync::OnceLock<std::ffi::OsString> = std::sync::OnceLock::new();
    if let Some(path) = PROGRAM.get() {
        return path.clone();
    }
    let shell = std::env::var("SHELL").unwrap_or_else(|_| "/bin/zsh".to_string());
    let found = std::process::Command::new(shell)
        .args(["-lc", "command -v spark"])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .filter(|path| !path.is_empty());
    match found {
        Some(path) => PROGRAM.get_or_init(|| path.into()).clone(),
        None => "spark".into(),
    }
}

#[cfg(not(target_os = "macos"))]
fn spark_program() -> std::ffi::OsString {
    "spark".into()
}

async fn run_spark(args: &[&str]) -> Result<serde_json::Value> {
    let mut command = tokio::process::Command::new(spark_program());
    command.args(args).arg("--json").kill_on_drop(true);
    #[cfg(target_os = "windows")]
    {
        const CREATE_NO_WINDOW: u32 = 0x08000000;
        command.creation_flags(CREATE_NO_WINDOW);
    }
    let output = command.output().await.map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            anyhow!("Spark's command line tool was not found. Install Spark Desktop and turn on its CLI in Spark's settings.")
        } else {
            anyhow!("Could not run spark: {e}")
        }
    })?;

    // Failures print {"error": {"message": "..."}} on stdout and exit non-zero.
    let value: serde_json::Value = serde_json::from_slice(&output.stdout).with_context(|| {
        format!(
            "spark returned no JSON (exit {:?}): {}",
            output.status.code(),
            String::from_utf8_lossy(&output.stderr).trim()
        )
    })?;
    if let Some(message) = value.pointer("/error/message").and_then(|m| m.as_str()) {
        return Err(anyhow!("Spark: {message}"));
    }
    if !output.status.success() {
        return Err(anyhow!("spark exited with {:?}", output.status.code()));
    }
    Ok(value)
}

#[tauri::command]
pub async fn list_spark_meetings<R: Runtime>(
    app: AppHandle<R>,
    page: Option<u32>,
) -> Result<SparkMeetingPage, String> {
    let page_arg = page.unwrap_or(1).max(1).to_string();
    let page_size = PAGE_SIZE.to_string();
    let list: SparkMeetingList = run_spark(&["meetings", "--page", &page_arg, "--page-size", &page_size])
        .await
        .and_then(|v| serde_json::from_value(v).context("Unexpected meeting list format from spark"))
        .map_err(|e| e.to_string())?;

    let state = app.try_state::<AppState>().ok_or("App state not available")?;
    let imported: HashSet<String> =
        sqlx::query_scalar::<_, String>(
            "SELECT id FROM meetings WHERE id LIKE 'meeting-%-spark' AND id NOT IN (SELECT meeting_id FROM sync_trash)",
        )
            .fetch_all(state.db_manager.pool())
            .await
            .map_err(|e| e.to_string())?
            .into_iter()
            .collect();

    Ok(SparkMeetingPage {
        meetings: list
            .meetings
            .into_iter()
            .map(|m| {
                let id = meeting_id_for(m.id);
                SparkMeetingSummary {
                    meeting_id: imported.contains(&id).then_some(id),
                    id: m.id,
                    title: m.title,
                    date: m.date,
                    duration_seconds: m.duration_seconds,
                }
            })
            .collect(),
        page: list.page.page,
        total_pages: list.page.total_pages,
        total_count: list.page.total_count,
    })
}
