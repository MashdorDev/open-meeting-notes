use std::sync::{Arc, Mutex};
use tokio::sync::Mutex as AsyncMutex;
use anyhow::Result;
use log::{info, warn, error};
use tauri::{AppHandle, Runtime, Emitter};
use tokio::sync::mpsc;
use serde::{Serialize, Deserialize};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::Duration;

use super::recording_state::AudioChunk;
use super::audio_processing::create_meeting_folder;
use super::incremental_saver::{missing_audio_folder, timed, timed_out, IncrementalAudioSaver, WRITE_TIMEOUT};

/// Structured transcript segment for JSON export
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TranscriptSegment {
    pub id: String,
    pub text: String,
    pub audio_start_time: f64, // Seconds from recording start
    pub audio_end_time: f64,   // Seconds from recording start
    pub duration: f64,          // Segment duration in seconds
    pub display_time: String,   // Formatted time for display like "[02:15]"
    pub confidence: f32,
    pub sequence_id: u64,
    /// "mic" or "system"; absent in transcripts.json written by older versions.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub speaker: Option<String>,
    /// Which voice on the other side ("Speaker 2"); None for the mic and old rows.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub speaker_label: Option<String>,
    /// When each word was said, for read-along; empty when the engine gave no times.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub words: Vec<crate::audio::transcription::words::TranscriptWord>,
}

/// The final say on one line's side. A call-side voice that was the user
/// moves to the mic side without its label. A line marked as the user while
/// recording keeps its label, so when that voice was not the user after all
/// it goes back to the call side. Returns whether the line changed.
pub fn settle_own_voice(speaker: &mut Option<String>, label: &mut Option<String>, own_voice: &[String]) -> bool {
    let Some(voice) = label.as_ref() else { return false };
    if own_voice.contains(voice) {
        *speaker = Some("mic".to_string());
        *label = None;
        true
    } else if speaker.as_deref() == Some("mic") {
        *speaker = Some("system".to_string());
        true
    } else {
        false
    }
}

/// While recording, each new or updated line is appended here; rewriting
/// transcripts.json per line cost O(n^2) writes over a meeting. The full
/// file is written once at stop, and rebuilt from this one after a crash.
pub(super) const JOURNAL_FILE: &str = "transcripts.jsonl";

/// Rebuilds transcripts.json from the journal a crashed recording left
/// behind, with the folds and own-voice settled as at a clean stop.
/// Returns the number of lines, or None when there was no journal.
pub fn rebuild_transcripts_from_journal(folder: &Path) -> Result<Option<usize>> {
    let journal = folder.join(JOURNAL_FILE);
    let text = match std::fs::read_to_string(&journal) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    let mut segments: Vec<TranscriptSegment> = Vec::new();
    let mut index = std::collections::HashMap::new();
    for line in text.lines() {
        // The last line can be cut off by the crash.
        let Ok(segment) = serde_json::from_str::<TranscriptSegment>(line) else { continue };
        match index.get(&segment.sequence_id) {
            Some(&i) => segments[i] = segment,
            None => {
                index.insert(segment.sequence_id, segments.len());
                segments.push(segment);
            }
        }
    }
    let folds = crate::diarization::voiceprints::read_folds(folder);
    let own_voice = crate::diarization::voiceprints::read_own_voice(folder);
    for segment in segments.iter_mut() {
        if let Some(target) = segment.speaker_label.as_ref().and_then(|l| folds.get(l)) {
            segment.speaker_label = target.clone();
        }
        settle_own_voice(&mut segment.speaker, &mut segment.speaker_label, &own_voice);
    }
    write_segments_json(folder, &segments)?;
    Ok(Some(segments.len()))
}

/// Writes transcripts.json (atomic: temp file, then rename) and drops the
/// journal it supersedes.
fn write_segments_json(folder: &Path, segments: &[TranscriptSegment]) -> Result<()> {
    let json = serde_json::json!({
        "version": "1.0",
        "segments": segments,
        "last_updated": chrono::Utc::now().to_rfc3339(),
        "total_segments": segments.len()
    });
    let temp_path = folder.join(".transcripts.json.tmp");
    std::fs::write(&temp_path, serde_json::to_string(&json)?)?;
    std::fs::rename(&temp_path, folder.join("transcripts.json"))?;
    match std::fs::remove_file(folder.join(JOURNAL_FILE)) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
            warn!("Failed to remove the transcript journal: {}", e)
        }
        _ => {}
    }
    Ok(())
}

fn append_lines(path: &Path, segments: &[TranscriptSegment]) -> Result<()> {
    // The line break first ends a line that a failed write cut off.
    let mut lines = String::from(if segments.len() > 1 { "\n" } else { "" });
    for segment in segments {
        lines.push_str(&serde_json::to_string(segment)?);
        lines.push('\n');
    }
    std::fs::OpenOptions::new().create(true).append(true).open(path)?.write_all(lines.as_bytes())?;
    Ok(())
}

