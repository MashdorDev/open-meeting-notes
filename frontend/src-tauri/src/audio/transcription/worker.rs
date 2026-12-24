// audio/transcription/worker.rs
//
// Parallel transcription worker pool and chunk processing logic.

use super::engine::TranscriptionEngine;
use super::provider::TranscriptionError;
use crate::audio::{AudioChunk, RecordingDeviceType};
use log::{debug, error, info, warn};
use serde::{Deserialize, Serialize};
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tauri::{AppHandle, Emitter, Runtime};

// Sequence counter for transcript updates
static SEQUENCE_COUNTER: AtomicU64 = AtomicU64::new(0);

// Speech detection flag - reset per recording session
static SPEECH_DETECTED_EMITTED: AtomicBool = AtomicBool::new(false);

/// Reset the speech detected flag for a new recording session
pub fn reset_speech_detected_flag() {
    SPEECH_DETECTED_EMITTED.store(false, Ordering::SeqCst);
}

/// Returns true if the transcript text is non-trivial and should be emitted.
/// Filters empty/whitespace-only text; no confidence gating is applied.
fn should_emit_transcript(text: &str) -> bool {
    !text.trim().is_empty()
}

fn should_log_transcript_snippet(accepted_count: u64) -> bool {
    accepted_count <= 5 || accepted_count % 25 == 0
}

#[derive(Default)]
struct WorkerLogStats {
    queued: u64,
    completed: u64,
    emitted: u64,
    empty: u64,
    too_short: u64,
    failed: u64,
    model_not_loaded_failures: u64,
    engine_failures: u64,
    unsupported_language_failures: u64,
    speech_detected_emit_failures: u64,
    transcript_update_emit_failures: u64,
    max_queue_depth: u64,
    total_processing_duration: Duration,
    confidence_total: f64,
    confidence_count: u64,
}

enum WorkerFailureCategory {
    ModelNotLoaded,
    EngineFailed,
    UnsupportedLanguage,
    SpeechDetectedEmit,
    TranscriptUpdateEmit,
}

impl WorkerLogStats {
    fn record_failure(&mut self, category: WorkerFailureCategory) {
        self.failed += 1;
        match category {
            WorkerFailureCategory::ModelNotLoaded => self.model_not_loaded_failures += 1,
            WorkerFailureCategory::EngineFailed => self.engine_failures += 1,
            WorkerFailureCategory::UnsupportedLanguage => self.unsupported_language_failures += 1,
            WorkerFailureCategory::SpeechDetectedEmit => self.speech_detected_emit_failures += 1,
            WorkerFailureCategory::TranscriptUpdateEmit => {
                self.transcript_update_emit_failures += 1
            }
        }
    }

    fn snapshot_and_reset(&mut self) -> Self {
        std::mem::take(self)
    }
}

