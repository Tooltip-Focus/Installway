// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Gaëtan Dezeiraud, Louis Pinaud

//! In-process elevation via a hidden worker subprocess.
//!
//! When a file operation fails with `ERROR_ACCESS_DENIED` (code 5, not a
//! transient AV/indexer lock which is `ERROR_SHARING_VIOLATION` code 32), the
//! same executable is relaunched as an elevated subprocess through UAC
//! (`runas`). The subprocess communicates via a named pipe: the main process
//! writes a JSON command; the worker streams JSON event lines back.

use crate::utils::wide;
use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use windows::Win32::Foundation::{CloseHandle, HANDLE, INVALID_HANDLE_VALUE};
use windows::Win32::Storage::FileSystem::{
    CreateFileW, FILE_FLAGS_AND_ATTRIBUTES, FILE_SHARE_NONE, OPEN_EXISTING,
};
use windows::Win32::System::Pipes::{
    ConnectNamedPipe, CreateNamedPipeW, GetNamedPipeServerProcessId, NAMED_PIPE_MODE,
    WaitNamedPipeW,
};
use windows::Win32::System::Threading::{
    CreateEventW, EVENT_MODIFY_STATE, INFINITE, OpenEventW, SYNCHRONIZATION_SYNCHRONIZE, SetEvent,
    WaitForSingleObject,
};
use windows::Win32::UI::Shell::{IsUserAnAdmin, ShellExecuteW};
use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
use windows::core::HSTRING;
use windows::core::PCWSTR;

// ─── permission helpers ───────────────────────────────────────────────────────

/// `ERROR_ACCESS_DENIED` (5) — a real permission refusal, distinct from
/// `ERROR_SHARING_VIOLATION` (32) which AV / indexers cause on locked files.
pub fn is_permission_denied(e: &std::io::Error) -> bool {
    e.raw_os_error() == Some(5)
}

/// `true` when the current process token has administrator privileges.
pub fn is_already_elevated() -> bool {
    unsafe { IsUserAnAdmin().as_bool() }
}

// ─── pipe naming ─────────────────────────────────────────────────────────────

pub fn pipe_name(pid: u32) -> String {
    format!(r"\\.\pipe\installway-elevation-{}", pid)
}

// ─── cancel ──────────────────────────────────────────────────────────────────

/// The event a main process sets to cancel its elevated worker.
fn cancel_event_name(main_pid: u32) -> HSTRING {
    HSTRING::from(format!(r"Local\installway-cancel-{main_pid}"))
}

/// The worker can open the cancel event while the returned handle lives.
fn create_cancel_event() -> Result<OwnedHandle> {
    let name = cancel_event_name(std::process::id());
    Ok(owned(unsafe { CreateEventW(None, true, false, &name)? }))
}

/// Asks this process's elevated worker, if one is running, to cancel.
pub fn cancel_worker() {
    let name = cancel_event_name(std::process::id());
    if let Ok(event) = unsafe { OpenEventW(EVENT_MODIFY_STATE, false, &name) } {
        unsafe {
            let _ = SetEvent(event);
            let _ = CloseHandle(event);
        }
    }
}

/// Sets `cancel` once the main process at the other end of `pipe` calls
/// [`cancel_worker`].
pub fn watch_cancel(pipe: &std::fs::File, cancel: Arc<AtomicBool>) -> Result<()> {
    let mut main_pid = 0;
    unsafe { GetNamedPipeServerProcessId(HANDLE(pipe.as_raw_handle()), &mut main_pid)? };
    let name = cancel_event_name(main_pid);
    let event = owned(unsafe { OpenEventW(SYNCHRONIZATION_SYNCHRONIZE, false, &name)? });
    std::thread::spawn(move || {
        // Returns only once the event is set: the handle is ours and valid.
        unsafe { WaitForSingleObject(HANDLE(event.as_raw_handle()), INFINITE) };
        cancel.store(true, Ordering::Relaxed);
    });
    Ok(())
}

// ─── wire protocol ───────────────────────────────────────────────────────────

