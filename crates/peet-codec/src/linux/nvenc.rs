//! Keeps NVIDIA's encoder library from crashing the process.
//!
//! Its driver (seen with 620.85) runs a thread that wakes every ten seconds or so and uses the
//! encoder the process opened first, without checking that it still exists. Close that one while
//! another is open, as when the first of two viewers leaves, and the thread takes the process
//! down. So the first encoder is one of our own, which nobody else uses and which is closed last.

use std::sync::{Mutex, MutexGuard, PoisonError};

use super::{FfmpegEncoder, RawEncoder};
use crate::{CodecError, EncoderConfig};

/// The first encoder, and how many others rely on it.
static FIRST: Mutex<(Option<RawEncoder>, usize)> = Mutex::new((None, 0));

fn lock() -> MutexGuard<'static, (Option<RawEncoder>, usize)> {
    FIRST.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Held by every NVENC encoder; the last to go closes the first encoder.
pub struct First(());

impl First {
    pub fn hold() -> Result<Self, CodecError> {
        let mut first = lock();
        if first.0.is_none() {
            // About the smallest picture NVENC takes. It never gets one.
            let config = EncoderConfig {
                width: 256,
                height: 144,
                fps: 1,
                bitrate_kbps: 100,
                keyframe_interval: 1,
            };
            first.0 = Some(FfmpegEncoder::open_raw("h264_nvenc", None, &config)?);
        }
        first.1 += 1;
        Ok(Self(()))
    }
}

impl Drop for First {
    fn drop(&mut self) {
        let mut first = lock();
        first.1 -= 1;
        if first.1 == 0 {
            // Under the lock: nobody may open another before this one is gone.
            first.0 = None;
        }
    }
}
