// diarization/session.rs
//
// Per-recording diarization state: embedding extractor + online clusterer.
// Created when a recording starts and dropped when it ends.

use super::clustering::{change_windows, cosine_similarity, SpeakerClusterer, CLUSTER_SIMILARITY_THRESHOLD};
use super::embedding::{EmbeddingError, EmbeddingExtractor};
use super::voiceprints::{guess_names, own_voice_references, update_own_profile, OwnVoiceProfile, VoiceProfile, Voiceprint};
use std::collections::HashMap;
use std::path::Path;

/// Shortest segment whose embedding is trusted: below about a second the
/// CAM++ embedding of one voice scatters too much to cluster.
const MIN_SAMPLES_FOR_EMBEDDING: usize = 16_000;
/// Shortest segment allowed to start a new speaker (2.5 s). An "Uh" or
/// "Mike." under that scatters enough to look like a stranger: in a test
/// call with 3 remote people, lines of 1 to 2 s minted 3 phantom speakers.
/// A short line may only join a voice already heard; one that matches no
/// one gets no label rather than the previous speaker's.
const MIN_SAMPLES_FOR_NEW_SPEAKER: usize = 40_000;
/// Speech a line must hold to start or move a voice (1 s). A "Yeah" padded
/// with silence to 2.7 s embeds mostly as silence: in a two-person call such
/// lines became two extra speakers, 0.52 and 0.06 from the voice they were.
const MIN_SPEECH_FOR_NEW_SPEAKER: usize = 16_000;
/// Share of a line that must be speech, for the same reason: 1.6 s of speech
/// in a 5.7 s line still scored 0.56 against its own voice, and six such
/// lines made that person a second speaker.
const MIN_SPEECH_SHARE_FOR_NEW_SPEAKER: f32 = 0.4;

/// Voice-change search inside one segment: 1.5 s windows every 0.75 s. A
/// window this short still separates two voices, though not well enough to
/// name them; each piece is labelled whole afterwards.
const CHANGE_WINDOW_SAMPLES: usize = 24_000;
const CHANGE_HOP_SAMPLES: usize = 12_000;
/// Lower than the clustering threshold: a 1.5 s window of the same voice
/// scatters more than a whole segment does.
const CHANGE_SIMILARITY_THRESHOLD: f32 = 0.4;
/// Mic lines shorter than this (1.5 s) do not teach the user's own voice.
const MIN_SAMPLES_FOR_OWN_VOICE: usize = 24_000;
/// How close a voice on the call side must sound to the user's mic to be
/// the user coming back through someone else's mic in the same room. On a
/// 3-person call the user's voice there scored 0.97 against the mic, the
/// other two 0.52 and 0.26. Compared per voice, not per line: single lines
/// scatter too much (at any threshold, many of another person's lines
/// passed).
const OWN_VOICE_SIMILARITY: f32 = 0.75;
/// Lines of a call-side voice needed before comparing it with the user.
const MIN_LINES_FOR_OWN_VOICE: usize = 3;

/// `change_windows` needs four windows to find a change.
const MIN_SAMPLES_FOR_CHANGES: usize = CHANGE_WINDOW_SAMPLES + 3 * CHANGE_HOP_SAMPLES;

/// Turns 16kHz audio into a voice embedding; tests stand in for the model.
trait Embedder: Send {
    fn compute(&mut self, samples_16k: &[f32]) -> Result<Vec<f32>, EmbeddingError>;
}

impl Embedder for EmbeddingExtractor {
    fn compute(&mut self, samples_16k: &[f32]) -> Result<Vec<f32>, EmbeddingError> {
        EmbeddingExtractor::compute(self, samples_16k)
    }
}

pub struct DiarizationSession {
    extractor: Box<dyn Embedder>,
    clusterer: SpeakerClusterer,
    /// The people already named in earlier meetings, loaded at start.
    profiles: Vec<VoiceProfile>,
    /// Lines given each label, including those after Stop while the queue
    /// drains, which the recording saver no longer receives.
    lines: HashMap<String, usize>,
    /// Voices on the user's mic. Someone in the room can be heard there
    /// too; `own_voice_anchor` picks which is the user.
    mic_voices: SpeakerClusterer,
    /// The user's voice saved from earlier meetings.
    own_profile: Option<OwnVoiceProfile>,
}

