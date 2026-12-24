use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;
use anyhow::{Result, anyhow};
use log::{info, warn, error};
use super::encode::encode_single_audio;
use super::import::extract_duration_from_metadata;
use super::recording_state::AudioChunk;
use serde::{Serialize, Deserialize};

use super::ffmpeg::find_ffmpeg_path;

/// Audio data without device type (we only store mixed audio)
#[derive(Clone)]
struct AudioData {
    data: Vec<f32>,
    // sample_rate: u32,
}

/// A dead network share can hang a write for minutes; past this it counts as
/// lost. Long enough for a busy machine to encode a part.
pub(super) const WRITE_TIMEOUT: Duration = Duration::from_secs(30);
/// For copying all earlier parts back at stop, which has 300 s for the whole
/// save. A drive that needs longer counts as gone for the parts left.
const RESTORE_BUDGET: Duration = Duration::from_secs(90);
/// Failed writes in a row before the folder counts as lost.
const MAX_FAILURES: u32 = 2;
const SAMPLE_RATE: u32 = 48000;
/// In .checkpoints of a recording that changed folders: the parts left in the
/// first one. After the save it lists those that are silent in audio.mp4, and
/// .checkpoints stays, so they can be added later.
const EARLIER_PARTS_FILE: &str = "earlier_parts.json";
/// The extension of a last part written as raw f32 samples when the app ended.
const RAW_PART: &str = "f32";

#[derive(Serialize, Deserialize)]
struct EarlierPart {
    path: PathBuf,
    samples: usize,
    /// Its folder answers, but the part is gone from it or does not play.
    #[serde(default)]
    unreadable: bool,
    /// The user closed the notice about it.
    #[serde(default)]
    dismissed: bool,
    /// Closed while its folder was not there: the notice returns with the folder.
    #[serde(default)]
    until_connected: bool,
}

/// Runs a file operation off the async threads and stops waiting for it after `limit`.
pub(super) async fn timed<T: Send + 'static>(
    limit: Duration,
    operation: impl FnOnce() -> Result<T> + Send + 'static,
) -> Result<T> {
    match tokio::time::timeout(limit, tokio::task::spawn_blocking(operation)).await {
        Ok(done) => done?,
        Err(_) => Err(std::io::Error::from(std::io::ErrorKind::TimedOut).into()),
    }
}

pub(super) fn timed_out(error: &anyhow::Error) -> bool {
    error.downcast_ref::<std::io::Error>().is_some_and(|e| e.kind() == std::io::ErrorKind::TimedOut)
}

/// Incremental audio saver that writes checkpoints every 30 seconds
/// to minimize memory usage and enable crash recovery
pub struct IncrementalAudioSaver {
    checkpoint_buffer: Vec<AudioData>,
    checkpoint_interval_samples: usize,  // 30s at 48kHz = 1,440,000 samples
    checkpoint_count: u32,
    checkpoints_dir: PathBuf,
    meeting_folder: PathBuf,
    sample_rate: u32,
    part_samples: Vec<usize>,
    next_write_samples: usize,
    failures: u32,
    attempts: u32,
    pub(super) restore_budget: Duration,
    moved_from: Option<PathBuf>,
}

impl IncrementalAudioSaver {
    /// Create a new incremental saver
    ///
    /// # Arguments
    /// * `meeting_folder` - Path to the meeting folder (contains .checkpoints/)
    /// * `sample_rate` - Sample rate of audio (typically 48000)
    pub fn new(meeting_folder: PathBuf, sample_rate: u32) -> Result<Self> {
        let checkpoints_dir = meeting_folder.join(".checkpoints");

        // Verify checkpoints directory exists
        if !checkpoints_dir.exists() {
            return Err(anyhow!("Checkpoints directory does not exist: {}", checkpoints_dir.display()));
        }

        Ok(Self {
            checkpoint_buffer: Vec::new(),
            checkpoint_interval_samples: sample_rate as usize * 30, // 30 seconds
            checkpoint_count: 0,
            checkpoints_dir,
            meeting_folder,
            sample_rate,
            part_samples: Vec::new(),
            next_write_samples: sample_rate as usize * 30,
            failures: 0,
            attempts: 0,
            restore_budget: RESTORE_BUDGET,
            moved_from: None,
        })
    }

    /// Add an audio chunk to the buffer
    /// Automatically saves a checkpoint when buffer reaches 30 seconds
    pub async fn add_chunk(&mut self, chunk: AudioChunk) -> Result<()> {
        let audio_data = AudioData {
            data: chunk.data,
            // sample_rate: chunk.sample_rate,
        };

        self.checkpoint_buffer.push(audio_data);
        self.write_if_due().await
    }

    /// Adds a chunk without saving a checkpoint, for `write_rest`.
    pub(super) fn keep_chunk(&mut self, chunk: AudioChunk) {
        self.checkpoint_buffer.push(AudioData { data: chunk.data });
    }

    /// Saves a checkpoint when 30 seconds are waiting. After a failed write the
    /// audio stays in the buffer and goes into the next try.
    pub(super) async fn write_if_due(&mut self) -> Result<()> {
        // Calculate total samples in buffer
        let total_samples: usize = self.checkpoint_buffer
            .iter()
            .map(|c| c.data.len())
            .sum();

        // Save checkpoint when buffer reaches threshold (30 seconds)
        if total_samples >= self.next_write_samples {
            if let Err(e) = self.save_checkpoint().await {
                let wait = if self.folder_lost() { 30 } else { 5 };
                self.next_write_samples = total_samples + self.sample_rate as usize * wait;
                return Err(e);
            }
            self.checkpoint_buffer.clear();
            self.next_write_samples = self.checkpoint_interval_samples;
        }

        Ok(())
    }

