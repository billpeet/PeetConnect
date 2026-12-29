//! The capture-and-encode loop on Windows: Desktop Duplication, Windows.Graphics.Capture or GDI
//! into Media Foundation, on the GPU throughout.

use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use peet_capture::windows::windows::Win32::Graphics::Direct3D11::ID3D11Texture2D;
use peet_capture::windows::{
    describe_window, Backend, D3dDevice, FrameSource, WgcCapturer, WgcOptions, WgcTarget,
};
use peet_capture::{CaptureError, FrameMeta};
use peet_codec::windows::MfH264Encoder;
use peet_codec::VideoEncoder;
use peet_proto::{ControlMessage, Rect, WindowChange, WindowId};

use super::{CursorTracker, Output, RateController, Source, WindowWatch, Worker};
use crate::crop::CropCapture;

/// The capture side of a stream.
enum Capture {
    Monitor(FrameSource),
    Window(WgcCapturer),
    Cropped(CropCapture),
}

impl Capture {
    fn name(&self) -> &'static str {
        match self {
            Capture::Monitor(s) => s.name(),
            Capture::Window(_) => "wgc-window",
            Capture::Cropped(c) => c.name(),
        }
    }

    fn size(&self) -> (u32, u32) {
        match self {
            Capture::Monitor(s) => s.size(),
            Capture::Window(c) => c.size(),
            Capture::Cropped(c) => c.size(),
        }
    }

    /// The window's current size, which the encoded size follows once it settles.
    fn content_size(&self) -> (u32, u32) {
        match self {
            Capture::Monitor(s) => s.size(),
            Capture::Window(c) => c.content_size(),
            Capture::Cropped(c) => c.content_size(),
        }
    }

    /// True when the capture must be rebuilt right away: a cut-out window moved to another
    /// monitor.
    fn stale(&self) -> bool {
        matches!(self, Capture::Cropped(c) if c.left_monitor())
    }

    fn wait_for_slot(&mut self) {
        match self {
            Capture::Monitor(s) => s.wait_for_slot(),
            Capture::Cropped(c) => c.wait_for_slot(),
            Capture::Window(_) => {}
        }
    }

    fn acquire(&mut self, timeout: Duration) -> Result<FrameMeta, CaptureError> {
        match self {
            Capture::Monitor(s) => s.acquire(timeout),
            Capture::Window(c) => c.acquire(timeout),
            Capture::Cropped(c) => c.acquire(timeout),
        }
    }

    fn texture(&self) -> &ID3D11Texture2D {
        match self {
            Capture::Monitor(s) => s.texture(),
            Capture::Window(c) => c.texture(),
            Capture::Cropped(c) => c.texture(),
        }
    }
}