/// The voices of one recording at its end.
#[derive(Debug, Default)]
pub struct FinishedSpeakers {
    pub voices: Vec<Voiceprint>,
    /// Labels of voices on the call side that are the user's own voice.
    pub own_voice: Vec<String>,
}

impl DiarizationSession {
    pub fn new(embedding_model_path: &Path, profiles: Vec<VoiceProfile>) -> Result<Self, EmbeddingError> {
        Ok(Self::with_extractor(Box::new(EmbeddingExtractor::new(embedding_model_path)?), profiles))
    }

    fn with_extractor(extractor: Box<dyn Embedder>, profiles: Vec<VoiceProfile>) -> Self {
        Self {
            extractor,
            clusterer: SpeakerClusterer::new(),
            profiles,
            lines: HashMap::new(),
            mic_voices: SpeakerClusterer::new(),
            own_profile: None,
        }
    }

    pub fn set_own_profile(&mut self, profile: Option<OwnVoiceProfile>) {
        self.own_profile = profile;
    }

    /// `saved` updated with this meeting, when it changes. The profile is
    /// read again at stop rather than taken from the start, in case another
    /// recording saved it in between.
    pub fn updated_own_profile(&self, saved: Option<&OwnVoiceProfile>) -> Option<OwnVoiceProfile> {
        update_own_profile(&self.mic_voices.voiceprints(), saved)
    }

    /// Learns the user's voice from a 16kHz mic line.
    pub fn learn_own_voice(&mut self, mic_16k: &[f32]) {
        if mic_16k.len() < MIN_SAMPLES_FOR_OWN_VOICE {
            return;
        }
        match self.extractor.compute(mic_16k) {
            Ok(embedding) => {
                self.mic_voices.assign(&embedding);
            }
            Err(e) => log::warn!("Could not learn the user's voice from a mic line: {}", e),
        }
    }

    /// Voices on the call side that sound like the user's mic, or like a
    /// call voice the user marked as theirs: the user heard through another
    /// mic on the call.
    pub fn own_voice_labels(&self) -> Vec<String> {
        let references = own_voice_references(&self.mic_voices.voiceprints(), self.own_profile.as_ref());
        if references.is_empty() {
            return Vec::new();
        }
        self.clusterer
            .voiceprints()
            .into_iter()
            .filter(|voice| self.lines.get(&voice.label).copied().unwrap_or(0) >= MIN_LINES_FOR_OWN_VOICE)
            .filter(|voice| references.iter().any(|own| cosine_similarity(&voice.embedding, own) >= OWN_VOICE_SIMILARITY))
            .map(|voice| voice.label)
            .collect()
    }

    /// Assign a speaker label to a 16kHz mono speech segment. A segment too
    /// short to embed (under a second, mostly "So" or "Um" from whoever is
    /// talking), or one whose embedding fails, carries the previous label
    /// (None before the first one): diarization never fails transcription.
    /// Short pieces cut at a voice change follow the same rule: allowing
    /// them to start a speaker minted a phantom from a 2 s piece in testing.
    pub fn label_segment(&mut self, samples_16k: &[f32]) -> Option<String> {
        let label = self.label_without_counting(samples_16k);
        if let Some(label) = &label {
            *self.lines.entry(label.clone()).or_insert(0) += 1;
        }
        label
    }

    fn label_without_counting(&mut self, samples_16k: &[f32]) -> Option<String> {
        if samples_16k.len() < MIN_SAMPLES_FOR_EMBEDDING {
            return self.clusterer.last_label();
        }
        match self.extractor.compute(samples_16k) {
            Ok(embedding)
                if samples_16k.len() < MIN_SAMPLES_FOR_NEW_SPEAKER || mostly_silence(samples_16k) =>
            {
                self.clusterer.match_existing(&embedding)
            }
            Ok(embedding) => Some(self.clusterer.assign(&embedding)),
            Err(e) => {
                log::warn!("Diarization embedding failed, carrying previous label: {}", e);
                self.clusterer.last_label()
            }
        }
    }