    /// Writes the audio still in memory, for when the app ends before the save.
    /// As raw samples: there is little time left, and Windows may not start
    /// ffmpeg while it signs out. The recovery makes a normal part of it.
    pub(super) async fn write_rest(&self) -> Result<()> {
        let audio: Vec<f32> = self.checkpoint_buffer.iter().flat_map(|c| &c.data).copied().collect();
        if audio.is_empty() {
            return Ok(());
        }
        let part = self.checkpoints_dir.join(format!("audio_chunk_{:03}.{}", self.checkpoint_count, RAW_PART));
        let seconds = audio.len() as f32 / self.sample_rate as f32;
        timed(WRITE_TIMEOUT, move || Ok(std::fs::write(part, bytemuck::cast_slice(&audio))?)).await?;
        info!("Wrote the last {:.2}s of audio", seconds);
        Ok(())
    }

    pub(super) fn folder_lost(&self) -> bool {
        self.failures >= MAX_FAILURES
    }

    /// Goes on in another meeting folder, noting where the parts so far are.
    pub(super) fn move_to(&mut self, meeting_folder: PathBuf) -> Result<()> {
        let checkpoints_dir = meeting_folder.join(".checkpoints");
        let parts: Vec<EarlierPart> = self.part_samples.iter().enumerate()
            .map(|(i, &samples)| EarlierPart { path: self.checkpoints_dir.join(format!("audio_chunk_{:03}.mp4", i)), samples, unreadable: false, dismissed: false, until_connected: false })
            .collect();
        write_earlier_parts(&checkpoints_dir, &parts)?;
        self.checkpoints_dir = checkpoints_dir;
        self.moved_from = Some(std::mem::replace(&mut self.meeting_folder, meeting_folder));
        self.failures = 0;
        self.next_write_samples = self.checkpoint_interval_samples;
        Ok(())
    }

    /// Save current buffer as a checkpoint file
    async fn save_checkpoint(&mut self) -> Result<()> {
        // Concatenate all chunks in buffer
        let audio_data: Vec<f32> = self.checkpoint_buffer
            .iter()
            .flat_map(|c| &c.data)
            .cloned()
            .collect();

        if audio_data.is_empty() {
            warn!("Attempted to save empty checkpoint, skipping");
            return Ok(());
        }

        // Generate checkpoint filename
        let checkpoint_path = self.checkpoints_dir
            .join(format!("audio_chunk_{:03}.mp4", self.checkpoint_count));

        // Encode and save checkpoint
        let samples = audio_data.len();
        let sample_rate = self.sample_rate;
        let limit = WRITE_TIMEOUT + Duration::from_secs(samples as u64 / (sample_rate as u64 * 10));
        // Each try has its own file, so one given up on cannot disturb the next,
        // and a part has its name only once it is complete.
        self.attempts += 1;
        let attempt_path = self.checkpoints_dir.join(format!("attempt_{}.tmp", self.attempts));
        let given_up = Arc::new(AtomicBool::new(false));
        let stop = given_up.clone();
        let written = timed(limit, move || {
            encode_single_audio(bytemuck::cast_slice(&audio_data), sample_rate, 1, &attempt_path)?;
            anyhow::ensure!(!stop.load(Ordering::SeqCst), "finished too late");
            Ok(std::fs::rename(&attempt_path, &checkpoint_path)?)
        }).await;
        if let Err(e) = written {
            given_up.store(true, Ordering::SeqCst);
            self.failures = if timed_out(&e) { MAX_FAILURES } else { self.failures + 1 };
            return Err(e);
        }

        // Not in the write above: one left behind when the app ends would remove
        // a raw part that has more audio than it saved.
        let _ = std::fs::remove_file(self.checkpoints_dir.join(format!("audio_chunk_{:03}.{}", self.checkpoint_count, RAW_PART)));

        let duration_seconds = samples as f32 / self.sample_rate as f32;
        self.failures = 0;
        self.part_samples.push(samples);
        self.checkpoint_count += 1;

        info!("Saved checkpoint {}: {:.2}s of audio ({} samples)",
              self.checkpoint_count,
              duration_seconds,
              samples);

        Ok(())
    }

