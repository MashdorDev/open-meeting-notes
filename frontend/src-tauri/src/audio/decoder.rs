// Audio file decoder for retranscription feature
// Uses Symphonia to decode MP4/AAC audio files, with ffmpeg fallback for
// formats Symphonia can't handle (MKV, WebM, WMA)

use anyhow::{anyhow, Result};
use log::{debug, error, info, warn};
use rayon::prelude::*;
use std::borrow::Cow;
use std::collections::VecDeque;
use std::path::Path;
use std::process::{Command, Stdio};
use std::thread::JoinHandle;

use symphonia::core::audio::SampleBuffer;
use symphonia::core::codecs::{DecoderOptions, CODEC_TYPE_NULL};
use symphonia::core::formats::FormatOptions;
use symphonia::core::io::MediaSourceStream;
use symphonia::core::meta::MetadataOptions;
use symphonia::core::probe::Hint;

use super::audio_processing::{audio_to_mono, resample, resample_audio, resampled_len};
use super::ffmpeg::find_ffmpeg_path;

/// Extensions requiring ffmpeg pre-conversion (Symphonia lacks these demuxers/codecs)
const FFMPEG_ONLY_EXTENSIONS: &[&str] = &["mkv", "webm", "wma"];

const WHISPER_SAMPLE_RATE: u32 = 16000;

/// Mono samples above which audio is resampled in chunks (5 min at 48 kHz).
const LARGE_FILE_THRESHOLD: usize = 14_400_000;

/// Progress callback for long-running operations
/// Returns current progress (0-100) and a message
pub type ProgressCallback = Box<dyn Fn(u32, &str) + Send>;

/// Decoded audio data from a file
#[derive(Debug, Clone)]
pub struct DecodedAudio {
    /// Raw audio samples (interleaved if stereo)
    pub samples: Vec<f32>,
    /// Sample rate of the decoded audio
    pub sample_rate: u32,
    /// Number of channels (1 = mono, 2 = stereo)
    pub channels: u16,
    /// Duration in seconds
    pub duration_seconds: f64,
}

impl DecodedAudio {
    /// Convert decoded audio to Whisper-compatible 16kHz mono f32 format.
    ///
    /// Performs mono conversion, normalization, and resampling. Large files
    /// (>5 min at 48kHz) use chunked sinc resampling to keep memory bounded
    /// while preserving audio quality for downstream VAD and transcription.
    /// Consumes the decoded audio, so a mono file is converted in place
    /// rather than copied (a 78-minute recording held two 900 MB copies).
    pub fn to_whisper_format(self) -> Vec<f32> {
        self.to_whisper_format_with_progress(None)
    }

    /// Convert decoded audio to Whisper format with optional progress callback
    pub fn to_whisper_format_with_progress(self, progress_callback: Option<ProgressCallback>) -> Vec<f32> {
        // Step 1: Convert to mono if needed
        let mono_samples = if self.channels > 1 {
            info!(
                "Converting {} channels to mono ({} samples)",
                self.channels,
                self.samples.len()
            );
            audio_to_mono(&self.samples, self.channels)
        } else {
            self.samples
        };

        // Step 1.5: Normalize samples to valid range (-1.0 to 1.0)
        // Some audio files may have samples slightly outside this range
        let mono_samples = normalize_audio_samples(mono_samples);

        // Step 2: Resample to 16kHz if needed
        if self.sample_rate != WHISPER_SAMPLE_RATE {
            // Large files are processed in chunks through the sinc resampler
            // to keep memory bounded while preserving audio quality.
            // Linear interpolation (fast_resample) was removed because it lacks
            // an anti-aliasing filter, causing aliasing artifacts that make VAD
            // miss ~99% of speech in long recordings.
            let mut resampled = if mono_samples.len() > LARGE_FILE_THRESHOLD {
                info!(
                    "Chunked sinc resampling {} samples from {}Hz to {}Hz (large file mode)",
                    mono_samples.len(),
                    self.sample_rate,
                    WHISPER_SAMPLE_RATE
                );
                chunked_resample_with_progress(&mono_samples, self.sample_rate, WHISPER_SAMPLE_RATE, progress_callback)
            } else {
                info!(
                    "Resampling {} samples from {}Hz to {}Hz",
                    mono_samples.len(),
                    self.sample_rate,
                    WHISPER_SAMPLE_RATE
                );
                resample_audio(&mono_samples, self.sample_rate, WHISPER_SAMPLE_RATE)
            };

            // Clamp after resampling: the sinc resampler can overshoot
            // slightly beyond [-1.0, 1.0] (Gibbs phenomenon), which causes
            // VAD to reject samples with "Float sample must be in the range -1.0 to 1.0"
            for s in &mut resampled {
                *s = s.clamp(-1.0, 1.0);
            }
            resampled
        } else {
            mono_samples
        }
    }
}