    /// Each voice heard, with the person it sounds like when one matches.
    /// Recomputed on every call: a voice's average settles as it speaks, so
    /// its guess can appear (or change) later in the meeting.
    pub fn voiceprints(&self) -> Vec<Voiceprint> {
        let mut voices = self.clusterer.voiceprints();
        let names = guess_names(&voices, &self.profiles);
        for (voice, name) in voices.iter_mut().zip(names) {
            voice.name = name;
            voice.lines = self.lines.get(&voice.label).copied().unwrap_or(0);
        }
        voices
    }

    /// Sample offsets inside a 16kHz segment where a different voice takes
    /// over, for speech with no pause between speakers. Leaves the speaker
    /// clusters alone.
    pub fn speaker_changes(&mut self, samples_16k: &[f32]) -> Vec<usize> {
        if samples_16k.len() < MIN_SAMPLES_FOR_CHANGES {
            return Vec::new();
        }
        let window_count = (samples_16k.len() - CHANGE_WINDOW_SAMPLES) / CHANGE_HOP_SAMPLES + 1;
        let mut embeddings: Vec<Option<Vec<f32>>> = vec![None; window_count];

        // Every other window first: they do not overlap, and when each is
        // like the next the segment is one voice, which is most segments.
        // That skips half the model runs; the in-between windows are only
        // computed when a change is likely.
        for i in (0..window_count).step_by(2) {
            match self.embed_or_none(samples_16k, i) {
                Some(embedding) => embeddings[i] = Some(embedding),
                None => return Vec::new(),
            }
        }
        // Also compare windows two apart: a turn in the middle of a window
        // makes it half of each voice, close enough to both neighbours.
        let coarse: Vec<&Vec<f32>> = embeddings.iter().step_by(2).flatten().collect();
        let departs = |a: usize, b: usize| {
            b < coarse.len() && cosine_similarity(coarse[a], coarse[b]) < CHANGE_SIMILARITY_THRESHOLD
        };
        let any_departure = (0..coarse.len()).any(|k| departs(k, k + 1) || departs(k, k + 2));
        if !any_departure {
            return Vec::new();
        }
        for i in (1..window_count).step_by(2) {
            match self.embed_or_none(samples_16k, i) {
                Some(embedding) => embeddings[i] = Some(embedding),
                None => return Vec::new(),
            }
        }
        let embeddings: Vec<Vec<f32>> = embeddings.into_iter().flatten().collect();

        // The window that starts a change is mostly the new voice and the one
        // before it mostly the old, so the turn sits in the first hop of the
        // new window. Cut at the quietest moment there, the likeliest gap
        // between words, so neither line gets half a word.
        let cuts: Vec<usize> = change_windows(&embeddings, CHANGE_SIMILARITY_THRESHOLD)
            .into_iter()
            .map(|i| quietest_frame_center(samples_16k, i * CHANGE_HOP_SAMPLES, CHANGE_HOP_SAMPLES))
            .collect();
        self.confirm_cuts(samples_16k, cuts)
    }

    /// Embedding of change window `index`, or None (no split) when the model
    /// fails.
    fn embed_or_none(&mut self, samples_16k: &[f32], index: usize) -> Option<Vec<f32>> {
        let start = index * CHANGE_HOP_SAMPLES;
        self.extractor
            .compute(&samples_16k[start..start + CHANGE_WINDOW_SAMPLES])
            .map_err(|e| log::warn!("Diarization window embedding failed, not splitting: {}", e))
            .ok()
    }

