//! Signing out of Windows or shutting it down ends the app without the tray's
//! Quit, so the page is asked here to save an open summary edit.

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};
use tauri::{AppHandle, Listener, Manager, WebviewWindow};
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::System::Threading::SetProcessShutdownParameters;
use windows::Win32::UI::Shell::{DefSubclassProc, SetWindowSubclass};
use windows::Win32::UI::WindowsAndMessaging::{
    DispatchMessageW, MsgWaitForMultipleObjects, PeekMessageW, TranslateMessage, MSG, PM_REMOVE,
    QS_ALLINPUT, WM_QUERYENDSESSION,
};

/// Windows gives an app about 5 s.
const SAVE_WAIT: Duration = Duration::from_secs(2);
static PAGE_DONE: AtomicBool = AtomicBool::new(false);

pub fn init(app: &AppHandle) {
    let Some(window) = app.get_webview_window("main") else {
        return;
    };
    app.listen("session-end-saved", |_| {
        PAGE_DONE.store(true, Ordering::SeqCst)
    });
    let hwnd = match window.hwnd() {
        Ok(hwnd) => hwnd,
        Err(e) => return log::error!("Session end: no main window handle: {}", e),
    };
    let window = Box::into_raw(Box::new(window)) as usize;
    unsafe {
        if !SetWindowSubclass(hwnd, Some(window_proc), 1, window).as_bool() {
            log::error!("Session end: could not watch the main window");
        }
        // Windows ends higher levels first (0x280 is the default), so the
        // WebView2 processes are still running when the page has to save.
        if let Err(e) = SetProcessShutdownParameters(0x300, 0) {
            log::warn!("Session end: could not set the shutdown order: {}", e);
        }
    }
}

unsafe extern "system" fn window_proc(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    _id: usize,
    window: usize,
) -> LRESULT {
    // WM_ENDSESSION is too late: tao is closing its event loop by then, and the
    // page no longer gets answers from commands.
    if message == WM_QUERYENDSESSION {
        save_open_edit(&*(window as *const WebviewWindow));
    }
    DefSubclassProc(hwnd, message, wparam, lparam)
}

/// Blocks the main thread. The page needs that thread for its commands, so
/// messages are handled during the wait.
fn save_open_edit(window: &WebviewWindow) {
    PAGE_DONE.store(false, Ordering::SeqCst);
    let start = Instant::now();
    if let Err(e) = window.eval("window.dispatchEvent(new CustomEvent('session-ending'))") {
        return log::error!("Session end: could not reach the page: {}", e);
    }
    while !PAGE_DONE.load(Ordering::SeqCst) {
        if start.elapsed() > SAVE_WAIT {
            return log::warn!("Session end: the page did not answer in time");
        }
        let mut message = MSG::default();
        unsafe {
            if PeekMessageW(&mut message, None, 0, 0, PM_REMOVE).as_bool() {
                let _ = TranslateMessage(&message);
                DispatchMessageW(&message);
            } else {
                MsgWaitForMultipleObjects(None, false, 20, QS_ALLINPUT);
            }
        }
    }
    log::info!("Session end: the page answered after {:?}", start.elapsed());
}
