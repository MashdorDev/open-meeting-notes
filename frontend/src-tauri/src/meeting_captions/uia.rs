//! Reads Meet's caption region from the browser through Windows UI Automation.

use super::{capture, parse_caption_texts, Read, Shared};
use std::sync::atomic::{AtomicBool, Ordering};
use windows::core::BOOL;
use windows::Win32::Foundation::{HWND, LPARAM};
use windows::Win32::System::Com::{CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED};
use windows::Win32::System::Variant::VARIANT;
use windows::Win32::UI::Accessibility::*;
use windows::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GetAncestor, GetClassNameW, GetForegroundWindow, GetWindowThreadProcessId, IsHungAppWindow, IsWindowVisible, GA_ROOTOWNER,
};

/// Top-level windows of Firefox and of Chromium browsers (Chrome, Edge).
const BROWSER_CLASSES: [&str; 2] = ["MozillaWindowClass", "Chrome_WidgetWin_1"];
/// Chromium's window class is shared by Electron apps (VS Code, Slack,
/// Discord), whose trees are large, so only these programs are searched.
const BROWSER_PROGRAMS: [&str; 7] = ["chrome.exe", "msedge.exe", "brave.exe", "firefox.exe", "arc.exe", "vivaldi.exe", "opera.exe"];
/// The caption region's label in an English Meet. Other languages are
/// recognised by the shape of what the region holds.
const CAPTIONS_LABEL: &str = "Captions";

/// Reads captions until told to stop; runs on its own thread.
pub(super) fn run(shared: &Shared) {
    let stop = &shared.stop;
    // SAFETY: COM is set up and torn down on this thread, which owns
    // every UI Automation object it creates.
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        match CoCreateInstance::<_, IUIAutomation>(&CUIAutomation, None, CLSCTX_INPROC_SERVER) {
            Ok(automation) => capture(
                shared,
                || find_meet_captions(&automation, stop, false).ok().flatten(),
                |region| match caption_texts(&automation, region) {
                    Ok(texts) => Read::Texts(texts),
                    Err(_) if region.CurrentName().is_err() => Read::Gone,
                    // A line went away mid-read: reading on would miss the
                    // lines after it, which the next read would log again.
                    Err(_) => Read::Partial,
                },
            ),
            Err(e) => log::warn!("Meeting captions off: UI Automation unavailable: {}", e),
        }
        CoUninitialize();
    }
}

/// The browser windows on the desktop, front to back. Listed through Win32,
/// which answers without asking the windows: one hung program made the same
/// list from UI Automation take over 30 s. A browser that is itself hung is
/// left for the next search.
unsafe fn browser_windows() -> Vec<HWND> {
    unsafe extern "system" fn add(window: HWND, windows: LPARAM) -> BOOL {
        let mut class = [0u16; 64];
        let len = GetClassNameW(window, &mut class) as usize;
        let class = String::from_utf16_lossy(&class[..len]);
        if IsWindowVisible(window).as_bool() && BROWSER_CLASSES.contains(&class.as_str()) && is_browser(window) && !IsHungAppWindow(window).as_bool() {
            // SAFETY: `windows` is the Vec below, alive for the whole call.
            (*(windows.0 as *mut Vec<HWND>)).push(window);
        }
        true.into()
    }
    let mut windows: Vec<HWND> = Vec::new();
    let _ = EnumWindows(Some(add), LPARAM(&mut windows as *mut _ as isize));
    windows
}

/// Whether the window belongs to one of the browsers in `BROWSER_PROGRAMS`.
unsafe fn is_browser(window: HWND) -> bool {
    let mut pid = 0;
    GetWindowThreadProcessId(window, Some(&mut pid));
    crate::windows_process::exe_name(pid).is_some_and(|exe| BROWSER_PROGRAMS.contains(&exe.as_str()))
}

/// The caption region of a Meet tab, when captions are on. With several
/// Meet tabs, the one in the focused window and on screen wins; otherwise
/// the first, and the log says which. Gives up as soon as `stop` is set.
unsafe fn find_meet_captions(automation: &IUIAutomation, stop: &AtomicBool, trace: bool) -> windows::core::Result<Option<IUIAutomationElement>> {
    let documents = automation.CreatePropertyCondition(UIA_ControlTypePropertyId, &VARIANT::from(UIA_DocumentControlTypeId.0))?;
    let focused = GetAncestor(GetForegroundWindow(), GA_ROOTOWNER);
    let mut found: Vec<(u8, String, IUIAutomationElement)> = Vec::new();
    for handle in browser_windows() {
        if stop.load(Ordering::SeqCst) {
            return Ok(None);
        }
        // Closed since it was listed.
        let Ok(window) = automation.ElementFromHandle(handle) else { continue };
        let in_focus = handle == focused;
        let docs = window.FindAll(TreeScope_Descendants, &documents)?;
        if trace {
            println!("window {:?} focused: {} documents: {}", window.CurrentName()?.to_string(), in_focus, docs.Length()?);
        }
        for j in 0..docs.Length()? {
            if stop.load(Ordering::SeqCst) {
                return Ok(None);
            }
            let doc = docs.GetElement(j)?;
            let title = doc.CurrentName()?.to_string();
            if trace {
                println!("   doc: {:?}", title);
            }
            // "Meet - abc-defg-hij": the tab title of a Meet call.
            if !title.starts_with("Meet ") {
                continue;
            }
            if let Some(region) = caption_region(automation, &doc, stop, trace)? {
                // A background tab's document is off screen.
                let on_screen = !doc.CurrentIsOffscreen()?.as_bool();
                found.push((in_focus as u8 * 2 + on_screen as u8, title, region));
            }
        }
    }
    let best = found.iter().map(|(score, _, _)| *score).max();
    let Some(i) = found.iter().position(|(score, _, _)| Some(*score) == best) else { return Ok(None) };
    if found.len() > 1 {
        log::info!(
            "{} Meet tabs show captions; reading {:?} (focused window and on screen first)",
            found.len(),
            found[i].1
        );
    }
    Ok(Some(found.swap_remove(i).2))
}

