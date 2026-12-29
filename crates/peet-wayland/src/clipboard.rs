//! The clipboard, through `ext_data_control_v1`.
//!
//! The compositor announces every new selection as an offer with a list of MIME types; the text
//! itself only crosses, over a pipe, when somebody asks for it. Text we put on the clipboard is
//! served from this process for as long as it stays there.

use std::fs::File;
use std::io::{Read, Write};
use std::os::fd::{AsFd, OwnedFd};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use rustix::event::{poll, PollFd, PollFlags, Timespec};
use wayland_protocols::ext::data_control::v1::client::{
    ext_data_control_offer_v1::ExtDataControlOfferV1,
    ext_data_control_source_v1::ExtDataControlSourceV1,
};

use crate::desktop::{Desktop, Error};

/// Text types, best first.
const TEXT: [&str; 5] = [
    "text/plain;charset=utf-8",
    "UTF8_STRING",
    "text/plain",
    "STRING",
    "TEXT",
];
/// Password managers mark what they copy with this, so clipboard managers leave it alone.
const SECRET: &str = "x-kde-passwordManagerHint";
/// How long the program that owns the clipboard gets to hand its text over.
const READ_TIMEOUT: Duration = Duration::from_secs(2);
/// More text than this is not worth syncing.
const MAX_BYTES: usize = 16 * 1024 * 1024;

#[derive(Default)]
struct State {
    /// Offers announced and not (yet) selected, with their types.
    announced: Vec<(ExtDataControlOfferV1, Vec<String>)>,
    current: Option<(ExtDataControlOfferV1, Vec<String>)>,
    /// What we put on the clipboard, while it is still ours.
    ours: Option<(ExtDataControlSourceV1, Arc<str>)>,
    changes: u32,
}

#[derive(Default)]
pub(crate) struct Clipboard(Mutex<State>);

impl Clipboard {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.0.lock().expect("clipboard poisoned")
    }

    pub(crate) fn offered(&self, offer: ExtDataControlOfferV1) {
        self.lock().announced.push((offer, Vec::new()));
    }

    pub(crate) fn offers(&self, offer: &ExtDataControlOfferV1, mime: String) {
        if let Some((_, types)) = self.lock().announced.iter_mut().find(|(o, _)| o == offer) {
            types.push(mime);
        }
    }

    /// `offer` became the clipboard's contents.
    pub(crate) fn selected(&self, offer: Option<ExtDataControlOfferV1>) {
        let mut state = self.lock();
        let next = offer.and_then(|offer| {
            let i = state.announced.iter().position(|(o, _)| *o == offer)?;
            Some(state.announced.swap_remove(i))
        });
        if let Some((old, _)) = std::mem::replace(&mut state.current, next) {
            old.destroy();
        }
        state.changes = state.changes.wrapping_add(1);
    }

    /// `offer` is for something other than the clipboard (the middle-click selection).
    pub(crate) fn discard(&self, offer: &ExtDataControlOfferV1) {
        self.lock().announced.retain(|(o, _)| o != offer);
        offer.destroy();
    }

    pub(crate) fn replaced(&self, source: &ExtDataControlSourceV1) {
        let mut state = self.lock();
        if state.ours.as_ref().is_some_and(|(s, _)| s == source) {
            state.ours = None;
        }
    }

    /// Hands our text to a program that is pasting it. On its own thread: the other end may
    /// read slowly, or never.
    pub(crate) fn send(text: Arc<str>, fd: OwnedFd) {
        let _ = std::thread::Builder::new()
            .name("clipboard-send".into())
            .spawn(move || {
                let _ = File::from(fd).write_all(text.as_bytes());
            });
    }
}

impl Desktop {
    /// Counts clipboard changes, so a watcher can poll it without reading the text.
    pub fn clipboard_changes(&self) -> u32 {
        self.shared.clipboard.lock().changes
    }

    /// The clipboard's text. `None` when it is empty, holds none, or holds a password.
    pub fn clipboard_text(&self) -> Result<Option<String>, Error> {
        if self.data_control.is_none() {
            return Err(Error::Missing("ext_data_control_manager_v1"));
        }
        let read = {
            let state = self.shared.clipboard.lock();
            if let Some((_, text)) = &state.ours {
                return Ok(Some(text.to_string()));
            }
            let Some((offer, types)) = &state.current else {
                return Ok(None);
            };
            if types.iter().any(|t| t == SECRET) {
                return Ok(None);
            }
            let Some(mime) = TEXT.iter().find(|t| types.iter().any(|o| o == *t)) else {
                return Ok(None);
            };
            let (read, write) = rustix::pipe::pipe_with(rustix::pipe::PipeFlags::CLOEXEC)
                .map_err(|e| Error::Lost(e.to_string()))?;
            offer.receive((*mime).to_string(), write.as_fd());
            // Our copy of the write end closes here, so the read ends when the owner is done.
            read
        };
        self.flush()?;
        Ok(read_text(read))
    }

    /// Puts text on the clipboard.
    pub fn set_clipboard_text(&self, text: &str) -> Result<(), Error> {
        let (manager, device) = self
            .data_control
            .as_ref()
            .ok_or(Error::Missing("ext_data_control_manager_v1"))?;
        let text: Arc<str> = text.into();
        let source = manager.create_data_source(&self.qh, text.clone());
        for mime in TEXT {
            source.offer(mime.to_string());
        }
        self.shared.clipboard.lock().ours = Some((source.clone(), text));
        device.set_selection(Some(&source));
        self.flush()
    }
}

/// Reads the pipe to its end, giving up when the writer stalls.
fn read_text(pipe: OwnedFd) -> Option<String> {
    let deadline = Instant::now() + READ_TIMEOUT;
    let mut pipe = File::from(pipe);
    let mut bytes = Vec::new();
    let mut chunk = vec![0u8; 64 * 1024];
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        let timeout = Timespec {
            tv_sec: i64::try_from(left.as_secs()).unwrap_or(0),
            tv_nsec: i64::from(left.subsec_nanos()),
        };
        let mut fds = [PollFd::new(&pipe, PollFlags::IN)];
        if left.is_zero() || !matches!(poll(&mut fds, Some(&timeout)), Ok(n) if n > 0) {
            tracing::debug!("the clipboard's owner did not hand its text over in time");
            return None;
        }
        match pipe.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => bytes.extend_from_slice(&chunk[..n]),
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => {}
            Err(_) => return None,
        }
        if bytes.len() > MAX_BYTES {
            tracing::debug!("clipboard text too long to sync");
            return None;
        }
    }
    Some(String::from_utf8_lossy(&bytes).into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_to_the_end_of_the_pipe() {
        let (read, write) = rustix::pipe::pipe().unwrap();
        Clipboard::send("héllo".into(), write);
        assert_eq!(read_text(read).as_deref(), Some("héllo"));
    }
}
