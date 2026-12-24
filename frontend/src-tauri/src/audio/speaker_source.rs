//! Labels each transcript segment as the local user (mic) or the other side
//! (system audio).
//!
//! Transcription runs on the mixed signal, so the label has to be recovered
//! afterwards. The pipeline records, on the same timeline the VAD uses
//! (samples fed so far), the energy of both channels for every mixing window
//! and the intervals where a separate VAD heard speech on the mic alone. A
//! segment is the local user's only if the mic carried speech for most of it
//! and was clearly louder than the system audio. Loudness alone is not enough:
//! typing, movement or a cough near the mic is loud but is not speech.
//!
//! When the local user talks over the other side, transcribing the mix keeps
//! only one of the two voices, so such segments are split: the raw mic and
//! system audio of the last minute is kept, and each channel is transcribed
//! on its own for that stretch. A split needs speech on both channels (a VAD
//! runs on the system channel too, so background noise there does not count).
//! Speaker echo is removed from the mic before it gets here; what is left is
//! held down by the cap on the mic normalizer's gain.

use super::recording_state::DeviceType;
use super::pipeline::VAD_REDEMPTION_TIME_MS;
use super::vad::{POST_SPEECH_PAD_MS, PRE_SPEECH_PAD_MS};
use std::collections::VecDeque;

/// System audio wins unless the mic is at least this many times louder (6 dB).
/// The mic is loudness-normalized and can pick up speaker echo, while the
/// system channel is near-silent whenever only the local user is talking.
const MIC_DOMINANCE: f64 = 2.0;

/// Below this RMS (about -50 dBFS) the system channel counts as silent.
const SYSTEM_SILENCE_RMS: f64 = 0.003;

/// Share of a segment the mic VAD must mark as speech for it to be the
/// local user's.
const MIN_MIC_SPEECH_SHARE: f64 = 0.5;

/// Mic speech, in ms and without the VAD's padding, above which a segment with active system audio is
/// treated as both sides talking, as long as the mic is not quieter than the
/// system channel while the mic hears speech (quieter mic speech is speaker
/// echo, not the local user). Comparing over the whole segment would count
/// the user's pauses and lose a short sentence said over a loud video. An
/// amount, not a share of the segment: on the 2026-12-02 call a share of 20%
/// sent 82 segments with a short reply ("yeah", "that's sick") over a long
/// remote sentence out whole as the other side, and the reply was lost under
/// the louder voice (Dor's side had 431 fewer words than Google's transcript).
const MIN_OVERLAP_MIC_SPEECH_MS: f64 = 300.0;

/// Share of system speech needed for a segment to count as both sides talking.
const MIN_OVERLAP_SYS_SPEECH_SHARE: f64 = 0.2;

/// System speech, in ms and without the VAD's padding, that is enough
/// whatever its share: a one second remark inside 12 s of the user talking is
/// a share of 15% and went to the user (seen live, 2026-12-23).
const MIN_OVERLAP_SYS_SPEECH_MS: f64 = 500.0;

/// A mic quieter than the system channel is still the local user when it is
/// this many times (12 dB) above the echo the mic carries. The echo level is
/// measured here, on the mic as compared (after cancellation and loudness
/// normalization): the median mic/system ratio over recent windows with
/// computer audio playing, most of which only the far side talks in. Without
/// this, every reply said while the other side talks went out in the mix,
/// under the louder voice. On the 2026-12-01 call, echo-only windows measured
/// a ratio under 0.01 and replies 0.035 to 0.06 against 0.07 to 0.13.
const ECHO_MARGIN: f64 = 4.0;

/// The mic must be at least this share of the system level while it speaks
/// (6 dB under) to be the user's when the other side is not talking, or when
/// only the windows without mic speech show that the echo is low.
const MIC_NEAR_SYSTEM: f64 = 0.5;

/// A stretch of mic speech with less than this inside a split segment (the
/// end of the previous sentence crossing its start, a blip) is not sent on
/// its own: short clips are where the engine invents words.
const MIN_RUN_MS: f64 = 200.0;

/// Pause, in ms, below which two stretches of mic speech in a split are sent
/// to transcription together, as one sentence.
const RUN_GAP_MS: f64 = 1_000.0;

/// Floor for that case (about -40 dBFS), below anything said into the mic.
const MIN_REPLY_MIC_RMS: f64 = 0.01;

/// How far back the echo level is measured. A new output route that cannot
/// be cancelled takes over the median in about half of this.
const ECHO_HISTORY_MS: f64 = 30_000.0;

/// Windows with computer audio needed before the echo level is trusted
/// (6 s at 600 ms each); until then the mic must out-level the system.
const MIN_ECHO_WINDOWS: usize = 10;

/// Windows with computer audio and no mic speech needed to measure the echo
/// from those alone. Few, because a user who talks most of the time leaves
/// few.
const MIN_LISTENING_WINDOWS: usize = 3;

/// Windows and speech intervals older than this behind the newest window are
/// dropped (about 23 MB of raw audio at 48 kHz). Live VAD segments are capped
/// well below this (`LIVE_MAX_SEGMENT_MS` in pipeline.rs), so a segment's
/// whole span is always still here when it is labelled.
pub(crate) const RETAIN_MS: f64 = 60_000.0;

