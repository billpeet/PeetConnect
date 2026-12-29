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
    copied: Arc<Mutex<Option<String>>>,
    write: Sender<String>,
}

impl LocalClipboard {
    /// `None` when the compositor does not let us; use GPUI's clipboard then.
    pub fn open() -> Option<Self> {
        if let Err(err) = Desktop::get().and_then(|d| d.clipboard_text()) {
            tracing::info!(%err, "no clipboard access of our own; copying works while focused");
            return None;
        }
        let (write, writes) = channel::<String>();
        let copied: Arc<Mutex<Option<String>>> = Arc::default();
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
                        *found.lock().expect("clipboard poisoned") = Some(text);
                    }
                }
            })
            .ok()?;
        Some(Self { copied, write })
    }

    /// Text copied since the last call.
    pub fn take_copied(&self) -> Option<String> {
        self.copied.lock().expect("clipboard poisoned").take()
    }

    pub fn set(&self, text: String) {
        let _ = self.write.send(text);
    }
}
