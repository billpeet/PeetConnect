//! Safe wrapper around `pipewire.c`: the newest frame and cursor of one screencast stream.

use std::ffi::{c_char, c_void, CStr};
use std::sync::{Condvar, Mutex};
use std::time::{Duration, Instant};

use crate::{CaptureError, CpuFrame, CursorShapeData, CursorShapeKind, CursorState};

#[repr(C)]
struct RawFrame {
    width: u32,
    height: u32,
    stride: u32,
    rgb: u32,
    data: *const u8,
}

#[repr(C)]
struct RawCursor {
    x: i32,
    y: i32,
    visible: u32,
    width: u32,
    height: u32,
    stride: u32,
    rgb: u32,
    hotspot_x: i32,
    hotspot_y: i32,
    pixels: *const u8,
}

#[repr(C)]
struct RawCallbacks {
    frame: unsafe extern "C" fn(*mut c_void, *const RawFrame),
    cursor: unsafe extern "C" fn(*mut c_void, *const RawCursor),
    failed: unsafe extern "C" fn(*mut c_void, *const c_char),
}

#[repr(C)]
struct RawStream {
    _private: [u8; 0],
}

extern "C" {
    fn peet_stream_open(
        node: u32,
        width: u32,
        height: u32,
        max_fps: u32,
        callbacks: *const RawCallbacks,
        user: *mut c_void,
        error: *mut c_char,
        error_len: usize,
    ) -> *mut RawStream;
    fn peet_stream_close(stream: *mut RawStream);
}

#[derive(Default)]
struct Slot {
    /// The newest frame, when `fresh`.
    frame: CpuFrame,
    captured_at: Option<Instant>,
    fresh: bool,
    /// Frames that arrived since the last take.
    accumulated: u32,
    cursor: Option<CursorState>,
    failed: Option<String>,
}

/// What the PipeWire thread writes and the capture thread reads.
#[derive(Default)]
struct Mailbox {
    slot: Mutex<Slot>,
    arrived: Condvar,
    /// The buffer the next frame is copied into, swapped with the slot's. Only the PipeWire
    /// thread touches it, so the slot is never locked during the copy.
    spare: Mutex<CpuFrame>,
}

pub struct Stream {
    raw: *mut RawStream,
    /// Boxed so its address, which the C side holds, never changes.
    mailbox: Box<Mailbox>,
}

// SAFETY: the C stream may be closed from any thread, and everything else is behind mutexes.
unsafe impl Send for Stream {}

/// What [`Stream::take`] found.
pub struct Taken {
    /// When the frame now in the caller's buffer arrived; `None` when only the cursor changed.
    pub frame: Option<Instant>,
    pub accumulated: u32,
    pub cursor: Option<CursorState>,
}

impl Stream {
    /// `size` is the source's own size in pixels, which a virtual display keeps only if asked.
    pub fn open(node: u32, size: (u32, u32), max_fps: u32) -> Result<Self, CaptureError> {
        let mailbox = Box::<Mailbox>::default();
        let callbacks = RawCallbacks {
            frame: on_frame,
            cursor: on_cursor,
            failed: on_failed,
        };
        let mut error = [0 as c_char; 256];
        // SAFETY: the callbacks get `mailbox`, which outlives the stream (see `Drop`); the C
        // side copies `callbacks` and writes at most `error.len()` bytes, NUL-terminated.
        let raw = unsafe {
            peet_stream_open(
                node,
                size.0.clamp(1, 16384),
                size.1.clamp(1, 16384),
                max_fps.max(1),
                &callbacks,
                (&raw const *mailbox).cast_mut().cast(),
                error.as_mut_ptr(),
                error.len(),
            )
        };
        if raw.is_null() {
            // SAFETY: NUL-terminated by snprintf.
            let message = unsafe { CStr::from_ptr(error.as_ptr()) };
            return Err(CaptureError::Unsupported(
                message.to_string_lossy().into_owned(),
            ));
        }
        Ok(Self { raw, mailbox })
    }

