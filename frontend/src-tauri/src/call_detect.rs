//! Notices when a call app starts using the microphone (a Zoom, Teams or
//! Meet call) and offers to record it, so nobody has to remember to press
//! record. When the call ends during a recording, however that recording was
//! started, it asks whether to stop; it never stops one by itself. It only
//! looks at which apps hold the microphone, never at what they capture.
//!
//! An app letting go of the microphone is not yet the end of a call: Firefox
//! releases it a few seconds after muting in Meet. While the app still plays
//! sound, or Meet still shows its captions, the call goes on. When the
//! captions go away in the same moment as the microphone, the call was left
//! and the sound is something else, such as music in another tab.
//!
//! macOS 14+ lists the audio clients and whether each is taking input
//! (Core Audio process objects, by bundle id). Windows lists the audio
//! sessions of each microphone with their process and whether they are
//! running. (Its consent store in the registry also names the apps using the
//! microphone, but newer Windows 11 builds stopped updating it.)

use crate::meeting_captions::Captions;
use log::{info, warn};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::time::{Duration, Instant};
use tauri::{AppHandle, Emitter, Runtime};
use tauri_plugin_store::StoreExt;

#[cfg(windows)]
mod wasapi;
#[cfg(windows)]
use wasapi::{microphone_users, speaker_users};

const POLL_EVERY: Duration = Duration::from_secs(3);
/// Polls in a row an app must hold the microphone before it counts as a
/// call: a voice memo or a quick dictation shouldn't trigger a prompt.
const POLLS_TO_START: u32 = 2;
/// Polls in a row without any sign of a call before it counts as over: long
/// enough to reload Meet, whose lobby takes the microphone again.
const POLLS_TO_END: u32 = 8;
/// How close together the microphone and Meet's captions must go for it to
/// be one act, leaving the call. A poll sees the microphone go up to 3 s late.
const LEFT_TOGETHER: Duration = Duration::from_secs(6);
/// After this long without the microphone, taking it again may be a new call
/// in an app that never went quiet (music in the browser), so it is offered.
const NEW_CALL_AFTER: Duration = Duration::from_secs(5 * 60);

const STORE_FILE: &str = "call-detection.json";
const SETTINGS_KEY: &str = "settings";

/// A call app, matched by bundle id on macOS and executable name on Windows.
pub struct CallApp {
    pub key: &'static str,
    pub name: &'static str,
    /// macOS bundle ids; an entry ending in '.' matches any id with that prefix
    /// (browser helper processes carry their own ids).
    mac: &'static [&'static str],
    /// Windows executable names, lowercase.
    windows: &'static [&'static str],
}

pub const CALL_APPS: &[CallApp] = &[
    CallApp { key: "zoom", name: "Zoom", mac: &["us.zoom.xos", "us.zoom."], windows: &["zoom.exe"] },
    CallApp {
        key: "teams",
        name: "Microsoft Teams",
        mac: &["com.microsoft.teams2", "com.microsoft.teams"],
        windows: &["ms-teams.exe", "teams.exe"],
    },
    CallApp { key: "slack", name: "Slack", mac: &["com.tinyspeck.slackmacgap"], windows: &["slack.exe"] },
    CallApp { key: "discord", name: "Discord", mac: &["com.hnc.Discord"], windows: &["discord.exe"] },
    CallApp { key: "webex", name: "Webex", mac: &["Cisco-Systems.Spark", "com.webex."], windows: &["webexmta.exe", "ciscocollabhost.exe"] },
    CallApp { key: "facetime", name: "FaceTime", mac: &["com.apple.FaceTime"], windows: &[] },
    CallApp { key: "whatsapp", name: "WhatsApp", mac: &["net.whatsapp.WhatsApp", "desktop.WhatsApp"], windows: &["whatsapp.exe", "whatsapp.root.exe"] },
    CallApp {
        key: "browser",
        name: "A browser call (Meet or another web call)",
        mac: &[
            "com.google.Chrome",
            "com.google.Chrome.",
            "org.mozilla.firefox",
            "com.apple.Safari",
            "com.apple.WebKit.GPU",
            "com.microsoft.edgemac",
            "com.microsoft.edgemac.",
            "company.thebrowser.Browser",
            "com.brave.Browser",
            "com.brave.Browser.",
        ],
        windows: &["chrome.exe", "msedge.exe", "firefox.exe", "brave.exe", "arc.exe"],
    },
];

