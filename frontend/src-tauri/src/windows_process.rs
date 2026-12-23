//! Looks up other processes on Windows by id, and ties helpers to this one.

use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle, RawHandle};
use std::sync::LazyLock;

use windows::core::PWSTR;
use windows::Win32::Foundation::{CloseHandle, HANDLE};
use windows::Win32::System::Diagnostics::ToolHelp::{CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W, TH32CS_SNAPPROCESS};
use windows::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, JobObjectExtendedLimitInformation, SetInformationJobObject, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
    JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
};
use windows::Win32::System::Threading::{OpenProcess, QueryFullProcessImageNameW, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION};

/// The process's executable name, lowercase and without its folder.
pub fn exe_name(pid: u32) -> Option<String> {
    let mut path = [0u16; 1024];
    let mut len = path.len() as u32;
    // SAFETY: the buffer outlives the call and `len` is its size; the handle
    // is closed before returning.
    unsafe {
        let process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
        let read = QueryFullProcessImageNameW(process, PROCESS_NAME_WIN32, PWSTR(path.as_mut_ptr()), &mut len);
        let _ = CloseHandle(process);
        read.ok()?;
    }
    let path = String::from_utf16_lossy(&path[..len as usize]).to_lowercase();
    path.rsplit('\\').next().map(str::to_string)
}

/// The id of the process that started this one.
pub fn parent(pid: u32) -> Option<u32> {
    // SAFETY: `entry` carries its size as the API requires; the snapshot is
    // closed before returning.
    unsafe {
        let snapshot = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0).ok()?;
        let mut entry = PROCESSENTRY32W { dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32, ..Default::default() };
        let mut found = None;
        let mut more = Process32FirstW(snapshot, &mut entry).is_ok();
        while more && found.is_none() {
            found = (entry.th32ProcessID == pid).then_some(entry.th32ParentProcessID);
            more = Process32NextW(snapshot, &mut entry).is_ok();
        }
        let _ = CloseHandle(snapshot);
        found
    }
}

/// Has Windows end `process` when this app ends, also when the app is killed or
/// crashes: that closes the job's only handle, which ends everything in it.
pub fn end_with_app(process: RawHandle) -> windows::core::Result<()> {
    static JOB: LazyLock<windows::core::Result<OwnedHandle>> = LazyLock::new(|| {
        let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        // SAFETY: the new handle has no other owner, and `limits` outlives the
        // call that reads it.
        unsafe {
            let job = CreateJobObjectW(None, None)?;
            let owned = OwnedHandle::from_raw_handle(job.0);
            SetInformationJobObject(job, JobObjectExtendedLimitInformation, (&raw const limits).cast(), std::mem::size_of_val(&limits) as u32)?;
            Ok(owned)
        }
    });
    let job = JOB.as_ref().map_err(Clone::clone)?;
    // SAFETY: the job handle is never closed; a bad process handle is an error.
    unsafe { AssignProcessToJobObject(HANDLE(job.as_raw_handle()), HANDLE(process)) }
}

#[cfg(test)]
mod tests {
    use std::os::windows::io::AsRawHandle;
    use std::process::{Command, Stdio};

    const CRASHING_APP: &str = "OMN_TEST_CRASHING_APP";

    /// Runs itself again as an app that starts a helper and then crashes. The
    /// helper holds the app's stdout, which closes once both are gone.
    #[test]
    fn a_helper_ends_when_the_app_crashes() {
        if std::env::var_os(CRASHING_APP).is_some() {
            let helper = Command::new("ping.exe").args(["-n", "60", "127.0.0.1"]).spawn().unwrap();
            super::end_with_app(helper.as_raw_handle()).unwrap();
            std::process::abort();
        }
        let started = std::time::Instant::now();
        let mut app = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "windows_process::tests::a_helper_ends_when_the_app_crashes", "--nocapture"])
            .env(CRASHING_APP, "1")
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        std::io::copy(&mut app.stdout.take().unwrap(), &mut std::io::sink()).unwrap();
        // The code Windows gives an abort; a failed setup step would be 101.
        assert_eq!(app.wait().unwrap().code(), Some(0xC000_0409_u32 as i32));
        assert!(started.elapsed() < std::time::Duration::from_secs(30));
    }

    #[test]
    fn a_child_process_is_named_and_traced_to_this_one() {
        let mut child = std::process::Command::new("cmd.exe")
            .args(["/c", "pause"])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let (name, parent) = (super::exe_name(child.id()), super::parent(child.id()));
        let _ = child.kill();
        let _ = child.wait();
        assert_eq!(name.as_deref(), Some("cmd.exe"));
        assert_eq!(parent, Some(std::process::id()));
    }
}