    /// Keeps a cut only when the whole pieces on either side sound like
    /// different people. Short windows of one voice over music or a noisy
    /// screen share can dip below the window threshold; the pieces, several
    /// seconds each, do not.
    fn confirm_cuts(&mut self, samples_16k: &[f32], cuts: Vec<usize>) -> Vec<usize> {
        let mut kept = Vec::new();
        let mut start = 0;
        // The right piece of a kept cut is the next cut's left piece.
        let mut left = None;
        for (i, &cut) in cuts.iter().enumerate() {
            let next = cuts.get(i + 1).copied().unwrap_or(samples_16k.len());
            let left_embedding = match left.take() {
                Some(embedding) => Ok(embedding),
                None => self.extractor.compute(&samples_16k[start..cut]),
            };
            let right = self.extractor.compute(&samples_16k[cut..next]);
            let same_voice = match (&left_embedding, &right) {
                (Ok(l), Ok(r)) => cosine_similarity(l, r) >= CLUSTER_SIMILARITY_THRESHOLD,
                _ => false,
            };
            if !same_voice {
                kept.push(cut);
                start = cut;
                left = right.ok();
            }
        }
        kept
    }
}

fn names_by_label(voices: Vec<Voiceprint>) -> HashMap<String, String> {
    voices.into_iter().filter_map(|v| Some((v.label, v.name?))).collect()
}

/// How much of a 16kHz segment is sound rather than the silence around it:
/// 25 ms frames every 10 ms, within 30 dB of the loudest and above -60 dBFS.
fn speech_samples(samples: &[f32]) -> usize {
    const HOP: usize = 160;
    let energies: Vec<f32> =
        samples.windows(400).step_by(HOP).map(|frame| frame.iter().map(|x| x * x).sum::<f32>() / 400.0).collect();
    let floor = (energies.iter().copied().fold(0.0, f32::max) * 1e-3).max(1e-6);
    energies.iter().filter(|e| **e > floor).count() * HOP
}

fn mostly_silence(samples: &[f32]) -> bool {
    let speech = speech_samples(samples);
    speech < MIN_SPEECH_FOR_NEW_SPEAKER || (speech as f32) < samples.len() as f32 * MIN_SPEECH_SHARE_FOR_NEW_SPEAKER
}

/// 20 ms at 16 kHz: short enough to land between two words.
const QUIET_FRAME_SAMPLES: usize = 320;

/// Center of the lowest-energy 20 ms frame in `samples[start..start + len]`.
fn quietest_frame_center(samples: &[f32], start: usize, len: usize) -> usize {
    let end = (start + len).min(samples.len());
    (start..end.saturating_sub(QUIET_FRAME_SAMPLES).max(start + 1))
        .step_by(QUIET_FRAME_SAMPLES / 2)
        .min_by(|&a, &b| {
            let energy = |s: usize| {
                samples[s..(s + QUIET_FRAME_SAMPLES).min(end)].iter().map(|x| x * x).sum::<f32>()
            };
            energy(a).partial_cmp(&energy(b)).unwrap_or(std::cmp::Ordering::Equal)
        })
        .map_or(start + len / 2, |s| s + QUIET_FRAME_SAMPLES / 2)
}

/// The current recording's diarization, so a page reloaded mid-call can ask
/// for the guessed names it missed (they are sent only when they change).
static CURRENT: std::sync::Mutex<Option<LiveDiarization>> = std::sync::Mutex::new(None);

/// The guessed names of the current recording's voices, by label.
pub fn current_guesses() -> HashMap<String, String> {
    CURRENT
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .as_ref()
        .map(|live| live.guesses())
        .unwrap_or_default()
}

/// Drops the own-voice profile from the current recording, after the user
/// forgot it, so a wrong mark stops counting right away rather than at stop.
pub fn forget_current_own_profile() {
    if let Some(live) = CURRENT.lock().unwrap_or_else(|p| p.into_inner()).as_ref() {
        if let Some(session) = live.session.lock().unwrap_or_else(|p| p.into_inner()).as_mut() {
            session.set_own_profile(None);
        }
    }
}

/// The diarization session of one recording, shared with the transcription
/// worker. The model downloads and loads in the background; segments that
/// arrive before it is ready get no label.
#[derive(Clone, Default)]
pub struct LiveDiarization {
    session: std::sync::Arc<std::sync::Mutex<Option<DiarizationSession>>>,
    /// Where the user's own-voice profile is kept; None without an app data folder.
    own_profile_path: Option<std::path::PathBuf>,
}