fn matches(patterns: &[&str], id: &str) -> bool {
    patterns.iter().any(|p| if p.ends_with('.') { id.starts_with(p) } else { id == *p })
}

/// The call app a microphone user belongs to, by its bundle id (macOS) or
/// executable name (Windows).
pub fn classify(id: &str) -> Option<&'static CallApp> {
    let lower = id.to_ascii_lowercase();
    CALL_APPS.iter().find(|app| {
        if cfg!(target_os = "windows") {
            app.windows.contains(&lower.as_str())
        } else {
            matches(app.mac, id)
        }
    })
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct CallDetectionSettings {
    pub enabled: bool,
    /// Start recording without asking (it still shows that it did).
    pub auto_start: bool,
    /// Keys of call apps not to watch.
    pub ignored_apps: Vec<String>,
}

impl Default for CallDetectionSettings {
    fn default() -> Self {
        // Asking is harmless, so it is on; recording without asking is opt-in.
        Self { enabled: true, auto_start: false, ignored_apps: Vec::new() }
    }
}

pub fn load_settings<R: Runtime>(app: &AppHandle<R>) -> CallDetectionSettings {
    app.store(STORE_FILE)
        .ok()
        .and_then(|store| store.get(SETTINGS_KEY))
        .and_then(|value| serde_json::from_value(value).ok())
        .unwrap_or_default()
}

#[derive(Debug, Clone, Serialize)]
pub struct CallApplication {
    pub key: String,
    pub name: String,
}

#[tauri::command]
pub fn get_call_detection_settings<R: Runtime>(app: AppHandle<R>) -> CallDetectionSettings {
    load_settings(&app)
}

#[tauri::command]
pub fn set_call_detection_settings<R: Runtime>(app: AppHandle<R>, settings: CallDetectionSettings) -> Result<(), String> {
    let store = app.store(STORE_FILE).map_err(|e| e.to_string())?;
    store.set(SETTINGS_KEY, serde_json::to_value(&settings).map_err(|e| e.to_string())?);
    store.save().map_err(|e| e.to_string())
}

/// The call apps the detector knows, for the settings list.
#[tauri::command]
pub fn list_call_apps() -> Vec<CallApplication> {
    CALL_APPS.iter().map(|a| CallApplication { key: a.key.into(), name: a.name.into() }).collect()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CallEvent {
    pub key: String,
    pub name: String,
    /// The app started recording by itself (auto_start).
    pub auto_started: bool,
}

/// Ids of the apps taking microphone input right now, other than this one.
#[cfg(target_os = "macos")]
fn microphone_users() -> Vec<String> {
    audio_users(|p| p.is_running_input().unwrap_or(false))
}

/// Ids of the apps playing sound right now, other than this one.
#[cfg(target_os = "macos")]
fn speaker_users() -> Vec<String> {
    audio_users(|p| p.is_running_output().unwrap_or(false))
}

#[cfg(target_os = "macos")]
fn audio_users(running: impl Fn(&cidre::core_audio::Process) -> bool) -> Vec<String> {
    use cidre::core_audio as ca;
    let me = std::process::id() as i32;
    let Ok(processes) = ca::System::processes() else { return Vec::new() };
    processes
        .iter()
        .filter(|p| running(p))
        .filter(|p| p.pid().map_or(true, |pid| pid != me))
        .filter_map(|p| p.bundle_id().ok().map(|id| id.to_string()))
        .collect()
}

#[cfg(not(any(target_os = "macos", target_os = "windows")))]
fn microphone_users() -> Vec<String> {
    Vec::new()
}

#[cfg(not(any(target_os = "macos", target_os = "windows")))]
fn speaker_users() -> Vec<String> {
    Vec::new()
}

fn call_apps(ids: Vec<String>) -> HashSet<&'static str> {
    ids.iter().filter_map(|id| classify(id)).map(|a| a.key).collect()
}

