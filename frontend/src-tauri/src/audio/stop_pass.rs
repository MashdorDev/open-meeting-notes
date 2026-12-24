//! The stop pass: once a recording is saved, transcribe the whole recording
//! again in the background with Parakeet and put the new words on the lines
//! the live pass made. Lines keep their times, speaker, label and name; the
//! live text and word times are kept in `live_text` and `live_words` so they
//! can be restored. Any failure leaves the live text as it was.

use super::decoder::decode_to_whisper_format;
use super::retranscription::{
    find_audio_to_transcribe, split_long_segments, RetranscriptionGuard,
    VAD_REDEMPTION_TIME_MS,
};
use super::transcription::word_fixes::{apply as apply_word_fixes, bare, WordFix};
use super::transcription::words::{shift_words, words_from_pieces, words_to_json, TranscriptWord};
use super::vad::{get_speech_chunks, SpeechSegment};
use crate::parakeet_engine::ParakeetModel;
use anyhow::{anyhow, Result};
use log::{info, warn};
use sqlx::SqlitePool;
use std::path::{Path, PathBuf};
use tauri::{AppHandle, Emitter, Runtime};

/// Full-precision Parakeet v3, used when it is downloaded.
const FULL_PRECISION_MODEL: &str = "parakeet-tdt-0.6b-v3";
/// The int8 model preferred when full precision is not installed.
const INT8_MODEL: &str = "parakeet-tdt-0.6b-v3-int8";
/// A word further than this from every line is speech the live pass never
/// made a line for; it is dropped rather than put on an unrelated line.
const MAX_WORD_DISTANCE_SECONDS: f64 = 5.0;

/// Starts the stop pass for a saved meeting without waiting for it. Runs only
/// when the transcript provider is Parakeet, and not on a call where both the
/// mic and the call audio have lines (see `has_both_sources`). Skipped when a retranscription
/// is running; holds the retranscription guard, so a retranscription the
/// user starts meanwhile is refused.
pub fn spawn<R: Runtime>(app: AppHandle<R>, pool: SqlitePool, meeting_id: String, folder_path: String) {
    tauri::async_runtime::spawn(async move {
        match uses_parakeet(&pool).await {
            Ok(true) => {}
            Ok(false) => {
                info!("Stop pass for {meeting_id}: skipped, the transcript provider is not Parakeet");
                return;
            }
            Err(e) => {
                warn!("Stop pass for {meeting_id}: skipped, could not read the transcript provider: {e}");
                return;
            }
        }
        match has_both_sources(&pool, &meeting_id).await {
            Ok(false) => {}
            Ok(true) => {
                info!("Stop pass for {meeting_id}: skipped, the mic and call audio were transcribed separately");
                return;
            }
            Err(e) => warn!("Stop pass for {meeting_id}: could not read line sources, running anyway: {e}"),
        }
        let Ok(_guard) = RetranscriptionGuard::acquire_for_stop_pass() else {
            info!("Stop pass for {meeting_id}: skipped, a retranscription is running");
            return;
        };
        let _ = run_and_report(&app, &pool, &meeting_id, &folder_path).await;
    });
}

/// The meeting the stop pass is working on, automatic or on demand, so a
/// meeting page opened mid-pass can show it. `stop-pass-finished` clears it.
static RUNNING_MEETING: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);

#[tauri::command]
pub fn api_stop_pass_meeting() -> Option<String> {
    RUNNING_MEETING.lock().unwrap_or_else(|p| p.into_inner()).clone()
}

async fn run_and_report<R: Runtime>(
    app: &AppHandle<R>,
    pool: &SqlitePool,
    meeting_id: &str,
    folder_path: &str,
) -> Result<usize> {
    let started = std::time::Instant::now();
    *RUNNING_MEETING.lock().unwrap_or_else(|p| p.into_inner()) = Some(meeting_id.to_string());
    let fixes = super::transcription::word_fixes::load(app);
    let result = run(pool, meeting_id, Path::new(folder_path), &fixes).await;
    *RUNNING_MEETING.lock().unwrap_or_else(|p| p.into_inner()) = None;
    let _ = app.emit("stop-pass-finished", serde_json::json!({ "meeting_id": meeting_id }));
    match &result {
        Ok(0) => info!("Stop pass for {meeting_id}: no line changed"),
        Ok(lines_updated) => {
            info!(
                "Stop pass for {meeting_id}: updated {lines_updated} lines in {:.1}s",
                started.elapsed().as_secs_f64()
            );
            let _ = app.emit(
                "meeting-transcript-refined",
                serde_json::json!({ "meeting_id": meeting_id, "lines_updated": lines_updated }),
            );
        }
        Err(e) => warn!("Stop pass for {meeting_id}: kept the live text: {e}"),
    }
    result
}