impl LiveDiarization {
    /// Starts loading the model. `OMN_DIARIZATION=off` turns it off.
    pub fn start<R: tauri::Runtime>(app: &tauri::AppHandle<R>) -> Self {
        use tauri::Manager;
        let live = Self {
            own_profile_path: app
                .path()
                .app_data_dir()
                .ok()
                .map(|dir| dir.join(super::voiceprints::OWN_VOICE_PROFILE_FILE)),
            ..Self::default()
        };
        *CURRENT.lock().unwrap_or_else(|p| p.into_inner()) = Some(live.clone());
        if std::env::var("OMN_DIARIZATION").as_deref() == Ok("off") {
            log::info!("Speaker diarization off: OMN_DIARIZATION=off");
            return live;
        }
        let app = app.clone();
        let slot = live.session.clone();
        let own_profile_path = live.own_profile_path.clone();
        tauri::async_runtime::spawn(async move {
            let path = match super::models::ensure_embedding_model(&app).await {
                Ok(path) => path,
                Err(e) => {
                    log::warn!("Speaker diarization unavailable: {}", e);
                    return;
                }
            };
            let profiles = match app.try_state::<crate::state::AppState>() {
                Some(state) => super::voiceprints::load_voice_profiles(state.db_manager.pool())
                    .await
                    .unwrap_or_else(|e| {
                        log::warn!("Voice profiles not loaded, no speaker will be named: {}", e);
                        Vec::new()
                    }),
                None => Vec::new(),
            };
            log::info!("Loaded {} voice profiles", profiles.len());
            match tokio::task::spawn_blocking(move || DiarizationSession::new(&path, profiles)).await {
                Ok(Ok(mut session)) => {
                    // Read under the profile lock as the session goes live, so
                    // a "Forget my voice" during the model load is not undone.
                    let _profile = super::voiceprints::OWN_VOICE_PROFILE_LOCK.lock().unwrap_or_else(|p| p.into_inner());
                    let own_profile = own_profile_path.as_deref().and_then(super::voiceprints::read_own_voice_profile);
                    log::info!("Own voice profile {}", if own_profile.is_some() { "loaded" } else { "not saved yet" });
                    session.set_own_profile(own_profile);
                    *slot.lock().unwrap_or_else(|p| p.into_inner()) = Some(session);
                    log::info!("Speaker diarization ready");
                }
                Ok(Err(e)) => log::warn!("Speaker diarization model failed to load: {}", e),
                Err(e) => log::warn!("Speaker diarization loader panicked: {}", e),
            }
        });
        live
    }

    /// Speaker label for a 16kHz segment, or None while the model is not
    /// ready. Runs the model on a blocking thread.
    pub async fn label(&self, samples_16k: Vec<f32>) -> Option<String> {
        let slot = self.session.clone();
        tokio::task::spawn_blocking(move || {
            slot.lock()
                .unwrap_or_else(|p| p.into_inner())
                .as_mut()
                .and_then(|session| session.label_segment(&samples_16k))
        })
        .await
        .ok()
        .flatten()
    }

    /// Learns the user's voice from a 16kHz mic line; nothing while the
    /// model is not ready.
    pub async fn learn_own_voice(&self, mic_16k: Vec<f32>) {
        let slot = self.session.clone();
        let _ = tokio::task::spawn_blocking(move || {
            if let Some(session) = slot.lock().unwrap_or_else(|p| p.into_inner()).as_mut() {
                session.learn_own_voice(&mic_16k);
            }
        })
        .await;
    }

    /// Whether a call-side label is the user's own voice.
    pub fn is_own_voice(&self, label: &str) -> bool {
        self.session
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .as_ref()
            .is_some_and(|session| session.own_voice_labels().iter().any(|l| l == label))
    }

    /// Each speaker heard so far; empty when the model never loaded.
    pub fn voiceprints(&self) -> Vec<Voiceprint> {
        self.session
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .as_ref()
            .map(|session| session.voiceprints())
            .unwrap_or_default()
    }