    /// Finalize the recording: save final checkpoint, merge all checkpoints, cleanup
    ///
    /// Returns the path to the final merged audio.mp4 file
    pub async fn finalize(&mut self) -> Result<PathBuf> {
        info!("Finalizing incremental recording...");

        // Save final buffer if not empty
        if !self.checkpoint_buffer.is_empty() {
            info!("Saving final checkpoint with remaining {} chunks", self.checkpoint_buffer.len());
            while let Err(e) = self.save_checkpoint().await {
                warn!("Failed to save the final checkpoint: {}", e);
                if self.folder_lost() {
                    return Err(e);
                }
            }
            self.checkpoint_buffer.clear();
        }

        if self.checkpoint_count == 0 {
            return Err(anyhow!("No audio checkpoints to merge - recording may have failed"));
        }

        let missing = restore_earlier_parts(&self.checkpoints_dir, self.restore_budget).await?;
        if self.moved_from.is_some() {
            write_earlier_parts(&self.checkpoints_dir, &missing)?;
        }

        // Merge all checkpoints using FFmpeg concat
        let final_audio_path = self.meeting_folder.join("audio.mp4");
        Self::merge_checkpoints(&self.checkpoints_dir, self.checkpoint_count, &final_audio_path).await?;

        if !missing.is_empty() {
            info!("Finalized recording, keeping the checkpoints until the missing parts are added");
            return Ok(final_audio_path);
        }

        // Clean up checkpoints directory
        info!("Cleaning up {} checkpoint files", self.checkpoint_count);
        if let Err(_) = std::fs::remove_dir_all(&self.checkpoints_dir) {
            warn!("Failed to clean up checkpoints");
            // Non-fatal - user can manually delete
        }

        if let Some(old) = self.moved_from.take() {
            clean_up_moved_folder(old).await;
        }

        info!("Finalized recording");

        Ok(final_audio_path)
    }

    /// Merge all checkpoint files into final audio.mp4 using FFmpeg concat
    /// Uses concat demuxer for fast merging without re-encoding
    async fn merge_checkpoints(checkpoints_dir: &Path, count: u32, output: &Path) -> Result<()> {
        info!("Merging {} checkpoints into final audio file...", count);

        // Create concat list file for FFmpeg
        let list_file = checkpoints_dir.join("concat_list.txt");
        let mut list_content = String::new();

        for i in 0..count {
            let checkpoint_path = checkpoints_dir
                .join(format!("audio_chunk_{:03}.mp4", i));

            // Verify checkpoint exists
            if !checkpoint_path.exists() {
                return Err(anyhow!("Checkpoint file missing: {}", checkpoint_path.display()));
            }

            // Use absolute path for FFmpeg (required for safe mode)
            let abs_path = checkpoint_path.canonicalize()?;
            list_content.push_str(&format!("file '{}'\n", abs_path.display()));
        }

        std::fs::write(&list_file, list_content)?;

        let ffmpeg_path = find_ffmpeg_path()
            .ok_or_else(|| anyhow!("FFmpeg not found. Please install FFmpeg to finalize recordings."))?;
        info!("FFmpeg selected");

        // Run FFmpeg concat command
        // Using concat demuxer with copy codec for fast merging (no re-encoding)
        
        let mut command = std::process::Command::new(ffmpeg_path);
        
        command.args(&[
            "-f", "concat",          // Use concat demuxer
            "-safe", "0",            // Allow absolute paths
            "-i", list_file.to_str().unwrap(),
            "-c", "copy",            // Copy codec - no re-encoding!
            "-f", "mp4",
            "-y",                    // Overwrite output file
            output.to_str().unwrap()
        ]);

        // Hide console window on Windows to prevent CMD popup during finalization
        #[cfg(target_os = "windows")]
        {
            use std::os::windows::process::CommandExt;
            const CREATE_NO_WINDOW: u32 = 0x08000000;
            command.creation_flags(CREATE_NO_WINDOW);
        }

        let ffmpeg_output = command.output()?;

        if !ffmpeg_output.status.success() {
            let stderr = String::from_utf8_lossy(&ffmpeg_output.stderr);
            error!("FFmpeg merge failed");
            return Err(anyhow!("FFmpeg concat failed: {}", stderr));
        }

        // Verify output file was created
        if !output.exists() {
            return Err(anyhow!("Merged audio file was not created: {}", output.display()));
        }

        info!("Successfully merged {} checkpoints", count);

        Ok(())
    }

    /// Get the meeting folder path
    pub fn get_meeting_folder(&self) -> &PathBuf {
        &self.meeting_folder
    }

    /// Get current checkpoint count
    pub fn get_checkpoint_count(&self) -> u32 {
        self.checkpoint_count
    }
}

/// Puts the parts listed in EARLIER_PARTS_FILE next to the later ones, under
/// the names the merge expects. A part that cannot be read becomes silence of
/// the same length, so transcript times still match. Returns the parts not read.
async fn restore_earlier_parts(checkpoints_dir: &Path, budget: Duration) -> Result<Vec<EarlierPart>> {
    let parts = read_earlier_parts(checkpoints_dir)?;
    let started = std::time::Instant::now();
    let mut answering = true;
    let mut last_silence: Option<(usize, PathBuf)> = None;
    let mut missing = Vec::new();
    for EarlierPart { path, samples, mut unreadable, dismissed, until_connected } in parts {
        let target = checkpoints_dir.join(path.file_name().unwrap_or_default());
        let left = budget.saturating_sub(started.elapsed());
        if answering && !left.is_zero() {
            let copied = checkpoints_dir.join("earlier_part.tmp");
            let (path, copy_to) = (path.clone(), copied.clone());
            // Renamed here, so a copy given up on cannot replace the silence later.
            let read = timed(left.min(WRITE_TIMEOUT), move || {
                let part = match std::fs::read(&path) {
                    Ok(part) => part,
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound && path.parent().is_some_and(Path::is_dir) => {
                        warn!("An earlier part of the recording was deleted");
                        return Ok(false);
                    }
                    // Locked, no access, offline: it may be fine later.
                    Err(e) => return Err(e.into()),
                };
                if let Err(e) = check_part(&part, samples) {
                    warn!("An earlier part of the recording is damaged: {}", e);
                    return Ok(false);
                }
                std::fs::write(&copy_to, part)?;
                Ok(true)
            }).await;
            match read.and_then(|whole| if whole { std::fs::rename(&copied, &target)?; Ok(true) } else { Ok(false) }) {
                Ok(true) => continue,
                Ok(false) => unreadable = true,
                Err(e) => {
                    warn!("Cannot read an earlier part of the recording: {}", e);
                    answering = !timed_out(&e);
                }
            }
        }
        missing.push(EarlierPart { path, samples, unreadable, dismissed, until_connected });
        // A run before this one may have copied it.
        if !std::fs::read(&target).is_ok_and(|part| check_part(&part, samples).is_ok()) {
            let silence = checkpoints_dir.join("silence.tmp");
            // Encoding takes a quarter of a second, too long for hundreds of parts.
            match &last_silence {
                Some((length, file)) if *length == samples => { std::fs::copy(file, &silence)?; }
                _ => encode_single_audio(bytemuck::cast_slice(&vec![0f32; samples]), SAMPLE_RATE, 1, &silence)?,
            }
            std::fs::rename(&silence, &target)?;
            last_silence = Some((samples, target));
        }
    }
    if !missing.is_empty() {
        warn!("{} earlier parts of the recording are missing and are silent in the audio", missing.len());
    }
    Ok(missing)
}

