//! Windows sign-in, start with Windows, and the one-copy-at-a-time lock.

use crate::store::now_ms;
use anyhow::{Context, Result, bail};
use std::ffi::c_void;
use std::os::windows::{fs::OpenOptionsExt, io::AsRawHandle, process::CommandExt};
use std::path::Path;
use windows::Win32::Foundation::{HANDLE, HANDLE_FLAG_INHERIT, HANDLE_FLAGS, SetHandleInformation};
use windows::Win32::System::Registry::*;
use windows::Win32::System::RemoteDesktop::*;
use windows::core::{HSTRING, PWSTR, w};

const RUN: windows::core::PCWSTR = w!("Software\\Microsoft\\Windows\\CurrentVersion\\Run");
const NAME: windows::core::PCWSTR = w!("NeuroTrack");
const NO_WINDOW: u32 = 0x0800_0000;
const NEW_CONSOLE: u32 = 0x0000_0010;

/// Held while tracking. Windows lets go of it even if the program crashes.
pub struct Lock(#[allow(dead_code)] std::fs::File);

/// None when another copy already tracks into this folder.
pub fn lock(dir: &Path) -> Result<Option<Lock>> {
    std::fs::create_dir_all(dir)?;
    match std::fs::OpenOptions::new().write(true).create(true).truncate(false).share_mode(0).open(dir.join("lock")) {
        Ok(f) => Ok(Some(Lock(f))),
        Err(e) if e.raw_os_error() == Some(32) => Ok(None), // in use
        Err(e) => Err(e).context("cannot use the data folder"),
    }
}

/// Minute the user signed in to Windows.
pub fn signed_in() -> Option<i64> {
    unsafe {
        let (mut p, mut n) = (PWSTR::null(), 0u32);
        WTSQuerySessionInformationW(None, u32::MAX, WTSSessionInfo, &mut p, &mut n).ok()?;
        let t = if n as usize >= size_of::<WTSINFOW>() { (*(p.0 as *const WTSINFOW)).LogonTime } else { 0 };
        WTSFreeMemory(p.0 as *mut c_void);
        // 100 ns steps since 1601
        let ms = t / 10_000 - 11_644_473_600_000;
        (t > 0 && ms <= now_ms()).then_some(ms.div_euclid(60_000))
    }
}

fn exe() -> Result<std::path::PathBuf> {
    Ok(std::env::current_exe()?)
}

pub fn autostart(on: bool) -> Result<()> {
    unsafe {
        if on {
            let line = HSTRING::from(format!("\"{}\" start --background", exe()?.display()));
            let bytes = (line.len() as u32 + 1) * 2;
            RegSetKeyValueW(HKEY_CURRENT_USER, RUN, NAME, REG_SZ.0, Some(line.as_ptr() as *const c_void), bytes).ok()?;
        } else if autostarts() {
            RegDeleteKeyValueW(HKEY_CURRENT_USER, RUN, NAME).ok()?;
        }
    }
    Ok(())
}

pub fn autostarts() -> bool {
    unsafe { RegGetValueW(HKEY_CURRENT_USER, RUN, NAME, RRF_RT_REG_SZ, None, None, None).is_ok() }
}

/// Start tracking again without a window, and leave it running.
pub fn background(port: u16) -> Result<()> {
    use std::process::Stdio;
    // Otherwise the hidden copy keeps our output open, and a script waiting for it never ends.
    for h in [std::io::stdin().as_raw_handle(), std::io::stdout().as_raw_handle(), std::io::stderr().as_raw_handle()] {
        let _ = unsafe { SetHandleInformation(HANDLE(h), HANDLE_FLAG_INHERIT.0, HANDLE_FLAGS(0)) };
    }
    let mut child = std::process::Command::new(exe()?)
        .args(["start", "--port", &port.to_string()])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .creation_flags(NO_WINDOW)
        .spawn()?;
    // It is up once it has written its port.
    for _ in 0..50 {
        std::thread::sleep(std::time::Duration::from_millis(100));
        if let Some(s) = child.try_wait()? {
            bail!("it stopped right away ({s}). Run neurotrack start to see why");
        }
        if crate::running().is_some() {
            return Ok(());
        }
    }
    bail!("it is taking too long to start")
}

/// Open the check-in questions in their own window.
pub fn open_checkin() {
    if let Ok(e) = exe() {
        let _ = std::process::Command::new(e).args(["checkin", "--wait"]).creation_flags(NEW_CONSOLE).spawn();
    }
}