/// Runs the stop pass on a saved meeting now and waits for it: for a meeting
/// the pass never reached (saved by a build without it, or skipped because a
/// retranscription was running). Running it again is safe: the first live
/// text stays in `live_text`.
#[tauri::command]
pub async fn api_improve_transcript<R: Runtime>(
    app: AppHandle<R>,
    meeting_id: String,
    state: tauri::State<'_, crate::state::AppState>,
) -> Result<usize, String> {
    let pool = state.db_manager.pool();
    let parakeet = uses_parakeet(pool)
        .await
        .map_err(|e| format!("Failed to read the transcription settings: {}", e))?;
    if !parakeet {
        return Err("Improving the transcript needs Parakeet as the transcription model".to_string());
    }
    let folder: Option<String> = sqlx::query_scalar("SELECT folder_path FROM meetings WHERE id = ?")
        .bind(&meeting_id)
        .fetch_optional(pool)
        .await
        .map_err(|e| format!("Failed to read the meeting: {}", e))?
        .flatten();
    let folder = folder.ok_or("This meeting has no recording folder")?;
    // The pass gives up whenever a recording runs, so refuse up front.
    if super::recording_commands::is_recording() {
        return Err("Stop the recording first, then improve the transcript".to_string());
    }
    let _guard = RetranscriptionGuard::acquire_for_stop_pass()
        .map_err(|_| "The transcript is already being improved or retranscribed, try again when it finishes".to_string())?;
    run_and_report(&app, pool, &meeting_id, &folder)
        .await
        .map_err(|e| format!("Could not improve the transcript: {}", e))
}

/// Whether the stop pass rewrote any line of the meeting, so its live
/// version can be restored.
#[tauri::command]
pub async fn api_meeting_has_live_text(
    meeting_id: String,
    state: tauri::State<'_, crate::state::AppState>,
) -> Result<bool, String> {
    sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM transcripts WHERE meeting_id = ? AND live_text IS NOT NULL)",
    )
    .bind(&meeting_id)
    .fetch_one(state.db_manager.pool())
    .await
    .map_err(|e| format!("Failed to read the transcript: {}", e))
}

/// Puts the live pass's text and word times back on every line the stop
/// pass rewrote, in one statement, and returns how many lines changed.
/// Refused while the stop pass or a retranscription runs. Emits
/// `meeting-transcript-refined` so an open meeting page refreshes its lines.
#[tauri::command]
pub async fn api_restore_live_text<R: Runtime>(
    app: AppHandle<R>,
    meeting_id: String,
    state: tauri::State<'_, crate::state::AppState>,
) -> Result<u64, String> {
    let _guard = RetranscriptionGuard::acquire_for_restore()?;
    let lines_updated = sqlx::query(
        "UPDATE transcripts SET transcript = live_text, words = live_words,
             live_text = NULL, live_words = NULL
         WHERE meeting_id = ? AND live_text IS NOT NULL",
    )
    .bind(&meeting_id)
    .execute(state.db_manager.pool())
    .await
    .map_err(|e| format!("Failed to restore the live text: {}", e))?
    .rows_affected();
    info!("Restored the live text of {lines_updated} lines for {meeting_id}");
    if lines_updated > 0 {
        let _ = app.emit(
            "meeting-transcript-refined",
            serde_json::json!({ "meeting_id": meeting_id, "lines_updated": lines_updated }),
        );
    }
    Ok(lines_updated)
}

/// Whether the saved transcript provider is Parakeet, read the same way
/// retranscription reads it.
async fn uses_parakeet(pool: &SqlitePool) -> Result<bool> {
    let provider: Option<String> =
        sqlx::query_scalar("SELECT provider FROM transcript_settings WHERE id = '1'")
            .fetch_optional(pool)
            .await?;
    Ok(provider.as_deref() == Some("parakeet"))
}

