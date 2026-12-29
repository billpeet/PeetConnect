//! The capture-and-encode loop on Linux: KWin's screencast through PipeWire into FFmpeg.

use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use peet_capture::linux::{describe_window, Capturer, Target};
use peet_capture::CaptureError;
use peet_codec::linux::FfmpegEncoder;
use peet_codec::VideoEncoder;
use peet_proto::WindowChange;

use super::{ControlMessage, CursorTracker, Output, RateController, Source, WindowWatch, Worker};

/// How long to keep trying to start capture: displays are waking up or were rearranged, or the
/// compositor restarted.
const START_PATIENCE: Duration = Duration::from_secs(10);

/// How long after the last change a picture is sent once more. The encoder spends the bits it
/// lacked on that change, so a page that appeared all at once turns sharp.
const POLISH_AFTER: Duration = Duration::from_millis(120);

impl Worker {
    pub(super) fn run(self) -> Result<()> {
        let id = self.source.id();
        let mut watch = match &self.source {
            Source::Monitor(_) => None,
            Source::Window(window) => {
                let Some(desc) = describe_window(window.0) else {
                    self.window_changed(*window, WindowChange::Closed);
                    return Ok(());
                };
                Some(WindowWatch {
                    id: *window,
                    bounds: desc.bounds,
                    minimized: desc.minimized,
                    last_poll: Instant::now(),
                    resize_seen: None,
                })
            }
        };
        // With the same patience as later on: displays that this session just woke drop out and
        // come back.
        let mut capture = match self.start() {
            Ok(None) => return Ok(()),
            Err(CaptureError::Closed) => {
                if let Some(w) = &watch {
                    self.window_changed(w.id, WindowChange::Closed);
                }
                return Ok(());
            }
            Ok(Some(capture)) => capture,
            Err(err) => return Err(err).context("starting capture"),
        };
        // Made for the first picture, whose size it takes.
        let mut encoder: Option<FfmpegEncoder> = None;
        let (mut width, mut height) = (0, 0);
        let mut rate = RateController::new(self.params.bitrate_kbps);
        let mut cursor = CursorTracker::default();
        let mut output = Output::new(&self);
        // The newest picture has not been sent: the network was behind, or a resize was going
        // on. Pictures come only when something changes, so it must not be forgotten.
        let mut pending = false;
        // When a picture last went out, until it has been sent again.
        let mut unpolished: Option<Instant> = None;

        while !self.stop.load(Ordering::Relaxed) {
            let size = (capture.frame().width & !1, capture.frame().height & !1);
            let mut rebuild = encoder.is_none() && size.0 > 0 && size.1 > 0;
            if encoder.is_some() {
                rebuild = match &mut watch {
                    // A window being dragged to a new size: wait until it stops.
                    Some(w) => self.poll_window(w, size, (width, height)),
                    None => size != (width, height) && size.0 > 0 && size.1 > 0,
                };
            }
            if rebuild {
                (width, height) = size;
                // Hardware encoders limit their sessions, so let go of the old one first.
                drop(encoder.take());
                let fresh = FfmpegEncoder::new(&self.encoder_config(width, height), true)?;
                tracing::info!(
                    source = %id, encoder = fresh.name(), width, height,
                    fps = self.params.fps, kbps = self.params.bitrate_kbps, "stream started"
                );
                encoder = Some(fresh);
                rate = RateController::new(self.params.bitrate_kbps);
                pending = true;
            }

            let patience = if pending { 5 } else { 50 };
            match capture.acquire(Duration::from_millis(patience)) {
                Ok(meta) => {
                    let origin = match (&self.source, &watch) {
                        (Source::Monitor(m), _) => (m.bounds.x, m.bounds.y),
                        (Source::Window(_), Some(w)) => (w.bounds.x, w.bounds.y),
                        (Source::Window(_), None) => (0, 0),
                    };
                    if let Some(update) = cursor.update(meta.cursor.as_ref(), origin) {
                        let _ = self.control.try_send(ControlMessage::Cursor(update));
                    }
                    pending |= meta.desktop_updated;
                }
                Err(CaptureError::Timeout) => {}
                Err(CaptureError::AccessLost) => {
                    tracing::info!(source = %id, "capture interrupted; starting it again");
                    match self.start() {
                        Ok(Some(again)) => capture = again,
                        Ok(None) => break,
                        Err(CaptureError::Closed) => {
                            if let Some(w) = &watch {
                                self.window_changed(w.id, WindowChange::Closed);
                            }
                            break;
                        }
                        Err(err) => return Err(err).context("restarting capture"),
                    }
                    pending = false;
                    continue;
                }
                Err(CaptureError::Closed) => {
                    if let Some(w) = &watch {
                        self.window_changed(w.id, WindowChange::Closed);
                    }
                    break;
                }
                Err(err) => return Err(err.into()),
            }

            let Some(encoder) = &mut encoder else {
                continue;
            };
            let frame = capture.frame();
            if (frame.width & !1, frame.height & !1) != (width, height) {
                continue; // resizing
            }
            let polish = unpolished.is_some_and(|sent| sent.elapsed() >= POLISH_AFTER);
            if !pending && !polish && !self.keyframe.load(Ordering::Relaxed) {
                continue;
            }
            if output.has_room() {
                if self.keyframe.swap(false, Ordering::Relaxed) {
                    encoder.request_keyframe();
                }
                let pts_us = u64::try_from(self.session_start.elapsed().as_micros()).unwrap_or(0);
                let packets = encoder.encode_bgra(&frame.bgra, frame.stride, pts_us)?;
                if !output.send(packets, width, height)? {
                    return Ok(());
                }
                unpolished = pending.then(Instant::now);
                pending = false;
            } else if pending {
                output.skipped();
                rate.on_skip();
            }
            if let Some(kbps) = rate.update() {
                tracing::debug!(source = %id, kbps, "bitrate adjusted");
                encoder.set_bitrate(kbps);
            }
        }
        tracing::info!(source = %id, "stream stopped");
        Ok(())
    }

    fn capture(&self) -> Result<Capturer, CaptureError> {
        let target = match &self.source {
            Source::Monitor(monitor) => Target::Monitor(monitor),
            Source::Window(window) => Target::Window(window.0),
        };
        Capturer::new(target, self.params.fps)
    }

    /// Starts capture, waiting for the compositor or the display if it is away. `None` when the
    /// viewer no longer wants the stream.
    fn start(&self) -> Result<Option<Capturer>, CaptureError> {
        let since = Instant::now();
        while !self.stop.load(Ordering::Relaxed) {
            match self.capture() {
                Ok(capture) => return Ok(Some(capture)),
                Err(CaptureError::Closed) => return Err(CaptureError::Closed),
                Err(err) if since.elapsed() > START_PATIENCE => return Err(err),
                Err(err) => {
                    tracing::debug!(%err, "cannot capture yet");
                    std::thread::sleep(Duration::from_millis(250));
                }
            }
        }
        Ok(None)
    }
}