/// Resample large audio files in fixed-size chunks through the sinc resampler.
///
/// Processes `input` in 60-second chunks using the high-quality sinc resampler
/// from [`resample_audio`], concatenating the results. This avoids the memory
/// spike of resampling the entire file at once while preserving anti-aliasing
/// quality that is critical for downstream VAD accuracy.
///
/// Chunked resampling with optional progress callback.
///
/// Resamples `input` in parallel 60-second chunks via [`rayon`], then merges
/// the results sequentially with a 100ms cross-fade to eliminate discontinuities
/// at chunk boundaries. Each chunk's [`resample`] call is independent and
/// CPU-bound, making this ideal for data parallelism.
///
/// Falls back to [`resample_audio`] (single-pass sinc) if any chunk fails.
fn chunked_resample_with_progress(
    input: &[f32],
    from_rate: u32,
    to_rate: u32,
    progress_callback: Option<ProgressCallback>,
) -> Vec<f32> {
    if input.is_empty() || from_rate == to_rate {
        return input.to_vec();
    }

    let (chunk_samples, overlap_input) = chunk_and_overlap(from_rate);
    let overlap_output = resampled_len(overlap_input, from_rate, to_rate);

    // Build overlapping chunk boundaries
    let mut chunk_ranges: Vec<(usize, usize)> = Vec::new();
    let mut start = 0usize;
    while start < input.len() {
        let end = (start + chunk_samples + overlap_input).min(input.len());
        chunk_ranges.push((start, end));
        start += chunk_samples;
    }

    let total_chunks = chunk_ranges.len();
    info!(
        "Parallel chunked sinc resampling: {} chunks of ~60s each with 100ms cross-fade ({} total samples)",
        total_chunks,
        input.len()
    );

    // Resample all chunks in parallel — each is independent and CPU-bound
    let resampled_chunks: Vec<Result<Vec<f32>>> = chunk_ranges
        .par_iter()
        .map(|&(chunk_start, chunk_end)| {
            let chunk = &input[chunk_start..chunk_end];
            resample(chunk, from_rate, to_rate)
        })
        .collect();

    // Merge sequentially with cross-fade (order-dependent, must be serial)
    let mut output = Vec::with_capacity(resampled_len(input.len(), from_rate, to_rate));
    for (chunk_idx, result) in resampled_chunks.into_iter().enumerate() {
        match result {
            Ok(resampled) => {
                append_cross_faded(&mut output, &resampled, overlap_output);
            }
            Err(e) => {
                warn!(
                    "Resampling failed on chunk {}/{}: {}, falling back to single-pass sinc resampler",
                    chunk_idx + 1,
                    total_chunks,
                    e
                );
                return resample_audio(input, from_rate, to_rate);
            }
        }

        if let Some(callback) = &progress_callback {
            let progress_pct = ((chunk_idx + 1) as f64 / total_chunks as f64) * 100.0;
            if (chunk_idx + 1) % 10 == 0 || chunk_idx + 1 == total_chunks {
                info!(
                    "Resampling progress: {}/{} chunks ({:.0}%)",
                    chunk_idx + 1,
                    total_chunks,
                    progress_pct
                );
            }
            callback(
                progress_pct as u32,
                &format!("Resampling audio: {:.0}%", progress_pct),
            );
        }
    }

    info!(
        "Parallel chunked sinc resampling complete: {} -> {} samples",
        input.len(),
        output.len()
    );
    output
}

/// Input samples per resampling chunk (60 s), and how far each chunk runs
/// into the next one for the cross-fade (100 ms).
fn chunk_and_overlap(from_rate: u32) -> (usize, usize) {
    (from_rate as usize * 60, from_rate as usize / 10)
}

/// Appends a resampled chunk, cross-fading its start with the end of `output`.
fn append_cross_faded(output: &mut Vec<f32>, resampled: &[f32], overlap: usize) {
    let fade_len = overlap.min(resampled.len()).min(output.len());
    let out_start = output.len() - fade_len;
    for i in 0..fade_len {
        let t = i as f32 / fade_len as f32;
        output[out_start + i] = output[out_start + i] * (1.0 - t) + resampled[i] * t;
    }
    output.extend_from_slice(&resampled[fade_len..]);
}

/// Chunks resampled at once while the decode goes on.
const RESAMPLE_THREADS: usize = 4;

/// Turns decoded packets into 16 kHz mono while they arrive, holding a few
/// minutes of source audio instead of the whole file. It cuts the same
/// chunks as [`DecodedAudio::to_whisper_format`], so the output is identical,
/// except for float rounding when the audio peaks above 1.0: the peak is only
/// known at the end, so that scaling happens after resampling.
struct WhisperStream {
    sample_rate: u32,
    channels: usize,
    /// Interleaved samples per chunk, and how far it runs into the next one.
    chunk: usize,
    overlap: usize,
    /// Interleaved samples not yet resampled; `dropped` came before them.
    pending: Vec<f32>,
    dropped: usize,
    peak: f32,
    /// Chunks being resampled, oldest first.
    running: VecDeque<JoinHandle<Result<Vec<f32>>>>,
    output: Vec<f32>,
}

impl WhisperStream {
    fn new(sample_rate: u32, channels: u16, expected_seconds: Option<f64>) -> Self {
        let mut output = Vec::new();
        // Reserved once, as in `decode_audio_file_with_progress`.
        if let Some(seconds) = expected_seconds {
            let _ = output.try_reserve(((seconds + 1.0) * WHISPER_SAMPLE_RATE as f64) as usize);
        }
        let channels = channels as usize;
        let (chunk, overlap) = chunk_and_overlap(sample_rate);
        // Audio already at 16 kHz is only copied: nothing to cross-fade.
        let overlap = if sample_rate == WHISPER_SAMPLE_RATE { 0 } else { overlap };
        Self {
            sample_rate,
            channels,
            chunk: chunk * channels,
            overlap: overlap * channels,
            pending: Vec::new(),
            dropped: 0,
            peak: 0.0,
            running: VecDeque::new(),
            output,
        }
    }

    /// Same rules as [`place_samples`]. Fails when a packet rewinds into audio
    /// that was already resampled.
    fn place(&mut self, at: Option<usize>, samples: &[f32]) -> Result<()> {
        if self.dropped > 0 && at.is_some_and(|at| at < self.dropped + self.overlap) {
            return Err(anyhow!("packet timestamp rewinds into resampled audio"));
        }
        // The last second waits: checkpoint joins rewind about 21 ms.
        let second = self.sample_rate as usize * self.channels;
        place_samples(&mut self.pending, at.map(|at| at - self.dropped), samples, second);

        // Shorter files are resampled in one piece, in `finish`.
        if self.dropped > 0 || self.pending.len() > LARGE_FILE_THRESHOLD * self.channels + second {
            while self.pending.len() >= self.chunk + self.overlap + second {
                self.resample_chunk()?;
            }
        }
        Ok(())
    }