/// Fewer lines than this on one side are strays (a chime, a short clip on a
/// room recording), not a call.
const MIN_LINES_PER_SIDE: i64 = 5;

/// True when the meeting has at least `MIN_LINES_PER_SIDE` lines from both
/// the mic and the call audio. The
/// live pass transcribed each side on its own there, while the stop pass
/// hears the mix, where the louder side covers the other: on an 87-min call
/// (2 Dec) it took 27 min and the call side went from 6.3% to 6.5% word error
/// against Google's transcript, with full precision only 0.6 points better.
async fn has_both_sources(pool: &SqlitePool, meeting_id: &str) -> Result<bool> {
    let (mic, system): (i64, i64) = sqlx::query_as(
        "SELECT COALESCE(SUM(speaker = 'mic'), 0), COALESCE(SUM(speaker = 'system'), 0) FROM transcripts WHERE meeting_id = ?",
    )
    .bind(meeting_id)
    .fetch_one(pool)
    .await?;
    Ok(mic >= MIN_LINES_PER_SIDE && system >= MIN_LINES_PER_SIDE)
}

async fn run(pool: &SqlitePool, meeting_id: &str, folder: &Path, fixes: &[WordFix]) -> Result<usize> {
    let (audio_path, silent) = find_audio_to_transcribe(folder)?;
    // Resolved before decoding so a missing model fails early.
    let full_precision = full_precision_dir().await?;
    let int8 = match full_precision {
        Some(_) => None,
        None => Some(int8_dir().await?),
    };

    stop_if_needed().await?;
    let samples = tokio::task::spawn_blocking(move || -> Result<Vec<f32>> {
        decode_to_whisper_format(&audio_path)
    })
    .await
    .map_err(|e| anyhow!("decode task panicked: {}", e))??;

    stop_if_needed().await?;
    let segments = tokio::task::spawn_blocking(move || -> Result<Vec<SpeechSegment>> {
        let speech = get_speech_chunks(&samples, VAD_REDEMPTION_TIME_MS)
            .map_err(|e| anyhow!("VAD processing failed: {}", e))?;
        Ok(split_long_segments(&speech))
    })
    .await
    .map_err(|e| anyhow!("VAD task panicked: {}", e))??;
    stop_if_needed().await?;

    info!("Stop pass for {meeting_id}: {} speech chunks", segments.len());
    let mut model = match full_precision {
        Some(dir) => match load_model(dir, false).await {
            Ok(model) => model,
            Err(e) => {
                warn!("Stop pass for {meeting_id}: full-precision model failed, using int8: {e}");
                load_model(int8_dir().await?, true).await?
            }
        },
        None => load_model(int8.expect("int8 resolved when no full precision"), true).await?,
    };

    let mut words: Vec<TranscriptWord> = Vec::new();
    for segment in segments {
        stop_if_needed().await?;
        // Under 100 ms of audio: nothing to hear.
        if segment.samples.len() < 1600 {
            continue;
        }
        let offset = segment.start_timestamp_ms / 1000.0;
        let seconds = segment.samples.len() as f64 / 16_000.0;
        let (returned, result) = tokio::task::spawn_blocking(move || {
            let result = model.transcribe_samples(segment.samples);
            (model, result)
        })
        .await
        .map_err(|e| anyhow!("transcription task panicked: {}", e))?;
        model = returned;
        let result = result.map_err(|e| anyhow!("Parakeet transcription failed: {}", e))?;
        words.extend(shift_words(words_from_pieces(&result.tokens, &result.timestamps, seconds), offset));
    }
    drop(model);
    stop_if_needed().await?;

    if words.is_empty() {
        return Ok(0);
    }
    store(pool, meeting_id, words, fixes, &silent).await
}

/// Stops the pass when a new recording started and needs the CPU for its
/// live transcript. The user's retranscription cancel flag is not shared.
async fn stop_if_needed() -> Result<()> {
    if super::recording_commands::is_recording() {
        return Err(anyhow!("a new recording started"));
    }
    Ok(())
}

fn parakeet_engine() -> Result<std::sync::Arc<crate::parakeet_engine::ParakeetEngine>> {
    let guard = crate::parakeet_engine::commands::PARAKEET_ENGINE
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    guard.as_ref().cloned().ok_or_else(|| anyhow!("Parakeet engine not initialized"))
}