/// What a poll saw.
struct Signals {
    now: Instant,
    /// Call apps using the microphone.
    mic: HashSet<&'static str>,
    /// Call apps playing sound.
    sound: HashSet<&'static str>,
    captions: Captions,
}

struct Call {
    /// Polls in a row with the microphone, until it counts as a call.
    seen: u32,
    active: bool,
    last_mic: Instant,
    /// When there was last any sign of the call: microphone, sound, captions.
    last_sign: Instant,
    /// Polls in a row without any sign of the call.
    quiet: u32,
}

/// Turns each poll's signals into start and end events. Pure, so it can be
/// tested without a microphone.
#[derive(Default)]
struct Tracker {
    calls: HashMap<&'static str, Call>,
}

impl Tracker {
    /// Whether a call's app is off the microphone, so its other signals count.
    fn needs_sound(&self, mic: &HashSet<&'static str>) -> bool {
        self.calls.iter().any(|(key, call)| call.active && !mic.contains(key))
    }

    /// Returns the calls that started, with whether that is certain (a browser
    /// back on the microphone after a long time may be a new call or an
    /// unmute, as its sound can be music), and those that ended with when there
    /// was last a sign of them.
    fn poll(&mut self, s: &Signals) -> (Vec<(&'static str, bool)>, Vec<(&'static str, Instant)>) {
        let mut started = Vec::new();
        let mut ended = Vec::new();
        for &key in &s.mic {
            let call = self.calls.entry(key).or_insert(Call { seen: 0, active: false, last_mic: s.now, last_sign: s.now, quiet: 0 });
            call.seen += 1;
            let again = call.active && key == "browser" && s.now.duration_since(call.last_mic) >= NEW_CALL_AFTER;
            if again || (!call.active && call.seen >= POLLS_TO_START) {
                call.active = true;
                started.push((key, !again));
            }
            call.last_mic = s.now;
            call.last_sign = s.now;
            call.quiet = 0;
        }
        self.calls.retain(|key, call| {
            if s.mic.contains(key) {
                return true;
            }
            if !call.active {
                return false;
            }
            let goes_on = match s.captions {
                Captions::Showing if *key == "browser" => true,
                Captions::GoneSince(gone) if *key == "browser" => s.sound.contains(key) && !within(gone, call.last_mic, LEFT_TOGETHER),
                _ => s.sound.contains(key),
            };
            if goes_on {
                call.quiet = 0;
                call.last_sign = s.now;
            } else {
                call.quiet += 1;
            }
            let over = call.quiet >= POLLS_TO_END;
            if over {
                ended.push((*key, call.last_sign));
            }
            !over
        });
        (started, ended)
    }
}

fn within(a: Instant, b: Instant, limit: Duration) -> bool {
    a.saturating_duration_since(b).max(b.saturating_duration_since(a)) <= limit
}

/// Through the notification manager, so the user's notification consent
/// and Do Not Disturb apply.
async fn notify<R: Runtime>(app: &AppHandle<R>, title: &str, body: &str) {
    use crate::notifications::commands::NotificationManagerState;
    use crate::notifications::types::{Notification, NotificationType};
    use tauri::Manager;
    let state = app.state::<NotificationManagerState<R>>();
    let manager = state.read().await;
    let Some(manager) = manager.as_ref() else { return };
    if let Err(e) = manager.show_notification(Notification::new(title, body, NotificationType::CallDetected)).await {
        warn!("Call detection: notification failed: {}", e);
    }
}

/// Which recording belongs to which call. Record (or auto-start) leaves a
/// pending mark; the next recording to start within a short wait claims it
/// by its session number. Only that call's end is then asked about. Without
/// a mark (record pressed by hand) any call that went on during the recording
/// is, also one that was muted all along.
#[derive(Debug, Clone, PartialEq)]
enum CallMark {
    Pending { key: String, at: std::time::Instant, after_session: u64 },
    Bound { key: String, session: u64 },
}

static CALL_MARK: std::sync::Mutex<Option<CallMark>> = std::sync::Mutex::new(None);