impl Worker {
    pub(super) fn run(self) -> Result<()> {
        // In service worker mode, sit on the active input desktop so capture keeps producing
        // frames across a switch to the secure desktop. Held for the thread's lifetime.
        let _desktop = self
            .params
            .follow_desktop
            .then(crate::desktop::attach_input_desktop)
            .flatten();
        let id = self.source.id();
        let (mut device, mut capture, mut watch) = match &self.source {
            Source::Monitor(monitor) => {
                let device = D3dDevice::for_adapter(monitor.adapter_index)?;
                let backend = match self.params.backend {
                    Backend::Auto if self.params.follow_desktop => Backend::AutoNoWgc,
                    other => other,
                };
                // DXGI lets a process duplicate each output once, so this fails while a
                // window cut out of this monitor is streaming (see `crate::crop`). GDI has no
                // such limit.
                let source =
                    match FrameSource::new(device.clone(), monitor, backend, self.params.fps) {
                        Ok(source) => source,
                        Err(err) if backend != Backend::Gdi => {
                            tracing::info!(
                                monitor = %monitor.name, %err,
                                "monitor capture busy or unavailable; using GDI"
                            );
                            FrameSource::new(
                                device.clone(),
                                monitor,
                                Backend::Gdi,
                                self.params.fps,
                            )?
                        }
                        Err(err) => return Err(err.into()),
                    };
                (device, Capture::Monitor(source), None)
            }
            Source::Window(window) => {
                let Some(desc) = describe_window(window.0) else {
                    self.window_changed(*window, WindowChange::Closed);
                    return Ok(());
                };
                let device = D3dDevice::for_adapter(adapter_for(desc.bounds))?;
                let capture = match self.window_capture(&device, *window) {
                    Ok(c) => c,
                    Err(CaptureError::Closed) => {
                        self.window_changed(*window, WindowChange::Closed);
                        return Ok(());
                    }
                    Err(err) => return Err(err).context("starting window capture"),
                };
                let watch = WindowWatch {
                    id: *window,
                    bounds: desc.bounds,
                    minimized: desc.minimized,
                    last_poll: Instant::now(),
                    resize_seen: None,
                };
                (device, capture, Some(watch))
            }
        };
        let (mut width, mut height) = capture.size();
        let mut encoder = self.encoder(&device, width, height)?;
        tracing::info!(
            source = %id, capture = capture.name(), encoder = encoder.name(),
            width, height, fps = self.params.fps, kbps = self.params.bitrate_kbps, "stream started"
        );

        let mut rate = RateController::new(self.params.bitrate_kbps);
        let mut cursor = CursorTracker::default();
        let mut output = Output::new(&self);
        // First frame must be an IDR frame; the encoder does that by itself, but a viewer
        // that joins an existing stream later asks explicitly.
        encoder.request_keyframe();

        // True once the capture texture holds a real frame. DXGI and WGC only deliver frames
        // when something changes, so on a still screen a keyframe request re-encodes this
        // texture instead of waiting for the next change.
        let mut have_frame = false;
        while !self.stop.load(Ordering::Relaxed) {
            if let Some(w) = &mut watch {
                let settled = self.poll_window(w, capture.content_size(), (width, height));
                if settled || capture.stale() {
                    // The resize settled (or a cut-out changed monitor): rebuild at the new
                    // size. The new encoder starts with an IDR frame at the new dimensions.
                    let adapter = adapter_for(w.bounds);
                    if adapter != device.adapter_index {
                        device = D3dDevice::for_adapter(adapter)?;
                    }
                    let rebuilt = match &mut capture {
                        // Same monitor: keep the monitor capture, new cut-out size.
                        Capture::Cropped(c) if !c.left_monitor() => c.resize().map(|()| None),
                        _ => self.window_capture(&device, w.id).map(Some),
                    };
                    match rebuilt {
                        Ok(Some(c)) => capture = c,
                        Ok(None) => {}
                        Err(CaptureError::Closed) => {
                            self.window_changed(w.id, WindowChange::Closed);
                            break;
                        }
                        Err(err) => return Err(err).context("restarting window capture"),
                    }
                    (width, height) = capture.size();
                    encoder = self.encoder(&device, width, height)?;
                    encoder.request_keyframe();
                    rate = RateController::new(self.params.bitrate_kbps);
                    have_frame = false;
                    tracing::info!(source = %id, width, height, "window resized; stream rebuilt");
                }
            }
            capture.wait_for_slot();
            let fresh = match capture.acquire(Duration::from_millis(100)) {
                Ok(meta) => {
                    let origin = match (&self.source, &watch) {
                        (Source::Monitor(m), _) => (m.bounds.x, m.bounds.y),
                        (Source::Window(_), Some(w)) => (w.bounds.x, w.bounds.y),
                        (Source::Window(_), None) => (0, 0),
                    };
                    if let Some(update) = cursor.update(meta.cursor.as_ref(), origin) {
                        let _ = self.control.try_send(ControlMessage::Cursor(update));
                    }
                    meta.desktop_updated
                }
                Err(CaptureError::Timeout) => false,
                Err(CaptureError::AccessLost) => {
                    // The source was recreated with a new, empty texture, perhaps at a new
                    // resolution.
                    have_frame = false;
                    if capture.size() != (width, height) {
                        (width, height) = capture.size();
                        encoder = self.encoder(&device, width, height)?;
                        encoder.request_keyframe();
                        rate = RateController::new(self.params.bitrate_kbps);
                        tracing::info!(source = %id, width, height, "monitor resized; stream rebuilt");
                    }
                    continue;
                }
                Err(CaptureError::Closed) => {
                    if let Some(w) = &watch {
                        self.window_changed(w.id, WindowChange::Closed);
                    }
                    break;
                }
                Err(err) => return Err(err.into()),
            };
            have_frame |= fresh;
            let repeat = !fresh && have_frame && self.keyframe.load(Ordering::Relaxed);
            if !fresh && !repeat {
                continue;
            }
            if !output.has_room() {
                // Network is behind: skip this capture rather than queue more.
                output.skipped();
                rate.on_skip();
                if let Some(kbps) = rate.update() {
                    encoder.set_bitrate(kbps);
                }
                continue;
            }
            if self.keyframe.swap(false, Ordering::Relaxed) {
                encoder.request_keyframe();
            }
            let pts_us = u64::try_from(self.session_start.elapsed().as_micros()).unwrap_or(0);
            let packets = encoder.encode_texture(capture.texture(), pts_us)?;
            if !output.send(packets, width, height)? {
                return Ok(());
            }
            if let Some(kbps) = rate.update() {
                tracing::debug!(source = %id, kbps, "bitrate adjusted");
                encoder.set_bitrate(kbps);
            }
        }
        tracing::info!(source = %id, "stream stopped");
        Ok(())
    }

