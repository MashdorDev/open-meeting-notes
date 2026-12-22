// Import meeting transcripts recorded by Spark (Readdle) through its `spark` CLI.
//
// Spark gives text only: a summary, notes and a transcript whose lines start
// with an offset (`MM:SS` or `HH:MM:SS`) and carry no speaker labels. Each
// Spark meeting becomes a meeting whose id is derived from the Spark id, so a
// second import of the same meeting opens the first one instead of copying it,
// and two devices that import it end up with one meeting after sync.

use std::collections::HashSet;

use anyhow::{anyhow, Context, Result};
use chrono::{DateTime, Duration, Utc};
use log::{info, warn};
use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Manager, Runtime};

use crate::audio::audio_processing::create_meeting_folder;
use crate::audio::common::{create_transcript_segments, write_transcripts_json};
use crate::audio::import::create_meeting_with_transcripts;
use crate::audio::recording_preferences::get_default_recordings_folder;
use crate::database::repositories::summary::SummaryProcessesRepository;
use crate::database::repositories::transcript_chunk::TranscriptChunksRepository;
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

#[derive(Debug, Deserialize)]
struct SparkMeeting {
    title: String,
    date: DateTime<Utc>,
    end_date: Option<DateTime<Utc>>,
    #[serde(default)]
    participants: Vec<SparkParticipant>,
    #[serde(default)]
    summary: String,
    #[serde(default)]
    notes: String,
    #[serde(default)]
    transcript: String,
}