/// Whether all of a part plays. The merge skips a part it cannot open, which
/// moves everything after it, and copies damaged sound as it is.
fn check_part(part: &[u8], samples: usize) -> Result<()> {
    use symphonia::core::{codecs::DecoderOptions, errors::Error, io::MediaSourceStream};
    let stream = MediaSourceStream::new(Box::new(std::io::Cursor::new(part.to_vec())), Default::default());
    let mut format = symphonia::default::get_probe()
        .format(&Default::default(), stream, &Default::default(), &Default::default())?.format;
    let track = format.default_track().ok_or_else(|| anyhow!("no audio in it"))?;
    let mut decoder = symphonia::default::get_codecs().make(&track.codec_params, &DecoderOptions::default())?;
    let mut decoded = 0;
    loop {
        match format.next_packet() {
            // Lost disk blocks read as zeros, which decode as silence.
            Ok(packet) if packet.data.iter().all(|&byte| byte == 0) => return Err(anyhow!("empty sound data")),
            Ok(packet) => decoded += decoder.decode(&packet)?.frames(),
            Err(Error::IoError(e)) if e.kind() == std::io::ErrorKind::UnexpectedEof => break,
            Err(e) => return Err(e.into()),
        }
    }
    // The encoder adds up to a few thousand samples.
    anyhow::ensure!(decoded >= samples && decoded - samples < SAMPLE_RATE as usize / 2, "{} samples instead of {}", decoded, samples);
    Ok(())
}

fn read_earlier_parts(checkpoints_dir: &Path) -> Result<Vec<EarlierPart>> {
    match std::fs::read(checkpoints_dir.join(EARLIER_PARTS_FILE)) {
        Ok(bytes) => Ok(serde_json::from_slice(&bytes)?),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(e) => Err(e.into()),
    }
}

fn write_earlier_parts(checkpoints_dir: &Path, parts: &[EarlierPart]) -> Result<()> {
    let temp = checkpoints_dir.join("earlier_parts.tmp");
    std::fs::write(&temp, serde_json::to_vec(parts)?)?;
    Ok(std::fs::rename(&temp, checkpoints_dir.join(EARLIER_PARTS_FILE))?)
}

/// The folder a recording started in, when it still has parts that are silent
/// in the meeting's audio.
pub(super) fn missing_audio_folder(meeting_folder: &Path) -> Result<Option<PathBuf>> {
    let missing = read_earlier_parts(&meeting_folder.join(".checkpoints"))?;
    // <folder>/.checkpoints/<part>
    Ok(missing.first().and_then(|part| part.path.ancestors().nth(2)).map(Path::to_path_buf))
}

/// Whether the user has yet to add or dismiss a silent part of the audio.
pub(super) fn missing_audio_is_open(meeting_folder: &Path) -> Result<bool> {
    Ok(read_earlier_parts(&meeting_folder.join(".checkpoints"))?.iter().any(|part| !part.dismissed))
}

/// The seconds of the meeting's audio that are silent because a part is missing.
pub(super) fn silent_times(meeting_folder: &Path) -> Result<Vec<(f64, f64)>> {
    let checkpoints_dir = meeting_folder.join(".checkpoints");
    let missing = read_earlier_parts(&checkpoints_dir)?;
    let (mut times, mut start) = (Vec::new(), 0.0);
    for i in 0.. {
        if times.len() == missing.len() {
            break;
        }
        let name = format!("audio_chunk_{:03}.mp4", i);
        // A part's length counts the AAC encoder's lead-in; the merged audio's does not.
        let end = start + extract_duration_from_metadata(&checkpoints_dir.join(&name))? - 1024.0 / SAMPLE_RATE as f64;
        if missing.iter().any(|part| part.path.ends_with(&name)) {
            times.push((start, end));
        }
        start = end;
    }
    Ok(times)
}