struct Window {
    start_ms: f64,
    end_ms: f64,
    mic_sum_sq: f64,
    sys_sum_sq: f64,
    mic: Vec<f32>,
    sys: Vec<f32>,
}

/// How a segment is attributed.
#[derive(Debug, Clone, PartialEq)]
pub enum Attribution {
    /// One side spoke: transcribe the mixed audio under this label.
    Single(DeviceType),
    /// Both sides spoke: transcribe the mic and system channels separately.
    Split,
}

/// Why a segment got its label; logged so the thresholds can be tuned.
#[derive(Debug, Clone, Copy)]
pub struct SourceEvidence {
    pub mic_rms: f64,
    pub sys_rms: f64,
    pub mic_speech_share: f64,
    pub sys_speech_share: f64,
    /// Levels over the windows where the mic heard speech.
    pub mic_rms_in_speech: f64,
    pub sys_rms_in_speech: f64,
}

#[derive(Default)]
pub struct SpeakerEnergyTimeline {
    windows: VecDeque<Window>,
    mic_speech: VecDeque<(f64, f64)>,
    sys_speech: VecDeque<(f64, f64)>,
    elapsed_ms: f64,
}

fn sum_sq(samples: &[f32]) -> f64 {
    samples.iter().map(|&s| (s as f64) * (s as f64)).sum()
}

fn overlap(a_start: f64, a_end: f64, b_start: f64, b_end: f64) -> f64 {
    (a_end.min(b_end) - a_start.max(b_start)).max(0.0)
}

/// The mic speech itself, without the VAD's padding: every interval it
/// reports is at least the padding (700 ms) long, so a cough would pass any
/// shorter threshold. Speech still in progress has only its start padded,
/// and up to the redemption time of silence at its end not yet confirmed.
fn unpadded(intervals: &VecDeque<(f64, f64)>, since: Option<f64>, now_ms: f64) -> impl Iterator<Item = (f64, f64)> + '_ {
    let open = since.map(|s| (s + PRE_SPEECH_PAD_MS, now_ms - VAD_REDEMPTION_TIME_MS as f64));
    intervals
        .iter()
        .map(|&(s, e)| (s + PRE_SPEECH_PAD_MS, e - POST_SPEECH_PAD_MS))
        .chain(open)
        .filter(|&(s, e)| e > s)
}

fn speech_share(
    intervals: &VecDeque<(f64, f64)>,
    since: Option<f64>,
    now_ms: f64,
    start_ms: f64,
    end_ms: f64,
) -> f64 {
    let mut speech_ms: f64 = intervals.iter().map(|&(s, e)| overlap(start_ms, end_ms, s, e)).sum();
    if let Some(since) = since {
        speech_ms += overlap(start_ms, end_ms, since, now_ms);
    }
    let duration = end_ms - start_ms;
    if duration > 0.0 { (speech_ms / duration).min(1.0) } else { 0.0 }
}

impl SpeakerEnergyTimeline {
    /// Records one mixing window. `mic` and `sys` are the same length.
    pub fn push_window(&mut self, mic: &[f32], sys: &[f32], sample_rate: u32) {
        let samples = mic.len().max(sys.len());
        if samples == 0 {
            return;
        }
        let duration_ms = samples as f64 * 1000.0 / sample_rate as f64;
        self.windows.push_back(Window {
            start_ms: self.elapsed_ms,
            end_ms: self.elapsed_ms + duration_ms,
            mic_sum_sq: sum_sq(mic),
            sys_sum_sq: sum_sq(sys),
            mic: mic.to_vec(),
            sys: sys.to_vec(),
        });
        self.elapsed_ms += duration_ms;

        let cutoff = self.elapsed_ms - RETAIN_MS;
        while self.windows.front().is_some_and(|w| w.end_ms < cutoff) {
            self.windows.pop_front();
        }
        for speech in [&mut self.mic_speech, &mut self.sys_speech] {
            while speech.front().is_some_and(|&(_, end)| end < cutoff) {
                speech.pop_front();
            }
        }
    }

    /// Records a finished stretch of speech heard on the mic alone.
    pub fn add_mic_speech(&mut self, start_ms: f64, end_ms: f64) {
        self.mic_speech.push_back((start_ms, end_ms));
    }

    /// Records a finished stretch of speech heard on the system audio alone.
    pub fn add_sys_speech(&mut self, start_ms: f64, end_ms: f64) {
        self.sys_speech.push_back((start_ms, end_ms));
    }