    /// Call-side labels recognized as the user so far.
    pub fn own_voice_labels(&self) -> Vec<String> {
        self.session
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .as_ref()
            .map(|session| session.own_voice_labels())
            .unwrap_or_default()
    }

    /// Each voice heard, then lets the recording's session go: the speaker
    /// model and the voices stay out of memory until the next recording,
    /// unless that one has already started.
    pub fn finish(&self) -> FinishedSpeakers {
        let voices = self.voiceprints();
        let own_voice = self.own_voice_labels();
        if let Some(path) = &self.own_profile_path {
            let _write = super::voiceprints::OWN_VOICE_PROFILE_LOCK.lock().unwrap_or_else(|p| p.into_inner());
            let saved = super::voiceprints::read_own_voice_profile(path);
            let updated = self
                .session
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .as_ref()
                .and_then(|session| session.updated_own_profile(saved.as_ref()));
            if let Some(profile) = updated {
                match super::voiceprints::write_own_voice_profile(path, &profile) {
                    Ok(()) => log::info!("Saved the user's voice profile ({} lines)", profile.lines),
                    Err(e) => log::warn!("Failed to save the user's voice profile: {}", e),
                }
            }
        }
        let mut current = CURRENT.lock().unwrap_or_else(|p| p.into_inner());
        if current.as_ref().is_some_and(|c| std::sync::Arc::ptr_eq(&c.session, &self.session)) {
            *current = None;
        }
        FinishedSpeakers { voices, own_voice }
    }

    /// The guessed name of each voice that has one, by label.
    pub fn guesses(&self) -> HashMap<String, String> {
        names_by_label(self.voiceprints())
    }

    /// `guesses`, or None when no voice changed since the call that set
    /// `seen` (0 at first). A guess depends only on the voices and on the
    /// profiles, which are loaded once per recording: line counts, the
    /// user's own voice and names given meanwhile play no part.
    pub fn guesses_if_changed(&self, seen: &mut usize) -> Option<HashMap<String, String>> {
        let session = self.session.lock().unwrap_or_else(|p| p.into_inner());
        let session = session.as_ref()?;
        let heard = session.clusterer.segment_count();
        if heard == *seen {
            return None;
        }
        *seen = heard;
        Some(names_by_label(session.voiceprints()))
    }

    /// Where the voice changes inside a 16kHz segment (see
    /// `DiarizationSession::speaker_changes`); empty while the model is not
    /// ready.
    pub async fn speaker_changes(&self, samples_16k: Vec<f32>) -> Vec<usize> {
        let slot = self.session.clone();
        tokio::task::spawn_blocking(move || {
            slot.lock()
                .unwrap_or_else(|p| p.into_inner())
                .as_mut()
                .map(|session| session.speaker_changes(&samples_16k))
                .unwrap_or_default()
        })
        .await
        .unwrap_or_default()
    }
}

#[cfg(test)]
mod tests {
    use super::super::voiceprints::fold_extra_voices;
    use super::*;

    /// Takes the first two samples as the voice.
    struct FakeEmbedder;

    impl Embedder for FakeEmbedder {
        fn compute(&mut self, samples_16k: &[f32]) -> Result<Vec<f32>, EmbeddingError> {
            let norm = samples_16k[0].hypot(samples_16k[1]);
            Ok(vec![samples_16k[0] / norm, samples_16k[1] / norm])
        }
    }

