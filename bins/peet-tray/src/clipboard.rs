//! Putting text on the clipboard (the host ID, for reading out or pasting into a message).

use anyhow::{Context, Result};
use windows::Win32::Foundation::{GlobalFree, HANDLE, HGLOBAL, HWND};
use windows::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, OpenClipboard, SetClipboardData,
};
use windows::Win32::System::Memory::{GlobalAlloc, GlobalLock, GlobalUnlock, GMEM_MOVEABLE};
use windows::Win32::System::Ole::CF_UNICODETEXT;

/// Replaces the clipboard contents with `text`.
pub fn set_text(owner: HWND, text: &str) -> Result<()> {
    let mut utf16: Vec<u16> = text.encode_utf16().collect();
    utf16.push(0);
    let bytes = std::mem::size_of_val(utf16.as_slice());
    // SAFETY: open, fill and close the clipboard on this thread. On success SetClipboardData
    // owns the block; on every failure path we free it.
    unsafe {
        OpenClipboard(Some(owner)).context("opening the clipboard")?;
        let result = (|| -> Result<()> {
            EmptyClipboard().context("emptying the clipboard")?;
            let block: HGLOBAL =
                GlobalAlloc(GMEM_MOVEABLE, bytes).context("allocating clipboard memory")?;
            let dst = GlobalLock(block).cast::<u16>();
            if dst.is_null() {
                let _ = GlobalFree(Some(block));
                anyhow::bail!("locking clipboard memory failed");
            }
            std::ptr::copy_nonoverlapping(utf16.as_ptr(), dst, utf16.len());
            let _ = GlobalUnlock(block);
            if let Err(err) = SetClipboardData(u32::from(CF_UNICODETEXT.0), Some(HANDLE(block.0))) {
                let _ = GlobalFree(Some(block));
                return Err(anyhow::Error::new(err).context("setting clipboard data"));
            }
            Ok(())
        })();
        let _ = CloseClipboard();
        result
    }
}