    fn encoder(&self, device: &D3dDevice, width: u32, height: u32) -> Result<MfH264Encoder> {
        let enc_config = self.encoder_config(width, height);
        let d3d = Some((&device.device, &device.context));
        match MfH264Encoder::new(&enc_config, true, d3d) {
            Ok(enc) if enc.accepts_textures() => Ok(enc),
            Ok(_) | Err(_) => {
                tracing::warn!(source = %self.source.id(), "no hardware encoder; using software MFT");
                // Microsoft's software MFT ships with every Windows edition except N, where
                // Media Foundation itself is an optional feature.
                MfH264Encoder::new(&enc_config, false, d3d).context(
                    "no H.264 encoder available (on Windows N editions, install the Media \
                     Feature Pack: Settings > Apps > Optional features)",
                )
            }
        }
    }

    /// WGC when it is available, else the window cut out of its monitor's capture.
    fn window_capture(
        &self,
        device: &D3dDevice,
        window: WindowId,
    ) -> Result<Capture, CaptureError> {
        let crop = || {
            CropCapture::new(device, window.0, self.params.backend, self.params.fps)
                .map(Capture::Cropped)
        };
        if self.params.window_crop || !crate::crop::wgc_usable() {
            return crop();
        }
        let options = WgcOptions {
            min_interval: Some(Duration::from_secs(1) / self.params.fps.max(1)),
            include_secondary_windows: self.params.window_popups,
            ..WgcOptions::default()
        };
        match WgcCapturer::new(device.clone(), WgcTarget::Window(window.0), options) {
            Ok(c) => Ok(Capture::Window(c)),
            Err(CaptureError::Closed) => Err(CaptureError::Closed),
            Err(err) => {
                tracing::warn!(
                    window = window.0, %err,
                    "WGC window capture failed; cutting the window out of the monitor capture"
                );
                crop()
            }
        }
    }
}

/// The graphics adapter driving the monitor under `bounds` (see [`crate::crop::monitor_for`]);
/// adapter 0 if none.
fn adapter_for(bounds: Rect) -> u32 {
    crate::crop::monitor_for(bounds).map_or(0, |m| m.adapter_index)
}
