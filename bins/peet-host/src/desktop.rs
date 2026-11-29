//! Attaching a worker thread to the interactive input desktop.
//!
//! When the host runs as a service worker in the console session, its capture and injection
//! threads must sit on whichever desktop currently has user input: `Default` normally, or the
//! `Winlogon` secure desktop during a UAC prompt or at the lock screen. `SetThreadDesktop` only
//! takes effect before a thread touches a device context or injects input, so each worker thread
//! calls [`attach_input_desktop`] once at start and again after a capture error, which is how a
//! desktop switch shows up.

use windows::Win32::System::StationsAndDesktops::{
    CloseDesktop, OpenInputDesktop, SetThreadDesktop, DESKTOP_ACCESS_FLAGS, DESKTOP_CONTROL_FLAGS,
    DESKTOP_JOURNALPLAYBACK, DESKTOP_READOBJECTS, DESKTOP_WRITEOBJECTS, HDESK,
};

/// Moves the calling thread onto the current input desktop. The handle carries
/// `DESKTOP_JOURNALPLAYBACK`, without which `SendInput` from the thread fails with access denied.
/// Returns the desktop handle, which
/// the caller keeps alive for as long as the thread should stay attached, or `None` if the
/// desktop could not be opened (for the secure desktop this needs the SYSTEM account).
pub fn attach_input_desktop() -> Option<DesktopGuard> {
    // SAFETY: OpenInputDesktop returns an owned handle or an error we map to None.
    let handle = unsafe {
        OpenInputDesktop(
            DESKTOP_CONTROL_FLAGS(0),
            false,
            DESKTOP_ACCESS_FLAGS(
                DESKTOP_READOBJECTS.0 | DESKTOP_WRITEOBJECTS.0 | DESKTOP_JOURNALPLAYBACK.0,
            ),
        )
    };
    let Ok(handle) = handle else {
        tracing::debug!("OpenInputDesktop failed; staying on the current desktop");
        return None;
    };
    // SAFETY: `handle` is a valid desktop handle for this call.
    if unsafe { SetThreadDesktop(handle) }.is_err() {
        // SAFETY: closing the handle we just opened.
        unsafe {
            let _ = CloseDesktop(handle);
        }
        tracing::debug!("SetThreadDesktop failed");
        return None;
    }
    Some(DesktopGuard(handle))
}

/// Whether the desktop taking input is the user's own (`Default`): not the lock screen, a UAC
/// prompt, or a session nobody is signed in to. An ordinary user cannot open the secure
/// desktop at all, which reads as locked too.
pub fn unlocked() -> bool {
    use windows::Win32::Foundation::HANDLE;
    use windows::Win32::System::StationsAndDesktops::{GetUserObjectInformationW, UOI_NAME};
    // SAFETY: OpenInputDesktop returns an owned handle or an error.
    let Ok(desktop) =
        (unsafe { OpenInputDesktop(DESKTOP_CONTROL_FLAGS(0), false, DESKTOP_READOBJECTS) })
    else {
        return false;
    };
    let mut name = [0u16; 64];
    let mut needed = 0u32;
    // SAFETY: `name` is a writable buffer of the size given; the handle is valid until closed
    // below.
    let read = unsafe {
        GetUserObjectInformationW(
            HANDLE(desktop.0),
            UOI_NAME,
            Some(name.as_mut_ptr().cast()),
            u32::try_from(std::mem::size_of_val(&name)).unwrap_or(0),
            Some(&raw mut needed),
        )
    };
    // SAFETY: closing the handle opened above.
    unsafe {
        let _ = CloseDesktop(desktop);
    }
    let len = name.iter().position(|&c| c == 0).unwrap_or(name.len());
    read.is_ok() && String::from_utf16_lossy(&name[..len]).eq_ignore_ascii_case("Default")
}

/// Keeps a thread's input desktop handle alive and closes it on drop.
#[derive(Debug)]
pub struct DesktopGuard(HDESK);

impl Drop for DesktopGuard {
    fn drop(&mut self) {
        // SAFETY: the handle came from OpenInputDesktop and is closed exactly once.
        unsafe {
            let _ = CloseDesktop(self.0);
        }
    }
}