    /// Waits for something new. A new frame is swapped into `frame`.
    pub fn take(&self, frame: &mut CpuFrame, timeout: Duration) -> Result<Taken, CaptureError> {
        let deadline = Instant::now() + timeout;
        let mut slot = self.mailbox.slot.lock().expect("capture poisoned");
        loop {
            if slot.fresh || slot.cursor.is_some() {
                let captured = slot.fresh.then(|| {
                    std::mem::swap(&mut slot.frame, frame);
                    slot.captured_at.unwrap_or_else(Instant::now)
                });
                slot.fresh = false;
                return Ok(Taken {
                    frame: captured,
                    accumulated: std::mem::take(&mut slot.accumulated),
                    cursor: slot.cursor.take(),
                });
            }
            if let Some(reason) = &slot.failed {
                tracing::debug!(%reason, "screen stream ended");
                return Err(CaptureError::AccessLost);
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err(CaptureError::Timeout);
            }
            slot = self
                .mailbox
                .arrived
                .wait_timeout(slot, left)
                .expect("capture poisoned")
                .0;
        }
    }
}

impl Drop for Stream {
    fn drop(&mut self) {
        // SAFETY: opened by `open` and closed once; it joins the PipeWire thread, so no
        // callback runs after this and the mailbox may go.
        unsafe { peet_stream_close(self.raw) };
    }
}

/// Copies `height` rows out of a C buffer, turning RGBA into BGRA if needed.
///
/// # Safety
/// `data` must be readable for `stride * height` bytes.
unsafe fn copy_pixels(out: &mut Vec<u8>, data: *const u8, stride: u32, height: u32, rgb: bool) {
    let len = stride as usize * height as usize;
    // SAFETY: the caller vouches for the source.
    let source = unsafe { std::slice::from_raw_parts(data, len) };
    out.clear();
    out.extend_from_slice(source);
    if rgb {
        for px in out.as_chunks_mut::<4>().0 {
            px.swap(0, 2);
        }
    }
}

unsafe extern "C" fn on_frame(user: *mut c_void, frame: *const RawFrame) {
    // SAFETY: `user` is the mailbox given to `peet_stream_open`; `frame` is valid for the call.
    let (mailbox, raw) = unsafe { (&*user.cast::<Mailbox>(), &*frame) };
    let mut spare = mailbox.spare.lock().expect("capture poisoned");
    spare.width = raw.width;
    spare.height = raw.height;
    spare.stride = raw.stride as usize;
    // SAFETY: the C side checked that the buffer holds the whole picture.
    unsafe {
        copy_pixels(
            &mut spare.bgra,
            raw.data,
            raw.stride,
            raw.height,
            raw.rgb != 0,
        );
    }
    let mut slot = mailbox.slot.lock().expect("capture poisoned");
    std::mem::swap(&mut slot.frame, &mut *spare);
    slot.captured_at = Some(Instant::now());
    slot.fresh = true;
    slot.accumulated += 1;
    mailbox.arrived.notify_one();
}

unsafe extern "C" fn on_cursor(user: *mut c_void, cursor: *const RawCursor) {
    // SAFETY: as in `on_frame`.
    let (mailbox, raw) = unsafe { (&*user.cast::<Mailbox>(), &*cursor) };
    let shape = (!raw.pixels.is_null()).then(|| {
        let mut data = Vec::new();
        // SAFETY: the C side checked that the metadata holds the whole bitmap.
        unsafe { copy_pixels(&mut data, raw.pixels, raw.stride, raw.height, raw.rgb != 0) };
        CursorShapeData {
            width: raw.width,
            height: raw.height,
            hotspot_x: raw.hotspot_x.max(0).cast_unsigned(),
            hotspot_y: raw.hotspot_y.max(0).cast_unsigned(),
            kind: CursorShapeKind::Color,
            pitch: raw.stride,
            data,
        }
    });
    let mut slot = mailbox.slot.lock().expect("capture poisoned");
    // A shape not taken yet stays, whatever moves follow it.
    let kept = slot.cursor.take().and_then(|c| c.shape);
    slot.cursor = Some(CursorState {
        x: raw.x,
        y: raw.y,
        visible: raw.visible != 0,
        shape: shape.or(kept),
    });
    mailbox.arrived.notify_one();
}

unsafe extern "C" fn on_failed(user: *mut c_void, message: *const c_char) {
    // SAFETY: as in `on_frame`; `message` is a NUL-terminated string.
    let (mailbox, message) = unsafe { (&*user.cast::<Mailbox>(), CStr::from_ptr(message)) };
    mailbox.slot.lock().expect("capture poisoned").failed =
        Some(message.to_string_lossy().into_owned());
    mailbox.arrived.notify_one();
}