/// Makes the audio again with the missing parts that can be read in their
/// place; the others stay silent and listed. The current audio stays as it is
/// until the new audio is complete, and the originals until all are added.
/// Returns whether they are.
pub(super) async fn add_missing_parts(meeting_folder: &Path) -> Result<bool> {
    let Some(old) = missing_audio_folder(meeting_folder)? else { return Ok(true) };
    let checkpoints_dir = meeting_folder.join(".checkpoints");
    let listed = read_earlier_parts(&checkpoints_dir)?.len();
    let missing = restore_earlier_parts(&checkpoints_dir, Duration::MAX).await?;
    if missing.len() == listed {
        write_earlier_parts(&checkpoints_dir, &missing)?;
        return Err(match missing.iter().find(|part| !part.unreadable) {
            Some(part) => anyhow!("Cannot read {}. Check that the drive is connected and try again. Nothing was changed.", part.path.display()),
            None => anyhow!("The files in {} are damaged or deleted. Nothing was changed.", old.display()),
        });
    }
    let audio = meeting_folder.join("audio.mp4");
    let merged = checkpoints_dir.join("merged.tmp");
    let count = (0..).take_while(|i| checkpoints_dir.join(format!("audio_chunk_{:03}.mp4", i)).exists()).count();
    IncrementalAudioSaver::merge_checkpoints(&checkpoints_dir, count as u32, &merged).await?;
    // FFmpeg skips a part it cannot read and still succeeds.
    let checked = audio.exists();
    if checked {
        let (before, after) = (extract_duration_from_metadata(&audio)?, extract_duration_from_metadata(&merged)?);
        anyhow::ensure!((before - after).abs() < 1.0, "The new audio is {:.0} s long instead of {:.0} s. Nothing was changed.", after, before);
    }
    std::fs::rename(&merged, &audio)?;
    write_earlier_parts(&checkpoints_dir, &missing)?;
    info!("Added {} missing parts to the recording, {} left", listed - missing.len(), missing.len());
    if !missing.is_empty() {
        return Ok(false);
    }
    if let Err(e) = cleanup_checkpoints(meeting_folder.to_string_lossy().into_owned()).await {
        warn!("Failed to clean up checkpoints: {}", e);
    }
    if checked {
        clean_up_moved_folder(old).await;
    }
    Ok(true)
}

async fn clean_up_moved_folder(folder: PathBuf) {
    if let Err(e) = timed(WRITE_TIMEOUT, move || remove_moved_folder(&folder)).await {
        warn!("Failed to clean up the folder the recording started in: {}", e);
    }
}

#[derive(Debug, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
pub(super) enum MissingState {
    /// The folder is there, so adding is worth a try.
    Available,
    /// The folder is not there, most likely a drive that is not connected.
    Unreachable,
    /// Every part left is damaged or deleted.
    Unreadable,
}

#[derive(Debug, Serialize)]
pub struct MissingAudio {
    folder: PathBuf,
    seconds: usize,
    pub(super) state: MissingState,
}

/// What the notice about a saved meeting's missing audio says, or None when it
/// is not shown.
pub(super) async fn missing_audio(meeting_folder: &Path) -> Result<Option<MissingAudio>> {
    let Some(folder) = missing_audio_folder(meeting_folder)? else { return Ok(None) };
    let parts = read_earlier_parts(&meeting_folder.join(".checkpoints"))?;
    let originals = folder.join(".checkpoints");
    let state = if parts.iter().all(|part| part.unreadable) {
        MissingState::Unreadable
    } else if timed(Duration::from_secs(5), move || Ok(originals.is_dir())).await.unwrap_or(false) {
        MissingState::Available
    } else {
        MissingState::Unreachable
    };
    let back = state != MissingState::Unreachable && parts.iter().any(|part| part.until_connected);
    if parts.iter().all(|part| part.dismissed) && !back {
        return Ok(None);
    }
    let seconds = parts.iter().map(|part| part.samples).sum::<usize>() / SAMPLE_RATE as usize;
    Ok(Some(MissingAudio { folder, seconds, state }))
}

/// Closes the notice, for good or until the folder is connected again. The
/// list, the parts and the originals all stay.
pub(super) fn dismiss_missing_parts(meeting_folder: &Path, until_connected: bool) -> Result<()> {
    let checkpoints_dir = meeting_folder.join(".checkpoints");
    let mut parts = read_earlier_parts(&checkpoints_dir)?;
    for part in &mut parts {
        (part.dismissed, part.until_connected) = (true, until_connected);
    }
    write_earlier_parts(&checkpoints_dir, &parts)
}

#[tauri::command]
pub async fn get_missing_audio(meeting_folder: String) -> Result<Option<MissingAudio>, String> {
    missing_audio(Path::new(&meeting_folder)).await.map_err(|e| format!("Failed to check for missing audio: {}", e))
}

#[tauri::command]
pub async fn dismiss_missing_audio(meeting_folder: String, until_connected: bool) -> Result<(), String> {
    let _guard = super::retranscription::RetranscriptionGuard::acquire_for_restore()?;
    dismiss_missing_parts(Path::new(&meeting_folder), until_connected).map_err(|e| e.to_string())
}

/// Adds the parts that were missing when the meeting was saved.
#[tauri::command]
pub async fn add_missing_audio(meeting_folder: String) -> Result<bool, String> {
    // Also keeps a second click out while the first one works.
    let _guard = super::retranscription::RetranscriptionGuard::acquire_for_restore()?;
    add_missing_parts(Path::new(&meeting_folder)).await.map_err(|e| {
        warn!("Failed to add the missing audio: {}", e);
        e.to_string()
    })
}