    /// Picks the attribution for a segment spanning `[start_ms, end_ms)`.
    /// `mic_speech_since` and `sys_speech_since` are the starts of speech
    /// still in progress on each channel, if any.
    pub fn source_for(
        &self,
        start_ms: f64,
        end_ms: f64,
        mic_speech_since: Option<f64>,
        sys_speech_since: Option<f64>,
    ) -> (Attribution, SourceEvidence) {
        let (mut mic, mut sys, mut samples) = (0.0, 0.0, 0usize);
        for w in self.windows.iter().filter(|w| w.end_ms > start_ms && w.start_ms < end_ms) {
            mic += w.mic_sum_sq;
            sys += w.sys_sum_sq;
            samples += w.mic.len().max(w.sys.len());
        }
        let level = |sum: f64, n: usize| if n == 0 { 0.0 } else { (sum / n as f64).sqrt() };
        let (mic_rms, sys_rms) = (level(mic, samples), level(sys, samples));

        // Levels over exactly the stretches the mic VAD marked as speech (the
        // raw samples are kept), so a short "yeah, exactly" is not averaged
        // with the silence around it.
        let mut speech: Vec<(f64, f64)> = self.mic_speech.iter().copied().collect();
        if let Some(since) = mic_speech_since {
            speech.push((since, self.elapsed_ms));
        }
        let (mut mic, mut sys, mut samples) = (0.0, 0.0, 0usize);
        for w in self.windows.iter().filter(|w| w.end_ms > start_ms && w.start_ms < end_ms) {
            let per_ms = w.mic.len().max(w.sys.len()) as f64 / (w.end_ms - w.start_ms);
            for &(s, e) in &speech {
                let (from_ms, to_ms) = (s.max(w.start_ms).max(start_ms), e.min(w.end_ms).min(end_ms));
                if to_ms <= from_ms {
                    continue;
                }
                let from = ((from_ms - w.start_ms) * per_ms) as usize;
                let to = ((to_ms - w.start_ms) * per_ms) as usize;
                mic += sum_sq(&w.mic[from.min(w.mic.len())..to.min(w.mic.len())]);
                sys += sum_sq(&w.sys[from.min(w.sys.len())..to.min(w.sys.len())]);
                samples += to - from;
            }
        }
        let (mic_rms_in_speech, sys_rms_in_speech) = (level(mic, samples), level(sys, samples));

        let mic_speech_ms: f64 = unpadded(&self.mic_speech, mic_speech_since, self.elapsed_ms)
            .map(|(s, e)| overlap(start_ms, end_ms, s, e))
            .sum();
        let mic_speech_share =
            speech_share(&self.mic_speech, mic_speech_since, self.elapsed_ms, start_ms, end_ms);
        let sys_speech_ms: f64 = unpadded(&self.sys_speech, sys_speech_since, self.elapsed_ms)
            .map(|(s, e)| overlap(start_ms, end_ms, s, e))
            .sum();
        let sys_speech_share =
            speech_share(&self.sys_speech, sys_speech_since, self.elapsed_ms, start_ms, end_ms);
        let system_active = sys_rms >= SYSTEM_SILENCE_RMS;

        let evidence = SourceEvidence {
            mic_rms,
            sys_rms,
            mic_speech_share,
            sys_speech_share,
            mic_rms_in_speech,
            sys_rms_in_speech,
        };
        // Mic speech that is the local user, not speaker echo: louder than the
        // system channel, or well above the echo the mic carries.
        let exceeds = |echo: f64| mic_rms_in_speech >= sys_rms_in_speech * echo * ECHO_MARGIN;
        let near_system = mic_rms_in_speech >= sys_rms_in_speech * MIC_NEAR_SYSTEM;
        let above_echo = mic_rms_in_speech >= MIN_REPLY_MIC_RMS
            && (self.echo_ratio(end_ms).is_some_and(exceeds)
                || (near_system && self.listening_echo_ratio(end_ms, &speech).is_some_and(exceeds)));
        let mic_is_user = mic_rms_in_speech >= sys_rms_in_speech || above_echo;
        let both_spoke = system_active
            && mic_speech_ms >= MIN_OVERLAP_MIC_SPEECH_MS
            && (sys_speech_share >= MIN_OVERLAP_SYS_SPEECH_SHARE
                || sys_speech_ms >= MIN_OVERLAP_SYS_SPEECH_MS)
            && mic_is_user
            && self.covers(start_ms);
        let attribution = if both_spoke {
            Attribution::Split
        } else if mic_speech_share >= MIN_MIC_SPEECH_SHARE
            && (!system_active
                || mic_rms_in_speech >= sys_rms_in_speech * MIC_DOMINANCE
                // The other side is not talking (music, a video's background)
                // while the user is: seen live (2026-12-02), a sentence said
                // over a video at the same level went to the other side.
                // The echo must be measured and the mic close to the system
                // level, since the system VAD (0.5) misses speech under music
                // that the mic VAD (0.25) hears in the echo.
                || (sys_speech_share < MIN_OVERLAP_SYS_SPEECH_SHARE
                    && near_system
                    && above_echo))
        {
            Attribution::Single(DeviceType::Microphone)
        } else {
            Attribution::Single(DeviceType::System)
        };
        (attribution, evidence)
    }

    /// The stretches of mic speech inside `[start_ms, end_ms)`, each with its
    /// padding, for the mic parts of a split. Each goes to transcription on
    /// its own: one clip from the first reply to the last put a short reply
    /// at the start of the sentence it answered, and two replies 5 s apart in
    /// one clip came back as only the first (seen live, 2026-12-02). Pauses
    /// shorter than `RUN_GAP_MS` stay inside one stretch.
    pub fn mic_speech_runs(&self, start_ms: f64, end_ms: f64, since: Option<f64>) -> Vec<(f64, f64)> {
        // Chosen by the speech itself, so the padded tail of the user's last
        // line reaching into this segment does not add a stretch; the padding
        // is put back around what is chosen.
        let mut speech: Vec<(f64, f64)> = unpadded(&self.mic_speech, since, self.elapsed_ms)
            .filter(|&(s, e)| overlap(start_ms, end_ms, s, e) > 0.0)
            .collect();
        speech.sort_by(|a, b| a.0.total_cmp(&b.0));
        let mut runs: Vec<(f64, f64)> = Vec::new();
        for (s, e) in speech {
            match runs.last_mut() {
                Some(last) if s - last.1 < RUN_GAP_MS => last.1 = last.1.max(e),
                _ => runs.push((s, e)),
            }
        }
        runs.into_iter()
            .filter(|&(s, e)| overlap(start_ms, end_ms, s, e) >= MIN_RUN_MS)
            .map(|(s, e)| ((s - PRE_SPEECH_PAD_MS).max(start_ms), (e + POST_SPEECH_PAD_MS).min(end_ms)))
            .collect()
    }

