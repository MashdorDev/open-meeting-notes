use std::sync::{Arc, Mutex};
use tokio::sync::Mutex as AsyncMutex;
use anyhow::Result;
use log::{info, warn, error};
use tauri::{AppHandle, Runtime, Emitter};
use tokio::sync::mpsc;
use serde::{Serialize, Deserialize};
use std::io::Write;
use std::path::{Path, PathBuf};

use super::recording_state::AudioChunk;
use super::audio_processing::create_meeting_folder;
use super::incremental_saver::IncrementalAudioSaver;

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
const JOURNAL_FILE: &str = "transcripts.jsonl";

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

/// New recording saver using incremental saving strategy
pub struct RecordingSaver {
    incremental_saver: Option<Arc<AsyncMutex<IncrementalAudioSaver>>>,
    meeting_folder: Option<PathBuf>,
    meeting_name: Option<String>,
    save_folder: Option<PathBuf>,
    metadata: Option<MeetingMetadata>,
    transcript_segments: Arc<Mutex<Vec<TranscriptSegment>>>,
    is_saving: Arc<Mutex<bool>>,
}

impl RecordingSaver {
    pub fn new() -> Self {
        Self {
            incremental_saver: None,
            meeting_folder: None,
            meeting_name: None,
            save_folder: None,
            metadata: None,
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

    /// Set device information in metadata
    pub fn set_device_info(&mut self, mic_name: Option<String>, sys_name: Option<String>) {
        if let Some(ref mut metadata) = self.metadata {
            metadata.devices.microphone = mic_name;
            metadata.devices.system_audio = sys_name;

            // Write updated metadata to disk if folder exists
            if let Some(folder) = &self.meeting_folder {
                let metadata_clone = metadata.clone();
                if let Err(_) = self.write_metadata(folder, &metadata_clone) {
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

        if let Some(folder) = &self.meeting_folder {
            let appended = serde_json::to_string(&segment).map_err(anyhow::Error::from).and_then(|mut line| {
                line.push('\n');
                let mut file = std::fs::OpenOptions::new().create(true).append(true).open(folder.join(JOURNAL_FILE))?;
                file.write_all(line.as_bytes())?;
                Ok(())
            });
            if let Err(e) = appended {
                warn!("Failed to append to the transcript journal: {}", e);
            }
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
        mut receiver: mpsc::UnboundedReceiver<AudioChunk>,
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

        tokio::spawn(async move {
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
                        if saver_guard.add_chunk(chunk).is_err() {
                            error!("Failed to add chunk to incremental saver");
                        }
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

        self.meeting_folder = Some(meeting_folder);
        self.metadata = Some(metadata);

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
        if let Some(folder) = &self.meeting_folder {
            if let Err(e) = self.write_transcripts_json(folder) {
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

        // Stop accumulation
        if let Ok(mut is_saving) = self.is_saving.lock() {
            *is_saving = false;
        }

        // Give time for final chunks
        tokio::time::sleep(tokio::time::Duration::from_millis(200)).await;

        // Before the audio: with audio saving off this is the only save.
        if let Some(folder) = &self.meeting_folder {
            if let Err(e) = self.write_transcripts_json(folder) {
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
            match saver.finalize().await {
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
        if let (Some(folder), Some(mut metadata)) = (&self.meeting_folder, self.metadata.clone()) {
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

            if let Err(e) = self.write_metadata(folder, &metadata) {
                error!("Failed to update metadata to completed");
                return Err(format!("Failed to update metadata: {}", e));
            }

            info!("✅ Metadata updated with duration: {:?}s", metadata.duration_seconds);
        }

        // Emit save event with audio and transcript paths
        let save_event = serde_json::json!({
            "audio_file": final_audio_path.to_string_lossy(),
            "transcript_file": self.meeting_folder.as_ref()
                .map(|f| f.join("transcripts.json").to_string_lossy().to_string()),
            "meeting_name": self.meeting_name,
            "meeting_folder": self.meeting_folder.as_ref()
                .map(|f| f.to_string_lossy().to_string())
        });

        if let Err(e) = app.emit("recording-saved", &save_event) {
            warn!("Failed to emit recording-saved event: {}", e);
        }

        // Clean up transcript segments
        if let Ok(mut segments) = self.transcript_segments.lock() {
            segments.clear();
        }

        Ok(Some(final_audio_path.to_string_lossy().to_string()))
    }

    /// Get the meeting folder path (for passing to backend)
    pub fn get_meeting_folder(&self) -> Option<&PathBuf> {
        self.meeting_folder.as_ref()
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
        let mut saver = RecordingSaver::new();
        saver.meeting_folder = Some(dir.path().to_path_buf());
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
        let mut saver = RecordingSaver::new();
        saver.meeting_folder = Some(dir.path().to_path_buf());
        saver.add_transcript_segment(line(1, "hello", None));
        saver.write_transcripts_json(dir.path()).unwrap();
        assert_eq!(saved(dir.path()).len(), 1);
        assert!(!dir.path().join(JOURNAL_FILE).exists());
    }
}
