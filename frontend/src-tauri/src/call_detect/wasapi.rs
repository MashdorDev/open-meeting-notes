//! Which programs have a running audio stream, from Windows' audio sessions.

use crate::windows_process::{exe_name, parent};
use windows::core::{Interface, Result};
use windows::Win32::Media::Audio::*;
use windows::Win32::System::Com::{CoCreateInstance, CoIncrementMTAUsage, CLSCTX_ALL};

/// Executable names of the programs capturing from any microphone right now,
/// other than this app.
pub fn microphone_users() -> Vec<String> {
    programs(eCapture)
}

/// The same for programs playing sound.
pub fn speaker_users() -> Vec<String> {
    programs(eRender)
}

fn programs(flow: EDataFlow) -> Vec<String> {
    // Setting COM up and tearing it down on every poll leaks about 2 KB each
    // time, so the process keeps it from the first poll on.
    static COM: std::sync::Once = std::sync::Once::new();
    // SAFETY: COM stays set up for every thread that has not chosen its own
    // apartment, so the objects `active_processes` uses are always valid.
    let pids = unsafe {
        COM.call_once(|| {
            if let Err(e) = CoIncrementMTAUsage() {
                log::warn!("Call detection: COM unavailable: {}", e);
            }
        });
        active_processes(flow)
    };
    let pids = pids.unwrap_or_else(|e| {
        log::debug!("Call detection: audio sessions unavailable: {}", e);
        Vec::new()
    });
    pids.into_iter().filter_map(program).collect()
}

/// Ids of the processes with a running stream on any active device.
unsafe fn active_processes(flow: EDataFlow) -> Result<Vec<u32>> {
    let me = std::process::id();
    let devices: IMMDeviceEnumerator = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
    let devices = devices.EnumAudioEndpoints(flow, DEVICE_STATE_ACTIVE)?;
    let mut pids = Vec::new();
    for i in 0..devices.GetCount()? {
        // A device can be unplugged mid-read; the others still count.
        let sessions = devices
            .Item(i)
            .and_then(|device| device.Activate::<IAudioSessionManager2>(CLSCTX_ALL, None))
            .and_then(|manager| manager.GetSessionEnumerator());
        let Ok(sessions) = sessions else { continue };
        for j in 0..sessions.GetCount().unwrap_or(0) {
            let Ok(session) = sessions.GetSession(j) else { continue };
            if session.GetState() != Ok(AudioSessionStateActive) {
                continue;
            }
            let pid = session.cast::<IAudioSessionControl2>().and_then(|s| s.GetProcessId()).unwrap_or(0);
            if pid != 0 && pid != me && !pids.contains(&pid) {
                pids.push(pid);
            }
        }
    }
    Ok(pids)
}

/// The program a process belongs to. WhatsApp and Teams show web pages in
/// WebView2, whose helper processes do the capturing, so those count as the
/// app that started them.
fn program(mut pid: u32) -> Option<String> {
    // The audio helper's parent is WebView2's main process, and the app is
    // that one's parent.
    for _ in 0..4 {
        let exe = exe_name(pid)?;
        if exe != "msedgewebview2.exe" {
            return Some(exe);
        }
        pid = parent(pid)?;
    }
    None
}