/// Removes what a recording that moved left behind, once all of it is in the
/// new folder. Files it does not know keep the folder.
fn remove_moved_folder(folder: &Path) -> Result<()> {
    std::fs::remove_dir_all(folder.join(".checkpoints"))?;
    for file in ["metadata.json", super::recording_saver::JOURNAL_FILE, crate::diarization::voiceprints::LIVE_VOICES_FILE] {
        let _ = std::fs::remove_file(folder.join(file));
    }
    std::fs::remove_dir(folder)?;
    Ok(())
}

/// Audio recovery status for transcript recovery feature
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AudioRecoveryStatus {
    pub status: String, // "success" | "partial" | "failed" | "none"
    pub chunk_count: u32,
    pub estimated_duration_seconds: f64,
    pub audio_file_path: Option<String>,
    pub message: String,
}

/// Makes a normal part of the audio written when the app ended.
fn encode_raw_parts(checkpoints_dir: &Path) -> Result<()> {
    for entry in std::fs::read_dir(checkpoints_dir)? {
        let raw = entry?.path();
        if raw.extension().and_then(|s| s.to_str()) != Some(RAW_PART) {
            continue;
        }
        let mut bytes = std::fs::read(&raw)?;
        // A write cut off by the sign-out can end inside a sample.
        bytes.truncate(bytes.len() / 4 * 4);
        if !bytes.is_empty() {
            let encoded = raw.with_extension("tmp");
            encode_single_audio(&bytes, SAMPLE_RATE, 1, &encoded)?;
            std::fs::rename(&encoded, raw.with_extension("mp4"))?;
        }
        std::fs::remove_file(&raw)?;
    }
    Ok(())
}

/// Marks a recovered meeting's metadata.json completed, with the recovered
/// audio's length when known. Left alone when the file is missing or unreadable.
fn mark_recovered(folder: &Path, duration_seconds: Option<f64>) {
    let path = folder.join("metadata.json");
    let Some(mut value) = std::fs::read(&path)
        .ok()
        .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok())
    else {
        return;
    };
    let Some(obj) = value.as_object_mut() else { return };
    obj.insert("status".to_string(), serde_json::json!("completed"));
    if obj.get("completed_at").map_or(true, |v| v.is_null()) {
        obj.insert("completed_at".to_string(), serde_json::json!(chrono::Utc::now().to_rfc3339()));
    }
    if let Some(seconds) = duration_seconds {
        obj.insert("duration_seconds".to_string(), serde_json::json!(seconds));
    }
    let temp = folder.join(".metadata.json.tmp");
    let written = serde_json::to_vec_pretty(&value)
        .map_err(std::io::Error::from)
        .and_then(|bytes| std::fs::write(&temp, bytes))
        .and_then(|_| std::fs::rename(&temp, &path));
    if let Err(e) = written {
        warn!("Failed to mark the recovered meeting completed: {}", e);
    }
}

