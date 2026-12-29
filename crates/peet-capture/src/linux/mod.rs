//! Linux backend: KWin's screencast protocol for what to capture, PipeWire for the frames.
//!
//! Frames arrive in system memory: the compositor renders the output (or the single window,
//! whether or not others cover it) and downloads it into a shared buffer. It only does so when
//! something changed, so a still screen costs nothing and delivers nothing.

mod pipewire;

use std::sync::Arc;
use std::time::Duration;

use peet_proto::MonitorId;
use peet_wayland::{Desktop, Output, Screencast, Window};

use crate::{CaptureError, CpuFrame, FrameMeta, MonitorDesc, Rotation, WindowDesc};

pub use peet_wayland;

impl From<peet_wayland::Error> for CaptureError {
    fn from(err: peet_wayland::Error) -> Self {
        CaptureError::Unsupported(err.to_string())
    }
}

/// Enabled outputs, primary first. IDs are positions in that order.
pub fn enumerate_monitors() -> Result<Vec<MonitorDesc>, CaptureError> {
    let outputs = Desktop::get()?.outputs();
    Ok((0u32..)
        .zip(outputs)
        .map(|(i, o)| describe_output(i, o))
        .collect())
}

fn describe_output(index: u32, output: Output) -> MonitorDesc {
    MonitorDesc {
        id: MonitorId(index),
        scale_percent: (output.scale() * 100.0).round() as u16,
        primary: output.primary,
        rotation: match output.transform % 4 {
            1 => Rotation::Rotate90,
            2 => Rotation::Rotate180,
            3 => Rotation::Rotate270,
            _ => Rotation::Identity,
        },
        name: output.name,
        bounds: output.bounds,
        adapter_name: output.description,
        adapter_index: 0,
        output_index: index,
    }
}

/// Windows a taskbar would show, front to back.
pub fn enumerate_windows() -> Result<Vec<WindowDesc>, CaptureError> {
    Ok(Desktop::get()?
        .windows()?
        .into_iter()
        .map(describe)
        .collect())
}

/// One window, or `None` once it has closed.
pub fn describe_window(id: u64) -> Option<WindowDesc> {
    Desktop::get().ok()?.window(id).map(describe)
}

fn describe(window: Window) -> WindowDesc {
    // The executable's name where we may read it, else what the window calls itself.
    let process = std::fs::read_link(format!("/proc/{}/exe", window.pid))
        .ok()
        .and_then(|exe| Some(exe.file_name()?.to_string_lossy().into_owned()))
        .unwrap_or(window.app_id);
    WindowDesc {
        id: window.id,
        title: window.title,
        process,
        pid: window.pid,
        bounds: window.bounds,
        minimized: window.minimized,
    }
}

/// What to capture.
#[derive(Debug, Clone, Copy)]
pub enum Target<'a> {
    Monitor(&'a MonitorDesc),
    Window(u64),
}

/// Captures one monitor or window.
pub struct Capturer {
    // Before `cast`: the consumer goes first, then the compositor's end.
    stream: pipewire::Stream,
    cast: Screencast,
    desktop: Arc<Desktop>,
    window: Option<u64>,
    /// The display being captured, and its size when capture started.
    output: Option<(String, (u32, u32))>,
    frame: CpuFrame,
}

/// A display's size in pixels as it is now, or `None` while it is away.
fn output_size(desktop: &Desktop, name: &str) -> Option<(u32, u32)> {
    let output = desktop.outputs().into_iter().find(|o| o.name == name)?;
    Some((output.bounds.width, output.bounds.height))
}

impl std::fmt::Debug for Capturer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Capturer")
            .field("node", &self.cast.node())
            .field("window", &self.window)
            .finish_non_exhaustive()
    }
}

impl Capturer {
    /// Starts capturing at up to `fps` frames a second.
    pub fn new(target: Target<'_>, fps: u32) -> Result<Self, CaptureError> {
        let desktop = Desktop::get()?;
        let (cast, window) = match target {
            Target::Monitor(monitor) => (desktop.stream_output(&monitor.name), None),
            Target::Window(id) => (desktop.stream_window(id), Some(id)),
        };
        let cast = cast.map_err(|err| match (err, target) {
            (peet_wayland::Error::NotFound(_), Target::Monitor(m)) => {
                CaptureError::MonitorNotFound(m.id)
            }
            (peet_wayland::Error::NotFound(_), Target::Window(_)) => CaptureError::Closed,
            (err, _) => err.into(),
        })?;
        // Looked up afresh: a caller starting again after a resolution change has the old one.
        let (size, output) = match target {
            Target::Monitor(m) => {
                let size =
                    output_size(&desktop, &m.name).unwrap_or((m.bounds.width, m.bounds.height));
                (size, Some((m.name.clone(), size)))
            }
            Target::Window(id) => {
                let bounds = desktop.window(id).map(|w| w.bounds);
                (bounds.map_or((1920, 1080), |b| (b.width, b.height)), None)
            }
        };
        Ok(Self {
            stream: pipewire::Stream::open(cast.node(), size, fps)?,
            cast,
            desktop,
            window,
            output,
            frame: CpuFrame::default(),
        })
    }

    /// Waits for the next change. After one with `desktop_updated`, [`frame`](Self::frame) is
    /// the new picture.
    ///
    /// [`CaptureError::Closed`] means the window closed; [`CaptureError::AccessLost`] that the
    /// stream died some other way, or its display changed size, and capture must be started
    /// again.
    pub fn acquire(&mut self, timeout: Duration) -> Result<FrameMeta, CaptureError> {
        // KWin keeps a stream at the size it began with and stretches the picture to fit, so a
        // new resolution needs a new stream.
        if let Some((name, began)) = &self.output {
            if output_size(&self.desktop, name).is_some_and(|now| now != *began) {
                return Err(CaptureError::AccessLost);
            }
        }
        let result = self.stream.take(&mut self.frame, timeout);
        // Whatever comes after the compositor's end has closed is not ours to show.
        let closed = self.cast.closed();
        if closed
            || matches!(
                result,
                Err(CaptureError::Timeout | CaptureError::AccessLost)
            )
        {
            if self
                .window
                .is_some_and(|id| self.desktop.window(id).is_none())
            {
                return Err(CaptureError::Closed);
            }
            if closed {
                return Err(CaptureError::AccessLost);
            }
        }
        let taken = result?;
        Ok(FrameMeta {
            captured_at: taken.frame,
            desktop_updated: taken.frame.is_some(),
            accumulated_frames: taken.accumulated,
            dirty: Vec::new(),
            moved: Vec::new(),
            cursor: taken.cursor,
        })
    }

    /// The newest frame. Zero-sized before the first.
    pub fn frame(&self) -> &CpuFrame {
        &self.frame
    }
}