/// Command the main process sends to the elevated installer worker.
#[derive(Serialize, Deserialize)]
pub struct InstallWorkerCommand {
    pub install_dir: PathBuf,
    /// Plugin-page answers (`HashMap<plugin_name, BTreeMap<field, value>>`).
    pub plugin_inputs: HashMap<String, BTreeMap<String, String>>,
    /// Skip creating desktop shortcuts.
    #[serde(default)]
    pub ignore_desktop_shortcuts: bool,
    /// Skip creating Start Menu shortcuts.
    #[serde(default)]
    pub ignore_start_menu_shortcuts: bool,
}

/// Events the elevated worker streams back to the main process.
#[derive(Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum WorkerEvent {
    Progress { done: u64, total: u64, name: String },
    Done,
    Error { msg: String },
}

/// Serialize `value` as a single JSON line into `writer`.
pub fn send<T: Serialize, W: Write>(writer: &mut W, value: &T) -> Result<()> {
    let line = serde_json::to_string(value)?;
    writer.write_all(line.as_bytes())?;
    writer.write_all(b"\n")?;
    writer.flush()?;
    Ok(())
}

/// Deserialize one JSON line from `reader`. Returns `None` on EOF.
pub fn recv<T: for<'de> Deserialize<'de>, R: BufRead>(reader: &mut R) -> Result<Option<T>> {
    let mut line = String::new();
    let n = reader.read_line(&mut line)?;
    if n == 0 {
        return Ok(None);
    }
    Ok(Some(serde_json::from_str(line.trim_end())?))
}

/// Returned when the user declines the UAC prompt. Callers can distinguish
/// this from pipe/worker failures via `e.is::<UacCancelledError>()`.
#[derive(Debug)]
pub struct UacCancelledError;

impl std::fmt::Display for UacCancelledError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "UAC elevation was cancelled")
    }
}

impl std::error::Error for UacCancelledError {}

/// Main-process side of the elevation protocol, shared by installer and
/// uninstaller: create the pipe, spawn the elevated worker via UAC, optionally
/// send one JSON command, then relay `WorkerEvent`s to `on_progress` until the
/// worker reports Done or Error. `Err(UacCancelledError)` when UAC is declined.
pub fn run_elevated_relay<C: Serialize>(
    command: Option<&C>,
    mut on_progress: impl FnMut(u64, u64, &str),
) -> Result<()> {
    // Kept open until the worker is done, so `cancel_worker` can reach it.
    let _cancel_event = create_cancel_event()?;
    let name = pipe_name(std::process::id());
    let pipe_handle = create_pipe_server(&name)?;

    if spawn_elevated_worker(&name).is_err() {
        unsafe {
            let _ = CloseHandle(pipe_handle);
        }
        return Err(anyhow::Error::new(UacCancelledError));
    }

    wait_for_client(pipe_handle)?;
    let mut pipe = open_pipe_handle(pipe_handle);
    if let Some(cmd) = command {
        send(&mut pipe, cmd)?;
    }

    let mut reader = event_reader(pipe);
    loop {
        match recv::<WorkerEvent, _>(&mut reader) {
            Ok(Some(WorkerEvent::Progress { done, total, name })) => {
                on_progress(done, total, &name)
            }
            Ok(Some(WorkerEvent::Done)) => return Ok(()),
            Ok(Some(WorkerEvent::Error { msg })) => bail!("{msg}"),
            Ok(None) => bail!("elevated worker exited unexpectedly"),
            Err(e) => return Err(e.context("pipe read error")),
        }
    }
}

// ─── server side (main process) ───────────────────────────────────────────────

/// Create a named-pipe server instance (byte-stream, blocking, duplex).
pub fn create_pipe_server(name: &str) -> Result<windows::Win32::Foundation::HANDLE> {
    // PIPE_ACCESS_DUPLEX = 3, byte-stream blocking mode.
    let name_w = wide(name);
    let handle = unsafe {
        CreateNamedPipeW(
            PCWSTR(name_w.as_ptr()),
            FILE_FLAGS_AND_ATTRIBUTES(3), // PIPE_ACCESS_DUPLEX
            NAMED_PIPE_MODE(0),           // PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT
            1,
            8192,
            8192,
            5000,
            None,
        )
    };
    if handle == INVALID_HANDLE_VALUE {
        bail!(
            "CreateNamedPipeW failed: {}",
            std::io::Error::last_os_error()
        );
    }
    Ok(handle)
}