    #[test]
    fn guesses_are_worked_out_again_only_when_a_voice_changed() {
        let profile = |name: &str, embedding| VoiceProfile { name: name.into(), embedding };
        let profiles = vec![profile("Ana", vec![1.0, 0.0]), profile("Ben", vec![0.0, 1.0])];
        let live = LiveDiarization::default();
        let mut seen = 0;
        assert_eq!(live.guesses_if_changed(&mut seen), None, "the model is not ready");
        *live.session.lock().unwrap() = Some(DiarizationSession::with_extractor(Box::new(FakeEmbedder), profiles));

        let line = |voice: [f32; 2], len: usize| {
            let mut samples = vec![0.5; len];
            samples[..2].copy_from_slice(&voice);
            samples
        };
        let (ana, ben) = ([1.0, 0.1], [0.1, 1.0]);
        let (long, short, tiny) = (MIN_SAMPLES_FOR_NEW_SPEAKER, MIN_SAMPLES_FOR_EMBEDDING, 100);
        // (voice, length, whether it moves a voice)
        let lines = [
            (ana, tiny, false),
            (ana, long, true),
            (ana, short, false),
            (ana, long, true),
            (ana, long, true),
            (ana, tiny, false),
            (ben, long, true),
            (ben, long, true),
            (ben, short, false),
            (ben, long, true),
            ([1.0, 0.9], long, true),
        ];
        let mut latest = HashMap::new();
        for (i, (voice, len, moves)) in lines.into_iter().enumerate() {
            live.session.lock().unwrap().as_mut().unwrap().label_segment(&line(voice, len));
            let changed = live.guesses_if_changed(&mut seen);
            assert_eq!(changed.is_some(), moves, "line {}", i);
            latest = changed.unwrap_or(latest);
            assert_eq!(latest, live.guesses(), "line {}", i);
        }
        let both = HashMap::from([("Speaker 1".into(), "Ana".into()), ("Speaker 2".into(), "Ben".into())]);
        assert_eq!(latest, both);

        // The user's own mic never changes a guess.
        live.session.lock().unwrap().as_mut().unwrap().learn_own_voice(&line(ana, long));
        assert_eq!(live.guesses_if_changed(&mut seen), None);
    }

    #[test]
    fn a_line_of_mostly_silence_joins_a_voice_but_never_starts_or_moves_one() {
        let mut session = DiarizationSession::with_extractor(Box::new(FakeEmbedder), Vec::new());
        // 3 s long, with this much sound at its start.
        let mut label = |voice: [f32; 2], speech: usize| {
            let mut samples = vec![0.0; 48_000];
            samples[..speech].fill(0.5);
            samples[..2].copy_from_slice(&voice);
            session.label_segment(&samples)
        };
        assert_eq!(label([0.5, 0.0], 9_600), None);
        assert_eq!(label([0.5, 0.0], 32_000).as_deref(), Some("Speaker 1"));
        assert_eq!(label([0.4, 0.3], 9_600).as_deref(), Some("Speaker 1"));
        assert_eq!(label([0.0, 0.5], 9_600), None);
        assert_eq!(label([0.0, 0.5], 32_000).as_deref(), Some("Speaker 2"));
        let voices = session.voiceprints();
        assert_eq!(voices.iter().map(|v| (v.segments, v.lines)).collect::<Vec<_>>(), [(1, 2), (1, 1)]);
        assert_eq!(voices[0].embedding, [1.0, 0.0]);
    }

    #[test]
    fn a_long_line_needs_more_than_a_second_of_speech_to_start_a_voice() {
        // 6 s long: 1.6 s of speech is a quarter of it, 3 s is half.
        let line = |speech: usize| {
            let mut samples = vec![0.0; 96_000];
            samples[..speech].fill(0.5);
            samples
        };
        assert!(mostly_silence(&line(25_600)));
        assert!(!mostly_silence(&line(48_000)));
        assert!(!mostly_silence(&line(25_600)[..48_000]));
    }

    #[test]
    fn speech_is_measured_against_the_loudest_part() {
        assert_eq!(speech_samples(&[0.0; 48_000]), 0);
        assert_eq!(speech_samples(&[0.0; 100]), 0);
        // Quiet speech counts; the room noise 40 dB under it does not.
        let mut samples = vec![0.0002; 48_000];
        samples[16_000..32_000].fill(0.02);
        assert!((15_600..=16_800).contains(&speech_samples(&samples)));
    }

