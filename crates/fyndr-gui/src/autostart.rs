//! The optional background watcher: its logon startup entry and starting/stopping the process.

use std::io;
use std::os::windows::process::CommandExt;
use std::process::{Command, Stdio};
use std::ptr::{null, null_mut};
use windows_sys::Win32::Foundation::{
    CloseHandle, ERROR_ALREADY_EXISTS, ERROR_FILE_NOT_FOUND, ERROR_PATH_NOT_FOUND, GetLastError, HANDLE,
};
use windows_sys::Win32::System::Registry::{
    HKEY_CURRENT_USER, REG_SZ, RRF_RT_REG_BINARY, RRF_RT_REG_SZ, RegDeleteKeyValueW, RegGetValueW, RegSetKeyValueW,
};
use windows_sys::Win32::System::Threading::{
    CreateEventW, DETACHED_PROCESS, EVENT_MODIFY_STATE, INFINITE, OpenEventW, SetEvent, WaitForSingleObject,
};

const RUN: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
/// Where Windows' "Startup apps" page records entries the user switched off (odd first byte).
const APPROVED: &str = r"Software\Microsoft\Windows\CurrentVersion\Explorer\StartupApproved\Run";
const VALUE: &str = "Fyndr";
/// Exists while a background watcher runs; signalling it makes the watcher exit.
const STOP_EVENT: &str = r"Local\FyndrBackgroundStop";

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}

fn check(code: u32) -> io::Result<()> {
    if code == 0 { Ok(()) } else { Err(io::Error::from_raw_os_error(code as i32)) }
}

fn delete_value(key: &str) -> io::Result<()> {
    // SAFETY: NUL-terminated strings that outlive the call.
    match unsafe { RegDeleteKeyValueW(HKEY_CURRENT_USER, wide(key).as_ptr(), wide(VALUE).as_ptr()) } {
        ERROR_FILE_NOT_FOUND | ERROR_PATH_NOT_FOUND => Ok(()),
        code => check(code),
    }
}

pub fn enabled() -> bool {
    let (run, approved, value) = (wide(RUN), wide(APPROVED), wide(VALUE));
    let mut state = [0u8; 12];
    let mut len = state.len() as u32;
    // SAFETY: NUL-terminated strings; `len` is the size of `state`.
    unsafe {
        let present = RegGetValueW(
            HKEY_CURRENT_USER, run.as_ptr(), value.as_ptr(), RRF_RT_REG_SZ, null_mut(), null_mut(), null_mut(),
        ) == 0;
        let switched_off = RegGetValueW(
            HKEY_CURRENT_USER, approved.as_ptr(), value.as_ptr(), RRF_RT_REG_BINARY, null_mut(),
            state.as_mut_ptr().cast(), &mut len,
        ) == 0 && state[0] & 1 == 1;
        present && !switched_off
    }
}

/// Registers the startup entry and starts the watcher, or removes the entry and stops it.
pub fn set(on: bool) -> io::Result<()> {
    if !on {
        delete_value(RUN)?;
        stop();
        return Ok(());
    }
    let exe = std::env::current_exe()?;
    let command = wide(&format!("\"{}\" --background", exe.display()));
    // SAFETY: NUL-terminated strings; the byte length covers the terminator.
    check(unsafe {
        RegSetKeyValueW(
            HKEY_CURRENT_USER, wide(RUN).as_ptr(), wide(VALUE).as_ptr(), REG_SZ,
            command.as_ptr().cast(), (command.len() * 2) as u32,
        )
    })?;
    delete_value(APPROVED)?;
    // A second watcher exits by itself, so there is no need to check for a running one.
    Command::new(exe)
        .arg("--background")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .creation_flags(DETACHED_PROCESS)
        .spawn()?;
    Ok(())
}

fn stop() {
    // SAFETY: the handle is checked and closed once.
    unsafe {
        let event = OpenEventW(EVENT_MODIFY_STATE, 0, wide(STOP_EVENT).as_ptr());
        if !event.is_null() {
            SetEvent(event);
            CloseHandle(event);
        }
    }
}

/// Held by the one running background watcher.
pub struct Watcher(HANDLE);

impl Watcher {
    /// `None` if a watcher already runs.
    pub fn claim() -> io::Result<Option<Self>> {
        // SAFETY: NUL-terminated name; the last error is read right after the call.
        unsafe {
            let event = CreateEventW(null(), 1, 0, wide(STOP_EVENT).as_ptr());
            let error = GetLastError();
            if event.is_null() {
                return Err(io::Error::from_raw_os_error(error as i32));
            }
            let watcher = Self(event);
            Ok((error != ERROR_ALREADY_EXISTS).then_some(watcher))
        }
    }

    pub fn wait_for_stop(&self) {
        // SAFETY: the handle is open for as long as `self` lives.
        unsafe { WaitForSingleObject(self.0, INFINITE) };
    }
}

impl Drop for Watcher {
    fn drop(&mut self) {
        // SAFETY: owned handle, closed once.
        unsafe { CloseHandle(self.0) };
    }
}