    /// Starts resampling the first chunk of `pending` and drops it from there.
    fn resample_chunk(&mut self) -> Result<()> {
        if self.running.len() == RESAMPLE_THREADS {
            self.collect_chunk()?;
        }
        let end = (self.chunk + self.overlap).min(self.pending.len());
        let mut mono = audio_to_mono(&self.pending[..end], self.channels as u16);
        for s in &mut mono {
            if !s.is_finite() {
                *s = 0.0;
            }
            self.peak = self.peak.max(s.abs());
        }
        let used = self.chunk.min(end);
        self.pending.drain(..used);
        self.dropped += used;
        let rate = self.sample_rate;
        self.running.push_back(std::thread::spawn(move || resample(&mono, rate, WHISPER_SAMPLE_RATE)));
        Ok(())
    }

    /// Waits for the oldest running chunk and appends it to the output.
    fn collect_chunk(&mut self) -> Result<()> {
        if let Some(chunk) = self.running.pop_front() {
            let resampled = chunk.join().map_err(|_| anyhow!("resampling panicked"))??;
            let fade = resampled_len(self.overlap / self.channels, self.sample_rate, WHISPER_SAMPLE_RATE);
            append_cross_faded(&mut self.output, &resampled, fade);
        }
        Ok(())
    }

    fn finish(mut self) -> Result<Vec<f32>> {
        if self.dropped == 0 {
            return Ok(DecodedAudio {
                duration_seconds: (self.pending.len() / self.channels) as f64 / self.sample_rate as f64,
                samples: self.pending,
                sample_rate: self.sample_rate,
                channels: self.channels as u16,
            }
            .to_whisper_format());
        }
        while !self.pending.is_empty() {
            self.resample_chunk()?;
        }
        while !self.running.is_empty() {
            self.collect_chunk()?;
        }
        let scale = 1.0 / self.peak.max(1.0);
        for s in &mut self.output {
            *s = (*s * scale).clamp(-1.0, 1.0);
        }
        Ok(self.output)
    }
}

/// Decodes a file straight to 16 kHz mono, with the output of
/// `decode_audio_file(path)?.to_whisper_format()` but without holding the
/// whole decode (900 MB for a 78-minute recording).
pub fn decode_to_whisper_format(path: &Path) -> Result<Vec<f32>> {
    let mut stream: Option<WhisperStream> = None;
    let decoded = decode_packets(path, None, |packet| {
        let stream = stream.get_or_insert_with(|| {
            WhisperStream::new(packet.sample_rate, packet.channels, packet.expected_seconds)
        });
        stream.place(packet.at, packet.samples)?;
        Ok(stream.dropped + stream.pending.len())
    });
    let streamed = decoded.and_then(|_| stream.take().map_or(Ok(Vec::new()), WhisperStream::finish));

    match streamed {
        Ok(samples) if !samples.is_empty() => return Ok(samples),
        Ok(_) => {}
        Err(e) => warn!("Streaming decode failed ({}), decoding the whole file", e),
    }
    // Also gives the error for a file with no audio.
    drop(stream);
    Ok(decode_audio_file(path)?.to_whisper_format())
}

/// Normalize audio samples to the valid range (-1.0 to 1.0)
/// This handles audio files that may have samples slightly outside the expected range
fn normalize_audio_samples(mut samples: Vec<f32>) -> Vec<f32> {
    // First, find the maximum absolute value
    let max_abs = samples
        .iter()
        .filter(|s| s.is_finite())
        .map(|s| s.abs())
        .fold(0.0f32, |a, b| a.max(b));

    if max_abs > 1.0 {
        // Audio exceeds valid range - normalize by scaling
        info!(
            "Audio samples exceed valid range (max: {:.3}), normalizing...",
            max_abs
        );
        let scale = 1.0 / max_abs;
        for sample in &mut samples {
            *sample *= scale;
        }
    }

    // Also clamp any remaining edge cases (NaN, infinity, etc.)
    for sample in &mut samples {
        if !sample.is_finite() {
            *sample = 0.0;
        } else {
            *sample = sample.clamp(-1.0, 1.0);
        }
    }

    samples
}

/// Check if a file extension requires ffmpeg pre-conversion
fn needs_ffmpeg_conversion(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .map(|ext| FFMPEG_ONLY_EXTENSIONS.contains(&ext.to_lowercase().as_str()))
        .unwrap_or(false)
}

