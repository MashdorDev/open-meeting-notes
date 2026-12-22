//! The small always-on-top window that asks whether to stop recording
//! when a call ends. It never takes focus and never brings the
//! main window forward. It is made once, at startup, and hidden between
//! prompts: making a webview blocks the main thread, for up to 30 s when
//! measured on a busy PC, and a prompt comes just as a call starts.
//!
//! The page (`public/call-hud.html`) is plain HTML that only draws the prompt
//! kept here; it has no Tauri permissions, just the commands below.

use crate::call_detect::CallEvent;
use log::{info, warn};
use serde::Serialize;
use tauri::{AppHandle, Listener, LogicalSize, Manager, PhysicalPosition, PhysicalSize, Position, Runtime, WebviewWindow, WebviewWindowBuilder};

const LABEL: &str = "call-hud";
const WIDTH: f64 = 340.0;

#[derive(Debug, Clone, PartialEq)]
enum Prompt {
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
            Self::Ended { .. } => ("The call ended. Stop recording?".into(), None, vec![("stop", "Stop"), ("dismiss", "Keep recording")]),
            Self::Failed { title, detail } => (title.to_string(), Some(detail.clone()), vec![("dismiss", "Dismiss")]),
        };
        PromptView { title, detail, buttons }
    }
}

/// The prompt on screen.
static PROMPT: std::sync::Mutex<Option<Prompt>> = std::sync::Mutex::new(None);

fn current() -> Option<Prompt> {
    PROMPT.lock().unwrap_or_else(|e| e.into_inner()).clone()
}

fn show<R: Runtime>(app: &AppHandle<R>, prompt: Prompt) {
    *PROMPT.lock().unwrap_or_else(|e| e.into_inner()) = Some(prompt);
    // The page draws it and calls call_hud_fit, which shows the window.
    if let Some(window) = app.get_webview_window(LABEL) {
        if let Err(e) = window.eval("renderPrompt()") {
            warn!("Call prompt: could not draw it: {}", e);
        }
    }
}

fn clear_if<R: Runtime>(app: &AppHandle<R>, matches: impl Fn(&Prompt) -> bool) {
    {
        let mut current = PROMPT.lock().unwrap_or_else(|e| e.into_inner());
        if !current.as_ref().is_some_and(&matches) {
            return;
        }
        *current = None;
    }
    let handle = app.clone();
    // On the main thread, like call_hud_fit, so that a prompt raised right
    // after this one is not hidden.
    let _ = app.run_on_main_thread(move || {
        if let (None, Some(window)) = (current(), handle.get_webview_window(LABEL)) {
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
    app.listen("call-ended", move |event| {
        let Ok(call) = serde_json::from_str::<CallEvent>(event.payload()) else { return };
        if crate::is_recording() {
            show(&handle, Prompt::Ended { key: call.key });
        }
    });
    let handle = app.clone();
    app.listen("recording-stopped", move |_| {
        clear_if(&handle, |p| matches!(p, Prompt::Ended { .. }));
    });
}

/// The app is on the microphone again (another call, or it was only muted), so
/// Stop would cut a live call.
pub fn call_restarted<R: Runtime>(app: &AppHandle<R>, key: &str) {
    clear_if(app, |p| p.asks_to_stop(key));
}

pub fn show_failure<R: Runtime>(app: &AppHandle<R>, title: &'static str, error: &str) {
    warn!("Call prompt: {}: {}", title, error);
    show(app, Prompt::Failed { title, detail: error.to_string() });
}

#[tauri::command]
pub fn call_hud_prompt() -> Option<PromptView> {
    current().map(|p| p.view())
}

/// The page drew the prompt and needs this much height.
#[tauri::command]
pub fn call_hud_fit<R: Runtime>(window: WebviewWindow<R>, height: f64) -> Result<(), String> {
    // The prompt may have been cleared while the page drew it.
    if window.label() != LABEL || current().is_none() {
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
pub async fn call_hud_action<R: Runtime>(app: AppHandle<R>, action: String) {
    match (action.as_str(), current()) {
        ("stop", Some(Prompt::Ended { key })) => {
            info!("Call prompt: Stop pressed");
            let stopped = crate::call_detect::stop_recording_for_call(app.clone(), key).await;
            if !stopped && crate::is_recording() {
                show_failure(&app, "The recording was not stopped", "It is not a recording of this call. Stop it in Open Meeting Notes.");
            } else {
                clear_if(&app, |p| matches!(p, Prompt::Ended { .. }));
            }
        }
        _ => clear_if(&app, |_| true),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_restarted_call_takes_back_only_its_own_stop_question() {
        let ended = Prompt::Ended { key: "zoom".into() };
        assert!(ended.asks_to_stop("zoom"));
        assert!(!ended.asks_to_stop("teams"));
        assert!(!Prompt::Failed { title: "x", detail: String::new() }.asks_to_stop("zoom"));
    }
}