/// The caption region in a Meet document: the region labelled "Captions",
/// or else the one landmark region whose texts read as speaker blocks.
unsafe fn caption_region(
    automation: &IUIAutomation,
    doc: &IUIAutomationElement,
    stop: &AtomicBool,
    trace: bool,
) -> windows::core::Result<Option<IUIAutomationElement>> {
    let labelled = automation.CreateAndCondition(
        &automation.CreatePropertyCondition(UIA_ControlTypePropertyId, &VARIANT::from(UIA_GroupControlTypeId.0))?,
        &automation.CreatePropertyCondition(UIA_NamePropertyId, &VARIANT::from(CAPTIONS_LABEL))?,
    )?;
    // ARIA regions with a label are custom landmarks.
    let landmark = automation.CreatePropertyCondition(UIA_LandmarkTypePropertyId, &VARIANT::from(UIA_CustomLandmarkTypeId.0))?;
    let candidates = doc.FindAll(TreeScope_Descendants, &automation.CreateOrCondition(&labelled, &landmark)?)?;
    let mut shaped = Vec::new();
    for i in 0..candidates.Length()? {
        if stop.load(Ordering::SeqCst) {
            return Ok(None);
        }
        let region = candidates.GetElement(i)?;
        let name = region.CurrentName()?.to_string();
        if name == CAPTIONS_LABEL {
            if trace {
                println!("      region {:?}: labelled", name);
            }
            return Ok(Some(region));
        }
        let blocks = parse_caption_texts(&caption_texts(automation, &region).unwrap_or_default()).len();
        if trace {
            println!("      region {:?}: {} speaker blocks", name, blocks);
        }
        if blocks > 0 {
            shaped.push(region);
        }
    }
    // Two regions with that shape (the chat panel can look alike): unsure.
    Ok(if shaped.len() == 1 { shaped.pop() } else { None })
}

/// The texts under the caption region in tree order, with their depth.
unsafe fn caption_texts(automation: &IUIAutomation, region: &IUIAutomationElement) -> windows::core::Result<Vec<(usize, String)>> {
    // Fails once the element is gone, which tells the caller to search again.
    region.CurrentName()?;
    let walker = automation.ControlViewWalker()?;
    let mut texts = Vec::new();
    walk(&walker, region, 0, &mut texts)?;
    Ok(texts)
}

/// The walker's next element: None at the end, an error when the element
/// went away (Meet replaces caption lines as it revises).
fn next(step: windows::core::Result<IUIAutomationElement>) -> windows::core::Result<Option<IUIAutomationElement>> {
    match step {
        Ok(element) => Ok(Some(element)),
        // A null element, which the walker returns at the end.
        Err(e) if e.code() == windows::core::Error::empty().code() => Ok(None),
        Err(e) => Err(e),
    }
}

unsafe fn walk(
    walker: &IUIAutomationTreeWalker,
    parent: &IUIAutomationElement,
    depth: usize,
    texts: &mut Vec<(usize, String)>,
) -> windows::core::Result<()> {
    let mut child = next(walker.GetFirstChildElement(parent))?;
    while let Some(element) = child {
        if element.CurrentControlType()? == UIA_TextControlTypeId {
            texts.push((depth, element.CurrentName()?.to_string()));
        }
        walk(walker, &element, depth + 1, texts)?;
        child = next(walker.GetNextSiblingElement(&element))?;
    }
    Ok(())
}

#[cfg(test)]
mod live {
    use super::*;

    /// Prints what the search sees; run during a Meet call with captions on:
    /// cargo test --lib meeting_captions::uia::live -- --ignored --nocapture
    #[test]
    #[ignore]
    fn search_steps() {
        unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            let automation: IUIAutomation = CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER).unwrap();
            let started = std::time::Instant::now();
            let found = find_meet_captions(&automation, &AtomicBool::new(false), true);
            println!("search took {:?}", started.elapsed());
            println!("found: {:?}", found.as_ref().map(|f| f.is_some()));
            if let Ok(Some(region)) = found {
                println!("texts: {:?}", caption_texts(&automation, &region));
            }
        }
    }
}