/// The full-precision v3 folder, when discovery finds every file at its
/// exact size (not while it is still downloading).
async fn full_precision_dir() -> Result<Option<PathBuf>> {
    let models = parakeet_engine()?.discover_models().await?;
    Ok(models
        .into_iter()
        .find(|m| {
            m.name == FULL_PRECISION_MODEL
                && matches!(m.status, crate::parakeet_engine::ModelStatus::Available)
        })
        .map(|m| m.path))
}

/// An installed int8 model folder, v3 first.
async fn int8_dir() -> Result<PathBuf> {
    let models = parakeet_engine()?.discover_models().await?;
    let available = |m: &&crate::parakeet_engine::ModelInfo| {
        matches!(m.status, crate::parakeet_engine::ModelStatus::Available)
            && m.quantization == crate::parakeet_engine::QuantizationType::Int8
    };
    models
        .iter()
        .filter(available)
        .find(|m| m.name == INT8_MODEL)
        .or_else(|| models.iter().find(available))
        .map(|m| m.path.clone())
        .ok_or_else(|| anyhow!("no Parakeet model installed"))
}

async fn load_model(dir: PathBuf, quantized: bool) -> Result<ParakeetModel> {
    info!(
        "Stop pass: loading {} ({})",
        dir.display(),
        if quantized { "int8" } else { "fp32" }
    );
    tokio::task::spawn_blocking(move || {
        ParakeetModel::new(&dir, quantized).map_err(|e| anyhow!("failed to load Parakeet model: {}", e))
    })
    .await
    .map_err(|e| anyhow!("model load task panicked: {}", e))?
}

/// Writes the new words onto the meeting's lines in one transaction. Lines
/// that get no words, or are partly in the `silent` times, keep their text; `live_text` and `live_words` keep
/// the first live version, so running again never loses it.
async fn store(pool: &SqlitePool, meeting_id: &str, words: Vec<TranscriptWord>, fixes: &[WordFix], silent: &[(f64, f64)]) -> Result<usize> {
    let mut tx = pool.begin().await?;
    let lines: Vec<(String, f64, f64, Option<String>, String)> = sqlx::query_as(
        "SELECT id, audio_start_time, audio_end_time, speaker, COALESCE(live_text, transcript) FROM transcripts
         WHERE meeting_id = ? AND audio_start_time IS NOT NULL AND audio_end_time IS NOT NULL
         ORDER BY audio_start_time, id",
    )
    .bind(meeting_id)
    .fetch_all(&mut *tx)
    .await?;
    let spans: Vec<Span> = lines
        .iter()
        .map(|(_, start, end, source, live)| Span {
            start: *start,
            end: *end,
            source: source.as_deref(),
            live: live.split_whitespace().map(bare).collect(),
        })
        .collect();

    let mut updated = 0;
    for ((id, start, end, ..), line_words) in lines.iter().zip(assign_words(&spans, words)) {
        if line_words.is_empty() || silent.iter().any(|(from, to)| start < to && from < end) {
            continue;
        }
        let mut text = line_words.iter().map(|w| w.text.as_str()).collect::<Vec<_>>().join(" ");
        let mut line_words = line_words;
        if let Some((fixed_text, fixed_words)) = apply_word_fixes(&text, &line_words, fixes) {
            text = fixed_text;
            line_words = fixed_words;
        }
        // live_words is keyed on live_text, not on itself: live words can be
        // NULL, and a later run must not store its own words as the live ones.
        sqlx::query(
            "UPDATE transcripts SET live_text = COALESCE(live_text, transcript),
                 live_words = CASE WHEN live_text IS NULL THEN words ELSE live_words END,
                 transcript = ?, words = ?
             WHERE id = ?",
        )
        .bind(text)
        .bind(words_to_json(&line_words))
        .bind(id)
        .execute(&mut *tx)
        .await?;
        updated += 1;
    }
    tx.commit().await?;
    Ok(updated)
}

const TOUCH_SECONDS: f64 = 0.001;
/// The live VAD's pre-speech padding (vad.rs): the most one source's lines
/// overlap without two voices.
pub(super) const VAD_PADDING_SECONDS: f64 = 0.3;