/// Recover audio from checkpoint files
/// This is called by the transcript recovery system to merge audio chunks after a crash
#[tauri::command]
pub async fn recover_audio_from_checkpoints(
    meeting_folder: String,
    _sample_rate: u32
) -> Result<AudioRecoveryStatus, String> {
    info!("Starting audio recovery");

    let folder_path = PathBuf::from(&meeting_folder);
    let checkpoints_dir = folder_path.join(".checkpoints");

    // Before the audio, which can be missing: the transcript save that
    // follows reads the folds this writes, as after a clean stop.
    match crate::diarization::voiceprints::finish_live_voices(&folder_path) {
        Ok(0) => {}
        Ok(folded) => info!("Recovered the meeting's voices and folded {} extra voices", folded),
        Err(e) => warn!("Failed to recover the meeting's voices: {}", e),
    }
    // After the folds, which it applies. Never for the meeting being
    // recorded: recovery can fall back to its folder, whose journal is in use.
    let live = super::recording_commands::live_meeting_folder().as_deref() == Some(folder_path.as_path());
    let rebuilt = if live {
        Ok(None)
    } else {
        super::recording_saver::rebuild_transcripts_from_journal(&folder_path)
    };
    match rebuilt {
        Ok(Some(lines)) => info!("Rebuilt transcripts.json from the journal ({} lines)", lines),
        Ok(None) => {}
        Err(e) => warn!("Failed to rebuild transcripts.json from the journal: {}", e),
    }
    // Recovery saves the meeting, so the folder stops claiming a recording.
    // Not the live one: recovery can fall back to its folder.
    if !live {
        mark_recovered(&folder_path, None);
    }

    // Check if checkpoints directory exists
    if !checkpoints_dir.exists() {
        info!("No checkpoints directory found");
        return Ok(AudioRecoveryStatus {
            status: "none".to_string(),
            chunk_count: 0,
            estimated_duration_seconds: 0.0,
            audio_file_path: None,
            message: "No audio checkpoints found".to_string(),
        });
    }

    if !live {
        let restored = restore_earlier_parts(&checkpoints_dir, Duration::MAX).await
            .and_then(|missing| write_earlier_parts(&checkpoints_dir, &missing));
        if let Err(e) = restored {
            warn!("Failed to restore the parts from before the folder change: {}", e);
        }
        if let Err(e) = encode_raw_parts(&checkpoints_dir) {
            error!("Failed to recover the last audio before the app ended: {}", e);
        }
    }

    // Scan for checkpoint files
    let mut checkpoint_files: Vec<_> = std::fs::read_dir(&checkpoints_dir)
        .map_err(|e| format!("Failed to read checkpoints directory: {}", e))?
        .filter_map(|entry| entry.ok())
        .filter(|entry| {
            entry.path().extension().and_then(|s| s.to_str()) == Some("mp4")
        })
        .collect();

    if checkpoint_files.is_empty() {
        info!("No checkpoint files found");
        return Ok(AudioRecoveryStatus {
            status: "none".to_string(),
            chunk_count: 0,
            estimated_duration_seconds: 0.0,
            audio_file_path: None,
            message: "No audio checkpoint files found".to_string(),
        });
    }

    // Sort by filename (audio_chunk_000.mp4, audio_chunk_001.mp4, etc.)
    checkpoint_files.sort_by_key(|entry| entry.path());

    let chunk_count = checkpoint_files.len() as u32;
    let estimated_duration = (chunk_count as f64) * 30.0; // 30 seconds per chunk

    info!("Found {} checkpoint files, estimated duration: {:.2}s", chunk_count, estimated_duration);

    // Create FFmpeg concat file
    let concat_file_path = checkpoints_dir.join("concat_list.txt");
    let mut concat_content = String::new();

    for entry in &checkpoint_files {
        let path = entry.path().canonicalize()
            .map_err(|e| format!("Failed to canonicalize path: {}", e))?;
        concat_content.push_str(&format!("file '{}'\n", path.display()));
    }

    std::fs::write(&concat_file_path, concat_content)
        .map_err(|e| format!("Failed to write concat file: {}", e))?;

    // Run FFmpeg to merge chunks
    let output_path = folder_path.join("audio.mp4");
    let output_path_str = output_path.to_str()
        .ok_or("Invalid output path")?
        .to_string();

    let ffmpeg_path = find_ffmpeg_path()
        .ok_or_else(|| "FFmpeg not found. Please install FFmpeg to recover audio.".to_string())?;
    info!("FFmpeg selected for recovery");

    let mut command = std::process::Command::new(ffmpeg_path);

    command.args(&[
        "-f", "concat",
        "-safe", "0",
        "-i", concat_file_path.to_str().unwrap(),
        "-c", "copy",
        "-y", // Overwrite if exists
        &output_path_str
    ]);

    // Hide console window on Windows
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x08000000;
        command.creation_flags(CREATE_NO_WINDOW);
    }

    let ffmpeg_result = command.output();

    match ffmpeg_result {
        Ok(output) if output.status.success() => {
            // Clean up concat file
            let _ = std::fs::remove_file(concat_file_path);
            let estimated_duration = extract_duration_from_metadata(&output_path).unwrap_or(estimated_duration);

            info!("Successfully recovered audio from {} checkpoints", chunk_count);
            if !live {
                mark_recovered(&folder_path, Some(estimated_duration));
            }

            Ok(AudioRecoveryStatus {
                status: "success".to_string(),
                chunk_count,
                estimated_duration_seconds: estimated_duration,
                audio_file_path: Some(output_path_str),
                message: format!("Successfully recovered {} audio chunks", chunk_count),
            })
        }
        Ok(output) => {
            let error = String::from_utf8_lossy(&output.stderr);
            error!("FFmpeg recovery failed");
            Ok(AudioRecoveryStatus {
                status: "failed".to_string(),
                chunk_count,
                estimated_duration_seconds: estimated_duration,
                audio_file_path: None,
                message: format!("FFmpeg failed: {}", error),
            })
        }
        Err(e) => {
            error!("Failed to run FFmpeg");
            Ok(AudioRecoveryStatus {
                status: "failed".to_string(),
                chunk_count,
                estimated_duration_seconds: estimated_duration,
                audio_file_path: None,
                message: format!("Failed to run FFmpeg: {}", e),
            })
        }
    }
}

/// Clean up checkpoint files after successful recording or recovery
/// This command is called by the frontend after successful save to clean up checkpoint files
#[tauri::command]
pub async fn cleanup_checkpoints(meeting_folder: String) -> Result<(), String> {
    info!("Cleaning up checkpoints");

    let folder_path = PathBuf::from(&meeting_folder);
    let checkpoints_dir = folder_path.join(".checkpoints");

    if !read_earlier_parts(&checkpoints_dir).is_ok_and(|missing| missing.is_empty()) {
        info!("Keeping the checkpoints until the missing parts are added");
        return Ok(());
    }

    if checkpoints_dir.exists() {
        // Still there when the recovery could not make a normal part of it.
        if std::fs::read_dir(&checkpoints_dir)
            .map_err(|e| format!("Failed to read checkpoints directory: {}", e))?
            .flatten()
            .any(|entry| entry.path().extension().and_then(|s| s.to_str()) == Some(RAW_PART))
        {
            warn!("Keeping the checkpoints: the last audio is not in the recording");
            return Ok(());
        }
        std::fs::remove_dir_all(&checkpoints_dir)
            .map_err(|e| format!("Failed to remove checkpoints directory: {}", e))?;
        info!("Successfully cleaned up checkpoints directory");
    } else {
        info!("No checkpoints directory to clean up");
    }

    Ok(())
}

