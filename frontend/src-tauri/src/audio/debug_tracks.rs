//! Debug only: with `OMN_DEBUG_TRACKS=<folder>` set, each recording also
//! writes three 16 kHz mono WAVs there, named by start time:
//!
//! - `<time>-mic-raw.wav`: the mic before echo cancellation and loudness
//!   normalization (high-pass and optional RNNoise already applied). It runs
//!   the canceller's lead (750 ms) ahead of the other two.
//! - `<time>-mic.wav` and `<time>-system.wav`: the two tracks the speaker
//!   timeline and the VADs see, aligned with each other and with the
//!   segment times in the log.
//!
//! About 115 MB per track per hour; the sizes in each header are kept
//! current every 10 s, so the files stay readable if the app is killed. Used to replay a real call's labelling
//! (who said what) offline; off when the variable is unset.

use super::vad::ContinuousVadProcessor;
use log::{info, warn};
use std::fs::File;
use std::io::{BufWriter, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

const RATE: u32 = 16_000;

pub struct DebugTracks {
    mic_raw: WavWriter,
    mic: WavWriter,
    system: WavWriter,
    sample_rate: u32,
}

impl DebugTracks {
    /// None unless `OMN_DEBUG_TRACKS` names a folder that can be written.
    pub fn from_env(sample_rate: u32) -> Option<Self> {
        let dir = PathBuf::from(std::env::var_os("OMN_DEBUG_TRACKS")?);
        match Self::create(&dir, sample_rate) {
            Ok(tracks) => {
                info!("Debug tracks: writing mic and system audio to {}", dir.display());
                Some(tracks)
            }
            Err(e) => {
                warn!("Debug tracks: cannot write to {}: {e}", dir.display());
                None
            }
        }
    }

    fn create(dir: &Path, sample_rate: u32) -> std::io::Result<Self> {
        std::fs::create_dir_all(dir)?;
        let stamp = chrono::Local::now().format("%Y-%m-%d_%H-%M-%S");
        let open = |name: &str| WavWriter::create(&dir.join(format!("{stamp}-{name}.wav")));
        Ok(Self { mic_raw: open("mic-raw")?, mic: open("mic")?, system: open("system")?, sample_rate })
    }

    pub fn write_raw_mic(&mut self, mic: &[f32]) {
        let samples = ContinuousVadProcessor::resample_rate_to_16k(mic, self.sample_rate);
        self.mic_raw.write(&samples);
    }

    pub fn write(&mut self, mic: &[f32], system: &[f32]) {
        self.mic.write(&ContinuousVadProcessor::resample_rate_to_16k(mic, self.sample_rate));
        self.system.write(&ContinuousVadProcessor::resample_rate_to_16k(system, self.sample_rate));
    }
}

/// Header sizes are rewritten this often (10 s of audio), so a killed or
/// crashed app still leaves readable files.
const HEADER_EVERY_BYTES: u32 = RATE * 2 * 10;

/// 16-bit PCM WAV. A write error stops that file, keeping what was written,
/// and is logged once; recording goes on.
struct WavWriter {
    out: Option<BufWriter<File>>,
    data_bytes: u32,
    header_at: u32,
}

impl WavWriter {
    fn create(path: &Path) -> std::io::Result<Self> {
        let mut out = BufWriter::new(File::create(path)?);
        out.write_all(&header(0))?;
        Ok(Self { out: Some(out), data_bytes: 0, header_at: 0 })
    }

    fn write(&mut self, samples: &[f32]) {
        let Some(out) = self.out.as_mut() else { return };
        let bytes: Vec<u8> = samples
            .iter()
            .flat_map(|s| ((s.clamp(-1.0, 1.0) * i16::MAX as f32) as i16).to_le_bytes())
            .collect();
        // A RIFF size is 32-bit: stop before it wraps (about 37 hours).
        if self.data_bytes as usize + bytes.len() > (u32::MAX - 44) as usize {
            return;
        }
        if let Err(e) = out.write_all(&bytes) {
            warn!("Debug tracks: write failed, stopping this file: {e}");
            self.finish();
            return;
        }
        self.data_bytes += bytes.len() as u32;
        if self.data_bytes - self.header_at >= HEADER_EVERY_BYTES {
            self.header_at = self.data_bytes;
            if let Err(e) = self.out.as_mut().map_or(Ok(()), |out| update_header(out, self.data_bytes)) {
                warn!("Debug tracks: header update failed, stopping this file: {e}");
                self.out = None;
            }
        }
    }

    /// Writes the final sizes (of what reached the file) and closes it.
    fn finish(&mut self) {
        let Some(mut out) = self.out.take() else { return };
        if let Err(e) = update_header(&mut out, self.data_bytes) {
            warn!("Debug tracks: could not finish a WAV header: {e}");
        }
    }
}

impl Drop for WavWriter {
    fn drop(&mut self) {
        self.finish();
    }
}

fn update_header(out: &mut BufWriter<File>, data_bytes: u32) -> std::io::Result<()> {
    out.seek(SeekFrom::Start(0))?;
    out.write_all(&header(data_bytes))?;
    out.seek(SeekFrom::End(0))?;
    out.flush()
}

fn header(data_bytes: u32) -> [u8; 44] {
    let mut h = [0u8; 44];
    let mut put = |at: usize, bytes: &[u8]| h[at..at + bytes.len()].copy_from_slice(bytes);
    put(0, b"RIFF");
    put(4, &(36 + data_bytes).to_le_bytes());
    put(8, b"WAVEfmt ");
    put(16, &16u32.to_le_bytes());
    put(20, &1u16.to_le_bytes()); // PCM
    put(22, &1u16.to_le_bytes()); // mono
    put(24, &RATE.to_le_bytes());
    put(28, &(RATE * 2).to_le_bytes());
    put(32, &2u16.to_le_bytes());
    put(34, &16u16.to_le_bytes());
    put(36, b"data");
    put(40, &data_bytes.to_le_bytes());
    h
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sizes_are_current_before_the_file_is_closed() {
        let path = std::env::temp_dir().join(format!("omn-debug-wav-{}.wav", std::process::id()));
        let mut wav = WavWriter::create(&path).unwrap();
        wav.write(&vec![0.1; (RATE * 11) as usize]); // 11 s, past one header update
        let bytes = std::fs::read(&path).unwrap();
        assert_eq!(u32::from_le_bytes(bytes[40..44].try_into().unwrap()), RATE * 2 * 11);
        drop(wav);
        std::fs::remove_file(&path).unwrap();
    }

    #[test]
    fn a_finished_wav_has_its_sizes_filled_in() {
        let dir = std::env::temp_dir().join(format!("omn-debug-tracks-{}", std::process::id()));
        let mut tracks = DebugTracks::create(&dir, 48_000).unwrap();
        tracks.write_raw_mic(&vec![0.5; 4_800]);
        tracks.write(&vec![0.25; 4_800], &vec![-0.25; 4_800]);
        drop(tracks);
        let files: Vec<_> = std::fs::read_dir(&dir).unwrap().map(|e| e.unwrap().path()).collect();
        assert_eq!(files.len(), 3);
        for file in &files {
            let bytes = std::fs::read(file).unwrap();
            let data = u32::from_le_bytes(bytes[40..44].try_into().unwrap()) as usize;
            assert_eq!(data, 1_600 * 2, "{}", file.display()); // 100 ms at 16 kHz
            assert_eq!(bytes.len(), 44 + data);
            assert_eq!(u32::from_le_bytes(bytes[4..8].try_into().unwrap()) as usize, 36 + data);
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