/// The recording each call's last prompt was about. Stop acts only on that
/// recording, so an old prompt never ends a later one.
static ASKED: std::sync::Mutex<BTreeMap<String, u64>> = std::sync::Mutex::new(BTreeMap::new());

/// How long a pending mark waits for its recording: Record reloads the page
/// and the recording starts a few seconds later. A start after this is
/// someone pressing record by hand.
const MARK_WAITS_FOR_START: Duration = Duration::from_secs(20);

fn current_session() -> u64 {
    crate::audio::recording_commands::recording_session()
}

fn mark_pending(key: String) {
    info!("Call detection: the next recording is for the {} call", key);
    *CALL_MARK.lock().unwrap_or_else(|e| e.into_inner()) =
        Some(CallMark::Pending { key, at: std::time::Instant::now(), after_session: current_session() });
}

/// Binds a pending mark to the recording that started for it, drops one
/// that waited too long, and returns the call the given recording is for.
fn mark_for_session(session: u64, started: Option<std::time::Instant>) -> Option<String> {
    let mut mark = CALL_MARK.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(CallMark::Pending { key, at, after_session }) = mark.clone() {
        if session > after_session {
            // The first recording after the mark claims it, if it came in time.
            // Judged by when the recording started, not when this poll ran.
            // Only the first recording after the mark can claim it; when more
            // than one started between polls the start time is the latest's,
            // which is no earlier than the first's, so a late first start
            // still can't pass.
            let in_time = started.is_some_and(|t| t.saturating_duration_since(at) <= MARK_WAITS_FOR_START);
            if in_time {
                info!("Call detection: recording {} is the {} call's", after_session + 1, key);
            } else {
                info!("Call detection: no recording started for the {} call in time", key);
            }
            *mark = in_time.then(|| CallMark::Bound { key, session: after_session + 1 });
        } else if at.elapsed() > MARK_WAITS_FOR_START + POLL_EVERY * 2 {
            // Nothing started; give a start near the end of the wait time to
            // be seen by a poll before dropping the mark.
            *mark = None;
        }
    }
    match mark.as_ref() {
        Some(CallMark::Bound { key, session: bound }) if *bound == session => Some(key.clone()),
        _ => None,
    }
}

/// Whether the end of a call is worth asking about: `call_recording` is the
/// call the running recording was started for, `recording_since` its start.
/// `silenced` is an ignored app, or another call still using the microphone (a
/// voice search during a Zoom call must not offer to stop recording it).
fn should_ask(key: &str, last_sign: Instant, call_recording: Option<&str>, recording_since: Option<Instant>, silenced: bool) -> bool {
    match call_recording {
        Some(call) => call == key,
        None => !silenced && recording_since.is_some_and(|start| last_sign >= start),
    }
}

/// Whether this call's last prompt was about this recording.
fn asked_about(key: &str, session: u64) -> bool {
    ASKED.lock().unwrap_or_else(|e| e.into_inner()).get(key) == Some(&session)
}

/// The prompt's Record: remembers which call the recording is for.
#[tauri::command]
pub fn mark_recording_for_call(key: String) {
    mark_pending(key);
}

/// The call-ended prompt's Stop: stops only the recording it asked about.
#[tauri::command]
pub async fn stop_recording_for_call<R: Runtime>(app: AppHandle<R>, key: String) -> bool {
    if !crate::is_recording() || !asked_about(&key, current_session()) {
        info!("Call detection: Stop for {} refused, it wasn't asked about the running recording", key);
        return false;
    }
    info!("Call detection: stopping the {} call's recording", key);
    crate::tray::stop_recording_from_detection(app).await;
    true
}

async fn onboarding_done<R: Runtime>(app: &AppHandle<R>) -> bool {
    crate::onboarding::load_onboarding_status(app).await.map(|s| s.completed).unwrap_or(false)
}