    /// Median mic/system level over the windows with computer audio in the
    /// `ECHO_HISTORY_MS` before `end_ms`; None until there are enough.
    fn echo_ratio(&self, end_ms: f64) -> Option<f64> {
        self.median_ratio(MIN_ECHO_WINDOWS, |w| w.end_ms <= end_ms + 1.0 && w.end_ms > end_ms - ECHO_HISTORY_MS)
    }

    /// The same over every kept window before `end_ms` that no mic speech
    /// touches. When the user does most of the talking, `echo_ratio` measures
    /// the user's own voice: on the 2026-12-23 call it rose to 0.3 to 1.8, with
    /// 0.005 to 0.05 in these windows, and the user's words next to a reply
    /// went to the other side. Echo the mic VAD always hears as speech leaves
    /// no such windows, so this is None and `echo_ratio` decides.
    fn listening_echo_ratio(&self, end_ms: f64, mic_speech: &[(f64, f64)]) -> Option<f64> {
        self.median_ratio(MIN_LISTENING_WINDOWS, |w| {
            w.end_ms <= end_ms + 1.0
                && !mic_speech.iter().any(|&(s, e)| overlap(w.start_ms, w.end_ms, s, e) > 0.0)
        })
    }

    /// Median mic/system level over the windows with computer audio that
    /// `include` picks; None if there are fewer than `min_windows`.
    fn median_ratio(&self, min_windows: usize, include: impl Fn(&Window) -> bool) -> Option<f64> {
        let mut ratios: Vec<f64> = self
            .windows
            .iter()
            .filter(|w| include(w))
            .filter_map(|w| {
                let n = w.mic.len().max(w.sys.len()) as f64;
                let (mic, sys) = ((w.mic_sum_sq / n).sqrt(), (w.sys_sum_sq / n).sqrt());
                (sys >= SYSTEM_SILENCE_RMS).then(|| mic / sys)
            })
            .collect();
        if ratios.len() < min_windows {
            return None;
        }
        ratios.sort_by(f64::total_cmp);
        Some(ratios[ratios.len() / 2])
    }

    /// True if raw audio from `start_ms` onwards is still kept.
    fn covers(&self, start_ms: f64) -> bool {
        self.windows.front().is_some_and(|w| w.start_ms <= start_ms)
    }

    /// Raw audio of one channel for `[start_ms, end_ms)`, at the capture rate.
    /// None if part of the range has already been dropped.
    pub fn channel_audio(
        &self,
        device: &DeviceType,
        start_ms: f64,
        end_ms: f64,
        sample_rate: u32,
    ) -> Option<Vec<f32>> {
        if !self.covers(start_ms) {
            return None;
        }
        let per_ms = sample_rate as f64 / 1000.0;
        let mut out = Vec::new();
        for w in self.windows.iter().filter(|w| w.end_ms > start_ms && w.start_ms < end_ms) {
            let data = match device {
                DeviceType::Microphone => &w.mic,
                DeviceType::System => &w.sys,
            };
            let from = (((start_ms - w.start_ms).max(0.0)) * per_ms) as usize;
            let to = ((((end_ms.min(w.end_ms)) - w.start_ms) * per_ms) as usize).min(data.len());
            if from < to {
                out.extend_from_slice(&data[from..to]);
            }
        }
        Some(out)
    }
}

