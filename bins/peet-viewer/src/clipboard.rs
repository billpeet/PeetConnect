//! The local clipboard on Linux, through the compositor's data control protocol.
//!
//! An ordinary Wayland client may only set the clipboard in answer to its own newest key press.
//! Text copied on the host arrives later than that, or after a click, and would be dropped.
//! Data control has no such rule. It also lets us tell (and leave alone) what a password
//! manager put there. Reading waits for the program that owns the text, so it all happens on a
//! thread of its own.

use std::sync::mpsc::{channel, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use peet_wayland::Desktop;

/// How often to look for a change.
const POLL: Duration = Duration::from_millis(250);

pub struct LocalClipboard {
    copied: Arc<Mutex<Option<Copied>>>,
    write: Sender<String>,
    since: Since,
}

/// Text and the clipboard change it was read at.
type Copied = (u32, String);

impl LocalClipboard {
    /// `None` when the compositor does not let us; use GPUI's clipboard then.
    pub fn open() -> Option<Self> {
        if let Err(err) = Desktop::get().and_then(|d| d.clipboard_text()) {
            tracing::info!(%err, "no clipboard access of our own; copying works while focused");
            return None;
        }
        let (write, writes) = channel::<String>();
        let copied: Arc<Mutex<Option<Copied>>> = Arc::default();
        let found = copied.clone();
        std::thread::Builder::new()
            .name("clipboard".into())
            .spawn(move || {
                let mut seen = Desktop::get().map_or(0, |d| d.clipboard_changes());
                loop {
                    let text = match writes.recv_timeout(POLL) {
                        Ok(text) => Some(text),
                        Err(RecvTimeoutError::Timeout) => None,
                        Err(RecvTimeoutError::Disconnected) => return,
                    };
                    let Ok(desktop) = Desktop::get() else {
                        continue;
                    };
                    if let Some(text) = text {
                        if let Err(err) = desktop.set_clipboard_text(&text) {
                            tracing::warn!(%err, "could not set the clipboard");
                        }
                        continue;
                    }
                    let changes = desktop.clipboard_changes();
                    if changes == seen {
                        continue;
                    }
                    seen = changes;
                    if let Ok(Some(text)) = desktop.clipboard_text() {
                        *found.lock().expect("clipboard poisoned") = Some((changes, text));
                    }
                }
            })
            .ok()?;
        Some(Self {
            copied,
            write,
            since: Since::default(),
        })
    }

    /// Text copied since the last call, if that was during the current connection.
    pub fn take_copied(&mut self, connected: bool) -> Option<String> {
        let changes = || Desktop::get().map_or(0, |d| d.clipboard_changes());
        self.since.update(connected, changes);
        let copied = self.copied.lock().expect("clipboard poisoned").take()?;
        self.since.admits(copied)
    }

    pub fn set(&self, text: String) {
        let _ = self.write.send(text);
    }
}

/// Where the clipboard stood when the connection was made. Reading takes time, so text copied
/// before it can turn up after it, and that is not the host's business.
#[derive(Default)]
struct Since(Option<u32>);

impl Since {
    fn update(&mut self, connected: bool, changes: impl FnOnce() -> u32) {
        if !connected {
            self.0 = None;
        } else if self.0.is_none() {
            self.0 = Some(changes());
        }
    }

    fn admits(&self, (change, text): Copied) -> Option<String> {
        self.0.is_some_and(|since| change > since).then_some(text)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_text_copied_during_the_connection_is_shared() {
        let mut since = Since::default();
        let copied = |change| (change, "text".to_string());
        since.update(false, || 5);
        assert_eq!(since.admits(copied(5)), None);
        // Copied just before connecting, read just after.
        since.update(true, || 6);
        assert_eq!(since.admits(copied(6)), None);
        since.update(true, || 7);
        assert!(since.admits(copied(7)).is_some());
        // The same across a reconnect.
        since.update(false, || 8);
        since.update(true, || 9);
        assert_eq!(since.admits(copied(9)), None);
        assert!(since.admits(copied(10)).is_some());
    }
}