/// How far from a line boundary a word may sit and still be moved to the
/// other line by its live text. The stop pass puts the first word of a line
/// 0.1 to 0.22 s before where the live pass started that line (2026-12-01
/// call: "But", "Well", "Oh well" landed on the previous speaker's line).
const EDGE_SECONDS: f64 = 0.3;
/// How many live words at each end of a line count as its edge.
const EDGE_WORDS: usize = 3;

/// A live line's place on the recording, which source (`mic` or `system`)
/// it was heard on, and its live words for matching (`bare`).
struct Span<'a> {
    start: f64,
    end: f64,
    source: Option<&'a str>,
    live: Vec<String>,
}

impl Span<'_> {
    fn head(&self) -> &[String] {
        &self.live[..self.live.len().min(EDGE_WORDS)]
    }
    fn tail(&self) -> &[String] {
        &self.live[self.live.len().saturating_sub(EDGE_WORDS)..]
    }
}

/// Groups words by line, in the order of `spans`. Lines that overlap a line
/// from the other source, or any line by more than VAD padding, never get
/// words: the recording is mixed, so a word there cannot be given to one
/// voice. A word that starts anywhere inside
/// such a line's span is dropped. Any other word goes to the eligible line whose span holds its
/// start, else to the nearest eligible line within MAX_WORD_DISTANCE_SECONDS,
/// else it is dropped. Words keep their order. Then `fix_edges` moves words
/// that landed just across a boundary.
fn assign_words(spans: &[Span], words: Vec<TranscriptWord>) -> Vec<Vec<TranscriptWord>> {
    // Live segments capped mid-speech sit end to start, and their times are
    // rounded along two different paths, so a touching pair can disagree by a
    // float step. Less than a millisecond of overlap is not two voices at once.
    // One source's own lines overlap by up to 0.2 s of VAD pre-speech padding;
    // that is one stream, not two voices. The source column alone cannot
    // tell: a system line in the user's own voice is saved as 'mic', so a
    // longer overlap is two voices whatever the labels say.
    let overlaps = |a: &Span, b: &Span| {
        let shared = a.end.min(b.end) - a.start.max(b.start);
        let same = a.start == b.start && a.end == b.end;
        (a.source != b.source && (shared > TOUCH_SECONDS || same))
            || shared > VAD_PADDING_SECONDS
    };
    let mut eligible = vec![true; spans.len()];
    for i in 0..spans.len() {
        for j in i + 1..spans.len() {
            if overlaps(&spans[i], &spans[j]) {
                eligible[i] = false;
                eligible[j] = false;
            }
        }
    }

    let mut per_line: Vec<Vec<TranscriptWord>> = vec![Vec::new(); spans.len()];
    for word in words {
        let t = word.start;
        let in_ineligible = spans
            .iter()
            .zip(&eligible)
            .any(|(span, &ok)| !ok && span.start <= t && t <= span.end);
        if in_ineligible {
            continue;
        }
        let distance = |span: &Span| (span.start - t).max(t - span.end).max(0.0);
        let nearest = spans
            .iter()
            .enumerate()
            .filter(|(i, _)| eligible[*i])
            .map(|(i, span)| (i, distance(span)))
            .min_by(|a, b| a.1.partial_cmp(&b.1).unwrap_or(std::cmp::Ordering::Equal));
        if let Some((i, d)) = nearest {
            if d <= MAX_WORD_DISTANCE_SECONDS {
                per_line[i].push(word);
            }
        }
    }
    fix_edges(spans, &eligible, &mut per_line);
    per_line
}