/// Carries speaker labels over to re-segmented lines (retranscription keeps
/// only the mixed audio, so labels cannot be rebuilt from it). Each new line
/// takes the label whose old lines overlap it for the longest total time.
/// Ties (a split, where both sides cover the same range) go to the other
/// side, so the result does not depend on row order.
pub fn speaker_by_overlap(old: &[(f64, f64, String)], start: f64, end: f64) -> Option<String> {
    let mut totals: Vec<(&str, f64)> = Vec::new();
    for (s, e, speaker) in old {
        let o = overlap(start, end, *s, *e);
        if o <= 0.0 {
            continue;
        }
        match totals.iter_mut().find(|(name, _)| *name == speaker.as_str()) {
            Some((_, total)) => *total += o,
            None => totals.push((speaker.as_str(), o)),
        }
    }
    totals
        .into_iter()
        .max_by(|a, b| a.1.total_cmp(&b.1).then_with(|| (a.0 == "system").cmp(&(b.0 == "system"))))
        .map(|(speaker, _)| speaker.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    const RATE: u32 = 48_000;
    const WINDOW: usize = 28_800; // 600 ms

    fn tone(level: f32) -> Vec<f32> {
        (0..WINDOW).map(|i| if i % 2 == 0 { level } else { -level }).collect()
    }

    /// Mic speech from `start` to `end`, padded the way the VAD reports it.
    fn mic_speech(t: &mut SpeakerEnergyTimeline, start: f64, end: f64) {
        t.add_mic_speech(start - PRE_SPEECH_PAD_MS, end + POST_SPEECH_PAD_MS);
    }

    fn label(t: &SpeakerEnergyTimeline, start: f64, end: f64) -> Attribution {
        t.source_for(start, end, None, None).0
    }

    const MIC: Attribution = Attribution::Single(DeviceType::Microphone);
    const SYS: Attribution = Attribution::Single(DeviceType::System);

    #[test]
    fn local_speech_with_silent_system_is_mic() {
        let mut t = SpeakerEnergyTimeline::default();
        t.push_window(&tone(0.1), &tone(0.0), RATE);
        mic_speech(&mut t, 0.0, 600.0);
        assert_eq!(label(&t, 0.0, 600.0), MIC);
    }

    #[test]
    fn loud_mic_without_speech_is_system() {
        // Typing near the mic while the other side talks quietly.
        let mut t = SpeakerEnergyTimeline::default();
        t.push_window(&tone(0.13), &tone(0.018), RATE);
        assert_eq!(label(&t, 0.0, 600.0), SYS);
    }

    #[test]
    fn remote_speech_with_mic_echo_is_system() {
        // Speaker echo the mic VAD hears as speech, quieter than the system channel.
        let mut t = SpeakerEnergyTimeline::default();
        t.push_window(&tone(0.05), &tone(0.1), RATE);
        mic_speech(&mut t, 0.0, 600.0);
        assert_eq!(label(&t, 0.0, 600.0), SYS);
    }

    #[test]
    fn talking_over_the_other_side_is_split() {
        // Dor talks over a video: the mic is louder and carries speech.
        let mut t = SpeakerEnergyTimeline::default();
        t.push_window(&tone(0.09), &tone(0.025), RATE);
        mic_speech(&mut t, 0.0, 600.0);
        t.add_sys_speech(0.0, 600.0);
        assert_eq!(label(&t, 0.0, 600.0), Attribution::Split);
    }

    #[test]
    fn talking_over_background_noise_is_mic() {
        // The other side is unmuted with a fan running: audible, but not speech.
        let mut t = SpeakerEnergyTimeline::default();
        t.push_window(&tone(0.09), &tone(0.006), RATE);
        mic_speech(&mut t, 0.0, 600.0);
        assert_eq!(label(&t, 0.0, 600.0), MIC);
    }

    #[test]
    fn short_interjection_over_the_other_side_is_split() {
        let mut t = SpeakerEnergyTimeline::default();
        for _ in 0..5 {
            t.push_window(&tone(0.06), &tone(0.04), RATE);
        }
        mic_speech(&mut t, 0.0, 800.0); // 800 of 3000 ms
        t.add_sys_speech(0.0, 3000.0);
        assert_eq!(label(&t, 0.0, 3000.0), Attribution::Split);
    }

    #[test]
    fn a_short_reply_in_a_long_remote_sentence_is_split() {
        // Seen live (2026-12-02): "yeah" for 450 ms inside 8.4 s of the other
        // side talking. 
        let mut t = SpeakerEnergyTimeline::default();
        for i in 0..14 {
            let mic = if i == 6 { tone(0.08) } else { tone(0.0) };
            t.push_window(&mic, &tone(0.05), RATE);
        }
        mic_speech(&mut t, 3_650.0, 4_100.0);
        t.add_sys_speech(0.0, 8_400.0);
        assert_eq!(label(&t, 0.0, 8_400.0), Attribution::Split);
        // The mic part is the reply, not the whole segment.
        assert_eq!(t.mic_speech_runs(0.0, 8_400.0, None), vec![(3_350.0, 4_500.0)]);
    }

    #[test]
    fn a_cough_is_not_split() {
        // 250 ms of mic "speech", the shortest the VAD reports.
        let mut t = SpeakerEnergyTimeline::default();
        for i in 0..14 {
            let mic = if i == 6 { tone(0.08) } else { tone(0.0) };
            t.push_window(&mic, &tone(0.05), RATE);
        }
        mic_speech(&mut t, 3_650.0, 3_900.0);
        t.add_sys_speech(0.0, 8_400.0);
        assert_eq!(label(&t, 0.0, 8_400.0), SYS);
    }

    #[test]
    fn the_tail_of_the_last_line_does_not_widen_a_reply() {
        let mut t = SpeakerEnergyTimeline::default();
        for _ in 0..14 {
            t.push_window(&tone(0.0), &tone(0.05), RATE);
        }
        mic_speech(&mut t, -2_000.0, -200.0); // padded end reaches 200 ms in
        mic_speech(&mut t, 3_650.0, 4_100.0);
        assert_eq!(t.mic_speech_runs(0.0, 8_400.0, None), vec![(3_350.0, 4_500.0)]);
    }

    #[test]
    fn a_cough_still_in_progress_is_not_split() {
        // 260 ms of cough, then 240 ms of silence the mic VAD is still
        // waiting through when the segment is cut.
        let mut t = SpeakerEnergyTimeline::default();
        for i in 0..20 {
            let mic = if i == 19 { tone(0.08) } else { tone(0.0) };
            t.push_window(&mic, &tone(0.05), RATE);
        }
        t.add_sys_speech(0.0, 12_000.0);
        let since = Some(11_500.0 - PRE_SPEECH_PAD_MS);
        assert_eq!(t.source_for(0.0, 12_000.0, since, None).0, SYS);
    }

    #[test]
    fn replies_seconds_apart_are_sent_on_their_own() {
        let mut t = SpeakerEnergyTimeline::default();
        for _ in 0..16 {
            t.push_window(&tone(0.0), &tone(0.05), RATE);
        }
        mic_speech(&mut t, 1_000.0, 2_000.0);
        mic_speech(&mut t, 2_500.0, 3_000.0); // a short pause: same sentence
        mic_speech(&mut t, 7_000.0, 7_600.0);
        assert_eq!(
            t.mic_speech_runs(0.0, 9_600.0, None),
            vec![(700.0, 3_400.0), (6_700.0, 8_000.0)]
        );
    }

    #[test]
    fn talking_over_a_video_with_no_speech_is_mic() {
        // Seen live: Dor's sentence at 0.041 while a video played music or
        // background at 0.044 with no speech in it, after a while of
        // listening with no echo on the mic.
        let mut t = SpeakerEnergyTimeline::default();
        for _ in 0..20 {
            t.push_window(&tone(0.0005), &tone(0.08), RATE);
        }
        for _ in 0..4 {
            t.push_window(&tone(0.041), &tone(0.044), RATE);
        }
        t.add_sys_speech(0.0, 12_000.0);
        mic_speech(&mut t, 12_100.0, 14_300.0);
        assert_eq!(label(&t, 12_000.0, 14_400.0), MIC);
    }

    #[test]
    fn echo_heard_as_speech_without_remote_speech_stays_system() {
        // Loud desk speakers: the mic carries 0.04 of the system's 0.044, and
        // the system VAD missed the speech in it.
        let mut t = SpeakerEnergyTimeline::default();
        for _ in 0..24 {
            t.push_window(&tone(0.04), &tone(0.044), RATE);
        }
        mic_speech(&mut t, 12_100.0, 14_300.0);
        assert_eq!(label(&t, 12_000.0, 14_400.0), SYS);
    }

    #[test]
    fn echo_of_a_loud_video_with_missed_speech_stays_system() {
        // Clean echo measured earlier, then a loud passage whose speech the
        // system VAD missed under music: the residue passes the echo margin
        // but is far below the system level.
        let mut t = SpeakerEnergyTimeline::default();
        for _ in 0..20 {
            t.push_window(&tone(0.001), &tone(0.1), RATE);
        }
        for _ in 0..4 {
            t.push_window(&tone(0.016), &tone(0.2), RATE);
        }
        t.add_sys_speech(0.0, 12_000.0);
        mic_speech(&mut t, 12_100.0, 14_300.0);
        assert_eq!(label(&t, 12_000.0, 14_400.0), SYS);
    }

    #[test]
    fn without_an_echo_measurement_a_level_mic_over_a_silent_side_stays_system() {
        let mut t = SpeakerEnergyTimeline::default();
        for _ in 0..4 {
            t.push_window(&tone(0.041), &tone(0.044), RATE);
        }
        mic_speech(&mut t, 100.0, 2_300.0);
        assert_eq!(label(&t, 0.0, 2_400.0), SYS);
    }

    #[test]
    fn the_edge_of_the_last_sentence_is_not_sent_on_its_own() {
        let mut t = SpeakerEnergyTimeline::default();
        for _ in 0..16 {
            t.push_window(&tone(0.0), &tone(0.05), RATE);
        }
        mic_speech(&mut t, -2_000.0, 50.0); // ends 50 ms into the segment
        mic_speech(&mut t, 4_000.0, 4_600.0);
        mic_speech(&mut t, 8_000.0, 8_150.0); // a 150 ms blip
        let since = None;
        assert_eq!(t.mic_speech_runs(0.0, 9_600.0, since), vec![(3_700.0, 5_000.0)]);
    }

    #[test]
    fn channel_audio_cuts_the_requested_range() {
        let mut t = SpeakerEnergyTimeline::default();
        let mic: Vec<f32> = (0..WINDOW).map(|i| i as f32).collect();
        t.push_window(&mic, &tone(0.0), RATE);
        t.push_window(&mic, &tone(0.0), RATE);
        // 300 ms into the first window up to 300 ms into the second
        let cut = t.channel_audio(&DeviceType::Microphone, 300.0, 900.0, RATE).unwrap();
        assert_eq!(cut.len(), WINDOW);
        assert_eq!(cut[0], (WINDOW / 2) as f32);
        assert_eq!(t.channel_audio(&DeviceType::System, 0.0, 600.0, RATE).unwrap().len(), WINDOW);
    }

    #[test]
    fn a_short_sentence_over_a_loud_video_is_split() {
        // Seen live: Dor talks for 2.4 of 6 s over a video. Averaged over the
        // whole segment the mic is quieter than the video, during his speech
        // it is louder.
        let mut t = SpeakerEnergyTimeline::default();
        for i in 0..10 {
            let mic = if i < 4 { tone(0.09) } else { tone(0.0) };
            t.push_window(&mic, &tone(0.06), RATE);
        }
        mic_speech(&mut t, 0.0, 2400.0);
        t.add_sys_speech(0.0, 6000.0);
        let (attribution, evidence) = t.source_for(0.0, 6000.0, None, None);
        assert!(evidence.mic_rms < evidence.sys_rms);
        assert_eq!(attribution, Attribution::Split);
    }

    #[test]
    fn a_short_interjection_is_not_averaged_with_silence() {
        // "yeah, exactly": 500 ms at 0.1 over a video at 0.06, inside two
        // 600 ms windows. The level is measured over the padded 1.2 s.
        let mut t = SpeakerEnergyTimeline::default();
        let mut speech = vec![0.0f32; WINDOW];
        for (i, s) in speech.iter_mut().enumerate().skip(WINDOW / 2) {
            *s = if i % 2 == 0 { 0.1 } else { -0.1 };
        }
        t.push_window(&speech, &tone(0.06), RATE);
        let mut rest = vec![0.0f32; WINDOW];
        for (i, s) in rest.iter_mut().enumerate().take(WINDOW / 3) {
            *s = if i % 2 == 0 { 0.09 } else { -0.09 };
        }
        t.push_window(&rest, &tone(0.06), RATE);
        for _ in 0..2 {
            t.push_window(&tone(0.0), &tone(0.06), RATE);
        }
        mic_speech(&mut t, 300.0, 800.0); // 500 of 2400 ms
        t.add_sys_speech(0.0, 2400.0);
        let (attribution, evidence) = t.source_for(0.0, 2400.0, None, None);
        assert!(evidence.mic_rms_in_speech > evidence.sys_rms_in_speech);
        assert_eq!(attribution, Attribution::Split);
    }

    /// 12 s with only the far side talking, at `echo` in the mic, then a
    /// 2.4 s segment with the mic at `mic` and speech on both channels.
    fn after_listening(echo: f32, mic: f32) -> Attribution {
        let mut t = SpeakerEnergyTimeline::default();
        for _ in 0..20 {
            t.push_window(&tone(echo), &tone(0.12), RATE);
        }
        for _ in 0..4 {
            t.push_window(&tone(mic), &tone(0.12), RATE);
        }
        mic_speech(&mut t, 12_000.0, 13_500.0);
        t.add_sys_speech(0.0, 14_400.0);
        label(&t, 12_000.0, 14_400.0)
    }

    #[test]
    fn a_reply_over_a_louder_remote_speaker_is_split_when_echo_is_low() {
        // Seen live: "oh, that sucks" at 0.045 while the other side talks at
        // 0.12, with the echo cancelled to under 0.001.
        assert_eq!(after_listening(0.001, 0.045), Attribution::Split);
    }

    #[test]
    fn residual_echo_is_not_split() {
        // Desk speakers, little removed, residue boosted by the normalizer:
        // the mic carries 0.03 of every remote sentence.
        assert_eq!(after_listening(0.03, 0.03), SYS);
        // A real reply at 0.045 is not enough over that much echo either.
        assert_eq!(after_listening(0.03, 0.045), SYS);
    }

    #[test]
    fn a_quiet_mic_needs_an_echo_measurement() {
        // The first seconds of a recording: no echo history yet.
        let mut t = SpeakerEnergyTimeline::default();
        for _ in 0..4 {
            t.push_window(&tone(0.045), &tone(0.12), RATE);
        }
        mic_speech(&mut t, 0.0, 1500.0);
        t.add_sys_speech(0.0, 2400.0);
        assert_eq!(label(&t, 0.0, 2400.0), SYS);
    }

    /// 6 s of listening with `echo` in the mic, then 24 s of mic speech at
    /// `mic` with computer audio at 0.057 under it. The last 6 s are the
    /// segment, with the other side talking for `reply_ms` at its end.
    fn after_a_long_turn(echo: f32, mic: f32, reply_ms: f64) -> Attribution {
        let mut t = SpeakerEnergyTimeline::default();
        for _ in 0..10 {
            t.push_window(&tone(echo * 0.057), &tone(0.057), RATE);
        }
        for _ in 0..40 {
            t.push_window(&tone(mic), &tone(0.057), RATE);
        }
        mic_speech(&mut t, 6_600.0, 30_000.0);
        if reply_ms > 0.0 {
            t.add_sys_speech(30_000.0 - reply_ms - PRE_SPEECH_PAD_MS, 30_000.0 + POST_SPEECH_PAD_MS);
        }
        label(&t, 24_000.0, 30_000.0)
    }

    #[test]
    fn a_reply_right_after_a_long_turn_is_split() {
        // Seen live (2026-12-23, headphones): the end of the user's sentence
        // at 0.05 and the reply at 0.057 in one segment. The user had talked
        // for most of the last 30 s, so the mic's median was the user's voice.
        assert_eq!(after_a_long_turn(0.01, 0.05, 3_600.0), Attribution::Split);
        // The same with no speech on the system channel.
        assert_eq!(after_a_long_turn(0.01, 0.05, 0.0), MIC);
    }

    #[test]
    fn echo_on_speakers_after_a_long_turn_stays_system() {
        // Uncancelled echo at 0.8 of the system level, some of it heard as
        // mic speech: the windows without mic speech carry it too.
        assert_eq!(after_a_long_turn(0.8, 0.046, 3_600.0), SYS);
        assert_eq!(after_a_long_turn(0.8, 0.046, 0.0), SYS);
        // Cancelled echo with a louder residue, still far below the system.
        assert_eq!(after_a_long_turn(0.01, 0.02, 3_600.0), SYS);
    }

    #[test]
    fn echo_always_heard_as_mic_speech_stays_system() {
        // No window without mic speech, so nothing says the echo is low.
        let mut t = SpeakerEnergyTimeline::default();
        for _ in 0..50 {
            t.push_window(&tone(0.046), &tone(0.057), RATE);
        }
        mic_speech(&mut t, 0.0, 30_000.0);
        t.add_sys_speech(0.0, 30_000.0);
        assert_eq!(label(&t, 24_000.0, 30_000.0), SYS);
    }

    #[test]
    fn a_short_remark_inside_a_long_turn_is_split() {
        // Seen live (2026-12-23): about 1 s of the other side in 12 s of the
        // user, a share of 15%.
        let remark = |ms: f64| {
            let mut t = SpeakerEnergyTimeline::default();
            for i in 0..20 {
                t.push_window(&tone(0.063), &tone(if i == 10 || i == 11 { 0.08 } else { 0.0 }), RATE);
            }
            mic_speech(&mut t, 0.0, 12_000.0);
            t.add_sys_speech(6_000.0 - PRE_SPEECH_PAD_MS, 6_000.0 + ms + POST_SPEECH_PAD_MS);
            label(&t, 0.0, 12_000.0)
        };
        assert_eq!(remark(1_050.0), Attribution::Split);
        // A blip is not worth a clip of its own.
        assert_eq!(remark(300.0), MIC);
    }

    #[test]
    fn dropped_range_is_not_split() {
        let mut t = SpeakerEnergyTimeline::default();
        for _ in 0..200 {
            t.push_window(&tone(0.09), &tone(0.025), RATE);
        }
        mic_speech(&mut t, 0.0, 120_000.0);
        t.add_sys_speech(0.0, 120_000.0);
        assert!(t.channel_audio(&DeviceType::Microphone, 0.0, 600.0, RATE).is_none());
        assert_ne!(label(&t, 0.0, 600.0), Attribution::Split);
    }

    #[test]
    fn brief_mic_speech_in_a_long_segment_is_system() {
        let mut t = SpeakerEnergyTimeline::default();
        for _ in 0..5 {
            t.push_window(&tone(0.1), &tone(0.0), RATE);
        }
        mic_speech(&mut t, 0.0, 600.0); // 600 of 3000 ms
        assert_eq!(label(&t, 0.0, 3000.0), SYS);
    }

    #[test]
    fn speech_still_in_progress_counts() {
        let mut t = SpeakerEnergyTimeline::default();
        t.push_window(&tone(0.1), &tone(0.0), RATE);
        t.push_window(&tone(0.1), &tone(0.0), RATE);
        assert_eq!(t.source_for(0.0, 1200.0, Some(100.0), None).0, MIC);
    }

    #[test]
    fn segment_uses_only_overlapping_windows() {
        let mut t = SpeakerEnergyTimeline::default();
        t.push_window(&tone(0.1), &tone(0.0), RATE); // 0-600: local
        t.push_window(&tone(0.01), &tone(0.1), RATE); // 600-1200: remote
        mic_speech(&mut t, 0.0, 600.0);
        assert_eq!(label(&t, 100.0, 500.0), MIC);
        assert_eq!(label(&t, 700.0, 1100.0), SYS);
    }

    #[test]
    fn unknown_range_is_system() {
        let t = SpeakerEnergyTimeline::default();
        assert_eq!(label(&t, 0.0, 600.0), SYS);
    }

    #[test]
    fn retranscribed_lines_keep_the_most_overlapping_label() {
        let old = vec![
            (0.0, 4.0, "system".to_string()),
            (4.0, 6.0, "mic".to_string()),
        ];
        assert_eq!(speaker_by_overlap(&old, 3.5, 6.0).as_deref(), Some("mic"));
        assert_eq!(speaker_by_overlap(&old, 0.5, 4.5).as_deref(), Some("system"));
        assert_eq!(speaker_by_overlap(&old, 7.0, 8.0), None);
    }

    #[test]
    fn retranscribed_label_sums_overlap_per_speaker() {
        let old = vec![
            (0.0, 3.0, "system".to_string()),
            (3.0, 6.0, "system".to_string()),
            (6.0, 10.0, "mic".to_string()),
        ];
        assert_eq!(speaker_by_overlap(&old, 0.0, 10.0).as_deref(), Some("system"));
        // A split row pair ties: the label does not depend on row order.
        let split_a = vec![(0.0, 4.0, "mic".to_string()), (0.0, 4.0, "system".to_string())];
        let split_b = vec![(0.0, 4.0, "system".to_string()), (0.0, 4.0, "mic".to_string())];
        assert_eq!(speaker_by_overlap(&split_a, 0.0, 4.0).as_deref(), Some("system"));
        assert_eq!(speaker_by_overlap(&split_b, 0.0, 4.0).as_deref(), Some("system"));
    }

    #[test]
    fn old_entries_are_pruned() {
        let mut t = SpeakerEnergyTimeline::default();
        for i in 0..400 {
            t.push_window(&tone(0.1), &tone(0.0), RATE);
            mic_speech(&mut t, i as f64 * 600.0, i as f64 * 600.0 + 300.0);
        }
        let limit = (RETAIN_MS / 600.0) as usize + 2;
        assert!(t.windows.len() <= limit);
        assert!(t.mic_speech.len() <= limit);
    }
}
