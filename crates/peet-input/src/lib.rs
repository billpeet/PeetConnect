//! Synthesises mouse and keyboard input from [`peet_proto::InputEvent`] values.
//!
//! On Windows this drives `SendInput`. The caller must run in an interactive desktop session
//! (the user's `winsta0\default` desktop, or a secure desktop handed over by the service in
//! milestone 4); `SendInput` silently targets the desktop the calling thread is attached to.
//!
//! On Linux it drives KWin's fake input protocol, or Hyprland's virtual pointer and keyboard, in
//! the session the process runs in.

pub mod keys;

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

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

#[cfg(target_os = "linux")]
pub use linux::wait_until_released;

/// Injects synthetic input into the current desktop session.
#[derive(Debug, Default)]
pub struct Injector {
    stop: Arc<AtomicBool>,
    #[cfg(windows)]
    inner: windows::WinInjector,
    #[cfg(target_os = "linux")]
    inner: linux::LinuxInjector,
}

impl Injector {
    pub fn new() -> Self {
        Self::default()
    }

    /// An injector that only lets go of keys and buttons once `stop` is set, even if that is in
    /// the middle of a text.
    pub fn until(stop: Arc<AtomicBool>) -> Self {
        Self {
            stop,
            ..Self::default()
        }
    }

    /// Applies one event. Mouse coordinates are host virtual-desktop pixels.
    pub fn inject(&mut self, event: &InputEvent) -> Result<(), InputError> {
        if self.stop.load(Ordering::Relaxed) && !lets_go(event) {
            return Ok(());
        }
        #[cfg(any(windows, target_os = "linux"))]
        {
            self.inner.inject(event, &self.stop)
        }
        #[cfg(not(any(windows, target_os = "linux")))]
        {
            let _ = event;
            Err(InputError::Unsupported)
        }
    }
}

fn lets_go(event: &InputEvent) -> bool {
    matches!(
        event,
        InputEvent::Key { pressed: false, .. } | InputEvent::MouseButton { pressed: false, .. }
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_releases_pass_once_stopped() {
        let key = |pressed| InputEvent::Key {
            scancode: 0x1D,
            extended: false,
            pressed,
        };
        assert!(lets_go(&key(false)));
        assert!(!lets_go(&key(true)));
        assert!(!lets_go(&InputEvent::MouseMove { x: 1, y: 1 }));
        // Nothing reaches the desktop, so this is safe to run anywhere.
        let mut stopped = Injector::until(Arc::new(AtomicBool::new(true)));
        let text = "not typed".to_string();
        assert!(stopped.inject(&InputEvent::Text { text }).is_ok());
    }
}