/// Starts the background watcher. It runs for the app's lifetime and reads
/// the settings on every poll, so changes apply without a restart.
pub fn start<R: Runtime>(app: AppHandle<R>) {
    if cfg!(not(any(target_os = "macos", target_os = "windows"))) {
        return;
    }
    tauri::async_runtime::spawn(async move {
        let mut tracker = Tracker::default();
        loop {
            tokio::time::sleep(POLL_EVERY).await;
            let settings = load_settings(&app);
            if !settings.enabled {
                tracker = Tracker::default();
                continue;
            }
            let now = Instant::now();
            // Every call app is tracked; the ignore list only silences
            // prompts, so unticking an app mid-call doesn't look like the
            // call ended.
            let mic = call_apps(tokio::task::spawn_blocking(microphone_users).await.unwrap_or_default());
            let sound = if tracker.needs_sound(&mic) {
                call_apps(tokio::task::spawn_blocking(speaker_users).await.unwrap_or_default())
            } else {
                HashSet::new()
            };
            let ignored = |key: &str| settings.ignored_apps.iter().any(|k| k == key);
            let on_a_call = mic.iter().any(|key| !ignored(key));
            let (started, ended) = tracker.poll(&Signals { now, mic, sound, captions: crate::meeting_captions::captions() });
            let recording = crate::is_recording();
            let session = current_session();
            let recording_since = crate::audio::recording_commands::recording_started_at();
            // Claim a pending mark as soon as its recording starts. Checking
            // only when the call ends would find the 20 s wait long over.
            let call_recording = if recording { mark_for_session(session, recording_since) } else { None };
            for (key, certain) in started {
                let Some(call_app) = CALL_APPS.iter().find(|a| a.key == key) else { continue };
                info!(
                    "Call detection: {} started using the microphone{}",
                    call_app.name,
                    if recording { " (already recording)" } else { "" }
                );
                crate::call_hud::call_restarted(&app, key);
                if recording || ignored(key) || !onboarding_done(&app).await {
                    continue;
                }
                // An unmute must not start recording a call the user chose to
                // stop recording, so when in doubt only ask.
                let auto_started = settings.auto_start && certain;
                if auto_started {
                    // The recording-started notification says it began.
                    mark_pending(key.to_string());
                    crate::tray::start_recording_from_detection(&app);
                } else {
                    notify(&app, "Call detected", &format!("{} is using your microphone. Open Meeting Notes to record it.", call_app.name)).await;
                }
                let _ = app.emit("call-detected", CallEvent { key: key.into(), name: call_app.name.into(), auto_started });
            }
            for (key, last_sign) in ended {
                let Some(call_app) = CALL_APPS.iter().find(|a| a.key == key) else { continue };
                info!("Call detection: the {} call ended", call_app.name);
                if recording && should_ask(key, last_sign, call_recording.as_deref(), recording_since, ignored(key) || on_a_call) {
                    info!("Call detection: asking whether to stop recording {}", session);
                    ASKED.lock().unwrap_or_else(|e| e.into_inner()).insert(key.to_string(), session);
                    let _ = app.emit("call-ended", CallEvent { key: key.into(), name: call_app.name.into(), auto_started: false });
                }
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn set(keys: &[&'static str]) -> HashSet<&'static str> {
        keys.iter().copied().collect()
    }

    /// Polls the tracker every 3 s from a fixed start.
    struct Run {
        tracker: Tracker,
        start: Instant,
        polls: u32,
    }

    impl Run {
        fn new() -> Self {
            Self { tracker: Tracker::default(), start: Instant::now(), polls: 0 }
        }

        fn now(&self) -> Instant {
            self.start + POLL_EVERY * self.polls
        }

        /// Polls `n` times; returns the keys that started and ended.
        fn poll(&mut self, n: u32, mic: &[&'static str], sound: &[&'static str], captions: Captions) -> (Vec<(&'static str, bool)>, Vec<&'static str>) {
            let (mut started, mut ended) = (Vec::new(), Vec::new());
            for _ in 0..n {
                self.polls += 1;
                let (s, e) = self.tracker.poll(&Signals { now: self.now(), mic: set(mic), sound: set(sound), captions });
                started.extend(s);
                ended.extend(e.into_iter().map(|(key, _)| key));
            }
            (started, ended)
        }
    }

    #[test]
    fn a_call_starts_after_two_polls_and_ends_once_quiet() {
        let mut run = Run::new();
        assert_eq!(run.poll(1, &["zoom"], &[], Captions::Unknown), (vec![], vec![]));
        assert_eq!(run.poll(9, &["zoom"], &[], Captions::Unknown), (vec![("zoom", true)], vec![]));
        assert_eq!(run.poll(POLLS_TO_END - 1, &[], &[], Captions::Unknown), (vec![], vec![]));
        // Back before the end counts (a reload): still the same call.
        assert_eq!(run.poll(1, &["zoom"], &[], Captions::Unknown), (vec![], vec![]));
        assert_eq!(run.poll(POLLS_TO_END, &[], &[], Captions::Unknown), (vec![], vec!["zoom"]));
        assert_eq!(run.poll(20, &[], &[], Captions::Unknown), (vec![], vec![]));
    }

    #[test]
    fn muting_or_hiding_captions_does_not_end_a_call() {
        let mut run = Run::new();
        run.poll(5, &["browser"], &["browser"], Captions::Showing);
        // Muted: the call still plays, or at least shows its captions.
        assert_eq!(run.poll(60, &[], &["browser"], Captions::Unknown), (vec![], vec![]));
        assert_eq!(run.poll(60, &[], &[], Captions::Showing), (vec![], vec![]));
        // Captions turned off while muted.
        let gone = Captions::GoneSince(run.now());
        assert_eq!(run.poll(60, &[], &["browser"], gone), (vec![], vec![]));
        // Then the call is left. It went on until now, so a recording that
        // started after the mute is asked about.
        let left = run.now();
        assert_eq!(run.poll(POLLS_TO_END - 1, &[], &[], gone), (vec![], vec![]));
        let last = Signals { now: left + POLL_EVERY * POLLS_TO_END, mic: set(&[]), sound: set(&[]), captions: gone };
        assert_eq!(run.tracker.poll(&last), (vec![], vec![("browser", left)]));
    }

    #[test]
    fn leaving_meet_ends_the_call_even_with_music_playing() {
        let mut run = Run::new();
        run.poll(5, &["browser"], &["browser"], Captions::Showing);
        let gone = Captions::GoneSince(run.now() + Duration::from_secs(1));
        assert_eq!(run.poll(POLLS_TO_END, &[], &["browser"], gone), (vec![], vec!["browser"]));
        // Captions say nothing about another app's call.
        run.poll(5, &["discord"], &["discord"], gone);
        let gone = Captions::GoneSince(run.now());
        assert_eq!(run.poll(60, &[], &["discord"], gone), (vec![], vec![]));
    }

    #[test]
    fn a_new_call_is_seen_when_the_app_never_went_quiet() {
        let mut run = Run::new();
        run.poll(5, &["browser"], &["browser"], Captions::Unknown);
        run.poll(20, &[], &["browser"], Captions::Unknown);
        assert_eq!(run.poll(5, &["browser"], &["browser"], Captions::Unknown), (vec![], vec![]));
        run.poll(100, &[], &["browser"], Captions::Unknown);
        assert_eq!(run.poll(5, &["browser"], &["browser"], Captions::Unknown), (vec![("browser", false)], vec![]));

        // Zoom's sound is the call itself, so it is still the same one.
        let mut run = Run::new();
        run.poll(5, &["zoom"], &["zoom"], Captions::Unknown);
        run.poll(120, &[], &["zoom"], Captions::Unknown);
        assert_eq!(run.poll(5, &["zoom"], &["zoom"], Captions::Unknown), (vec![], vec![]));
    }

    #[test]
    fn asks_about_calls_that_went_on_during_the_recording() {
        let start = Instant::now();
        let (before, during) = (start - Duration::from_secs(5), start + Duration::from_secs(5));
        // Started by hand.
        assert!(should_ask("browser", during, None, Some(start), false));
        assert!(!should_ask("browser", during, None, Some(start), true));
        // The call was over before this recording began.
        assert!(!should_ask("browser", before, None, Some(start), false));
        // Started for a call: only that one.
        assert!(should_ask("zoom", before, Some("zoom"), Some(start), false));
        assert!(!should_ask("browser", during, Some("zoom"), Some(start), false));

        ASKED.lock().unwrap().insert("browser".into(), 3);
        assert!(asked_about("browser", 3));
        assert!(!asked_about("zoom", 3));
        assert!(!asked_about("browser", 4));
    }

    #[test]
    fn a_mark_belongs_to_the_one_recording_that_started_for_it() {
        // Recording 4 is the user's, then Record marks the call.
        *CALL_MARK.lock().unwrap() = Some(CallMark::Pending { key: "zoom".into(), at: std::time::Instant::now(), after_session: 4 });
        // Waiting for its recording (the page reloads first).
        assert_eq!(mark_for_session(4, None), None);
        // Recording 5 starts for it.
        assert_eq!(mark_for_session(5, Some(std::time::Instant::now())).as_deref(), Some("zoom"));
        assert_eq!(mark_for_session(5, Some(std::time::Instant::now())).as_deref(), Some("zoom"));
        // The user stops it and starts recording 6 at once: not the call's.
        assert_eq!(mark_for_session(6, Some(std::time::Instant::now())), None);

        // A pending mark nobody claimed in time doesn't go to a later recording.
        *CALL_MARK.lock().unwrap() = Some(CallMark::Pending {
            key: "teams".into(),
            at: std::time::Instant::now() - MARK_WAITS_FOR_START - Duration::from_secs(1),
            after_session: 6,
        });
        assert_eq!(mark_for_session(7, Some(std::time::Instant::now())), None);

        // A recording that started 18 s after Record is in time even when
        // the poll that sees it runs at 21 s.
        let marked = std::time::Instant::now() - Duration::from_secs(21);
        *CALL_MARK.lock().unwrap() = Some(CallMark::Pending { key: "meet".into(), at: marked, after_session: 7 });
        assert_eq!(mark_for_session(8, Some(marked + Duration::from_secs(18))).as_deref(), Some("meet"));
    }

    #[test]
    fn a_short_mic_use_never_counts_as_a_call() {
        let mut run = Run::new();
        for _ in 0..3 {
            assert_eq!(run.poll(1, &["slack"], &[], Captions::Unknown), (vec![], vec![]));
            assert_eq!(run.poll(3, &[], &[], Captions::Unknown), (vec![], vec![]));
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn bundle_ids_map_to_call_apps() {
        assert_eq!(classify("us.zoom.xos").map(|a| a.key), Some("zoom"));
        assert_eq!(classify("com.google.Chrome.helper").map(|a| a.key), Some("browser"));
        assert_eq!(classify("com.microsoft.teams2").map(|a| a.key), Some("teams"));
        assert_eq!(classify("com.apple.VoiceMemos").map(|a| a.key), None);
        // "us.zoom." is a prefix; "us.zoomer" is not Zoom.
        assert_eq!(classify("us.zoomer.app").map(|a| a.key), None);
    }
}

#[cfg(all(test, any(target_os = "macos", windows)))]
mod live {
    /// Lists the apps taking microphone input right now:
    ///   cargo test --lib call_detect::live -- --ignored --nocapture
    #[test]
    #[ignore]
    fn print_microphone_users() {
        println!("microphone users: {:?}", super::microphone_users());
    }

    /// The watcher polls for as long as the app runs, so a poll must be cheap
    /// and leave no handles or memory behind.
    #[cfg(windows)]
    #[test]
    #[ignore]
    fn polling_is_cheap_and_leaks_nothing() {
        use windows::Win32::System::Threading::{GetCurrentProcess, GetProcessHandleCount};
        let usage = || {
            let mut handles = 0;
            unsafe { GetProcessHandleCount(GetCurrentProcess(), &mut handles) }.unwrap();
            (handles, memory_stats::memory_stats().unwrap().virtual_mem / 1024)
        };
        for round in 0..5 {
            let started = std::time::Instant::now();
            for _ in 0..500 {
                super::microphone_users();
            }
            let (handles, kib) = usage();
            println!("round {round}: {:?} per poll, {handles} handles, {kib} KiB", started.elapsed() / 500);
        }
    }
}
