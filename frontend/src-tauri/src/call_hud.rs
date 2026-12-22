//! The small always-on-top window that asks whether to record a call and
//! whether to stop when it ends. It never takes focus and never brings the
//! main window forward. It is made once, at startup, and hidden between
//! prompts: making a webview blocks the main thread, for up to 30 s when
//! measured on a busy PC, and a prompt comes just as a call starts.
//!
//! The page (`public/call-hud.html`) is plain HTML that only draws the prompt
//! kept here; it has no Tauri permissions, just the commands below.

use crate::call_detect::CallEvent;
use log::{info, warn};
use serde::Serialize;
use std::time::Duration;
use tauri::{AppHandle, Emitter, Listener, LogicalSize, Manager, PhysicalPosition, PhysicalSize, Position, Runtime, WebviewWindow, WebviewWindowBuilder};

const LABEL: &str = "call-hud";
const NOT_STARTED: &str = "The recording did not start";
const STILL_SAVING: &str = "The last recording is still being saved. Try again in a moment.";
const WIDTH: f64 = 340.0;
const ASK_FOR: Duration = Duration::from_secs(20);
const CONFIRM_FOR: Duration = Duration::from_secs(8);
const SAVING_LIMIT: Duration = Duration::from_secs(120);

#[derive(Debug, Clone, PartialEq)]
enum Prompt {
    Detected { key: String, name: String },
    /// Until the main window has saved the recording before this one.
    Waiting { key: String },
    Starting,
    Started { name: String },
    Ended { key: String },
    Failed { title: &'static str, detail: String },
}

#[derive(Debug, Serialize, PartialEq)]
pub struct PromptView {
    title: String,
    detail: Option<String>,
    /// (action, label), the main one first.
    buttons: Vec<(&'static str, &'static str)>,
}

impl Prompt {
    fn asks_to_stop(&self, call: &str) -> bool {
        matches!(self, Self::Ended { key } if key == call)
    }

    fn view(&self) -> PromptView {
        let (title, detail, buttons) = match self {
            Self::Detected { name, .. } => (format!("{name} call. Record it?"), None, vec![("record", "Record"), ("dismiss", "Dismiss")]),
            Self::Waiting { .. } => ("Saving the last recording first...".into(), None, vec![("dismiss", "Cancel")]),
            Self::Starting => ("Starting the recording...".into(), None, vec![]),
            Self::Started { name } => (format!("Now recording: {name} call."), Some("Let everyone on the call know.".into()), vec![("dismiss", "Dismiss")]),
            Self::Ended { .. } => ("The call ended. Stop recording?".into(), None, vec![("stop", "Stop"), ("dismiss", "Keep recording")]),
            Self::Failed { title, detail } => (title.to_string(), Some(detail.clone()), vec![("dismiss", "Dismiss")]),
        };
        PromptView { title, detail, buttons }
    }