/// Meeting metadata structure
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MeetingMetadata {
    pub version: String,
    pub meeting_id: Option<String>,
    pub meeting_name: Option<String>,
    pub created_at: String,
    pub completed_at: Option<String>,
    pub duration_seconds: Option<f64>,
    pub devices: DeviceInfo,
    pub audio_file: String,
    pub transcript_file: String,
    pub sample_rate: u32,
    pub status: String,  // "recording", "completed", "error"
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DeviceInfo {
    pub microphone: Option<String>,
    pub system_audio: Option<String>,
}

/// Changes when the recording has to go on in another folder.
pub type MeetingFolder = Arc<Mutex<Option<PathBuf>>>;

enum Journal {
    Good,
    /// A line failed to be written: the next one brings all of them.
    Behind,
    /// A write does not come back: nothing more is written until it does.
    Stalled(std::sync::mpsc::Receiver<Result<()>>),
}

/// New recording saver using incremental saving strategy
#[derive(Clone)]
pub struct RecordingSaver {
    incremental_saver: Option<Arc<AsyncMutex<IncrementalAudioSaver>>>,
    meeting_folder: MeetingFolder,
    meeting_name: Option<String>,
    save_folder: Option<PathBuf>,
    /// Where a recording goes on when its own folder is lost.
    fallback_folder: PathBuf,
    on_moved: Option<Arc<dyn Fn(&Path, &Path) + Send + Sync>>,
    metadata: Arc<Mutex<Option<MeetingMetadata>>>,
    journal: Arc<Mutex<Journal>>,
    writer: Arc<Mutex<Option<tokio::task::JoinHandle<()>>>>,
    /// Audio on its way to the writer, which holds this while it runs.
    queue: Arc<AsyncMutex<Option<mpsc::UnboundedReceiver<AudioChunk>>>>,
    transcript_segments: Arc<Mutex<Vec<TranscriptSegment>>>,
    is_saving: Arc<Mutex<bool>>,
}

impl RecordingSaver {
    pub fn new() -> Self {
        Self {
            incremental_saver: None,
            meeting_folder: Arc::new(Mutex::new(None)),
            meeting_name: None,
            save_folder: None,
            fallback_folder: super::recording_preferences::get_default_recordings_folder(),
            on_moved: None,
            metadata: Arc::new(Mutex::new(None)),
            journal: Arc::new(Mutex::new(Journal::Good)),
            writer: Arc::new(Mutex::new(None)),
            queue: Arc::new(AsyncMutex::new(None)),
            transcript_segments: Arc::new(Mutex::new(Vec::new())),
            is_saving: Arc::new(Mutex::new(false)),
        }
    }

    /// Set the meeting name for this recording session
    pub fn set_meeting_name(&mut self, name: Option<String>) {
        self.meeting_name = name;
    }

    /// Set the folder the meeting folder is made in; the default when not set
    pub fn set_save_folder(&mut self, folder: PathBuf) {
        self.save_folder = Some(folder);
    }

    /// Called with the old and the new meeting folder when the recording moves
    pub fn set_on_moved(&mut self, on_moved: impl Fn(&Path, &Path) + Send + Sync + 'static) {
        self.on_moved = Some(Arc::new(on_moved));
    }

    /// Set device information in metadata
    pub fn set_device_info(&mut self, mic_name: Option<String>, sys_name: Option<String>) {
        if let Some(metadata) = self.metadata.lock().unwrap().as_mut() {
            metadata.devices.microphone = mic_name;
            metadata.devices.system_audio = sys_name;

            // Write updated metadata to disk if folder exists
            if let Some(folder) = self.get_meeting_folder() {
                if self.write_metadata(&folder, metadata).is_err() {
                    warn!("Failed to update metadata with device info");
                }
            }
        }
    }

    /// Add or update a structured transcript segment (upserts based on sequence_id)
    /// Also saves incrementally to disk
    pub fn add_transcript_segment(&self, segment: TranscriptSegment) {
        if let Ok(mut segments) = self.transcript_segments.lock() {
            // Check if segment with same sequence_id exists (update it)
            if let Some(existing) = segments.iter_mut().find(|s| s.sequence_id == segment.sequence_id) {
                *existing = segment.clone();
                info!("Updated transcript segment {} (seq: {}) - total segments: {}",
                      segment.id, segment.sequence_id, segments.len());
            } else {
                // New segment, add it
                segments.push(segment.clone());
                info!("Added new transcript segment {} (seq: {}) - total segments: {}",
                      segment.id, segment.sequence_id, segments.len());
            }
        } else {
            error!("Failed to lock transcript segments for adding segment {}", segment.id);
        }

        self.append_to_journal(segment);
    }

    fn append_to_journal(&self, segment: TranscriptSegment) {
        let mut journal = self.journal.lock().unwrap();
        let Some(folder) = self.get_meeting_folder() else { return };
        let segments = match &*journal {
            Journal::Good => vec![segment],
            Journal::Behind => self.get_transcript_segments(),
            Journal::Stalled(pending) => match pending.try_recv() {
                Err(std::sync::mpsc::TryRecvError::Empty) => return,
                _ => self.get_transcript_segments(),
            },
        };
        // On its own thread: the caller holds the recording manager, which a
        // dead network share must not block.
        let (done, result) = std::sync::mpsc::channel();
        std::thread::spawn(move || done.send(append_lines(&folder.join(JOURNAL_FILE), &segments)));
        *journal = match result.recv_timeout(Duration::from_secs(2)) {
            Ok(Ok(())) => Journal::Good,
            Ok(Err(e)) => {
                warn!("Failed to append to the transcript journal: {}", e);
                Journal::Behind
            }
            Err(_) => {
                warn!("The transcript journal does not answer");
                Journal::Stalled(result)
            }
        };
    }

    /// Goes on in a new meeting folder under the default recordings folder.
    /// The caller holds the audio saver, so no part is written meanwhile.
    fn move_to_fallback(&self, audio: Option<&mut IncrementalAudioSaver>) -> Result<()> {
        let mut journal = self.journal.lock().unwrap();
        let old = self.get_meeting_folder().ok_or_else(|| anyhow::anyhow!("no meeting folder"))?;
        anyhow::ensure!(old.parent() != Some(self.fallback_folder.as_path()), "already in the default folder");
        let name = self.meeting_name.as_deref().unwrap_or("Meeting");
        let new = create_meeting_folder(&self.fallback_folder, name, audio.is_some())?;
        if let Some(metadata) = self.metadata.lock().unwrap().as_ref() {
            self.write_metadata(&new, metadata)?;
        }
        append_lines(&new.join(JOURNAL_FILE), &self.get_transcript_segments())?;
        if let Some(audio) = audio {
            audio.move_to(new.clone())?;
        }
        *self.meeting_folder.lock().unwrap() = Some(new.clone());
        *journal = Journal::Good;
        warn!("The meeting folder is lost, the recording goes on in the default recordings folder");
        if let Some(on_moved) = &self.on_moved {
            on_moved(&old, &new);
        }
        Ok(())
    }

    /// Audio that cannot be written stays in memory. Once the folder counts as
    /// lost, the recording goes on in the default one.
    async fn save_chunk(&self, audio: &mut IncrementalAudioSaver, chunk: AudioChunk) {
        let Err(e) = audio.add_chunk(chunk).await else { return };
        error!("Failed to save audio, keeping it in memory: {}", e);
        if !audio.folder_lost() {
            return;
        }
        let saved = match self.move_to_fallback(Some(&mut *audio)) {
            Ok(()) => audio.write_if_due().await,
            Err(e) => Err(e),
        };
        if let Err(e) = saved {
            error!("Failed to save audio in the default folder: {}", e);
        }
    }

    /// Called after the capture stopped: writes the audio that is still queued
    /// or in memory, in case the app ends before the save.
    pub async fn write_rest(&self) {
        let writer = self.writer.lock().unwrap().take();
        // Still there only when the app is about to end.
        if let Some(mut writer) = writer {
            if tokio::time::timeout(Duration::from_millis(500), &mut writer).await.is_err() {
                warn!("The audio writer is still busy, writing what it has");
                // Ending it frees the audio it holds, which stays in memory.
                writer.abort();
                let _ = writer.await;
            }
        }
        if let Some(audio) = &self.incremental_saver {
            let mut audio = audio.lock().await;
            // A writer still running keeps its queue, and may wait for `audio`.
            if let Ok(mut queue) = self.queue.try_lock() {
                while let Some(Ok(chunk)) = queue.as_mut().map(|queue| queue.try_recv()) {
                    audio.keep_chunk(chunk);
                }
            }
            if let Err(e) = audio.write_rest().await {
                error!("Failed to write the last audio: {}", e);
            }
        }
    }

    /// Called at stop, before anything is written to the meeting folder: waits
    /// for the audio still queued, then moves if the folder cannot be written to.
    pub async fn secure_folder(&self) {
        let writer = self.writer.lock().unwrap().take();
        if let Some(writer) = writer {
            if tokio::time::timeout(Duration::from_secs(60), writer).await.is_err() {
                error!("The audio writer did not finish in time");
            }
        }
        let Some(folder) = self.get_meeting_folder() else { return };
        for _ in 0..2 {
            let (saver, folder) = (self.clone(), folder.clone());
            let written = timed(WRITE_TIMEOUT, move || {
                // Not held during the write, which can hang.
                let metadata = saver.metadata.lock().unwrap().clone();
                metadata.map_or(Ok(()), |m| saver.write_metadata(&folder, &m))
            }).await;
            let Err(e) = written else { return };
            warn!("Cannot write to the meeting folder: {}", e);
            if timed_out(&e) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
        let mut audio = match &self.incremental_saver {
            Some(audio) => Some(audio.lock().await),
            None => None,
        };
        if let Err(e) = self.move_to_fallback(audio.as_deref_mut()) {
            error!("Cannot move the recording to another folder: {}", e);
        }
    }

    /// Gives the lines of each folded voice the label it was folded into
    /// (none when it matched no one). Runs just before the final save,
    /// which writes transcripts.json.
    pub fn apply_speaker_folds(&self, folds: &std::collections::HashMap<String, Option<String>>) {
        if folds.is_empty() {
            return;
        }
        if let Ok(mut segments) = self.transcript_segments.lock() {
            for segment in segments.iter_mut() {
                if let Some(target) = segment.speaker_label.as_ref().and_then(|l| folds.get(l)) {
                    segment.speaker_label = target.clone();
                }
            }
        }
    }

    /// Settles which call-side voices were the user (see
    /// `settle_own_voice`). Runs just before the final save.
    pub fn apply_own_voice(&self, labels: &[String]) {
        if let Ok(mut segments) = self.transcript_segments.lock() {
            for segment in segments.iter_mut() {
                settle_own_voice(&mut segment.speaker, &mut segment.speaker_label, labels);
            }
        }
    }

    /// Legacy method for backward compatibility - converts text to basic segment
    pub fn add_transcript_chunk(&self, text: String) {
        let segment = TranscriptSegment {
            id: format!("seg_{}", chrono::Utc::now().timestamp_millis()),
            text,
            audio_start_time: 0.0,
            audio_end_time: 0.0,
            duration: 0.0,
            display_time: "[00:00]".to_string(),
            confidence: 1.0,
            sequence_id: 0,
            speaker: None,
            speaker_label: None,
            words: Vec::new(),
        };
        self.add_transcript_segment(segment);
    }

    /// Start accumulation with optional incremental saving
    ///
    /// # Arguments
    /// * `auto_save` - If true, creates checkpoints and enables saving. If false, audio chunks are discarded.
    pub fn start_accumulation(
        &mut self,
        auto_save: bool,
        receiver: mpsc::UnboundedReceiver<AudioChunk>,
    ) {
        if auto_save {
            info!("Initializing incremental audio saver for recording (auto-save ENABLED)");
        } else {
            info!("Starting recording without audio saving (auto-save DISABLED - transcripts only)");
        }

        // Initialize meeting folder and incremental saver ONLY if auto_save is enabled
        if auto_save {
            if let Some(name) = self.meeting_name.clone() {
                match self.initialize_meeting_folder(&name, true) {
                    Ok(()) => info!("Successfully initialized meeting folder with checkpoints"),
                    Err(_) => {
                        error!("Failed to initialize recording storage");
                        // Continue anyway - will use fallback flat structure
                    }
                }
            }
        } else {
            // When auto_save is false, still create meeting folder for transcripts/metadata
            // but skip .checkpoints directory
            if let Some(name) = self.meeting_name.clone() {
                match self.initialize_meeting_folder(&name, false) {
                    Ok(()) => info!("Successfully initialized meeting folder (transcripts only)"),
                    Err(_) => {
                        error!("Failed to initialize recording storage");
                    }
                }
            }
        }

        // Start accumulation task
        let is_saving_clone = self.is_saving.clone();
        let incremental_saver_arc = self.incremental_saver.clone();
        let save_audio = auto_save;
        let this = self.clone();
        self.queue = Arc::new(AsyncMutex::new(Some(receiver)));
        let queue = self.queue.clone();

        let writer = tokio::spawn(async move {
            let mut queue = queue.lock().await;
            let Some(receiver) = queue.as_mut() else { return };
            info!("Recording saver accumulation task started (save_audio: {})", save_audio);

            while let Some(chunk) = receiver.recv().await {
                // Check if we should continue
                let should_continue = if let Ok(is_saving) = is_saving_clone.lock() {
                    *is_saving
                } else {
                    false
                };

                if !should_continue {
                    break;
                }

                // Only process audio chunks if auto_save is enabled
                if save_audio {
                    // Add chunk to incremental saver
                    if let Some(saver_arc) = &incremental_saver_arc {
                        let mut saver_guard = saver_arc.lock().await;
                        this.save_chunk(&mut saver_guard, chunk).await;
                    } else {
                        error!("Incremental saver not available while accumulating");
                    }
                } else {
                    // auto_save is false: discard audio chunk (no-op)
                    // Transcription already happened in the pipeline before this point
                }
            }

            info!("Recording saver accumulation task ended");
        });
        *self.writer.lock().unwrap() = Some(writer);

        // Set saving flag
        if let Ok(mut is_saving) = self.is_saving.lock() {
            *is_saving = true;
        }
    }

    /// Initialize meeting folder structure and metadata
    ///
    /// # Arguments
    /// * `meeting_name` - Name of the meeting
    /// * `create_checkpoints` - Whether to create .checkpoints/ directory and IncrementalAudioSaver
    fn initialize_meeting_folder(&mut self, meeting_name: &str, create_checkpoints: bool) -> Result<()> {
        let base_folder = self.save_folder.clone()
            .unwrap_or_else(super::recording_preferences::get_default_recordings_folder);

        // Create meeting folder structure (with or without .checkpoints/ subdirectory)
        let meeting_folder = create_meeting_folder(&base_folder, meeting_name, create_checkpoints)?;

        // Only initialize incremental saver if checkpoints are needed (auto_save is true)
        if create_checkpoints {
            let incremental_saver = IncrementalAudioSaver::new(meeting_folder.clone(), 48000)?;
            self.incremental_saver = Some(Arc::new(AsyncMutex::new(incremental_saver)));
            info!("Incremental audio saver initialized");
        } else {
            info!("⚠️  Skipped incremental audio saver (auto-save disabled)");
        }

        // Create initial metadata
        let metadata = MeetingMetadata {
            version: "1.0".to_string(),
            meeting_id: None,  // Will be set by backend
            meeting_name: Some(meeting_name.to_string()),
            created_at: chrono::Utc::now().to_rfc3339(),
            completed_at: None,
            duration_seconds: None,
            devices: DeviceInfo {
                microphone: None,  // Could be enhanced to store actual device names
                system_audio: None,
            },
            audio_file: if create_checkpoints { "audio.mp4".to_string() } else { "".to_string() },
            transcript_file: "transcripts.json".to_string(),
            sample_rate: 48000,
            status: "recording".to_string(),
        };

        // Write initial metadata.json
        self.write_metadata(&meeting_folder, &metadata)?;

        *self.meeting_folder.lock().unwrap() = Some(meeting_folder);
        *self.metadata.lock().unwrap() = Some(metadata);

        Ok(())
    }

    /// Write metadata.json to disk (atomic write with temp file)
    fn write_metadata(&self, folder: &PathBuf, metadata: &MeetingMetadata) -> Result<()> {
        let metadata_path = folder.join("metadata.json");
        let temp_path = folder.join(".metadata.json.tmp");

        let json_string = serde_json::to_string_pretty(metadata)?;
        std::fs::write(&temp_path, json_string)?;
        std::fs::rename(&temp_path, &metadata_path)?;  // Atomic

        Ok(())
    }

    /// Writes transcripts.json now, for a stop that fails before the final save.
    pub fn save_transcripts(&self) {
        if let Some(folder) = self.get_meeting_folder() {
            if let Err(e) = self.write_transcripts_json(&folder) {
                error!("Failed to write transcripts: {}", e);
            }
        }
    }

    /// Write transcripts.json from the lines in memory.
    fn write_transcripts_json(&self, folder: &Path) -> Result<()> {
        // Clone so the lock is not held during I/O.
        let segments = self
            .transcript_segments
            .lock()
            .map_err(|_| anyhow::anyhow!("Failed to lock transcript segments"))?
            .clone();
        write_segments_json(folder, &segments)?;
        info!("Wrote transcripts.json with {} segments", segments.len());
        Ok(())
    }

    // in frontend/src-tauri/src/audio/recording_saver.rs
    pub fn get_stats(&self) -> (usize, u32) {
        if let Some(ref saver) = self.incremental_saver {
            if let Ok(guard) = saver.try_lock() {
                (guard.get_checkpoint_count() as usize, 48000)
            } else {
                (0, 48000)
            }
        } else {
            (0, 48000)
        }
    }

    /// Stop and save using incremental saving approach
    ///
    /// # Arguments
    /// * `app` - Tauri app handle for emitting events
    /// * `recording_duration` - Actual recording duration in seconds (from RecordingState)
    pub async fn stop_and_save<R: Runtime>(
        &mut self,
        app: &AppHandle<R>,
        recording_duration: Option<f64>
    ) -> Result<Option<String>, String> {
        info!("Stopping recording saver");
        self.secure_folder().await;

        // Stop accumulation
        if let Ok(mut is_saving) = self.is_saving.lock() {
            *is_saving = false;
        }

        // Give time for final chunks
        tokio::time::sleep(tokio::time::Duration::from_millis(200)).await;

        // Before the audio: with audio saving off this is the only save.
        if let Some(folder) = self.get_meeting_folder() {
            if let Err(e) = self.write_transcripts_json(&folder) {
                error!("Failed to write final transcripts: {}", e);
                return Err(format!("Failed to save transcripts: {}", e));
            }
        }

        // Check if incremental saver exists (indicates auto_save was enabled)
        let should_save_audio = self.incremental_saver.is_some();

        if !should_save_audio {
            info!("No audio saver initialized (auto-save was disabled) - skipping audio finalization");
            return Ok(None);
        }

        // Finalize incremental saver (merge checkpoints into final audio.mp4)
        let final_audio_path = if let Some(saver_arc) = &self.incremental_saver {
            let mut saver = saver_arc.lock().await;
            let mut merged = saver.finalize().await;
            if merged.is_err() && saver.folder_lost() {
                match self.move_to_fallback(Some(&mut *saver)) {
                    Ok(()) => self.save_transcripts(),
                    Err(e) => warn!("Trying the same folder once more: {}", e),
                }
                merged = saver.finalize().await;
            }
            match merged {
                Ok(path) => {
                    info!("Successfully finalized audio");
                    path
                }
                Err(e) => {
                    error!("Failed to finalize incremental saver");
                    return Err(format!("Failed to finalize audio: {}", e));
                }
            }
        } else {
            error!("No incremental saver initialized - cannot save recording");
            return Err("No incremental saver initialized".to_string());
        };

        // Update metadata to completed status with actual recording duration
        if let (Some(folder), Some(mut metadata)) = (self.get_meeting_folder(), self.metadata.lock().unwrap().clone()) {
            metadata.status = "completed".to_string();
            metadata.completed_at = Some(chrono::Utc::now().to_rfc3339());

            // Use actual recording duration from RecordingState (more accurate than transcript segments)
            // Falls back to last transcript segment if duration not provided
            metadata.duration_seconds = recording_duration.or_else(|| {
                if let Ok(segments) = self.transcript_segments.lock() {
                    segments.last().map(|seg| seg.audio_end_time)
                } else {
                    None
                }
            });

            if let Err(e) = self.write_metadata(&folder, &metadata) {
                error!("Failed to update metadata to completed");
                return Err(format!("Failed to update metadata: {}", e));
            }

            info!("✅ Metadata updated with duration: {:?}s", metadata.duration_seconds);
        }

        // Emit save event with audio and transcript paths
        let save_event = serde_json::json!({
            "audio_file": final_audio_path.to_string_lossy(),
            "transcript_file": self.get_meeting_folder()
                .map(|f| f.join("transcripts.json").to_string_lossy().to_string()),
            "meeting_name": self.meeting_name,
            "meeting_folder": self.get_meeting_folder()
                .map(|f| f.to_string_lossy().to_string())
        });

        if let Err(e) = app.emit("recording-saved", &save_event) {
            warn!("Failed to emit recording-saved event: {}", e);
        }

        if let Some(folder) = self.get_meeting_folder() {
            if let Ok(Some(missing_in)) = missing_audio_folder(&folder) {
                let _ = app.emit("recording-audio-missing", serde_json::json!({ "missing_in": missing_in }));
            }
        }

        // Clean up transcript segments
        if let Ok(mut segments) = self.transcript_segments.lock() {
            segments.clear();
        }

        Ok(Some(final_audio_path.to_string_lossy().to_string()))
    }

    /// Get the meeting folder path (for passing to backend)
    pub fn get_meeting_folder(&self) -> Option<PathBuf> {
        self.meeting_folder.lock().unwrap().clone()
    }

    /// The same, for a task that outlives this recording: it follows a move.
    pub fn meeting_folder_handle(&self) -> MeetingFolder {
        self.meeting_folder.clone()
    }

    /// Get accumulated transcript segments (for reload sync)
    pub fn get_transcript_segments(&self) -> Vec<TranscriptSegment> {
        if let Ok(segments) = self.transcript_segments.lock() {
            segments.clone()
        } else {
            Vec::new()
        }
    }

    /// Get meeting name (for reload sync)
    pub fn get_meeting_name(&self) -> Option<String> {
        self.meeting_name.clone()
    }
}

impl Default for RecordingSaver {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod own_voice_tests {
    use super::settle_own_voice;

    fn settle(speaker: &str, label: Option<&str>, own: &[&str]) -> (Option<String>, Option<String>, bool) {
        let mut speaker = Some(speaker.to_string());
        let mut label = label.map(str::to_string);
        let own: Vec<String> = own.iter().map(|l| l.to_string()).collect();
        let changed = settle_own_voice(&mut speaker, &mut label, &own);
        (speaker, label, changed)
    }

    #[test]
    fn the_users_voice_moves_to_the_mic_side() {
        assert_eq!(settle("system", Some("Speaker 1"), &["Speaker 1"]), (Some("mic".into()), None, true));
        assert_eq!(settle("mic", Some("Speaker 1"), &["Speaker 1"]), (Some("mic".into()), None, true));
    }

    #[test]
    fn a_live_guess_that_did_not_hold_goes_back() {
        assert_eq!(settle("mic", Some("Speaker 3"), &["Speaker 1"]), (Some("system".into()), Some("Speaker 3".into()), true));
    }

    #[test]
    fn other_lines_stay() {
        assert_eq!(settle("system", Some("Speaker 2"), &["Speaker 1"]), (Some("system".into()), Some("Speaker 2".into()), false));
        assert_eq!(settle("mic", None, &["Speaker 1"]), (Some("mic".into()), None, false));
    }
}

#[cfg(test)]
mod journal_tests {
    use super::*;

    fn line(seq: u64, text: &str, label: Option<&str>) -> TranscriptSegment {
        TranscriptSegment {
            id: format!("seg_{seq}"),
            text: text.to_string(),
            audio_start_time: seq as f64,
            audio_end_time: seq as f64 + 1.0,
            duration: 1.0,
            display_time: "[00:00]".to_string(),
            confidence: 1.0,
            sequence_id: seq,
            speaker: Some("system".to_string()),
            speaker_label: label.map(str::to_string),
            words: Vec::new(),
        }
    }

    fn saved(folder: &Path) -> Vec<TranscriptSegment> {
        let json: serde_json::Value = serde_json::from_slice(&std::fs::read(folder.join("transcripts.json")).unwrap()).unwrap();
        serde_json::from_value(json["segments"].clone()).unwrap()
    }

    #[test]
    fn a_crash_rebuilds_the_transcript_from_the_journal() {
        let dir = tempfile::tempdir().unwrap();
        let saver = RecordingSaver::new();
        *saver.meeting_folder.lock().unwrap() = Some(dir.path().to_path_buf());
        saver.add_transcript_segment(line(1, "hello", Some("Speaker 2")));
        saver.add_transcript_segment(line(2, "draft", Some("Speaker 3")));
        saver.add_transcript_segment(line(2, "final", Some("Speaker 3")));
        assert!(!dir.path().join("transcripts.json").exists(), "no full rewrite per line");

        // A line cut off by the crash, and a one-line voice folded at recovery.
        let mut journal = std::fs::OpenOptions::new().append(true).open(dir.path().join(JOURNAL_FILE)).unwrap();
        journal.write_all(b"{\"id\":\"seg_3\",\"te").unwrap();
        let folds = std::collections::HashMap::from([("Speaker 3".to_string(), Some("Speaker 2".to_string()))]);
        crate::diarization::voiceprints::write_folds(dir.path(), &folds).unwrap();

        assert_eq!(rebuild_transcripts_from_journal(dir.path()).unwrap(), Some(2));
        let lines = saved(dir.path());
        assert_eq!(lines.iter().map(|l| l.text.as_str()).collect::<Vec<_>>(), ["hello", "final"]);
        assert_eq!(lines[1].speaker_label.as_deref(), Some("Speaker 2"));
        assert!(!dir.path().join(JOURNAL_FILE).exists());
        assert_eq!(rebuild_transcripts_from_journal(dir.path()).unwrap(), None);
    }

    #[test]
    fn the_meeting_folder_is_made_in_the_save_folder() {
        let dir = tempfile::tempdir().unwrap();
        let mut saver = RecordingSaver::new();
        saver.set_save_folder(dir.path().to_path_buf());
        saver.initialize_meeting_folder("Team standup", true).unwrap();
        let folder = saver.get_meeting_folder().unwrap();
        assert_eq!(folder.parent(), Some(dir.path()));
        assert!(folder.join("metadata.json").exists() && folder.join(".checkpoints").exists());
    }

    #[test]
    fn the_final_save_replaces_the_journal() {
        let dir = tempfile::tempdir().unwrap();
        let saver = RecordingSaver::new();
        *saver.meeting_folder.lock().unwrap() = Some(dir.path().to_path_buf());
        saver.add_transcript_segment(line(1, "hello", None));
        saver.write_transcripts_json(dir.path()).unwrap();
        assert_eq!(saved(dir.path()).len(), 1);
        assert!(!dir.path().join(JOURNAL_FILE).exists());
    }

    #[test]
    fn the_journal_catches_up_after_a_failed_line() {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().join("meeting");
        let saver = RecordingSaver::new();
        *saver.meeting_folder.lock().unwrap() = Some(folder.clone());
        saver.add_transcript_segment(line(1, "one", None));
        std::fs::create_dir(&folder).unwrap();
        saver.add_transcript_segment(line(2, "two", None));
        // A slow write came back: the line skipped meanwhile is written too.
        let (done, pending) = std::sync::mpsc::channel();
        *saver.journal.lock().unwrap() = Journal::Stalled(pending);
        saver.add_transcript_segment(line(3, "three", None));
        done.send(Ok(())).unwrap();
        saver.add_transcript_segment(line(4, "four", None));
        assert_eq!(rebuild_transcripts_from_journal(&folder).unwrap(), Some(4));
    }
}

#[cfg(test)]
mod lost_folder_tests {
    use super::*;
    use crate::audio::ffmpeg::find_ffmpeg_path;
    use crate::audio::incremental_saver::{add_missing_parts, dismiss_missing_parts, missing_audio, silent_times, MissingState};
    use crate::audio::retranscription::find_audio_to_transcribe;
    use crate::audio::recording_state::DeviceType;

    /// Quieter when `seconds` is odd, to tell parts apart.
    fn tone(seconds: usize) -> AudioChunk {
        let volume = if seconds % 2 == 1 { 0.25 } else { 0.5 };
        let data = (0..48000 * seconds).map(|i| (i as f32 * 0.05).sin() * volume).collect();
        AudioChunk { data, sample_rate: 48000, timestamp: 0.0, chunk_id: 0, device_type: DeviceType::Microphone }
    }

    /// Records in "drive", with "default" to fall back on. A number is one
    /// chunk of that many seconds, "-" takes the drive away, "+" brings it
    /// back. Returns the saver and the folders the recording moved to.
    async fn record(dir: &Path, steps: &[&str]) -> (RecordingSaver, Vec<PathBuf>) {
        let mut saver = RecordingSaver::new();
        saver.set_meeting_name(Some("Team standup".to_string()));
        saver.set_save_folder(dir.join("drive"));
        saver.fallback_folder = dir.join("default");
        let moves: Arc<Mutex<Vec<PathBuf>>> = Arc::default();
        let seen = moves.clone();
        saver.set_on_moved(move |_, new| seen.lock().unwrap().push(new.to_path_buf()));
        saver.initialize_meeting_folder("Team standup", true).unwrap();
        let audio = saver.incremental_saver.clone().unwrap();
        for step in steps {
            match *step {
                "-" => std::fs::rename(dir.join("drive"), dir.join("gone")).unwrap(),
                "+" => std::fs::rename(dir.join("gone"), dir.join("drive")).unwrap(),
                "stop" => saver.secure_folder().await,
                seconds => saver.save_chunk(&mut *audio.lock().await, tone(seconds.parse().unwrap())).await,
            }
        }
        let moves = moves.lock().unwrap().clone();
        (saver, moves)
    }

    /// Merges the audio and returns which seconds of it have sound.
    async fn finish(saver: &RecordingSaver) -> Vec<bool> {
        let file = saver.incremental_saver.as_ref().unwrap().lock().await.finalize().await.unwrap();
        assert_eq!(file.parent().map(Path::to_path_buf), saver.get_meeting_folder());
        seconds_with_sound(&file)
    }

    fn seconds_with_sound(file: &Path) -> Vec<bool> {
        let samples = decode(file);
        samples.chunks_exact(48000).map(|s| loudest(&s[12000..36000]) > 0.1).collect()
    }

    fn loudest(samples: &[f32]) -> f32 {
        samples.iter().fold(0.0, |loudest, v| v.abs().max(loudest))
    }

    fn decode(file: &Path) -> Vec<f32> {
        let decoded = std::process::Command::new(find_ffmpeg_path().unwrap())
            .args(["-v", "error", "-i"]).arg(file).args(["-ac", "1", "-f", "f32le", "-"]).output().unwrap();
        assert!(decoded.status.success());
        decoded.stdout.chunks_exact(4).map(|b| f32::from_le_bytes(b.try_into().unwrap())).collect()
    }

    #[tokio::test]
    async fn one_failed_write_does_not_move_the_recording() {
        let dir = tempfile::tempdir().unwrap();
        let (saver, moves) = record(dir.path(), &["30", "-", "30", "+", "5", "10", "stop"]).await;
        assert_eq!(finish(&saver).await, vec![true; 75]);
        assert!(moves.is_empty() && !dir.path().join("default").exists());
    }

    #[tokio::test]
    async fn a_drive_gone_for_good_leaves_silence_for_its_parts() {
        let dir = tempfile::tempdir().unwrap();
        let (saver, moves) = record(dir.path(), &["30", "30", "-", "30", "5", "30", "10", "stop"]).await;
        assert_eq!(finish(&saver).await, [vec![false; 60], vec![true; 75]].concat());
        assert_eq!(moves, [saver.get_meeting_folder().unwrap()], "told once");
        let old = std::fs::read_dir(dir.path().join("gone")).unwrap().next().unwrap().unwrap().path();
        assert!(old.join(".checkpoints/audio_chunk_001.mp4").exists(), "unmerged parts are kept");
    }

    #[tokio::test]
    async fn a_drive_back_at_stop_gives_its_parts() {
        let dir = tempfile::tempdir().unwrap();
        let (saver, moves) = record(dir.path(), &["30", "30", "-", "30", "5", "+", "10", "stop"]).await;
        assert_eq!(finish(&saver).await, vec![true; 105]);
        assert_eq!(moves.len(), 1);
        assert_eq!(std::fs::read_dir(dir.path().join("drive")).unwrap().count(), 0, "nothing left behind");
    }

    #[tokio::test]
    async fn parts_not_copied_in_time_are_silent_and_kept() {
        let dir = tempfile::tempdir().unwrap();
        let (saver, _) = record(dir.path(), &["30", "30", "-", "30", "5", "+", "10", "stop"]).await;
        saver.incremental_saver.as_ref().unwrap().lock().await.restore_budget = Duration::ZERO;
        assert_eq!(finish(&saver).await, [vec![false; 60], vec![true; 45]].concat());
        let old = std::fs::read_dir(dir.path().join("drive")).unwrap().next().unwrap().unwrap().path();
        for part in ["audio_chunk_000.mp4", "audio_chunk_001.mp4"] {
            assert!(old.join(".checkpoints").join(part).exists());
        }
    }

    #[tokio::test]
    async fn missing_parts_are_added_in_their_place_once_the_drive_is_back() {
        let dir = tempfile::tempdir().unwrap();
        let (saver, _) = record(dir.path(), &["30", "31", "-", "30", "5", "10", "stop"]).await;
        assert_eq!(finish(&saver).await, [vec![false; 61], vec![true; 45]].concat());
        let folder = saver.get_meeting_folder().unwrap();
        let audio = folder.join("audio.mp4");
        let (before, length) = (std::fs::read(&audio).unwrap(), decode(&audio).len());
        let old = missing_audio_folder(&folder).unwrap().unwrap();
        assert_eq!(old.parent(), Some(dir.path().join("drive").as_path()));

        let error = add_missing_parts(&folder).await.unwrap_err().to_string();
        assert!(error.contains("audio_chunk_000.mp4"), "{error}");
        assert!(std::fs::read(&audio).unwrap() == before);

        // An original cut short.
        std::fs::rename(dir.path().join("gone"), dir.path().join("drive")).unwrap();
        let part = old.join(".checkpoints/audio_chunk_001.mp4");
        let whole = std::fs::read(&part).unwrap();
        std::fs::write(&part, &whole[..20]).unwrap();
        add_missing_parts(&folder).await.unwrap();
        assert_eq!(seconds_with_sound(&audio), [vec![true; 30], vec![false; 31], vec![true; 45]].concat());
        assert!(part.exists());

        std::fs::write(&part, &whole).unwrap();
        add_missing_parts(&folder).await.unwrap();
        assert_eq!(seconds_with_sound(&audio), vec![true; 106]);
        let samples = decode(&audio);
        assert_eq!(samples.len(), length);
        let at = |second: usize| loudest(&samples[second * 48000..(second + 1) * 48000]);
        assert!(at(28) > 0.4 && at(32) < 0.3 && at(59) < 0.3 && at(63) > 0.4, "each part at its own time");
        assert_eq!(missing_audio_folder(&folder).unwrap(), None);
        assert!(!folder.join(".checkpoints").exists() && !old.exists());
    }

    #[tokio::test]
    async fn parts_that_can_be_read_are_added_when_another_is_damaged() {
        let dir = tempfile::tempdir().unwrap();
        let (saver, _) = record(dir.path(), &["30", "31", "30", "-", "30", "5", "10", "stop"]).await;
        finish(&saver).await;
        let folder = saver.get_meeting_folder().unwrap();
        let audio = folder.join("audio.mp4");
        let length = decode(&audio).len();
        let old = missing_audio_folder(&folder).unwrap().unwrap();
        let state = || async { missing_audio(&folder).await.unwrap().map(|missing| missing.state) };

        // Not connected: dismissing lasts only until the folder is back.
        assert_eq!(state().await, Some(MissingState::Unreachable));
        assert!(find_audio_to_transcribe(&folder).is_err());
        dismiss_missing_parts(&folder, true).unwrap();
        assert_eq!(state().await, None);
        assert_eq!(find_audio_to_transcribe(&folder).unwrap().1.len(), 3);
        std::fs::rename(dir.path().join("gone"), dir.path().join("drive")).unwrap();
        dismiss_missing_parts(&folder, false).unwrap();
        assert_eq!(state().await, None, "closed with the folder there");
        dismiss_missing_parts(&folder, true).unwrap();
        assert_eq!(state().await, Some(MissingState::Available));

        // The container is whole, but the sound in it is lost.
        let part = |i: usize| old.join(format!(".checkpoints/audio_chunk_{i:03}.mp4"));
        let whole = std::fs::read(part(1)).unwrap();
        let mut damaged = whole.clone();
        let sound = whole.windows(4).position(|name| name == b"mdat").unwrap() + 4;
        damaged[sound + 20_000..sound + 40_000].fill(0);
        std::fs::write(part(1), &damaged).unwrap();
        let deleted = std::fs::read(part(2)).unwrap();
        std::fs::remove_file(part(2)).unwrap();
        // Something that is there but cannot be read now is not called damaged.
        std::fs::create_dir(part(2)).unwrap();
        assert!(!add_missing_parts(&folder).await.unwrap(), "not all of it");
        assert_eq!(state().await, Some(MissingState::Available));
        assert_eq!(find_audio_to_transcribe(&folder).unwrap().1.len(), 2, "still allowed");
        assert!(add_missing_parts(&folder).await.unwrap_err().to_string().contains("Check that the drive"));
        std::fs::remove_dir(part(2)).unwrap();
        let sound = [vec![true; 30], vec![false; 61], vec![true; 45]].concat();
        assert_eq!(seconds_with_sound(&audio), sound);
        assert_eq!(decode(&audio).len(), length);
        assert!(std::fs::read(part(1)).unwrap() == damaged && part(0).exists(), "the originals stay");
        let silent = silent_times(&folder).unwrap();
        assert!((silent[0].0 - 30.0).abs() < 0.2 && (silent[1].1 - 91.0).abs() < 0.2, "{silent:?}");

        // The audio stays, and the notice can be closed.
        let before = std::fs::read(&audio).unwrap();
        assert!(add_missing_parts(&folder).await.unwrap_err().to_string().contains("damaged or deleted"));
        assert!(std::fs::read(&audio).unwrap() == before);
        assert_eq!(state().await, Some(MissingState::Unreadable));
        dismiss_missing_parts(&folder, false).unwrap();
        assert_eq!(state().await, None);
        assert_eq!(find_audio_to_transcribe(&folder).unwrap(), (audio.clone(), silent));

        std::fs::write(part(1), &whole).unwrap();
        std::fs::write(part(2), &deleted).unwrap();
        assert!(add_missing_parts(&folder).await.unwrap());
        assert_eq!(seconds_with_sound(&audio), vec![true; 136]);
        assert!(!folder.join(".checkpoints").exists() && !old.exists());
    }

    #[tokio::test]
    async fn a_disk_that_wakes_up_at_stop_keeps_the_recording() {
        let dir = tempfile::tempdir().unwrap();
        let (saver, _) = record(dir.path(), &["10"]).await;
        // Stands in for the disk: the write at stop waits for this lock.
        let metadata = saver.metadata.clone();
        let (held, ready) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _held = metadata.lock().unwrap();
            held.send(()).unwrap();
            std::thread::sleep(Duration::from_secs(7));
        });
        ready.recv().unwrap();
        saver.secure_folder().await;
        assert!(!dir.path().join("default").exists());
    }

    #[tokio::test]
    async fn audio_written_when_the_app_ends_is_recovered() {
        use crate::audio::incremental_saver::{has_audio_checkpoints, recover_audio_from_checkpoints};
        for (steps, seconds) in [(vec!["30", "30", "12"], 72), (vec!["5"], 5)] {
            let dir = tempfile::tempdir().unwrap();
            let (saver, _) = record(dir.path(), &steps).await;
            saver.write_rest().await;
            let folder = saver.get_meeting_folder().unwrap();
            let path = folder.to_string_lossy().into_owned();
            assert!(has_audio_checkpoints(path.clone()).await.unwrap());
            let recovered = recover_audio_from_checkpoints(path, 48000).await.unwrap();
            assert_eq!(seconds_with_sound(&folder.join("audio.mp4")), vec![true; seconds]);
            assert!((recovered.estimated_duration_seconds - seconds as f64).abs() < 0.2, "{}", recovered.estimated_duration_seconds);
        }
    }

    #[tokio::test]
    async fn a_busy_writer_does_not_hold_up_the_last_audio() {
        use crate::audio::incremental_saver::recover_audio_from_checkpoints;
        let dir = tempfile::tempdir().unwrap();
        let (saver, _) = record(dir.path(), &["30", "12"]).await;
        let audio = saver.incremental_saver.clone().unwrap();
        // Still waiting behind the write.
        let (sender, receiver) = mpsc::unbounded_channel();
        sender.send(tone(3)).unwrap();
        *saver.queue.lock().await = Some(receiver);
        let (held, ready) = tokio::sync::oneshot::channel();
        *saver.writer.lock().unwrap() = Some(tokio::spawn(async move {
            let _audio = audio.lock().await;
            held.send(()).unwrap();
            std::future::pending::<()>().await;
        }));
        ready.await.unwrap();
        tokio::time::timeout(Duration::from_secs(3), saver.write_rest()).await.unwrap();
        let folder = saver.get_meeting_folder().unwrap();
        recover_audio_from_checkpoints(folder.to_string_lossy().into_owned(), 48000).await.unwrap();
        assert_eq!(seconds_with_sound(&folder.join("audio.mp4")), vec![true; 45]);
    }

    #[tokio::test]
    async fn the_last_audio_is_never_in_the_recording_twice() {
        use crate::audio::incremental_saver::recover_audio_from_checkpoints;
        let dir = tempfile::tempdir().unwrap();
        // A normal stop writes it too, then saves it as a part.
        let (saver, _) = record(dir.path(), &["30", "12", "stop"]).await;
        saver.write_rest().await;
        let parts = saver.get_meeting_folder().unwrap().join(".checkpoints");
        let raw = std::fs::read(parts.join("audio_chunk_001.f32")).unwrap();
        assert_eq!(finish(&saver).await, vec![true; 42]);

        // The app ended after that save, before the raw part was removed.
        let (saver, _) = record(dir.path(), &["30", "30"]).await;
        let folder = saver.get_meeting_folder().unwrap();
        std::fs::write(folder.join(".checkpoints/audio_chunk_001.f32"), raw).unwrap();
        recover_audio_from_checkpoints(folder.to_string_lossy().into_owned(), 48000).await.unwrap();
        assert_eq!(seconds_with_sound(&folder.join("audio.mp4")), vec![true; 42]);
    }

    #[tokio::test]
    async fn last_audio_that_cannot_be_recovered_is_kept() {
        use crate::audio::incremental_saver::{cleanup_checkpoints, recover_audio_from_checkpoints};
        let dir = tempfile::tempdir().unwrap();
        let (saver, _) = record(dir.path(), &["30", "12"]).await;
        saver.write_rest().await;
        let folder = saver.get_meeting_folder().unwrap();
        let path = folder.to_string_lossy().into_owned();
        // A folder in the way of the encoded part.
        std::fs::create_dir(folder.join(".checkpoints/audio_chunk_001.tmp")).unwrap();
        assert_eq!(recover_audio_from_checkpoints(path.clone(), 48000).await.unwrap().status, "success");
        cleanup_checkpoints(path).await.unwrap();
        assert!(folder.join(".checkpoints/audio_chunk_001.f32").exists());
    }

    #[tokio::test]
    async fn a_drive_lost_just_before_the_stop_moves_the_recording() {
        let dir = tempfile::tempdir().unwrap();
        let (saver, moves) = record(dir.path(), &["30", "10", "-", "stop"]).await;
        assert_eq!(finish(&saver).await, [vec![false; 30], vec![true; 10]].concat());
        assert_eq!(moves.len(), 1);
    }

    #[tokio::test]
    async fn a_crash_after_the_move_recovers_and_a_missing_part_is_silent() {
        let dir = tempfile::tempdir().unwrap();
        let (saver, _) = record(dir.path(), &["30", "30", "-", "30", "5"]).await;
        std::fs::rename(dir.path().join("gone"), dir.path().join("drive")).unwrap();
        let old = std::fs::read_dir(dir.path().join("drive")).unwrap().next().unwrap().unwrap().path();
        std::fs::remove_file(old.join(".checkpoints/audio_chunk_001.mp4")).unwrap();

        let folder = saver.get_meeting_folder().unwrap();
        let recovered = crate::audio::incremental_saver::recover_audio_from_checkpoints(folder.to_string_lossy().into_owned(), 48000).await.unwrap();
        assert_eq!(recovered.status, "success");
        assert_eq!(seconds_with_sound(&folder.join("audio.mp4")), [vec![true; 30], vec![false; 30], vec![true; 35]].concat());
        crate::audio::incremental_saver::cleanup_checkpoints(folder.to_string_lossy().into_owned()).await.unwrap();
        assert_eq!(missing_audio_folder(&folder).unwrap(), Some(old), "can still be added");
    }
}