/// Convert an audio file to WAV using ffmpeg for formats Symphonia can't decode.
///
/// Returns a `TempPath` that auto-deletes the temporary WAV file when dropped.
/// The caller must keep the `TempPath` alive until decoding of the WAV is complete.
fn convert_to_wav_with_ffmpeg(
    input_path: &Path,
    progress_callback: Option<&ProgressCallback>,
) -> Result<tempfile::TempPath> {
    let ffmpeg_path = find_ffmpeg_path().ok_or_else(|| {
        anyhow!(
            "FFmpeg not found. FFmpeg is required to decode .{} files. \
             It will be downloaded automatically on next launch, or install it manually.",
            input_path
                .extension()
                .and_then(|e| e.to_str())
                .unwrap_or("this format")
        )
    })?;

    // Create temp file in the same directory as the input to avoid cross-device issues
    let parent_dir = input_path.parent().unwrap_or_else(|| Path::new("."));
    let temp_file = tempfile::Builder::new()
        .prefix(".open_meeting_notes_decode_")
        .suffix(".wav")
        .tempfile_in(parent_dir)
        .map_err(|e| anyhow!("Failed to create temporary WAV file: {}", e))?;

    let temp_path = temp_file.into_temp_path();

    info!(
        "Converting .{} to temporary WAV via ffmpeg: {} -> {}",
        input_path
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("unknown"),
        input_path.display(),
        temp_path.display()
    );

    if let Some(cb) = progress_callback {
        cb(0, "Converting audio format with FFmpeg...");
    }

    let input_str = input_path
        .to_str()
        .ok_or_else(|| anyhow!("Invalid input path (non-UTF8)"))?;
    let output_str = temp_path
        .to_str()
        .ok_or_else(|| anyhow!("Invalid temp path (non-UTF8)"))?;

    let mut command = Command::new(&ffmpeg_path);
    command
        .args([
            "-i", input_str,
            "-vn",                  // Strip video tracks
            "-acodec", "pcm_s16le", // Output PCM WAV (Symphonia handles natively)
            "-y",                   // Overwrite without prompt
            output_str,
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    // Hide console window on Windows
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x08000000;
        command.creation_flags(CREATE_NO_WINDOW);
    }

    debug!("FFmpeg conversion command: {:?}", command);

    #[allow(clippy::zombie_processes)]
    let child = command
        .spawn()
        .map_err(|e| anyhow!("Failed to spawn ffmpeg process: {}", e))?;

    let output = child
        .wait_with_output()
        .map_err(|e| anyhow!("Failed to wait for ffmpeg process: {}", e))?;

    let stderr_text = String::from_utf8_lossy(&output.stderr);
    debug!("FFmpeg stderr: {}", stderr_text);

    if !output.status.success() {
        error!(
            "FFmpeg conversion failed (exit code: {}): {}",
            output.status, stderr_text
        );
        return Err(anyhow!(
            "FFmpeg conversion failed with exit code: {}. \
             The file may be corrupted or in an unsupported format.",
            output.status
        ));
    }

    // Verify output file exists and has content
    let output_meta = std::fs::metadata(&temp_path)
        .map_err(|e| anyhow!("FFmpeg output file not found: {}", e))?;

    if output_meta.len() == 0 {
        return Err(anyhow!(
            "FFmpeg produced an empty output file. The input may contain no audio."
        ));
    }

    if let Some(cb) = progress_callback {
        cb(100, "FFmpeg conversion complete");
    }

    info!(
        "FFmpeg conversion complete: {} bytes output",
        output_meta.len()
    );

    Ok(temp_path)
}

/// Decode an audio file (MP4, M4A, WAV, etc.) to raw samples
pub fn decode_audio_file(path: &Path) -> Result<DecodedAudio> {
    decode_audio_file_with_progress(path, None)
}

/// Decode an audio file with optional progress callback
pub fn decode_audio_file_with_progress(
    path: &Path,
    progress_callback: Option<ProgressCallback>,
) -> Result<DecodedAudio> {
    let mut all_samples: Vec<f32> = Vec::new();
    let (sample_rate, channels) = decode_packets(path, progress_callback, |packet| {
        let per_second = packet.sample_rate as usize * packet.channels as usize;
        // Reserved once, from the track's length at the decoder's rates:
        // growing by doubling held up to 1.5 times the audio while it copied.
        // A file can claim any length, so a failed reservation just grows.
        if all_samples.capacity() == 0 {
            if let Some(seconds) = packet.expected_seconds {
                let wanted = (seconds * per_second as f64) as usize;
                let _ = all_samples.try_reserve(wanted.saturating_add(per_second));
            }
        }
        place_samples(&mut all_samples, packet.at, packet.samples, per_second);
        Ok(all_samples.len())
    })?;

    if all_samples.is_empty() {
        return Err(anyhow!("No audio samples decoded from file"));
    }

    let total_frames = all_samples.len() / channels as usize;
    let duration_seconds = total_frames as f64 / sample_rate as f64;

    info!(
        "Decoded {} samples ({:.2}s) at {}Hz, {} channels",
        all_samples.len(),
        duration_seconds,
        sample_rate,
        channels
    );

    Ok(DecodedAudio {
        samples: all_samples,
        sample_rate,
        channels,
        duration_seconds,
    })
}

/// One decoded packet, at the rate and channel count the decoder produced.
struct DecodedPacket<'a> {
    /// Position on the file's timeline, in interleaved samples.
    at: Option<usize>,
    /// Interleaved samples.
    samples: &'a [f32],
    sample_rate: u32,
    channels: u16,
    /// Track length the container claims.
    expected_seconds: Option<f64>,
}