    /// Replays a recorded meeting through the labeling, for tuning against
    /// an answer key: `cargo test --lib replay_meeting -- --ignored`.
    /// OMN_REPLAY_PCM: 16 kHz mono f32le; OMN_REPLAY_SEGMENTS: JSON
    /// [[start_s, end_s], ...] in the order the app labeled them;
    /// OMN_REPLAY_OUT: where the labels go; OMN_EMBED_MODEL: the CAM++ file;
    /// OMN_MAX_SPEAKERS and OMN_THRESHOLD override the clustering settings.
    /// OMN_REPLAY_SOURCES: optional JSON ["mic"|"system", ...] per segment;
    /// mic segments teach the user's voice, and system segments in it come
    /// out as "Me". The voices found to be the user at the end are printed,
    /// and the folds made at stop are applied.
    #[test]
    #[ignore]
    fn replay_meeting() {
        let var = |k: &str| std::env::var(k).unwrap_or_else(|_| panic!("{} not set", k));
        let bytes = std::fs::read(var("OMN_REPLAY_PCM")).unwrap();
        let pcm: Vec<f32> = bytes.chunks_exact(4).map(|b| f32::from_le_bytes([b[0], b[1], b[2], b[3]])).collect();
        let segments: Vec<(f64, f64)> = serde_json::from_str(&std::fs::read_to_string(var("OMN_REPLAY_SEGMENTS")).unwrap()).unwrap();
        let max = std::env::var("OMN_MAX_SPEAKERS").ok().and_then(|v| v.parse().ok()).unwrap_or(super::super::clustering::DEFAULT_MAX_SPEAKERS);
        let threshold = std::env::var("OMN_THRESHOLD").ok().and_then(|v| v.parse().ok()).unwrap_or(CLUSTER_SIMILARITY_THRESHOLD);
        let mut session = DiarizationSession::new(Path::new(&var("OMN_EMBED_MODEL")), Vec::new()).unwrap();
        session.clusterer = SpeakerClusterer::with_settings(max, threshold);
        let sources: Option<Vec<String>> = std::env::var("OMN_REPLAY_SOURCES")
            .ok()
            .map(|path| serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap());
        let mut labels: Vec<Option<String>> = segments
            .iter()
            .enumerate()
            .map(|(i, &(start, end))| {
                let a = ((start * 16_000.0) as usize).min(pcm.len());
                let b = ((end * 16_000.0) as usize).min(pcm.len());
                if sources.as_ref().is_some_and(|s| s[i] == "mic") {
                    session.learn_own_voice(&pcm[a..b]);
                    return None;
                }
                let label = session.label_segment(&pcm[a..b]);
                match label {
                    Some(l) if sources.is_some() && session.own_voice_labels().contains(&l) => Some("Me".to_string()),
                    other => other,
                }
            })
            .collect();
        let own_voice = session.own_voice_labels();
        println!("own voice at the end: {:?}", own_voice);
        let (_, folds) = fold_extra_voices(session.voiceprints(), &own_voice);
        println!("folds at stop: {:?}", folds);
        for label in &mut labels {
            if let Some(target) = label.as_ref().and_then(|l| folds.get(l)) {
                *label = target.clone();
            }
        }
        std::fs::write(var("OMN_REPLAY_OUT"), serde_json::to_string(&labels).unwrap()).unwrap();
        if let Ok(path) = std::env::var("OMN_REPLAY_EMBEDDINGS") {
            let embeddings: Vec<Option<Vec<f32>>> = segments
                .iter()
                .map(|&(start, end)| {
                    let a = ((start * 16_000.0) as usize).min(pcm.len());
                    let b = ((end * 16_000.0) as usize).min(pcm.len());
                    (b - a >= MIN_SAMPLES_FOR_EMBEDDING).then(|| session.extractor.compute(&pcm[a..b]).ok()).flatten()
                })
                .collect();
            std::fs::write(path, serde_json::to_string(&embeddings).unwrap()).unwrap();
        }
    }

    #[test]
    fn cuts_in_the_gap_between_words() {
        let mut samples = vec![0.5f32; 12_000];
        samples[7_000..7_400].iter_mut().for_each(|x| *x = 0.0);
        let cut = quietest_frame_center(&samples, 0, 12_000);
        assert!((7_000..7_400).contains(&cut), "cut at {}", cut);
    }
}