#[derive(Debug, Deserialize, Serialize)]
struct SparkParticipant {
    name: Option<String>,
    email: Option<String>,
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

#[derive(Debug, Serialize)]
pub struct SparkImportResult {
    pub meeting_id: String,
    pub segments_count: usize,
    pub already_imported: bool,
    /// False when Spark had a summary and it could not be saved.
    pub summary_saved: bool,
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

/// Parses an offset like `05:07` or `01:28:20` into seconds.
fn parse_offset(token: &str) -> Option<f64> {
    let parts: Vec<&str> = token.split(':').collect();
    if !(2..=3).contains(&parts.len()) || parts[1..].iter().any(|p| p.len() != 2) {
        return None;
    }
    let mut seconds = 0u64;
    for part in parts {
        seconds = seconds * 60 + part.parse::<u64>().ok()?;
    }
    Some(seconds as f64)
}

/// Splits Spark's transcript into (text, start_ms, end_ms). A line without an
/// offset continues the line before it; each segment ends where the next one
/// starts, and the last one at the meeting's end.
fn parse_transcript(transcript: &str, duration_seconds: f64) -> Vec<(String, f64, f64)> {
    let mut lines: Vec<(f64, String)> = Vec::new();
    for line in transcript.lines().map(str::trim).filter(|l| !l.is_empty()) {
        let offset = line
            .split_once(' ')
            .and_then(|(token, rest)| parse_offset(token).map(|s| (s, rest.trim())));
        match (offset, lines.last_mut()) {
            (Some((start, text)), _) => lines.push((start, text.to_string())),
            (None, Some((_, text))) => {
                text.push(' ');
                text.push_str(line);
            }
            (None, None) => lines.push((0.0, line.to_string())),
        }
    }
    lines.retain(|(_, text)| !text.is_empty());

    let mut segments = Vec::with_capacity(lines.len());
    for (i, (start, text)) in lines.iter().enumerate() {
        let end = lines
            .get(i + 1)
            .map(|(next, _)| *next)
            .unwrap_or(duration_seconds)
            .max(*start);
        segments.push((text.clone(), start * 1000.0, end * 1000.0));
    }
    segments
}

/// Spark's summary with the participants and notes the meeting page has no other place for.
fn summary_markdown(meeting: &SparkMeeting) -> String {
    let mut markdown = meeting.summary.trim().to_string();
    let names: Vec<&str> = meeting
        .participants
        .iter()
        .filter_map(|p| p.name.as_deref().or(p.email.as_deref()))
        .filter(|n| !n.trim().is_empty())
        .collect();
    if !names.is_empty() {
        markdown.push_str(&format!("\n\n### Participants\n\n{}", names.join(", ")));
    }
    if !meeting.notes.trim().is_empty() {
        markdown.push_str(&format!("\n\n### Notes\n\n{}", meeting.notes.trim()));
    }
    markdown.trim().to_string()
}

fn write_metadata(
    folder: &std::path::Path,
    meeting_id: &str,
    spark_id: i64,
    meeting: &SparkMeeting,
    duration_seconds: f64,
) -> Result<()> {
    let json = serde_json::json!({
        "version": "1.0",
        "meeting_id": meeting_id,
        "meeting_name": meeting.title,
        "created_at": meeting.date.to_rfc3339(),
        "completed_at": meeting.end_date.unwrap_or(meeting.date).to_rfc3339(),
        "duration_seconds": duration_seconds,
        "transcript_file": "transcripts.json",
        "status": "completed",
        "source": "spark",
        "spark_id": spark_id,
        "participants": meeting.participants,
    });
    let temp_path = folder.join(".metadata.json.tmp");
    std::fs::write(&temp_path, serde_json::to_string_pretty(&json)?)?;
    std::fs::rename(&temp_path, folder.join("metadata.json"))?;
    Ok(())
}

async fn import_meeting<R: Runtime>(app: &AppHandle<R>, spark_id: i64) -> Result<SparkImportResult> {
    let state = app
        .try_state::<AppState>()
        .ok_or_else(|| anyhow!("App state not available"))?;
    let pool = state.db_manager.pool();
    let meeting_id = meeting_id_for(spark_id);

    // Another device may have imported and edited this meeting. Without its copy
    // here, the next push would replace those edits with Spark's version.
    crate::sync::sync_if_set(app)
        .await
        .map_err(|_| anyhow!("Could not sync first, so nothing was imported. Check the Sync tab in Settings, then try again."))?;

    let existing: Option<(bool,)> = sqlx::query_as(
        "SELECT id IN (SELECT meeting_id FROM sync_trash) FROM meetings WHERE id = ?",
    )
    .bind(&meeting_id)
    .fetch_optional(pool)
    .await?;
    match existing {
        Some((true,)) => {
            return Err(anyhow!(
                "This meeting was deleted on another device. Restore it in Settings, on the Sync tab."
            ))
        }
        Some((false,)) => {
            return Ok(SparkImportResult { meeting_id, segments_count: 0, already_imported: true, summary_saved: true })
        }
        None => {}
    }

    let id_arg = spark_id.to_string();
    let meeting: SparkMeeting =
        serde_json::from_value(run_spark(&["meeting", "--transcript", "--notes", &id_arg]).await?)
            .context("Unexpected meeting format from spark")?;

    let duration_seconds = meeting
        .end_date
        .map(|end| (end - meeting.date).num_milliseconds() as f64 / 1000.0)
        .unwrap_or(0.0)
        .max(0.0);
    let parsed = parse_transcript(&meeting.transcript, duration_seconds);
    if parsed.is_empty() {
        return Err(anyhow!("This Spark meeting has no transcript"));
    }

    let mut segments = create_transcript_segments(&parsed);
    for (n, segment) in segments.iter_mut().enumerate() {
        // Same ids on every device, so sync merges the lines instead of doubling them.
        segment.id = format!("transcript-spark-{spark_id}-{n}");
        let offset_ms = (segment.audio_start_time.unwrap_or(0.0) * 1000.0) as i64;
        segment.timestamp = (meeting.date + Duration::milliseconds(offset_ms)).to_rfc3339();
    }
    let fixes = crate::audio::transcription::word_fixes::load(app);
    crate::audio::transcription::word_fixes::apply_to_segments(&mut segments, &fixes);

    // The Spark id keeps two same-named meetings imported in one minute apart.
    // 80 characters keep a Hebrew title under the 255-byte limit on folder names.
    let short_title: String = meeting.title.chars().take(80).collect();
    let folder_name = format!("{} spark-{spark_id}", short_title.trim());
    let folder = create_meeting_folder(&get_default_recordings_folder(), &folder_name, false)?;
    if let Err(e) = create_meeting_with_transcripts(
        pool,
        &meeting_id,
        meeting.date,
        &meeting.title,
        &segments,
        folder.to_string_lossy().to_string(),
    )
    .await
    {
        let _ = std::fs::remove_dir_all(&folder);
        return Err(e);
    }

    if let Err(e) = write_transcripts_json(&folder, &segments) {
        warn!("Failed to write transcripts.json for {meeting_id}: {e}");
    }
    if let Err(e) = write_metadata(&folder, &meeting_id, spark_id, &meeting, duration_seconds) {
        warn!("Failed to write metadata.json for {meeting_id}: {e}");
    }

    let mut summary_saved = true;
    let summary = summary_markdown(&meeting);
    if !summary.is_empty() {
        let started_at = Utc::now();
        let transcript_text = segments.iter().map(|s| s.text.as_str()).collect::<Vec<_>>().join("\n");
        let saved = async {
            // The summary page only reads a summary that has a transcript_chunks row.
            TranscriptChunksRepository::save_transcript_data(pool, &meeting_id, &transcript_text, "spark", "spark", 0, 0)
                .await?;
            SummaryProcessesRepository::create_or_reset_process(pool, &meeting_id, started_at).await?;
            SummaryProcessesRepository::update_process_completed(
                pool,
                &meeting_id,
                started_at,
                serde_json::json!({ "markdown": summary }),
                0,
                0.0,
            )
            .await
        }
        .await;
        summary_saved = matches!(saved, Ok(true));
        match saved {
            Ok(true) => {}
            Ok(false) => warn!("Imported {meeting_id} without Spark's summary: the summary row was not pending"),
            Err(e) => warn!("Imported {meeting_id} without Spark's summary: {e}"),
        }
    }

    info!("Imported Spark meeting {spark_id} as {meeting_id} with {} segments", segments.len());
    Ok(SparkImportResult { meeting_id, segments_count: segments.len(), already_imported: false, summary_saved })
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

#[tauri::command]
pub async fn import_spark_meeting<R: Runtime>(
    app: AppHandle<R>,
    spark_id: i64,
) -> Result<SparkImportResult, String> {
    import_meeting(&app, spark_id).await.map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_offsets_past_an_hour_and_joins_wrapped_lines() {
        let transcript = "00:00 Hello there.\n\n00:07 Second line\nthat wrapped.\n\n59:58 Near the hour.\n\n01:00:03 Past it.";
        let segments = parse_transcript(transcript, 3610.0);
        assert_eq!(segments.len(), 4);
        assert_eq!(segments[0], ("Hello there.".to_string(), 0.0, 7000.0));
        assert_eq!(segments[1].0, "Second line that wrapped.");
        assert_eq!(segments[2].2, 3_603_000.0);
        assert_eq!(segments[3], ("Past it.".to_string(), 3_603_000.0, 3_610_000.0));
    }

    #[test]
    fn last_segment_never_ends_before_it_starts() {
        let segments = parse_transcript("00:10 Only line", 0.0);
        assert_eq!(segments, vec![("Only line".to_string(), 10_000.0, 10_000.0)]);
    }

    #[test]
    fn rejects_text_that_only_looks_like_a_time() {
        assert_eq!(parse_offset("5:7"), None);
        assert_eq!(parse_offset("1:2:3:4"), None);
        assert_eq!(parse_offset("ab:cd"), None);
        assert_eq!(parse_offset("10:05"), Some(605.0));
    }
}