/// Decodes every packet of the first audio track into `place`, which returns
/// how many samples it has so far. Returns the sample rate and channel count.
fn decode_packets(
    path: &Path,
    progress_callback: Option<ProgressCallback>,
    mut place: impl FnMut(DecodedPacket) -> Result<usize>,
) -> Result<(u32, u16)> {
    info!("Decoding audio file: {}", path.display());

    // FFmpeg pre-conversion for unsupported formats (MKV, WebM, WMA).
    // If the file is in a format Symphonia can't decode, use ffmpeg to convert
    // it to a temporary WAV file first, then decode the WAV with Symphonia.
    // The _temp_wav_guard keeps the temp file alive until decoding completes,
    // then auto-deletes it when dropped (even on error/panic).
    let (_temp_wav_guard, decode_path): (Option<tempfile::TempPath>, Cow<'_, Path>) =
        if needs_ffmpeg_conversion(path) {
            info!(
                "Format requires ffmpeg pre-conversion: .{}",
                path.extension()
                    .and_then(|e| e.to_str())
                    .unwrap_or("unknown")
            );
            let temp_path = convert_to_wav_with_ffmpeg(path, progress_callback.as_ref())?;
            let wav_path = temp_path.to_path_buf();
            (Some(temp_path), Cow::Owned(wav_path))
        } else {
            (None, Cow::Borrowed(path))
        };

    // Open the file (use decode_path which may be the temp WAV)
    let file = std::fs::File::open(decode_path.as_ref())
        .map_err(|e| anyhow!("Failed to open audio file '{}': {}", decode_path.display(), e))?;

    let mss = MediaSourceStream::new(Box::new(file), Default::default());

    // Set up format hint based on file extension
    let mut hint = Hint::new();
    if let Some(ext) = decode_path.extension().and_then(|e| e.to_str()) {
        hint.with_extension(ext);
    }

    // Probe the file format
    let probed = symphonia::default::get_probe()
        .format(
            &hint,
            mss,
            &FormatOptions::default(),
            &MetadataOptions::default(),
        )
        .map_err(|e| anyhow!("Failed to probe audio format: {}", e))?;

    let mut format = probed.format;

    // Find the first audio track
    let track = format
        .tracks()
        .iter()
        .find(|t| t.codec_params.codec != CODEC_TYPE_NULL)
        .ok_or_else(|| anyhow!("No audio track found in file"))?;

    let track_id = track.id;
    let time_base = track.codec_params.time_base;
    let mut first_ts: Option<u64> = None;

    // Get audio parameters
    let mut sample_rate = track
        .codec_params
        .sample_rate
        .ok_or_else(|| anyhow!("Unknown sample rate"))?;

    let mut channels = track
        .codec_params
        .channels
        .map(|c| c.count() as u16)
        .unwrap_or(1);

    debug!(
        "Audio track: {}Hz, {} channels (from metadata)",
        sample_rate, channels
    );

    // Create the decoder
    let mut decoder = symphonia::default::get_codecs()
        .make(&track.codec_params, &DecoderOptions::default())
        .map_err(|e| anyhow!("Failed to create decoder: {}", e))?;

    // Decode all packets
    let mut placed = 0usize;
    let mut sample_buf: Option<SampleBuffer<f32>> = None;

    // Calculate expected samples for progress tracking
    let expected_duration = track.codec_params.n_frames
        .map(|frames| frames as f64 / sample_rate as f64);
    let expected_samples = expected_duration
        .map(|dur| (dur * sample_rate as f64 * channels as f64) as usize);

    let mut last_progress = 0u32;

    loop {
        // Get the next packet
        let packet = match format.next_packet() {
            Ok(packet) => packet,
            Err(symphonia::core::errors::Error::IoError(ref e))
                if e.kind() == std::io::ErrorKind::UnexpectedEof =>
            {
                // End of file
                break;
            }
            Err(e) => {
                warn!("Error reading packet: {}", e);
                break;
            }
        };

        // Skip packets from other tracks
        if packet.track_id() != track_id {
            continue;
        }

        // Decode the packet
        match decoder.decode(&packet) {
            Ok(decoded) => {
                // Initialize sample buffer if needed
                if sample_buf.is_none() {
                    let spec = *decoded.spec();
                    let duration = decoded.capacity() as u64;
                    // Detect actual channel count from decoded audio (metadata may be wrong/missing)
                    let actual_channels = spec.channels.count() as u16;
                    if actual_channels != channels {
                        info!(
                            "Channel count corrected: metadata={} actual={} (using actual)",
                            channels, actual_channels
                        );
                        channels = actual_channels;
                    }
                    // Detect actual sample rate from decoded audio. The container can
                    // declare a different rate than the decoder produces: HE-AAC (SBR)
                    // files declare e.g. 48000 Hz, but Symphonia has no SBR support and
                    // decodes the AAC-LC core at half that rate. Trusting the container
                    // rate makes the audio play at 2x speed and halves the duration.
                    let actual_rate = spec.rate;
                    if actual_rate != sample_rate {
                        info!(
                            "Sample rate corrected: metadata={} actual={} (using actual)",
                            sample_rate, actual_rate
                        );
                        sample_rate = actual_rate;
                    }
                    sample_buf = Some(SampleBuffer::<f32>::new(duration, spec));
                }

                // Copy samples to buffer
                if let Some(ref mut buf) = sample_buf {
                    buf.copy_interleaved_ref(decoded);
                    let first = *first_ts.get_or_insert(packet.ts());
                    let at = time_base.and_then(|tb| {
                        let frame = packet.ts().saturating_sub(first) as u128
                            * tb.numer as u128
                            * sample_rate as u128
                            / tb.denom as u128;
                        usize::try_from(frame * channels as u128).ok()
                    });
                    placed = place(DecodedPacket {
                        at,
                        samples: buf.samples(),
                        sample_rate,
                        channels,
                        expected_seconds: expected_duration,
                    })?;
                }

                // Emit progress updates (every 10%)
                if let (Some(callback), Some(expected)) = (&progress_callback, expected_samples) {
                    let current_progress = ((placed as f64 / expected as f64) * 100.0) as u32;
                    if current_progress >= last_progress + 10 && current_progress <= 100 {
                        last_progress = current_progress;
                        callback(current_progress, &format!("Decoding audio: {}%", current_progress));
                    }
                }
            }
            Err(e) => {
                warn!("Error decoding packet: {}", e);
                continue;
            }
        }
    }

    // Ensure we report 100% completion
    if let Some(callback) = &progress_callback {
        callback(100, "Decoding complete");
    }

    Ok((sample_rate, channels))
}

/// Writes a decoded packet at its timestamp. Recordings are 30 s AAC
/// checkpoints joined with `ffmpeg -c copy`, which keeps each checkpoint's
/// encoder priming and end padding (about 37 ms) but squeezes them into a few
/// timestamp ticks. Appending every sample put the audio 1.7 s late after
/// 23 minutes, against the live transcript's clock; overwriting from the
/// packet's timestamp keeps the file's own timeline. A gap is filled with
/// silence. Samples are appended when there is no timestamp, when it is
/// within PLACE_SLACK_SECONDS of the end (a coarse container timescale
/// rounds every packet's time), or when it jumps past MAX_GAP_SECONDS
/// (a damaged timestamp, not a real gap).
fn place_samples(all_samples: &mut Vec<f32>, at: Option<usize>, samples: &[f32], per_second: usize) {
    let slack = (per_second as f64 * PLACE_SLACK_SECONDS) as usize;
    let max_gap = (per_second as f64 * MAX_GAP_SECONDS) as usize;
    let len = all_samples.len();
    match at {
        Some(at) if at + slack < len => all_samples.truncate(at),
        Some(at) if at > len + slack && at - len <= max_gap => all_samples.resize(at, 0.0),
        _ => {}
    }
    all_samples.extend_from_slice(samples);
}

/// Checkpoint joins are off by about 21 ms; rounding is under 1 ms.
const PLACE_SLACK_SECONDS: f64 = 0.01;
const MAX_GAP_SECONDS: f64 = 5.0;

#[cfg(test)]
mod tests {
    use super::*;

    // At 1000 samples a second the slack is 10 samples and the gap cap 5000.
    const RATE: usize = 1000;

    #[test]
    fn packets_overlapping_the_timeline_overwrite_the_earlier_tail() {
        let mut all = vec![1.0; 100];
        // A checkpoint join: the next packet starts 50 samples before the end.
        place_samples(&mut all, Some(50), &[2.0; 100], RATE);
        assert_eq!(all.len(), 150);
        assert_eq!((all[49], all[50]), (1.0, 2.0));
    }

    #[test]
    fn a_gap_in_the_timeline_is_filled_with_silence() {
        let mut all = vec![1.0; 100];
        place_samples(&mut all, Some(200), &[2.0; 10], RATE);
        assert_eq!(all.len(), 210);
        assert_eq!((all[150], all[200]), (0.0, 2.0));
    }

    #[test]
    fn rounding_and_damaged_timestamps_append() {
        let mut all = vec![1.0; 100];
        // A coarse timescale puts the packet a few samples off: no clicks.
        place_samples(&mut all, Some(97), &[2.0; 10], RATE);
        place_samples(&mut all, Some(113), &[3.0; 10], RATE);
        assert_eq!(all.len(), 120);
        // A timestamp a day ahead is damage, not 24 hours of silence.
        place_samples(&mut all, Some(86_400_000), &[4.0; 10], RATE);
        place_samples(&mut all, None, &[5.0; 10], RATE);
        assert_eq!(all.len(), 140);
    }

    /// Feeds the same packets to the streaming and whole-buffer paths: a 21 ms
    /// rewind every 30 s, a 0.7 s gap, one damaged and one missing timestamp.
    fn stream_and_whole(rate: u32, channels: u16, seconds: usize, gain: f32) -> (Vec<f32>, Vec<f32>) {
        let (hz, ch) = (rate as usize, channels as usize);
        let mut stream = WhisperStream::new(rate, channels, None);
        let mut samples: Vec<f32> = Vec::new();
        let (mut noise, mut frame, mut join, mut gap) = (1u32, 0, 30 * hz, 95 * hz);
        for n in 0.. {
            if frame >= seconds * hz {
                break;
            }
            if frame > join {
                frame -= hz * 21 / 1000;
                join += 30 * hz;
            }
            if frame > gap {
                frame += hz * 7 / 10;
                gap = usize::MAX;
            }
            let packet: Vec<f32> = (0..1024 * ch)
                .map(|_| {
                    noise = noise.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                    gain * ((noise >> 16) as f32 / 32_768.0 - 1.0)
                })
                .collect();
            let at = match n {
                500 => None,
                900 => Some((frame + 86_400 * hz) * ch),
                _ => Some(frame * ch),
            };
            place_samples(&mut samples, at, &packet, hz * ch);
            stream.place(at, &packet).unwrap();
            frame += 1024;
        }
        assert_eq!(stream.dropped > 0, samples.len() / ch > LARGE_FILE_THRESHOLD + hz);
        assert!(stream.pending.len() / ch <= LARGE_FILE_THRESHOLD + hz);
        let whole = DecodedAudio { samples, sample_rate: rate, channels, duration_seconds: 0.0 };
        (stream.finish().unwrap(), whole.to_whisper_format())
    }

    #[test]
    fn streaming_equals_the_whole_buffer_path() {
        for (rate, channels, seconds) in [(48_000, 1, 340), (16_000, 1, 920), (48_000, 2, 3), (24_000, 1, 1)] {
            let (stream, whole) = stream_and_whole(rate, channels, seconds, 0.9);
            assert!(stream == whole, "{rate} Hz, {channels} channels, {seconds} s");
        }
    }

    #[test]
    fn streaming_audio_above_full_scale_differs_only_by_rounding() {
        let (stream, whole) = stream_and_whole(44_100, 2, 340, 2.0);
        assert_eq!(stream.len(), whole.len());
        let max = stream.iter().zip(&whole).map(|(a, b)| (a - b).abs()).fold(0.0, f32::max);
        assert!(max < 1e-5, "max difference {max}");
    }

    #[test]
    fn a_rewind_into_resampled_audio_is_refused() {
        let mut stream = WhisperStream::new(16_000, 1, None);
        let second = vec![0.1; 16_000];
        for i in 0..910 {
            stream.place(Some(i * 16_000), &second).unwrap();
        }
        let used = stream.dropped;
        assert!(used > 0);
        assert!(stream.place(Some(used - 1), &second).is_err());
        assert!(stream.place(Some(used), &second).is_ok());
    }

    #[test]
    fn decoding_a_file_to_whisper_format_equals_the_whole_buffer_path() {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/he_aac_48k_5s.m4a");
        let whole = decode_audio_file(&path).unwrap().to_whisper_format();
        assert!(decode_to_whisper_format(&path).unwrap() == whole);
        assert!(decode_to_whisper_format(Path::new("missing.mp4")).is_err());
    }

    #[test]
    fn test_decode_he_aac_uses_decoded_rate_not_container_rate() {
        // HE-AAC (SBR) fixture: the container declares 48 kHz stereo, but
        // Symphonia has no SBR support and decodes only the AAC-LC core at
        // 24 kHz. Trusting the container rate halves the duration and makes
        // the audio play at 2x speed, which truncated long imported
        // recordings to half their length.
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/he_aac_48k_5s.m4a");
        let decoded = decode_audio_file(&path).expect("failed to decode HE-AAC fixture");

        assert_eq!(
            decoded.sample_rate, 24000,
            "sample_rate must come from the decoder output, not container metadata"
        );
        assert!(
            (decoded.duration_seconds - 5.16).abs() < 0.5,
            "duration must be ~5s (was reported as ~2.6s before the fix), got {:.2}s",
            decoded.duration_seconds
        );

        // The 16 kHz conversion must preserve the real duration as well.
        let whisper_samples = decoded.to_whisper_format();
        let duration_16k = whisper_samples.len() as f64 / 16000.0;
        assert!(
            (duration_16k - 5.16).abs() < 0.5,
            "whisper-format duration must be ~5s, got {:.2}s",
            duration_16k
        );
    }

    #[test]
    fn test_to_whisper_format_mono_16k() {
        // Already in correct format
        let audio = DecodedAudio {
            samples: vec![0.1, 0.2, 0.3],
            sample_rate: 16000,
            channels: 1,
            duration_seconds: 0.0001875,
        };

        let result = audio.to_whisper_format();
        assert_eq!(result.len(), 3);
    }

    #[test]
    fn test_to_whisper_format_stereo_to_mono() {
        // Stereo input
        let audio = DecodedAudio {
            samples: vec![0.2, 0.4, 0.6, 0.8], // 2 stereo frames
            sample_rate: 16000,
            channels: 2,
            duration_seconds: 0.000125,
        };

        let result = audio.to_whisper_format();
        assert_eq!(result.len(), 2); // Should be mono now
        // Average of (0.2, 0.4) = 0.3 and (0.6, 0.8) = 0.7
        assert!((result[0] - 0.3).abs() < 0.001);
        assert!((result[1] - 0.7).abs() < 0.001);
    }

    #[test]
    fn test_to_whisper_format_resamples_48k_to_16k() {
        // 48kHz mono input - should be downsampled to 16kHz
        // Use a larger sample to ensure resampler works correctly
        // 48000 samples at 48kHz = 1 second → 16000 samples at 16kHz
        let audio = DecodedAudio {
            samples: vec![0.5; 4800], // 0.1 seconds at 48kHz
            sample_rate: 48000,
            channels: 1,
            duration_seconds: 4800.0 / 48000.0,
        };

        let result = audio.to_whisper_format();
        // Output length should be approximately input_len / 3 (16000/48000 ratio)
        // 4800 / 3 = 1600
        assert!(!result.is_empty(), "Result should not be empty");
        assert!(result.len() > 1000 && result.len() < 2000,
            "Expected ~1600 samples, got {}", result.len());
    }

    #[test]
    fn test_chunked_resample_same_rate() {
        let input = vec![0.1, 0.2, 0.3, 0.4, 0.5];
        let result = chunked_resample_with_progress(&input, 16000, 16000, None);
        assert_eq!(result.len(), input.len());
        for (i, &sample) in result.iter().enumerate() {
            assert!((sample - input[i]).abs() < 0.001);
        }
    }

    #[test]
    fn test_chunked_resample_empty_input() {
        let input: Vec<f32> = vec![];
        let result = chunked_resample_with_progress(&input, 48000, 16000, None);
        assert!(result.is_empty());
    }

    #[test]
    fn test_chunked_resample_downsamples_correctly() {
        // 48kHz to 16kHz = 3x downsampling with a 2-second signal
        let input: Vec<f32> = (0..96000).map(|i| (i as f32 / 96000.0)).collect();
        let result = chunked_resample_with_progress(&input, 48000, 16000, None);

        // Output should be approximately 1/3 the length
        let expected_len = 96000.0 * (16000.0 / 48000.0);
        assert!(
            (result.len() as f64 - expected_len).abs() < 200.0,
            "Expected ~{} samples, got {}",
            expected_len,
            result.len()
        );
    }

    #[test]
    fn test_chunked_resample_preserves_signal_range() {
        // 1 second of sine wave at 44100Hz
        let input: Vec<f32> = (0..44100)
            .map(|i| (2.0 * std::f32::consts::PI * 440.0 * i as f32 / 44100.0).sin())
            .collect();
        let result = chunked_resample_with_progress(&input, 44100, 16000, None);

        for sample in &result {
            assert!(
                *sample >= -1.1 && *sample <= 1.1,
                "Sample {} out of expected range",
                sample
            );
        }
    }

    #[test]
    fn test_chunked_resample_matches_single_pass() {
        // Verify chunked output is close to single-pass for small files
        let input: Vec<f32> = (0..48000)
            .map(|i| (2.0 * std::f32::consts::PI * 300.0 * i as f32 / 48000.0).sin() * 0.5)
            .collect();

        let single_pass = resample_audio(&input, 48000, 16000);
        let chunked = chunked_resample_with_progress(&input, 48000, 16000, None);

        // Lengths should be very close
        let len_diff = (single_pass.len() as i64 - chunked.len() as i64).unsigned_abs();
        assert!(
            len_diff < 50,
            "Length mismatch: single_pass={}, chunked={}",
            single_pass.len(),
            chunked.len()
        );

        // Compare overlapping samples (allow some tolerance at chunk boundaries)
        let compare_len = single_pass.len().min(chunked.len());
        let mut max_diff = 0.0f32;
        for i in 0..compare_len {
            let diff = (single_pass[i] - chunked[i]).abs();
            max_diff = max_diff.max(diff);
        }
        // Chunk boundaries may introduce small discontinuities
        assert!(
            max_diff < 0.15,
            "Max sample difference too large: {}",
            max_diff
        );
    }

    #[test]
    fn resampled_audio_keeps_its_length_and_timing_across_chunks() {
        // Steady tone plus a click near the start, at a join and near the end.
        // Low rates keep it fast: the ratios of 48 and 44.1 kHz to 16 kHz.
        for (rate, to_rate) in [(6_000u32, 2_000u32), (11_025, 4_000)] {
            let (hz, to_hz, seconds) = (rate as f64, to_rate as f64, 125);
            let clicks = [1.0, 60.05, 124.99];
            let tone = |t: f64| 0.3 * (std::f64::consts::TAU * to_hz * 0.0275 * t).sin();
            let mut input: Vec<f32> = (0..rate as usize * seconds).map(|i| tone(i as f64 / hz) as f32).collect();
            for at in clicks {
                let center = (at * hz) as usize;
                for i in center - 60..center + 60 {
                    input[i] += (0.6 * (-0.5 * ((i as f64 / hz - at) * to_hz / 2.4).powi(2)).exp()) as f32;
                }
            }

            let output = chunked_resample_with_progress(&input, rate, to_rate, None);
            assert_eq!(output.len(), seconds * to_rate as usize, "{rate} Hz");

            // What is left without the tone is the clicks, each in its place.
            let rest: Vec<f32> = output.iter().enumerate().map(|(i, s)| (*s as f64 - tone(i as f64 / to_hz)).abs() as f32).collect();
            for at in clicks {
                let center = (at * to_hz).round() as usize;
                assert!(rest[center] > 0.4, "{rate} Hz: no click at {at} s");
            }
            // The tone starts and stops abruptly, so skip the first and last 80 samples.
            for i in 80..rest.len() - 80 {
                let near_click = clicks.iter().any(|at| (i as f64 - at * to_hz).abs() < 64.0);
                assert!(near_click || rest[i] < 0.05, "{rate} Hz: off by {} at sample {i}", rest[i]);
            }
        }
    }

    #[test]
    fn short_audio_keeps_its_length() {
        for (rate, len, expected) in [(48_000, 1, 0), (48_000, 960, 320), (44_100, 44_100, 16_000), (8_000, 100, 200)] {
            assert_eq!(resample_audio(&vec![0.1; len], rate, 16_000).len(), expected, "{len} samples at {rate} Hz");
        }
    }

    #[test]
    fn test_decoded_audio_duration_calculation() {
        let audio = DecodedAudio {
            samples: vec![0.0; 48000], // 1 second at 48kHz mono
            sample_rate: 48000,
            channels: 1,
            duration_seconds: 1.0,
        };

        // Duration should be samples / sample_rate for mono
        let calculated_duration = audio.samples.len() as f64 / audio.sample_rate as f64;
        assert!((calculated_duration - audio.duration_seconds).abs() < 0.001);
    }

    #[test]
    fn test_decoded_audio_stereo_duration() {
        let audio = DecodedAudio {
            samples: vec![0.0; 96000], // 1 second at 48kHz stereo (2 channels)
            sample_rate: 48000,
            channels: 2,
            duration_seconds: 1.0,
        };

        // Duration should be samples / (sample_rate * channels) for stereo
        let frames = audio.samples.len() / audio.channels as usize;
        let calculated_duration = frames as f64 / audio.sample_rate as f64;
        assert!((calculated_duration - audio.duration_seconds).abs() < 0.001);
    }

    #[test]
    fn test_to_whisper_format_handles_large_file_threshold() {
        // Test that large files use chunked sinc resampling path
        // LARGE_FILE_THRESHOLD is 14_400_000 samples
        // We'll test with a smaller sample to verify the path selection logic works
        let audio = DecodedAudio {
            samples: vec![0.5; 1000], // Small file
            sample_rate: 48000,
            channels: 1,
            duration_seconds: 1000.0 / 48000.0,
        };

        let result = audio.to_whisper_format();
        // Should complete without error and produce valid output
        assert!(!result.is_empty());
        assert!(result.len() < 1000); // Downsampled
    }

    #[test]
    fn test_normalize_audio_samples_already_normalized() {
        let samples = vec![0.5, -0.5, 0.0, 0.9, -0.9];
        let result = normalize_audio_samples(samples.clone());
        // Should be unchanged (already in range)
        for (i, &s) in result.iter().enumerate() {
            assert!((s - samples[i]).abs() < 0.001);
        }
    }

    #[test]
    fn test_normalize_audio_samples_exceeds_range() {
        let samples = vec![0.5, -0.5, 2.0, -1.5]; // max_abs = 2.0
        let result = normalize_audio_samples(samples);
        // All samples should be scaled by 0.5 (1.0 / 2.0)
        assert!((result[0] - 0.25).abs() < 0.001);
        assert!((result[1] - -0.25).abs() < 0.001);
        assert!((result[2] - 1.0).abs() < 0.001);
        assert!((result[3] - -0.75).abs() < 0.001);
    }

    #[test]
    fn test_normalize_audio_samples_handles_nan() {
        let samples = vec![0.5, f32::NAN, 0.3];
        let result = normalize_audio_samples(samples);
        assert!((result[0] - 0.5).abs() < 0.001);
        assert_eq!(result[1], 0.0); // NaN replaced with 0
        assert!((result[2] - 0.3).abs() < 0.001);
    }

    #[test]
    fn test_normalize_audio_samples_handles_infinity() {
        let samples = vec![0.5, f32::INFINITY, -0.3];
        let result = normalize_audio_samples(samples);
        assert!((result[0] - 0.5).abs() < 0.001); // preserved
        assert_eq!(result[1], 0.0); // infinity → 0
        assert!((result[2] - (-0.3)).abs() < 0.001); // preserved
    }

    #[test]
    fn test_needs_ffmpeg_conversion() {
        assert!(needs_ffmpeg_conversion(Path::new("video.mkv")));
        assert!(needs_ffmpeg_conversion(Path::new("audio.webm")));
        assert!(needs_ffmpeg_conversion(Path::new("audio.wma")));
        // Case insensitive
        assert!(needs_ffmpeg_conversion(Path::new("meeting.MKV")));
        assert!(needs_ffmpeg_conversion(Path::new("audio.WMA")));
        assert!(needs_ffmpeg_conversion(Path::new("audio.WebM")));
        // Symphonia-native formats should NOT need ffmpeg
        assert!(!needs_ffmpeg_conversion(Path::new("audio.mp4")));
        assert!(!needs_ffmpeg_conversion(Path::new("audio.wav")));
        assert!(!needs_ffmpeg_conversion(Path::new("audio.mp3")));
        assert!(!needs_ffmpeg_conversion(Path::new("audio.flac")));
        assert!(!needs_ffmpeg_conversion(Path::new("audio.ogg")));
        assert!(!needs_ffmpeg_conversion(Path::new("audio.aac")));
        assert!(!needs_ffmpeg_conversion(Path::new("audio.m4a")));
        // No extension
        assert!(!needs_ffmpeg_conversion(Path::new("noext")));
    }
}
