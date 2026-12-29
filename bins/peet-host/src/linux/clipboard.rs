//! Host clipboard access, as text, through the compositor's data control protocol.

use anyhow::Result;
use peet_capture::linux::peet_wayland::Desktop;

/// Reads the clipboard as text. `Ok(None)` means it is empty, holds no text, or a password
/// manager marked it secret.
pub fn get_text() -> Result<Option<String>> {
    Ok(Desktop::get()?.clipboard_text()?)
}

/// Replaces the clipboard contents with `text`.
pub fn set_text(text: &str) -> Result<()> {
    Ok(Desktop::get()?.set_clipboard_text(text)?)
}

/// Increments on every change by any program.
pub fn sequence_number() -> u32 {
    Desktop::get().map_or(0, |d| d.clipboard_changes())
}