/// Between two neighbouring lines, a word within EDGE_SECONDS of the
/// boundary goes to the other line when that line's live text has it at the
/// facing edge and its own line's does not. Only the words nearest the
/// boundary move, so order is kept. A line the stop pass gave no words
/// receives none: one moved word would replace its whole live text.
fn fix_edges(spans: &[Span], eligible: &[bool], per_line: &mut [Vec<TranscriptWord>]) {
    for i in 0..spans.len().saturating_sub(1) {
        let (a, b) = (&spans[i], &spans[i + 1]);
        if !eligible[i] || !eligible[i + 1] || b.start - a.end > EDGE_SECONDS {
            continue;
        }
        let (left, right) = per_line.split_at_mut(i + 1);
        let (earlier, later) = (&mut left[i], &mut right[0]);
        if earlier.is_empty() || later.is_empty() {
            continue;
        }
        let mut moved = false;
        while let Some(w) = earlier.last() {
            let text = bare(&w.text);
            if w.start < b.start - EDGE_SECONDS || !b.head().contains(&text) || a.tail().contains(&text) {
                break;
            }
            later.insert(0, earlier.pop().expect("last word exists"));
            moved = true;
        }
        if moved {
            continue;
        }
        while let Some(w) = later.first() {
            let text = bare(&w.text);
            if w.start > a.end + EDGE_SECONDS || !a.tail().contains(&text) || b.head().contains(&text) {
                break;
            }
            earlier.push(later.remove(0));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn word(text: &str, start: f64) -> TranscriptWord {
        TranscriptWord { text: text.into(), start, end: start + 0.2 }
    }

    fn span(start: f64, end: f64, source: &str) -> Span<'_> {
        Span { start, end, source: Some(source), live: Vec::new() }
    }

    fn live(start: f64, end: f64, source: &'static str, text: &str) -> Span<'static> {
        Span { start, end, source: Some(source), live: text.split_whitespace().map(bare).collect() }
    }

    fn texts(per_line: &[Vec<TranscriptWord>]) -> Vec<Vec<&str>> {
        per_line.iter().map(|w| w.iter().map(|w| w.text.as_str()).collect()).collect()
    }

    #[test]
    fn the_next_speakers_first_word_goes_back_to_their_line() {
        // 2026-12-01 call: the stop pass put "But" 0.14 s before the mic line
        // that the live pass started on it.
        let spans = [
            live(736.0, 739.95, "system", "You know, I mean I say take it out."),
            live(739.95, 743.4, "mic", "But we'll see. Do we have a brood?"),
        ];
        let words = vec![word("it", 738.37), word("out.", 738.45), word("But", 739.81), word("we'll", 740.13)];
        assert_eq!(texts(&assign_words(&spans, words)), vec![vec!["it", "out."], vec!["But", "we'll"]]);
    }

    #[test]
    fn a_line_without_stop_pass_words_keeps_its_live_text() {
        let spans = [live(736.0, 739.95, "system", "I say take it out."), live(739.95, 743.4, "mic", "But we'll see.")];
        let words = vec![word("out.", 738.45), word("But", 739.81)];
        assert_eq!(texts(&assign_words(&spans, words)), vec![vec!["out.", "But"], vec![]]);
    }

    #[test]
    fn a_last_word_just_past_the_boundary_comes_back() {
        let spans = [live(10.0, 12.0, "system", "the minister matters machine."), live(12.0, 13.0, "mic", "Mm.")];
        let words = vec![word("matters", 11.5), word("machine.", 12.1), word("Mm.", 12.5)];
        assert_eq!(texts(&assign_words(&spans, words)), vec![vec!["matters", "machine."], vec!["Mm."]]);
    }

    #[test]
    fn edge_words_stay_when_both_lines_have_them_or_they_are_far() {
        // "you" ends one line and starts the next; "think" is 0.5 s away.
        let spans = [live(0.0, 5.0, "mic", "I think you"), live(5.0, 8.0, "system", "you think so")];
        let words = vec![word("think", 4.5), word("you", 4.85), word("so", 5.5)];
        assert_eq!(texts(&assign_words(&spans, words)), vec![vec!["think", "you"], vec!["so"]]);
    }

    #[test]
    fn touching_lines_with_rounding_noise_both_get_words() {
        // Two capped live segments: the first line's end was computed as
        // start + len/16000, the second's start through whole milliseconds.
        let spans = [span(10.0, 22.000000000000004, "mic"), span(22.0, 34.0, "system")];
        let words = vec![word("one", 15.0), word("two", 25.0)];
        let per_line = assign_words(&spans, words);
        assert_eq!(per_line[0].len(), 1);
        assert_eq!(per_line[1].len(), 1);
    }

    #[test]
    fn lines_from_both_sources_that_overlap_get_no_words() {
        let spans = [span(10.0, 22.5, "mic"), span(22.0, 34.0, "system")];
        let per_line = assign_words(&spans, vec![word("one", 15.0), word("two", 25.0)]);
        assert!(per_line.iter().all(|w| w.is_empty()));
    }

    #[test]
    fn a_long_overlap_is_two_voices_even_with_one_label() {
        // A call-side line matched to the user's voice is saved as 'mic' and
        // talks over a real mic line.
        let spans = [span(100.0, 104.0, "mic"), span(101.0, 106.0, "mic")];
        let per_line = assign_words(&spans, vec![word("one", 100.5), word("two", 102.0)]);
        assert!(per_line.iter().all(|w| w.is_empty()));
    }

    #[test]
    fn one_source_overlapping_by_its_vad_padding_still_gets_words() {
        // Two system lines from a 2026-12-01 meeting: 0.1 s of pre-speech
        // padding overlap. Each kept its live text and its last word was
        // written again at the start of the next line.
        let spans = [
            span(777.99, 782.02, "system"),
            span(781.92, 793.49, "system"),
            span(793.49, 805.44, "system"),
        ];
        let words = vec![word("say", 780.0), word("Holy", 793.0), word("land.", 793.3), word("He's", 794.0)];
        assert_eq!(texts(&assign_words(&spans, words)), vec![vec!["say"], vec!["Holy", "land."], vec!["He's"]]);
    }

    #[tokio::test]
    async fn only_a_meeting_with_enough_lines_from_both_sides_counts_as_a_call() {
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        sqlx::query("CREATE TABLE transcripts (meeting_id TEXT, speaker TEXT)").execute(&pool).await.unwrap();
        let lines = [("call", "mic", 5), ("call", "system", 40), ("room", "mic", 60), ("room", "system", 4), ("old", "", 9)];
        for (meeting, speaker, count) in lines {
            for _ in 0..count {
                sqlx::query("INSERT INTO transcripts VALUES (?, ?)").bind(meeting).bind(speaker).execute(&pool).await.unwrap();
            }
        }
        assert!(has_both_sources(&pool, "call").await.unwrap());
        // A few stray call-side lines on a room recording.
        assert!(!has_both_sources(&pool, "room").await.unwrap());
        assert!(!has_both_sources(&pool, "old").await.unwrap());
        assert!(!has_both_sources(&pool, "missing").await.unwrap());
    }

    #[tokio::test]
    async fn the_live_text_stays_while_audio_is_missing() {
        let folder = tempfile::tempdir().unwrap();
        let checkpoints = folder.path().join(".checkpoints");
        std::fs::create_dir(&checkpoints).unwrap();
        let parts = serde_json::json!([{ "path": "gone/.checkpoints/audio_chunk_000.mp4", "samples": 48000 }]);
        std::fs::write(checkpoints.join("earlier_parts.json"), parts.to_string()).unwrap();
        let pool = SqlitePool::connect("sqlite::memory:").await.unwrap();

        let error = run(&pool, "meeting", folder.path(), &[]).await.unwrap_err().to_string();
        assert!(error.contains("add the missing audio or dismiss"), "{error}");
    }

    #[tokio::test]
    async fn lines_partly_in_a_dismissed_silence_keep_their_text() {
        let pool = sqlx::sqlite::SqlitePoolOptions::new().max_connections(1).connect("sqlite::memory:").await.unwrap();
        sqlx::query("CREATE TABLE transcripts (id TEXT, meeting_id TEXT, audio_start_time REAL, audio_end_time REAL, speaker TEXT, transcript TEXT, words TEXT, live_text TEXT, live_words TEXT)")
            .execute(&pool).await.unwrap();
        for (id, start, end) in [("before", 0.0, 9.0), ("partly", 9.0, 12.0), ("after", 40.0, 45.0)] {
            sqlx::query("INSERT INTO transcripts VALUES (?, 'm', ?, ?, 'mic', 'live words', NULL, NULL, NULL)")
                .bind(id).bind(start).bind(end).execute(&pool).await.unwrap();
        }
        let words = vec![word("one", 5.0), word("two", 9.2), word("three", 42.0)];
        assert_eq!(store(&pool, "m", words, &[], &[(10.0, 40.0)]).await.unwrap(), 2);
        let texts: Vec<String> = sqlx::query_scalar("SELECT transcript FROM transcripts ORDER BY audio_start_time").fetch_all(&pool).await.unwrap();
        assert_eq!(texts, ["one", "live words", "three"]);
    }
}
