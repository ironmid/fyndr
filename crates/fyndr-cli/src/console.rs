//! `fyndr.exe` is a console program so the CLI works in pipes and terminals. The desktop app and
//! the background watcher must not hold on to a terminal; this module lets go of it.

use std::os::windows::process::CommandExt;
use std::process::{Command, Stdio};
use windows_sys::Win32::Foundation::{HANDLE_FLAG_INHERIT, SetHandleInformation};
use windows_sys::Win32::System::Console::{
    FreeConsole, GetConsoleProcessList, GetStdHandle, STD_ERROR_HANDLE, STD_INPUT_HANDLE, STD_OUTPUT_HANDLE,
};
use windows_sys::Win32::System::Threading::DETACHED_PROCESS;

/// Returns `true` when a detached copy was started and this process should exit, so the terminal
/// gets its prompt back.
pub fn detach() -> std::io::Result<bool> {
    let mut ids = [0u32; 2];
    // SAFETY: the buffer length matches; the call only writes process ids.
    match unsafe { GetConsoleProcessList(ids.as_mut_ptr(), ids.len() as u32) } {
        // Started from Explorer, a shortcut or the logon entry.
        0 => Ok(false),
        // Windows opened a console just for us (before Windows 11 24H2): close it.
        1 => {
            // SAFETY: no console handles are used afterwards.
            unsafe { FreeConsole() };
            Ok(false)
        }
        _ => {
            // Otherwise the copy inherits a caller's pipe and the caller waits for the app to close.
            for id in [STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, STD_ERROR_HANDLE] {
                // SAFETY: only clears a flag; missing handles make the call fail harmlessly.
                unsafe { SetHandleInformation(GetStdHandle(id), HANDLE_FLAG_INHERIT, 0) };
            }
            Command::new(std::env::current_exe()?)
                .args(std::env::args_os().skip(1))
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .creation_flags(DETACHED_PROCESS)
                .spawn()?;
            Ok(true)
        }
    }
}
