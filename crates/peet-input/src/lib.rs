//! Synthesises mouse and keyboard input from [`peet_proto::InputEvent`] values.
//!
//! On Windows this drives `SendInput`. The caller must run in an interactive desktop session
//! (the user's `winsta0\default` desktop, or a secure desktop handed over by the service in
//! milestone 4); `SendInput` silently targets the desktop the calling thread is attached to.
//!
//! On Linux it drives KWin's fake input protocol, in the session the process runs in.

pub mod keys;

use peet_proto::InputEvent;

#[derive(Debug, thiserror::Error)]
pub enum InputError {
    #[error("SendInput delivered {delivered} of {expected} events: {reason}")]
    Partial {
        delivered: u32,
        expected: u32,
        reason: std::io::Error,
    },
    #[cfg(target_os = "linux")]
    #[error("cannot inject input: {0}")]
    Compositor(#[from] peet_wayland::Error),
    #[error("typing text needs Plasma 6.5 or later")]
    NoText,
    #[error("input injection is not implemented on this platform")]
    Unsupported,
}

#[cfg(target_os = "linux")]
mod linux;
#[cfg(windows)]
mod windows;

/// Injects synthetic input into the current desktop session.
#[derive(Debug, Default)]
pub struct Injector {
    #[cfg(windows)]
    inner: windows::WinInjector,
    #[cfg(target_os = "linux")]
    inner: linux::LinuxInjector,
}

impl Injector {
    pub fn new() -> Self {
        Self::default()
    }

    /// Applies one event. Mouse coordinates are host virtual-desktop pixels.
    pub fn inject(&mut self, event: &InputEvent) -> Result<(), InputError> {
        #[cfg(any(windows, target_os = "linux"))]
        {
            self.inner.inject(event)
        }
        #[cfg(not(any(windows, target_os = "linux")))]
        {
            let _ = event;
            Err(InputError::Unsupported)
        }
    }
}