/// Block until the elevated worker connects (or the pipe errors out).
pub fn wait_for_client(handle: windows::Win32::Foundation::HANDLE) -> Result<()> {
    unsafe { ConnectNamedPipe(handle, None)? };
    Ok(())
}

// ─── client side (elevated worker) ───────────────────────────────────────────

/// Connect to the named-pipe server created by the main process.
pub fn connect_pipe_client(name: &str) -> Result<windows::Win32::Foundation::HANDLE> {
    let name_w = wide(name);
    // Wait up to 5 s for the server to be ready (process startup latency).
    let _ = unsafe { WaitNamedPipeW(PCWSTR(name_w.as_ptr()), 5000) };

    // GENERIC_READ | GENERIC_WRITE = 0xC0000000
    let handle = unsafe {
        CreateFileW(
            PCWSTR(name_w.as_ptr()),
            0xC000_0000u32,
            FILE_SHARE_NONE,
            None,
            OPEN_EXISTING,
            Default::default(),
            None,
        )?
    };
    Ok(handle)
}

// ─── handle → std::fs::File ───────────────────────────────────────────────────

/// Wrap a raw Windows pipe `HANDLE` into a `std::fs::File`.
///
/// # Safety
/// The handle must be valid, open, and owned by the caller. Ownership
/// transfers to the returned `File`; the handle is closed on drop.
pub fn open_pipe_handle(handle: windows::Win32::Foundation::HANDLE) -> std::fs::File {
    owned(handle).into()
}

/// Takes ownership of `handle`: it is closed on drop.
fn owned(handle: HANDLE) -> OwnedHandle {
    unsafe { OwnedHandle::from_raw_handle(handle.0) }
}

// ─── spawn elevated worker ────────────────────────────────────────────────────

/// Re-launch this executable as an elevated worker via UAC (`runas`).
///
/// The OS presents the UAC dialog. Returns `Ok(())` if the prompt was
/// approved and the worker process started. Returns `Err` if the user
/// cancelled UAC or an OS error occurred.
pub fn spawn_elevated_worker(pipe_name: &str) -> Result<()> {
    let exe = std::env::current_exe()?;
    // Forward the resolved UI language so the worker's messages match the parent's.
    let args = format!(
        "--elevated-worker \"{pipe_name}\" --lang {}",
        crate::i18n::current_lang()
    );

    let result = unsafe {
        ShellExecuteW(
            None,
            &HSTRING::from("runas"),
            &HSTRING::from(exe.to_str().unwrap_or("")),
            &HSTRING::from(args.as_str()),
            None,
            SW_SHOWNORMAL,
        )
    };

    if result.0 as usize > 32 {
        Ok(())
    } else {
        bail!("elevation cancelled or failed (code {})", result.0 as usize)
    }
}

// ─── byte-by-byte line reader for worker command parsing ─────────────────────

/// Read one `\n`-terminated line from `file` byte-by-byte.
/// Avoids buffering that could consume bytes intended for later reads.
pub fn read_line_unbuffered(file: &mut std::fs::File) -> std::io::Result<String> {
    let mut bytes = Vec::new();
    let mut buf = [0u8; 1];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        if buf[0] == b'\n' {
            break;
        }
        bytes.push(buf[0]);
    }
    String::from_utf8(bytes).map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))
}

/// Wrap `file` in a `BufReader` for reading streamed events.
pub fn event_reader(file: std::fs::File) -> BufReader<std::fs::File> {
    BufReader::new(file)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    #[test]
    fn cancel_worker_reaches_the_watching_worker() {
        let name = format!(r"\\.\pipe\installway-cancel-test-{}", std::process::id());
        let _server = open_pipe_handle(create_pipe_server(&name).unwrap());
        let worker_end = open_pipe_handle(connect_pipe_client(&name).unwrap());
        let _cancel_event = create_cancel_event().unwrap();
        let cancel = Arc::new(AtomicBool::new(false));
        watch_cancel(&worker_end, cancel.clone()).unwrap();

        cancel_worker();
        let deadline = Instant::now() + Duration::from_secs(5);
        while !cancel.load(Ordering::Relaxed) {
            assert!(Instant::now() < deadline, "the worker never saw the cancel");
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}