fn emit_worker_log_snapshot(stats: WorkerLogStats, final_summary: bool) {
    let confidence_average = if stats.confidence_count == 0 {
        0.0
    } else {
        stats.confidence_total / stats.confidence_count as f64
    };

    if final_summary {
        info!(
            "transcription worker final summary queued={} completed={} emitted={} empty={} too_short={} failed={} model_not_loaded_failures={} engine_failures={} unsupported_language_failures={} speech_detected_emit_failures={} transcript_update_emit_failures={} max_queue_depth={} processing_ms={} confidence_average={:.2} confidence_count={}",
            stats.queued,
            stats.completed,
            stats.emitted,
            stats.empty,
            stats.too_short,
            stats.failed,
            stats.model_not_loaded_failures,
            stats.engine_failures,
            stats.unsupported_language_failures,
            stats.speech_detected_emit_failures,
            stats.transcript_update_emit_failures,
            stats.max_queue_depth,
            stats.total_processing_duration.as_millis(),
            confidence_average,
            stats.confidence_count
        );
        if stats.failed > 0 {
            warn!(
                "transcription worker final failures={} model_not_loaded_failures={} engine_failures={} unsupported_language_failures={} speech_detected_emit_failures={} transcript_update_emit_failures={} queued={} completed={}",
                stats.failed,
                stats.model_not_loaded_failures,
                stats.engine_failures,
                stats.unsupported_language_failures,
                stats.speech_detected_emit_failures,
                stats.transcript_update_emit_failures,
                stats.queued,
                stats.completed
            );
        }
    } else if stats.failed > 0 {
        warn!(
            "transcription worker summary queued={} completed={} emitted={} empty={} too_short={} failed={} model_not_loaded_failures={} engine_failures={} unsupported_language_failures={} speech_detected_emit_failures={} transcript_update_emit_failures={} max_queue_depth={} processing_ms={} confidence_average={:.2} confidence_count={}",
            stats.queued,
            stats.completed,
            stats.emitted,
            stats.empty,
            stats.too_short,
            stats.failed,
            stats.model_not_loaded_failures,
            stats.engine_failures,
            stats.unsupported_language_failures,
            stats.speech_detected_emit_failures,
            stats.transcript_update_emit_failures,
            stats.max_queue_depth,
            stats.total_processing_duration.as_millis(),
            confidence_average,
            stats.confidence_count
        );
    } else {
        debug!(
            "transcription worker summary queued={} completed={} emitted={} empty={} too_short={} failed={} model_not_loaded_failures={} engine_failures={} unsupported_language_failures={} speech_detected_emit_failures={} transcript_update_emit_failures={} max_queue_depth={} processing_ms={} confidence_average={:.2} confidence_count={}",
            stats.queued,
            stats.completed,
            stats.emitted,
            stats.empty,
            stats.too_short,
            stats.failed,
            stats.model_not_loaded_failures,
            stats.engine_failures,
            stats.unsupported_language_failures,
            stats.speech_detected_emit_failures,
            stats.transcript_update_emit_failures,
            stats.max_queue_depth,
            stats.total_processing_duration.as_millis(),
            confidence_average,
            stats.confidence_count
        );
    }
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct TranscriptUpdate {
    pub text: String,
    pub timestamp: String, // Wall-clock time for reference (e.g., "14:30:05")
    pub source: String,
    pub sequence_id: u64,
    pub chunk_start_time: f64, // Legacy field, kept for compatibility
    pub is_partial: bool,
    pub confidence: f32,
    // NEW: Recording-relative timestamps for playback sync
    pub audio_start_time: f64, // Seconds from recording start (e.g., 125.3)
    pub audio_end_time: f64,   // Seconds from recording start (e.g., 128.6)
    pub duration: f64,          // Segment duration in seconds (e.g., 3.3)
    /// Which voice on the other side spoke ("Speaker 2"); None for the
    /// mic and before the diarization model is ready.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub speaker_label: Option<String>,
    /// When each word was said, for read-along; empty when the engine gave no times.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub words: Vec<crate::audio::transcription::words::TranscriptWord>,
}

/// The speaker model's sample rate; segments at any other rate are not split.
const DIARIZATION_SAMPLE_RATE: u32 = 16_000;

/// Cut a chunk at ascending sample offsets into pieces with their own start
/// times. No offsets gives back the chunk itself.
fn split_at_samples(chunk: AudioChunk, cuts: &[usize]) -> Vec<AudioChunk> {
    if cuts.is_empty() {
        return vec![chunk];
    }
    let bounds: Vec<usize> = std::iter::once(0)
        .chain(cuts.iter().copied().filter(|&c| c > 0 && c < chunk.data.len()))
        .chain(std::iter::once(chunk.data.len()))
        .collect();
    bounds
        .windows(2)
        .map(|w| AudioChunk {
            data: chunk.data[w[0]..w[1]].to_vec(),
            sample_rate: chunk.sample_rate,
            timestamp: chunk.timestamp + w[0] as f64 / chunk.sample_rate as f64,
            chunk_id: chunk.chunk_id,
            device_type: chunk.device_type.clone(),
        })
        .collect()
}

/// Silence put around a clip for a second try (250 ms). Parakeet returned
/// nothing for some mic clips with a full sentence in them, and the sentence
/// once the clip had this around it.
const RETRY_PAD_SAMPLES: usize = 4_000;

/// Clips shorter than this (1.25 s) are not tried again: on short noise the
/// second try can invent a word.
const MIN_RETRY_SAMPLES: usize = 20_000;

/// The clip to try when Parakeet finds nothing in `samples` (16 kHz). Only for
/// the mic, whose segments the mic VAD confirmed as speech: a system segment
/// with no text is mostly a chime.
fn retry_clip(device: &RecordingDeviceType, samples: &[f32]) -> Option<Vec<f32>> {
    if *device != RecordingDeviceType::Microphone || samples.len() < MIN_RETRY_SAMPLES {
        return None;
    }
    let mut padded = vec![0.0; samples.len() + 2 * RETRY_PAD_SAMPLES];
    padded[RETRY_PAD_SAMPLES..RETRY_PAD_SAMPLES + samples.len()].copy_from_slice(samples);
    Some(padded)
}

/// Word times of a retried clip, back on the time of the clip without padding.
fn unpad_words(words: Vec<super::words::TranscriptWord>, clip_seconds: f64) -> Vec<super::words::TranscriptWord> {
    let mut words = super::words::shift_words(words, -(RETRY_PAD_SAMPLES as f64) / 16_000.0);
    for word in &mut words {
        word.start = word.start.clamp(0.0, clip_seconds);
        word.end = word.end.clamp(0.0, clip_seconds);
    }
    words
}

// NOTE: get_transcript_history and get_recording_meeting_name functions
// have been moved to recording_commands.rs where they have access to RECORDING_MANAGER

/// Optimized parallel transcription task ensuring ZERO chunk loss
pub fn start_transcription_task<R: Runtime>(
    app: AppHandle<R>,
    transcription_receiver: tokio::sync::mpsc::UnboundedReceiver<AudioChunk>,
) -> tokio::task::JoinHandle<crate::diarization::FinishedSpeakers> {
    tokio::spawn(async move {
        info!("Starting transcription worker task");

        // Started first so the speaker model loads while the speech model does.
        let diarization = crate::diarization::LiveDiarization::start(&app);

        let transcription_engine = match super::engine::get_or_init_transcription_engine(&app).await {
            Ok(engine) => engine,
            Err(e) => {
                error!("Failed to initialize transcription engine");
                let _ = app.emit("transcription-error", serde_json::json!({
                    "error": e,
                    "userMessage": "Recording failed: Unable to initialize speech recognition. Please check your model settings.",
                    "actionable": true,
                    "phase": "active"
                }));
                // The model loads after capture has started, so end the
                // recording here (the audio so far is kept). Spawned: the stop
                // waits for this task to finish.
                let app = app.clone();
                tauri::async_runtime::spawn(async move {
                    let args = crate::audio::recording_commands::RecordingArgs { save_path: String::new() };
                    if let Err(e) = crate::audio::recording_commands::stop_recording(app, args).await {
                        error!("Failed to stop recording after transcription init failure: {}", e);
                    }
                });
                return crate::diarization::FinishedSpeakers::default();
            }
        };

        const NUM_WORKERS: usize = 1;
        let (work_sender, work_receiver) = tokio::sync::mpsc::unbounded_channel::<AudioChunk>();
        let work_receiver = Arc::new(tokio::sync::Mutex::new(work_receiver));
        let chunks_queued = Arc::new(AtomicU64::new(0));
        let chunks_completed = Arc::new(AtomicU64::new(0));
        let mut worker_handles = Vec::new();

        for worker_id in 0..NUM_WORKERS {
            let engine_clone = match &transcription_engine {
                TranscriptionEngine::Whisper(e) => TranscriptionEngine::Whisper(e.clone()),
                TranscriptionEngine::Parakeet(e) => TranscriptionEngine::Parakeet(e.clone()),
                TranscriptionEngine::Provider(p) => TranscriptionEngine::Provider(p.clone()),
            };
            let app_clone = app.clone();
            let work_receiver_clone = work_receiver.clone();
            let chunks_completed_clone = chunks_completed.clone();
            let chunks_queued_clone = chunks_queued.clone();
            let diarization = diarization.clone();

            worker_handles.push(tokio::spawn(async move {
                let mut stats = WorkerLogStats::default();
                let mut last_summary = Instant::now();
                // Pieces of a segment split at a voice change, run before
                // the next chunk so their sequence ids stay in order.
                let mut pending_pieces: VecDeque<AudioChunk> = VecDeque::new();
                // Guessed names already sent to the live transcript.
                let mut sent_guesses = std::collections::HashMap::new();
                // How much had been heard when they were last worked out.
                let mut guessed_at = 0;

                loop {
                    let (chunk, is_piece) = match pending_pieces.pop_front() {
                        Some(piece) => (piece, true),
                        None => {
                            let next = {
                                let mut receiver = work_receiver_clone.lock().await;
                                receiver.recv().await
                            };
                            match next {
                                Some(chunk) => (chunk, false),
                                None => break,
                            }
                        }
                    };
                    stats.queued += 1;
                    let queued = chunks_queued_clone.load(Ordering::SeqCst);
                    let completed_before = chunks_completed_clone.load(Ordering::SeqCst);
                    stats.max_queue_depth = stats
                        .max_queue_depth
                        .max(queued.saturating_sub(completed_before));

                    // Several voices with no pause between them arrive as one
                    // segment and would share one label. Split it where the
                    // voice changes; each extra piece counts as a queued chunk.
                    let chunk = if !is_piece
                        && matches!(chunk.device_type, RecordingDeviceType::System)
                        && chunk.sample_rate == DIARIZATION_SAMPLE_RATE
                    {
                        let cuts = diarization.speaker_changes(chunk.data.clone()).await;
                        let mut pieces = split_at_samples(chunk, &cuts).into_iter();
                        let first = pieces.next().expect("split always returns a piece");
                        let rest: Vec<AudioChunk> = pieces.collect();
                        if !rest.is_empty() {
                            info!("Worker {}: split a system segment at {} voice changes", worker_id, rest.len());
                            chunks_queued_clone.fetch_add(rest.len() as u64, Ordering::SeqCst);
                            pending_pieces.extend(rest);
                        }
                        first
                    } else {
                        chunk
                    };

                    let chunk_timestamp = chunk.timestamp;
                    let chunk_duration = chunk.data.len() as f64 / chunk.sample_rate as f64;
                    let chunk_device_type = chunk.device_type.clone();
                    // Kept for diarization, which runs only on segments that
                    // turn out to be speech: a chime the VAD passed and the
                    // speech model dropped must not become a speaker.
                    let system_audio = match chunk_device_type {
                        RecordingDeviceType::System => Some(chunk.data.clone()),
                        RecordingDeviceType::Microphone => None,
                    };
                    // Mic speech teaches diarization the user's own voice, to
                    // catch it when another mic on the call sends it back.
                    let mic_audio = match chunk_device_type {
                        RecordingDeviceType::Microphone if chunk.sample_rate == DIARIZATION_SAMPLE_RATE => Some(chunk.data.clone()),
                        _ => None,
                    };
                    let processing_started = Instant::now();

                    if !engine_clone.is_model_loaded().await {
                        stats.record_failure(WorkerFailureCategory::ModelNotLoaded);
                    } else {
                        match transcribe_chunk_with_provider(&engine_clone, chunk, &app_clone).await {
                            Ok((transcript, confidence_opt, is_partial, words)) => {
                                if let Some(confidence) = confidence_opt {
                                    stats.confidence_total += confidence as f64;
                                    stats.confidence_count += 1;
                                }

                                if should_emit_transcript(&transcript) {
                                    if SPEECH_DETECTED_EMITTED
                                        .compare_exchange(
                                            false,
                                            true,
                                            Ordering::SeqCst,
                                            Ordering::SeqCst,
                                        )
                                        .is_ok()
                                        && app_clone
                                            .emit(
                                                "speech-detected",
                                                serde_json::json!({
                                                    "message": "Speech activity detected"
                                                }),
                                            )
                                            .is_err()
                                    {
                                        stats.record_failure(WorkerFailureCategory::SpeechDetectedEmit);
                                    }

                                    let sequence_id =
                                        SEQUENCE_COUNTER.fetch_add(1, Ordering::SeqCst);
                                    let speaker_label = match system_audio {
                                        Some(samples) => diarization.label(samples).await,
                                        None => None,
                                    };
                                    if let Some(samples) = mic_audio {
                                        diarization.learn_own_voice(samples).await;
                                    }
                                    // The line keeps its voice label, so the check
                                    // at stop can move it back if that voice turns
                                    // out not to be the user.
                                    let own_voice = speaker_label.as_deref().is_some_and(|l| diarization.is_own_voice(l));
                                    if let Some(guesses) = diarization.guesses_if_changed(&mut guessed_at) {
                                        if guesses != sent_guesses {
                                            let _ = app_clone.emit("speaker-guesses", &guesses);
                                            sent_guesses = guesses;
                                        }
                                    }
                                    let update = TranscriptUpdate {
                                        text: transcript,
                                        timestamp: format_current_timestamp(),
                                        source: match chunk_device_type {
                                            RecordingDeviceType::Microphone => "mic",
                                            RecordingDeviceType::System if own_voice => "mic",
                                            RecordingDeviceType::System => "system",
                                        }
                                        .to_string(),
                                        speaker_label,
                                        sequence_id,
                                        chunk_start_time: chunk_timestamp,
                                        is_partial,
                                        confidence: confidence_opt.unwrap_or(0.85),
                                        audio_start_time: chunk_timestamp,
                                        audio_end_time: chunk_timestamp + chunk_duration,
                                        duration: chunk_duration,
                                        words: super::words::shift_words(words, chunk_timestamp),
                                    };

                                    if app_clone.emit("transcript-update", &update).is_ok() {
                                        stats.emitted += 1;
                                        #[cfg(debug_assertions)]
                                        if should_log_transcript_snippet(stats.emitted) {
                                            debug!(
                                                "accepted transcript result #{}: {}",
                                                stats.emitted,
                                                crate::utils::log_snippet(&update.text, 200)
                                            );
                                        }
                                    } else {
                                        stats.record_failure(WorkerFailureCategory::TranscriptUpdateEmit);
                                    }
                                } else {
                                    stats.empty += 1;
                                    info!(
                                        "No text for the {:?} segment at {:.2}s ({:.2}s long)",
                                        chunk_device_type, chunk_timestamp, chunk_duration
                                    );
                                }
                            }
                            Err(TranscriptionError::AudioTooShort { .. }) => {
                                stats.too_short += 1;
                            }
                            Err(TranscriptionError::ModelNotLoaded) => {
                                stats.record_failure(WorkerFailureCategory::ModelNotLoaded);
                            }
                            Err(error @ TranscriptionError::EngineFailed(_)) => {
                                stats.record_failure(WorkerFailureCategory::EngineFailed);
                                warn!("Transcription engine failed: {}", error);
                                let _ =
                                    app_clone.emit("transcription-warning", error.to_string());
                            }
                            Err(error @ TranscriptionError::UnsupportedLanguage(_)) => {
                                stats.record_failure(WorkerFailureCategory::UnsupportedLanguage);
                                let _ =
                                    app_clone.emit("transcription-warning", error.to_string());
                            }
                        }
                    }

                    stats.total_processing_duration += processing_started.elapsed();
                    stats.completed += 1;
                    let completed = chunks_completed_clone.fetch_add(1, Ordering::SeqCst) + 1;
                    let progress_percentage = if queued > 0 {
                        (completed as f64 / queued as f64 * 100.0) as u32
                    } else {
                        100
                    };
                    let _ = app_clone.emit("transcription-progress", serde_json::json!({
                        "worker_id": worker_id,
                        "chunks_completed": completed,
                        "chunks_queued": queued,
                        "progress_percentage": progress_percentage,
                        "message": format!("Worker {} processing... ({}/{})", worker_id, completed, queued)
                    }));

                    if last_summary.elapsed() >= Duration::from_secs(60) {
                        emit_worker_log_snapshot(stats.snapshot_and_reset(), false);
                        last_summary = Instant::now();
                    }
                }

                emit_worker_log_snapshot(stats.snapshot_and_reset(), true);
            }));
        }

        // Keeps the voices on disk while recording, so a meeting recovered
        // after a crash still gets the fold a clean stop does. The folder is
        // looked up until it exists, then kept: the stop takes the recording
        // manager away while the workers still drain, and a task outliving a
        // timed-out stop must not write into the next meeting's folder.
        let live_voices_saver = {
            let diarization = diarization.clone();
            tokio::spawn(async move {
                let mut tick = tokio::time::interval(Duration::from_secs(30));
                tick.tick().await;
                let mut folder = None;
                let mut written = None;
                loop {
                    tick.tick().await;
                    if folder.is_none() {
                        folder = crate::audio::recording_commands::current_meeting_folder();
                    }
                    let Some(folder) = folder.as_ref().and_then(|f| f.lock().unwrap().clone()) else { continue };
                    let voices = diarization.voiceprints();
                    if voices.is_empty() {
                        continue;
                    }
                    let live = crate::diarization::voiceprints::LiveVoices { voices, own_voice: diarization.own_voice_labels() };
                    let saved = tokio::task::block_in_place(|| {
                        crate::diarization::voiceprints::update_live_voices(&folder, live, &mut written)
                    });
                    if let Err(e) = saved {
                        warn!("Failed to keep the voices heard so far: {}", e);
                    }
                }
            })
        };

        let mut receiver = transcription_receiver;
        while let Some(chunk) = receiver.recv().await {
            chunks_queued.fetch_add(1, Ordering::SeqCst);
            if work_sender.send(chunk).is_err() {
                error!("Failed to send transcription chunk to worker");
                break;
            }
        }
        drop(work_sender);

        let total_chunks_queued = chunks_queued.load(Ordering::SeqCst);
        let _ = app.emit("transcription-queue-complete", serde_json::json!({
            "total_chunks": total_chunks_queued,
            "message": format!("{} chunks queued for processing - waiting for completion", total_chunks_queued)
        }));

        for handle in worker_handles {
            if handle.await.is_err() {
                error!("Transcription worker panicked");
            }
        }
        // Its writes are synchronous, so the abort never cuts one short; the
        // stop then saves the final voices and deletes the live file.
        live_voices_saver.abort();

        const MAX_VERIFICATION_ATTEMPTS: u32 = 10;
        for _ in 0..MAX_VERIFICATION_ATTEMPTS {
            if chunks_queued.load(Ordering::SeqCst) == chunks_completed.load(Ordering::SeqCst) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }

        let final_queued = chunks_queued.load(Ordering::SeqCst);
        let final_completed = chunks_completed.load(Ordering::SeqCst);
        if final_queued != final_completed {
            error!(
                "Transcription chunk loss detected queued={} completed={}",
                final_queued, final_completed
            );
            let _ = app.emit(
                "transcript-chunk-loss-detected",
                serde_json::json!({
                    "chunks_queued": final_queued,
                    "chunks_completed": final_completed,
                    "chunks_lost": final_queued - final_completed,
                    "message": "Some transcript chunks may have been lost during shutdown"
                }),
            );
        }

        info!(
            "Transcription worker task completed queued={} completed={}",
            final_queued, final_completed
        );
        diarization.finish()
    })
}

/// Transcribe audio chunk using the appropriate provider (Whisper, Parakeet, or trait-based)
/// Returns: (text, confidence Option, is_partial, word times within the chunk)
async fn transcribe_chunk_with_provider<R: Runtime>(
    engine: &TranscriptionEngine,
    chunk: AudioChunk,
    app: &AppHandle<R>,
) -> std::result::Result<(String, Option<f32>, bool, Vec<super::words::TranscriptWord>), TranscriptionError> {
    let speech_samples = if chunk.sample_rate != 16000 {
        crate::audio::audio_processing::resample_audio(&chunk.data, chunk.sample_rate, 16000)
    } else {
        chunk.data
    };

    if speech_samples.is_empty() {
        return Err(TranscriptionError::AudioTooShort {
            samples: 0,
            minimum: 1600,
        });
    }

    match engine {
        TranscriptionEngine::Whisper(whisper_engine) => {
            let language = crate::get_language_preference_internal();
            match whisper_engine
                .transcribe_audio_with_confidence(speech_samples, language)
                .await
            {
                Ok((text, confidence, is_partial)) => {
                    Ok((text.trim().to_string(), Some(confidence), is_partial, Vec::new()))
                }
                Err(error) => {
                    let transcription_error = TranscriptionError::EngineFailed(error.to_string());
                    let _ = app.emit(
                        "transcription-error",
                        &serde_json::json!({
                            "error": transcription_error.to_string(),
                            "userMessage": format!("Transcription failed: {}", transcription_error),
                            "actionable": false,
                            "phase": "active"
                        }),
                    );
                    Err(transcription_error)
                }
            }
        }
        TranscriptionEngine::Parakeet(parakeet_engine) => {
            let clip_seconds = speech_samples.len() as f64 / 16_000.0;
            let retry = retry_clip(&chunk.device_type, &speech_samples);
            let mut result = parakeet_engine.transcribe_audio_with_words(speech_samples).await;
            if let (Ok((text, _)), Some(padded)) = (&result, retry) {
                if !should_emit_transcript(text) {
                    result = parakeet_engine
                        .transcribe_audio_with_words(padded)
                        .await
                        .map(|(text, words)| (text, unpad_words(words, clip_seconds)));
                }
            }
            match result {
                Ok((text, words)) => Ok((text.trim().to_string(), None, false, words)),
                Err(error) => {
                    let transcription_error = TranscriptionError::EngineFailed(error.to_string());
                    let _ = app.emit(
                        "transcription-error",
                        &serde_json::json!({
                            "error": transcription_error.to_string(),
                            "userMessage": format!("Transcription failed: {}", transcription_error),
                            "actionable": false,
                            "phase": "active"
                        }),
                    );
                    Err(transcription_error)
                }
            }
        }
        TranscriptionEngine::Provider(provider) => {
            let language = crate::get_language_preference_internal();
            match provider.transcribe(speech_samples, language).await {
                Ok(result) => Ok((
                    result.text.trim().to_string(),
                    result.confidence,
                    result.is_partial,
                    Vec::new(),
                )),
                Err(error) => {
                    let _ = app.emit(
                        "transcription-error",
                        &serde_json::json!({
                            "error": error.to_string(),
                            "userMessage": format!("Transcription failed: {}", error),
                            "actionable": false,
                            "phase": "active"
                        }),
                    );
                    Err(error)
                }
            }
        }
    }
}

/// Format current timestamp (wall-clock time)
fn format_current_timestamp() -> String {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();

    let hours = (now.as_secs() / 3600) % 24;
    let minutes = (now.as_secs() / 60) % 60;
    let seconds = now.as_secs() % 60;

    format!("{:02}:{:02}:{:02}", hours, minutes, seconds)
}

/// Format recording-relative time as [MM:SS]
#[allow(dead_code)]
fn format_recording_time(seconds: f64) -> String {
    let total_seconds = seconds.floor() as u64;
    let minutes = total_seconds / 60;
    let secs = total_seconds % 60;

    format!("[{:02}:{:02}]", minutes, secs)
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn keeps_short_acknowledgements() {
            assert!(should_emit_transcript("Yes"));
            assert!(should_emit_transcript("ok"));
        }

        #[test]
        fn drops_empty_and_whitespace_only() {
            assert!(!should_emit_transcript(""));
            assert!(!should_emit_transcript("   "));
        }

        #[test]
        fn logging_worker_sampling_and_diagnostics_are_bounded() {
            for accepted_count in [1, 2, 3, 4, 5, 25, 50] {
                assert!(should_log_transcript_snippet(accepted_count));
            }
            for accepted_count in [6, 24, 26, 49] {
                assert!(!should_log_transcript_snippet(accepted_count));
            }

            let mut stats = WorkerLogStats::default();
            for category in [
                WorkerFailureCategory::ModelNotLoaded,
                WorkerFailureCategory::EngineFailed,
                WorkerFailureCategory::UnsupportedLanguage,
                WorkerFailureCategory::SpeechDetectedEmit,
                WorkerFailureCategory::TranscriptUpdateEmit,
            ] {
                stats.record_failure(category);
            }
            let snapshot = stats.snapshot_and_reset();
            assert_eq!(snapshot.failed, 5);
            assert_eq!(snapshot.model_not_loaded_failures, 1);
            assert_eq!(snapshot.engine_failures, 1);
            assert_eq!(snapshot.unsupported_language_failures, 1);
            assert_eq!(snapshot.speech_detected_emit_failures, 1);
            assert_eq!(snapshot.transcript_update_emit_failures, 1);
            assert_eq!(stats.failed, 0);
            assert_eq!(stats.model_not_loaded_failures, 0);
            assert_eq!(stats.engine_failures, 0);
            assert_eq!(stats.unsupported_language_failures, 0);
            assert_eq!(stats.speech_detected_emit_failures, 0);
            assert_eq!(stats.transcript_update_emit_failures, 0);
        }

        #[test]
        fn only_mic_clips_long_enough_are_tried_again() {
            let clip = vec![0.5; MIN_RETRY_SAMPLES];
            let padded = retry_clip(&RecordingDeviceType::Microphone, &clip).unwrap();
            assert_eq!(padded.len(), clip.len() + 2 * RETRY_PAD_SAMPLES);
            assert_eq!(padded[RETRY_PAD_SAMPLES..][..clip.len()], clip[..]);
            assert!(padded[..RETRY_PAD_SAMPLES].iter().chain(&padded[RETRY_PAD_SAMPLES + clip.len()..]).all(|&s| s == 0.0));
            assert!(retry_clip(&RecordingDeviceType::Microphone, &clip[1..]).is_none());
            assert!(retry_clip(&RecordingDeviceType::System, &clip).is_none());
        }

        #[test]
        fn words_of_a_retried_clip_stay_inside_it() {
            let word = |start, end| crate::audio::transcription::words::TranscriptWord { text: "hi".into(), start, end };
            let words = unpad_words(vec![word(0.1, 0.75), word(0.75, 2.4)], 2.0);
            assert_eq!(words, [word(0.0, 0.5), word(0.5, 2.0)]);
        }

        #[test]
        fn splits_a_chunk_with_its_own_start_times() {
            let chunk = AudioChunk {
                data: vec![0.0; 48_000],
                sample_rate: 16_000,
                timestamp: 10.0,
                chunk_id: 7,
                device_type: RecordingDeviceType::System,
            };
            let pieces = split_at_samples(chunk, &[16_000, 40_000]);
            let shape: Vec<(usize, f64)> = pieces.iter().map(|p| (p.data.len(), p.timestamp)).collect();
            assert_eq!(shape, vec![(16_000, 10.0), (24_000, 11.0), (8_000, 12.5)]);
        }
    }
