//! Opening files, the sign-in Run key and the service, on Windows.

use std::os::windows::process::CommandExt;
use std::path::Path;
use std::process::Command;

use anyhow::{Context, Result};
use windows::core::{w, HSTRING, PCWSTR};
use windows::Win32::System::Registry::{
    RegDeleteKeyValueW, RegGetValueW, RegSetKeyValueW, HKEY_CURRENT_USER, REG_SZ, RRF_RT_REG_SZ,
};
use windows::Win32::UI::Shell::ShellExecuteW;
use windows::Win32::UI::WindowsAndMessaging::{SW_HIDE, SW_SHOWNORMAL};

const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const RUN_KEY: PCWSTR = w!(r"Software\Microsoft\Windows\CurrentVersion\Run");
const RUN_VALUE: PCWSTR = w!("PeetConnect");

/// Keeps a console program from opening a console window.
pub(super) fn windowless(command: &mut Command) {
    command.creation_flags(CREATE_NO_WINDOW);
}

/// Opens `path` with its associated program, falling back to Notepad for files with no
/// association (a fresh machine has none for `.toml` or `.log`).
pub fn open(path: &Path) {
    let file = HSTRING::from(path.as_os_str());
    // SAFETY: plain shell call with valid NUL-terminated strings.
    let result = unsafe { ShellExecuteW(None, w!("open"), &file, None, None, SW_SHOWNORMAL) };
    if result.0 as usize <= 32 {
        let _ = Command::new("notepad.exe").arg(path).spawn();
    }
}

/// Opens the service's configuration in Notepad as administrator: the file is writable only
/// by SYSTEM and Administrators. Declining the UAC prompt just does nothing.
pub fn edit_elevated(path: &Path) {
    let args = HSTRING::from(format!("\"{}\"", path.display()));
    // SAFETY: plain shell call with valid NUL-terminated strings.
    let _ = unsafe {
        ShellExecuteW(
            None,
            w!("runas"),
            w!("notepad.exe"),
            &args,
            None,
            SW_SHOWNORMAL,
        )
    };
}

/// Restarts the service through an elevated, hidden PowerShell (the tray itself never runs
/// elevated). Declining the UAC prompt just does nothing.
pub fn restart_service() {
    // SAFETY: plain shell call with valid NUL-terminated strings.
    let _ = unsafe {
        ShellExecuteW(
            None,
            w!("runas"),
            w!("powershell.exe"),
            w!("-NoProfile -WindowStyle Hidden -Command Restart-Service PeetConnect"),
            None,
            SW_HIDE,
        )
    };
}

/// True when the Run key starts the tray at sign-in.
pub fn autostart_enabled() -> bool {
    // SAFETY: querying existence only; no output buffers.
    unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            RUN_KEY,
            RUN_VALUE,
            RRF_RT_REG_SZ,
            None,
            None,
            None,
        )
    }
    .is_ok()
}

/// Adds or removes the Run value that starts this executable at sign-in.
pub fn set_autostart(enabled: bool) -> Result<()> {
    if enabled {
        let exe = std::env::current_exe().context("locating peet-tray.exe")?;
        let command = format!("\"{}\"", exe.display());
        let wide: Vec<u16> = command.encode_utf16().chain(std::iter::once(0)).collect();
        let bytes = u32::try_from(wide.len() * 2).context("path too long")?;
        // SAFETY: `wide` is a NUL-terminated UTF-16 buffer of `bytes` bytes.
        unsafe {
            RegSetKeyValueW(
                HKEY_CURRENT_USER,
                RUN_KEY,
                RUN_VALUE,
                REG_SZ.0,
                Some(wide.as_ptr().cast()),
                bytes,
            )
        }
        .ok()
        .context("writing the Run key")
    } else {
        // SAFETY: deleting a value by name.
        unsafe { RegDeleteKeyValueW(HKEY_CURRENT_USER, RUN_KEY, RUN_VALUE) }
            .ok()
            .context("removing the Run key")
    }
}

/// Whether the service is there to be the host, so that the tray must not start a console one:
/// that would take the port first and leave viewers with a host that cannot reach elevated
/// windows or the secure desktop.
pub use peet_update::service_active;
