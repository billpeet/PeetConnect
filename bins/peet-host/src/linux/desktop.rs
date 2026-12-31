//! Whether somebody is at the desktop.

use peet_capture::linux::peet_wayland::Desktop;

/// Stands in for the Windows desktop attachment, which Linux has no counterpart of: the
/// compositor routes input and capture itself, lock screen included.
#[derive(Debug)]
pub struct DesktopGuard;

pub fn attach_input_desktop() -> Option<DesktopGuard> {
    None
}

/// Whether the session is in use rather than showing the lock screen. False when the screen
/// locker does not answer, so that nobody is taken to be there by mistake.
pub fn unlocked() -> bool {
    // Hyprland's lock screens do not tell anybody that they are up; it does.
    let told = Desktop::get().ok().and_then(|d| d.locked());
    if let Some(locked) = told {
        return locked.map_or_else(
            |err| {
                tracing::warn!(%err, "cannot tell whether the screen is locked");
                false
            },
            |locked| !locked,
        );
    }
    let locked = super::off_runtime(|| -> zbus::Result<bool> {
        zbus::blocking::Connection::session()?
            .call_method(
                Some("org.freedesktop.ScreenSaver"),
                "/ScreenSaver",
                Some("org.freedesktop.ScreenSaver"),
                "GetActive",
                &(),
            )?
            .body()
            .deserialize()
    });
    match locked {
        Some(Ok(locked)) => !locked,
        Some(Err(err)) => {
            tracing::warn!(%err, "cannot tell whether the screen is locked");
            false
        }
        None => false,
    }
}