    fn shown_for(&self) -> Option<Duration> {
        match self {
            Self::Detected { .. } => Some(ASK_FOR),
            Self::Started { .. } => Some(CONFIRM_FOR),
            _ => None,
        }
    }
}

/// Whether the main window is still saving the last recording.
static SAVING: std::sync::LazyLock<tokio::sync::watch::Sender<bool>> = std::sync::LazyLock::new(|| tokio::sync::watch::channel(false).0);
/// The prompt on screen, with a number that changes with every prompt.
static PROMPT: std::sync::Mutex<(u64, Option<Prompt>)> = std::sync::Mutex::new((0, None));

fn current() -> (u64, Option<Prompt>) {
    PROMPT.lock().unwrap_or_else(|e| e.into_inner()).clone()
}

fn show<R: Runtime>(app: &AppHandle<R>, prompt: Prompt) {
    let shown_for = prompt.shown_for();
    let number = {
        let mut current = PROMPT.lock().unwrap_or_else(|e| e.into_inner());
        *current = (current.0 + 1, Some(prompt));
        current.0
    };
    // The page draws it and calls call_hud_fit, which shows the window.
    if let Some(window) = app.get_webview_window(LABEL) {
        if let Err(e) = window.eval("renderPrompt()") {
            warn!("Call prompt: could not draw it: {}", e);
        }
    }
    if let Some(time) = shown_for {
        let app = app.clone();
        tauri::async_runtime::spawn(async move {
            tokio::time::sleep(time).await;
            clear_if(&app, |n, _| n == number);
        });
    }
}

fn clear_if<R: Runtime>(app: &AppHandle<R>, matches: impl Fn(u64, &Prompt) -> bool) {
    {
        let mut current = PROMPT.lock().unwrap_or_else(|e| e.into_inner());
        if !current.1.as_ref().is_some_and(|p| matches(current.0, p)) {
            return;
        }
        current.1 = None;
    }
    let handle = app.clone();
    // On the main thread, like call_hud_fit, so that a prompt raised right
    // after this one is not hidden.
    let _ = app.run_on_main_thread(move || {
        if let (None, Some(window)) = (current().1, handle.get_webview_window(LABEL)) {
            if let Err(e) = set_visible(&window, false) {
                warn!("Call prompt: could not hide it: {}", e);
            }
        }
    });
}

/// Tauri's own show() activates the window from the second time on.
#[cfg(target_os = "windows")]
fn set_visible<R: Runtime>(window: &WebviewWindow<R>, visible: bool) -> tauri::Result<()> {
    use windows::Win32::UI::WindowsAndMessaging::{ShowWindow, SW_HIDE, SW_SHOWNOACTIVATE};
    let command = if visible { SW_SHOWNOACTIVATE } else { SW_HIDE };
    // Returns whether the window was visible before, not success.
    let _ = unsafe { ShowWindow(window.hwnd()?, command) };
    // A window that was hidden gets its taskbar button back when shown.
    window.set_skip_taskbar(true)
}

#[cfg(not(target_os = "windows"))]
fn set_visible<R: Runtime>(window: &WebviewWindow<R>, visible: bool) -> tauri::Result<()> {
    if visible { window.show() } else { window.hide() }
}

/// Puts the window in the top right corner of the screen the pointer is on.
fn place<R: Runtime>(window: &WebviewWindow<R>, height: f64) -> tauri::Result<()> {
    let pointer_monitor = window.cursor_position().ok().and_then(|p| window.monitor_from_point(p.x, p.y).ok().flatten());
    let Some(monitor) = pointer_monitor.or(window.primary_monitor()?) else { return Ok(()) };
    let (area, scale) = (monitor.work_area(), monitor.scale_factor());
    let width = (WIDTH * scale).round() as u32;
    let corner = PhysicalPosition::new(area.position.x + area.size.width as i32 - width as i32, area.position.y);
    // macOS places windows in logical units, and would convert with the scale
    // of the screen the window was on before.
    window.set_position(if cfg!(target_os = "macos") { Position::Logical(corner.to_logical(scale)) } else { corner.into() })?;
    window.set_size(PhysicalSize::new(width, (height * scale).round() as u32))
}

/// Follows the call events (call_detect.rs) and the recording state.
pub fn init<R: Runtime>(app: &AppHandle<R>) {
    if cfg!(not(any(target_os = "macos", target_os = "windows"))) {
        return;
    }
    let config = app.config().app.windows.iter().find(|w| w.label == LABEL);
    let built = config.map(|config| WebviewWindowBuilder::from_config(app, config).and_then(|b| b.build()));
    if let Some(Err(e)) = built {
        warn!("Call prompt: could not make the window: {}", e);
    }
    let handle = app.clone();
    app.listen("call-detected", move |event| {
        let Ok(call) = serde_json::from_str::<CallEvent>(event.payload()) else { return };
        // An automatic start reports through start_recording.
        // And another app's call must not replace a start already asked for.
        let starting = matches!(current().1, Some(Prompt::Waiting { .. } | Prompt::Starting));
        if !call.auto_started && !starting && !crate::is_recording() {
            show(&handle, Prompt::Detected { name: short_name(&call.key, call.name), key: call.key });
        }
    });
    let handle = app.clone();
    app.listen("call-ended", move |event| {
        let Ok(call) = serde_json::from_str::<CallEvent>(event.payload()) else { return };
        if crate::is_recording() {
            show(&handle, Prompt::Ended { key: call.key });
        }
    });
    let handle = app.clone();
    app.listen("recording-started", move |_| {
        clear_if(&handle, |_, p| matches!(p, Prompt::Detected { .. } | Prompt::Waiting { .. } | Prompt::Failed { .. }));
    });
    let handle = app.clone();
    app.listen("recording-stopped", move |_| {
        clear_if(&handle, |_, p| matches!(p, Prompt::Ended { .. } | Prompt::Started { .. }));
    });
}

/// The settings list names browsers in a phrase too long for "<name> call".
fn short_name(key: &str, name: String) -> String {
    if key == "browser" { "Browser".into() } else { name }
}

/// The call ended: an unanswered offer is out of date.
pub fn call_over<R: Runtime>(app: &AppHandle<R>, over: &str) {
    clear_if(app, |_, p| matches!(p, Prompt::Detected { key, .. } | Prompt::Waiting { key } if key == over));
}

/// The call may have ended during the wait, which call_detect.rs notices late
/// or, with music playing in the browser, not at all. Off the microphone can
/// also mean muted, so that asks again.
fn after_waiting(saved: bool, on_call: bool, key: &str, name: &str) -> Prompt {
    match (saved, on_call) {
        (false, _) => Prompt::Failed { title: NOT_STARTED, detail: STILL_SAVING.into() },
        (true, true) => Prompt::Starting,
        (true, false) => Prompt::Detected { key: key.into(), name: name.into() },
    }
}

/// Starts a recording of a call without the main window: a reload to the home
/// page, which the tray uses, would drop unsaved edits on another page.
pub fn start_recording<R: Runtime>(app: &AppHandle<R>, key: String, name: String) {
    let app = app.clone();
    let name = short_name(&key, name);
    tauri::async_runtime::spawn(async move {
        // The main window saves a recording from the text it holds, which the
        // next start clears.
        if *SAVING.borrow() {
            let waiting = Prompt::Waiting { key: key.clone() };
            show(&app, waiting.clone());
            let mut saving = SAVING.subscribe();
            let saved = tokio::time::timeout(SAVING_LIMIT, saving.wait_for(|saving| !saving)).await.is_ok();
            let on_call = crate::call_detect::on_microphone(&key).await;
            // Cancelled, or the call is over.
            if current().1 != Some(waiting) {
                return;
            }
            let next = after_waiting(saved, on_call, &key, &name);
            show(&app, next.clone());
            if next != Prompt::Starting {
                return;
            }
        } else {
            show(&app, Prompt::Starting);
        }
        crate::call_detect::mark_recording_for_call(key);
        // The title format of the home page's own starts.
        let title = chrono::Local::now().format("Meeting %d_%m_%y_%H_%M_%S").to_string();
        match crate::start_recording_with_devices_and_meeting(app.clone(), None, None, Some(title)).await {
            Ok(()) => show(&app, Prompt::Started { name }),
            // Started by hand meanwhile.
            Err(_) if crate::is_recording() => clear_if(&app, |_, p| *p == Prompt::Starting),
            Err(e) => {
                let _ = app.emit("recording-start-failed", ());
                crate::tray::update_tray_menu(&app);
                show_failure(&app, NOT_STARTED, &e);
            }
        }
    });
}

/// The app is on the microphone again (another call, or it was only muted), so
/// Stop would cut a live call.
pub fn call_restarted<R: Runtime>(app: &AppHandle<R>, key: &str) {
    clear_if(app, |_, p| p.asks_to_stop(key));
}

pub fn show_failure<R: Runtime>(app: &AppHandle<R>, title: &'static str, error: &str) {
    warn!("Call prompt: {}: {}", title, error);
    show(app, Prompt::Failed { title, detail: plain_reason(error) });
}

fn plain_reason(error: &str) -> String {
    if error == "Recording already in progress" {
        return STILL_SAVING.into();
    }
    if error == crate::audio::recording_commands::TRANSCRIPTION_RUNTIME_START_ERROR_CODE {
        return crate::audio::recording_commands::TRANSCRIPTION_RUNTIME_USER_MESSAGE.into();
    }
    error.trim_start_matches("Failed to start recording: ").to_string()
}

#[tauri::command]
pub fn call_hud_prompt() -> Option<PromptView> {
    current().1.map(|p| p.view())
}

/// The page drew the prompt and needs this much height.
#[tauri::command]
pub fn call_hud_fit<R: Runtime>(window: WebviewWindow<R>, height: f64) -> Result<(), String> {
    // The prompt may have been cleared while the page drew it.
    if window.label() != LABEL || current().1.is_none() {
        return Ok(());
    }
    let fit = || -> tauri::Result<()> {
        if window.is_visible()? {
            return window.set_size(LogicalSize::new(WIDTH, height));
        }
        place(&window, height)?;
        set_visible(&window, true)
    };
    fit().map_err(|e| e.to_string())
}

#[tauri::command]
pub fn set_saving_recording(saving: bool) {
    SAVING.send_replace(saving);
}

#[tauri::command]
pub async fn call_hud_action<R: Runtime>(app: AppHandle<R>, action: String) {
    match (action.as_str(), current().1) {
        ("record", Some(Prompt::Detected { key, name })) => {
            info!("Call prompt: Record pressed");
            start_recording(&app, key, name);
        }
        ("stop", Some(Prompt::Ended { key })) => {
            info!("Call prompt: Stop pressed");
            let stopped = crate::call_detect::stop_recording_for_call(app.clone(), key).await;
            if !stopped && crate::is_recording() {
                show_failure(&app, "The recording was not stopped", "It is not a recording of this call. Stop it in Open Meeting Notes.");
            } else {
                clear_if(&app, |_, p| matches!(p, Prompt::Ended { .. }));
            }
        }
        _ => clear_if(&app, |_, _| true),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_offer_and_the_confirmation_go_away_by_themselves() {
        let name = || "Zoom".to_string();
        assert_eq!(Prompt::Detected { key: "zoom".into(), name: name() }.shown_for(), Some(ASK_FOR));
        assert_eq!(Prompt::Started { name: name() }.shown_for(), Some(CONFIRM_FOR));
        assert_eq!(Prompt::Ended { key: "zoom".into() }.shown_for(), None);
        assert_eq!(Prompt::Failed { title: "x", detail: String::new() }.shown_for(), None);
    }

    #[test]
    fn a_start_that_waited_never_records_a_call_that_is_over() {
        assert_eq!(after_waiting(true, true, "zoom", "Zoom"), Prompt::Starting);
        let asks_again = after_waiting(true, false, "zoom", "Zoom");
        assert_eq!(asks_again, Prompt::Detected { key: "zoom".into(), name: "Zoom".into() });
        assert_eq!(asks_again.shown_for(), Some(ASK_FOR));
        assert!(matches!(after_waiting(false, true, "zoom", "Zoom"), Prompt::Failed { .. }));
    }

    #[test]
    fn start_errors_read_as_plain_text() {
        assert_eq!(plain_reason("Failed to start recording: no input device"), "no input device");
        assert!(plain_reason("Recording already in progress").contains("still being saved"));
        assert!(plain_reason("TRANSCRIPTION_RUNTIME_INITIALIZATION_FAILED").contains("Restart"));
    }

    #[test]
    fn a_restarted_call_takes_back_only_its_own_stop_question() {
        let ended = Prompt::Ended { key: "zoom".into() };
        assert!(ended.asks_to_stop("zoom"));
        assert!(!ended.asks_to_stop("teams"));
        assert!(!Prompt::Failed { title: "x", detail: String::new() }.asks_to_stop("zoom"));
    }
}