/// Check if a meeting folder has audio checkpoint files
/// Returns true if .checkpoints/ directory exists and contains audio parts
#[tauri::command]
pub async fn has_audio_checkpoints(meeting_folder: String) -> Result<bool, String> {
    let folder_path = PathBuf::from(&meeting_folder);
    let checkpoints_dir = folder_path.join(".checkpoints");

    // Check if checkpoints directory exists
    if !checkpoints_dir.exists() {
        return Ok(false);
    }

    let has_parts = std::fs::read_dir(&checkpoints_dir)
        .map_err(|e| format!("Failed to read checkpoints directory: {}", e))?
        .filter_map(|entry| entry.ok())
        .any(|entry| {
            matches!(entry.path().extension().and_then(|s| s.to_str()), Some("mp4" | RAW_PART))
        });

    Ok(has_parts)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;
    use super::super::recording_state::DeviceType;

    #[tokio::test]
    async fn silent_times_fit_the_merged_audio_after_many_parts() {
        let meeting = tempdir().unwrap();
        let parts = meeting.path().join(".checkpoints");
        std::fs::create_dir(&parts).unwrap();
        let part = |i: usize| parts.join(format!("audio_chunk_{i:03}.mp4"));
        let tone: Vec<f32> = (0..49_500).map(|i| (i as f32 * 0.05).sin() * 0.5).collect();
        encode_single_audio(bytemuck::cast_slice(&tone), SAMPLE_RATE, 1, &part(0)).unwrap();
        (1..60).for_each(|i| { std::fs::copy(part(0), part(i)).unwrap(); });
        encode_single_audio(&[0; 49_500 * 4], SAMPLE_RATE, 1, &part(60)).unwrap();
        let lost = EarlierPart { path: part(60), samples: 49_500, unreadable: true, dismissed: true, until_connected: false };
        write_earlier_parts(&parts, &[lost]).unwrap();
        let merged = meeting.path().join("audio.mp4");
        IncrementalAudioSaver::merge_checkpoints(&parts, 61, &merged).await.unwrap();
        let audio = crate::audio::decoder::decode_audio_file(&merged).unwrap().samples;
        let sound_ends = audio.iter().rposition(|v| v.abs() > 0.1).unwrap() as f64 / SAMPLE_RATE as f64;
        let start = silent_times(meeting.path()).unwrap()[0].0;
        assert!((start - sound_ends).abs() < 0.05, "silent from {start}, sound until {sound_ends}");
    }

    #[tokio::test]
    async fn test_checkpoint_creation() {
        // Create temp meeting folder
        let temp_dir = tempdir().unwrap();
        let meeting_folder = temp_dir.path().join("Test_Meeting");
        std::fs::create_dir_all(&meeting_folder).unwrap();
        std::fs::create_dir_all(meeting_folder.join(".checkpoints")).unwrap();

        let mut saver = IncrementalAudioSaver::new(
            meeting_folder.clone(),
            48000
        ).unwrap();

        // Add 60 seconds worth of audio (should create 2 checkpoints)
        for i in 0..120 {  // 120 chunks of 0.5s each
            let chunk = AudioChunk {
                data: vec![0.5f32; 24000],  // 0.5s at 48kHz
                sample_rate: 48000,
                timestamp: i as f64 * 0.5,  // timestamp in seconds
                chunk_id: i as u64,
                device_type: DeviceType::Microphone,
            };
            saver.add_chunk(chunk).await.unwrap();
        }

        // Verify 2 checkpoints created
        assert_eq!(saver.checkpoint_count, 2);

        // Finalize and verify merge
        let final_path = saver.finalize().await.unwrap();
        assert!(final_path.exists());

        // Verify checkpoints directory deleted
        assert!(!meeting_folder.join(".checkpoints").exists());
    }

    #[tokio::test]
    async fn test_empty_recording() {
        let temp_dir = tempdir().unwrap();
        let meeting_folder = temp_dir.path().join("Empty_Test");
        std::fs::create_dir_all(&meeting_folder).unwrap();
        std::fs::create_dir_all(meeting_folder.join(".checkpoints")).unwrap();

        let mut saver = IncrementalAudioSaver::new(
            meeting_folder.clone(),
            48000
        ).unwrap();

        // Try to finalize without adding any chunks
        let result = saver.finalize().await;
        assert!(result.is_err());
        assert!(result.unwrap_err().to_string().contains("No audio checkpoints"));
    }
}

#[cfg(test)]
mod recovered_metadata_tests {
    use super::mark_recovered;

    #[test]
    fn a_recovered_meeting_is_marked_completed() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("metadata.json");
        std::fs::write(&path, r#"{"status":"recording","completed_at":null,"duration_seconds":null,"meeting_name":"Standup"}"#).unwrap();
        mark_recovered(dir.path(), None);
        mark_recovered(dir.path(), Some(42.5));
        let value: serde_json::Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(value["status"], "completed");
        assert!(value["completed_at"].is_string());
        assert_eq!(value["duration_seconds"], 42.5);
        assert_eq!(value["meeting_name"], "Standup");
    }

    #[test]
    fn a_folder_without_metadata_is_left_alone() {
        let dir = tempfile::tempdir().unwrap();
        mark_recovered(dir.path(), Some(1.0));
        assert!(!dir.path().join("metadata.json").exists());
    }
}
