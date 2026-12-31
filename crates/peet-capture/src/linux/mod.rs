//! Linux backend: KWin's screencast protocol for what to capture and PipeWire for the frames, or
//! on Hyprland the image copy protocol for both.
//!
//! Frames arrive in system memory: the compositor renders the output (or the single window,
//! whether or not others cover it) and downloads it into a shared buffer. It only does so when
//! something changed, so a still screen costs nothing and delivers nothing.

mod pipewire;

use std::sync::Arc;
use std::time::{Duration, Instant};

use peet_proto::MonitorId;
use peet_wayland::{Desktop, Layout, Output, Picture, ScreenCopy, Screencast, Source, Window};

use crate::{
    CaptureError, CpuFrame, CursorShapeData, CursorShapeKind, CursorState, FrameMeta, MonitorDesc,
    Rotation, WindowDesc,
};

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

/// Where the pictures come from.
enum Frames {
    PipeWire {
        // Before `cast`: the consumer goes first, then the compositor's end.
        stream: pipewire::Stream,
        cast: Screencast,
    },
    Copy {
        // Boxed: it is much bigger than the other.
        copy: Box<ScreenCopy>,
        pointer: PaintedPointer,
        /// For a window.
        lock: Option<LockWatch>,
    },
}

/// Tells viewers of a pointer that is part of the pictures: it has a blank shape, so that they
/// show neither their own nor another one over it.
struct PaintedPointer {
    wanted: bool,
    /// What was told last.
    shown: Option<bool>,
    checked: Instant,
}

impl PaintedPointer {
    /// How often to look whether the window is still the active one.
    const CHECK: Duration = Duration::from_millis(250);

    fn new(wanted: bool) -> Self {
        Self {
            wanted,
            shown: None,
            checked: Instant::now(),
        }
    }

    /// News for the viewer. A window has the pointer painted into it only while it is active.
    fn update(&mut self, desktop: &Desktop, window: Option<u64>) -> Option<CursorState> {
        if !self.wanted || (self.shown.is_some() && self.checked.elapsed() < Self::CHECK) {
            return None;
        }
        self.checked = Instant::now();
        let shown = window.is_none_or(|id| desktop.window(id).is_some_and(|w| w.active));
        self.tell(shown)
    }

    fn tell(&mut self, shown: bool) -> Option<CursorState> {
        let first = self.shown.is_none();
        if self.shown.replace(shown) == Some(shown) {
            return None;
        }
        Some(CursorState {
            // Where it really is does not matter with nothing to draw.
            x: 0,
            y: 0,
            visible: shown,
            shape: first.then(|| CursorShapeData {
                width: 1,
                height: 1,
                hotspot_x: 0,
                hotspot_y: 0,
                kind: CursorShapeKind::Color,
                pitch: 4,
                data: vec![0; 4],
            }),
        })
    }
}

/// Keeps windows from being seen while the screen is locked. Hyprland copies them all the same,
/// and a lock screen is there for whoever does not know the password, viewers included.
struct LockWatch {
    locked: bool,
    checked: Option<Instant>,
}

impl LockWatch {
    const CHECK: Duration = Duration::from_millis(250);

    fn new() -> Self {
        Self {
            // Until we know better.
            locked: true,
            checked: None,
        }
    }

    /// Whether the screen is locked. When Hyprland does not answer, whatever it said last.
    fn locked(&mut self, desktop: &Desktop) -> bool {
        if self.checked.is_none_or(|at| at.elapsed() >= Self::CHECK) {
            self.checked = Some(Instant::now());
            match desktop.locked() {
                Some(Ok(locked)) => self.locked = locked,
                Some(Err(err)) => tracing::debug!(%err, "cannot tell whether the screen is locked"),
                None => self.locked = false,
            }
        }
        self.locked
    }
}

/// Captures one monitor or window.
pub struct Capturer {
    frames: Frames,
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
            .field("window", &self.window)
            .field("output", &self.output)
            .finish_non_exhaustive()
    }
}

impl Capturer {
    /// Starts capturing at up to `fps` frames a second.
    ///
    /// Where the pointer cannot be had by itself (see [`ScreenCopy`]) it is in the frames, and its
    /// reported shape is blank.
    pub fn new(target: Target<'_>, fps: u32) -> Result<Self, CaptureError> {
        Self::start(target, fps, true)
    }

    /// For a still picture, which never has the pointer in it.
    pub fn still(target: Target<'_>) -> Result<Self, CaptureError> {
        Self::start(target, 60, false)
    }

    fn start(target: Target<'_>, fps: u32, pointer: bool) -> Result<Self, CaptureError> {
        let desktop = Desktop::get()?;
        if desktop.is_hyprland() {
            desktop.ready()?;
        }
        let refused = |err| match (err, target) {
            (peet_wayland::Error::NotFound(_), Target::Monitor(m)) => {
                CaptureError::MonitorNotFound(m.id)
            }
            (peet_wayland::Error::NotFound(_), Target::Window(_)) => CaptureError::Closed,
            (err, _) => err.into(),
        };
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
        let frames = if desktop.is_hyprland() {
            let source = match target {
                Target::Monitor(m) => Source::Output(&m.name),
                Target::Window(id) => Source::Window(id),
            };
            Frames::Copy {
                copy: Box::new(ScreenCopy::new(source, fps, pointer).map_err(refused)?),
                pointer: PaintedPointer::new(pointer),
                lock: matches!(target, Target::Window(_)).then(LockWatch::new),
            }
        } else {
            let cast = match target {
                Target::Monitor(monitor) => desktop.stream_output(&monitor.name),
                Target::Window(id) => desktop.stream_window(id),
            }
            .map_err(refused)?;
            Frames::PipeWire {
                stream: pipewire::Stream::open(cast.node(), size, fps)?,
                cast,
            }
        };
        Ok(Self {
            frames,
            desktop,
            window: match target {
                Target::Monitor(_) => None,
                Target::Window(id) => Some(id),
            },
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
        let (result, closed) = match &mut self.frames {
            Frames::PipeWire { stream, cast } => {
                let result = stream.take(&mut self.frame, timeout);
                // Whatever comes after the compositor's end has closed is not ours to show.
                (result, cast.closed())
            }
            Frames::Copy {
                copy,
                pointer,
                lock,
            } => {
                let locked = lock.as_mut().is_some_and(|l| l.locked(&self.desktop));
                let result = if !locked {
                    let cursor = pointer.update(&self.desktop, self.window);
                    copy_next(copy, cursor, &mut self.frame, timeout)
                } else if self.frame.bgra.iter().any(|b| *b != 0) {
                    // What viewers have seen last goes too.
                    self.frame.bgra.fill(0);
                    Ok(pipewire::Taken {
                        frame: Some(Instant::now()),
                        accumulated: 1,
                        cursor: None,
                    })
                } else {
                    std::thread::sleep(timeout);
                    Err(CaptureError::Timeout)
                };
                (result, copy.stopped())
            }
        };
        if closed
            || matches!(
                result,
                Err(CaptureError::Timeout | CaptureError::AccessLost)
            )
        {
            if self.window.is_some_and(|id| !self.desktop.is_open(id)) {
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

/// [`ScreenCopy::next`] in this crate's terms. Does not wait when there is a `cursor` to tell of.
fn copy_next(
    copy: &mut ScreenCopy,
    cursor: Option<CursorState>,
    frame: &mut CpuFrame,
    timeout: Duration,
) -> Result<pipewire::Taken, CaptureError> {
    let timeout = if cursor.is_some() {
        Duration::ZERO
    } else {
        timeout
    };
    let new = copy
        .next(timeout, |picture| convert(&picture, frame))
        .map_err(|err| match err {
            // The compositor restarted; there may be a new one.
            peet_wayland::Error::Lost(_) => CaptureError::AccessLost,
            err => err.into(),
        })?;
    if !new && cursor.is_none() {
        return Err(CaptureError::Timeout);
    }
    Ok(pipewire::Taken {
        frame: new.then(Instant::now),
        accumulated: u32::from(new),
        cursor,
    })
}

/// Copies a picture into `frame` as BGRA.
fn convert(picture: &Picture<'_>, frame: &mut CpuFrame) {
    frame.width = picture.width;
    frame.height = picture.height;
    frame.stride = picture.stride as usize;
    frame.bgra.clear();
    frame.bgra.extend_from_slice(picture.data);
    let pixels = frame.bgra.as_chunks_mut::<4>().0;
    match picture.layout {
        Layout::Bgrx => {}
        Layout::Rgbx => pixels.iter_mut().for_each(|px| px.swap(0, 2)),
        // The top eight of each ten bits.
        Layout::Rgb10 => pixels.iter_mut().for_each(|px| {
            let v = u32::from_le_bytes(*px);
            *px = [(v >> 22) as u8, (v >> 12) as u8, (v >> 2) as u8, 255];
        }),
        Layout::Bgr10 => pixels.iter_mut().for_each(|px| {
            let v = u32::from_le_bytes(*px);
            *px = [(v >> 2) as u8, (v >> 12) as u8, (v >> 22) as u8, 255];
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_painted_pointer_is_told_of_once() {
        let mut pointer = PaintedPointer::new(true);
        let first = pointer.tell(false).unwrap();
        assert!(!first.visible && first.shape.is_some());
        assert_eq!(pointer.tell(false), None);
        let shown = pointer.tell(true).unwrap();
        assert!(shown.visible && shown.shape.is_none());
        assert_eq!(pointer.tell(true), None);
    }

    #[test]
    fn every_layout_becomes_bgra() {
        // Red 255, green 128, blue 1, in eight and in ten bits.
        let ten = |low: u32, high: u32| (low | 512 << 10 | high << 20).to_le_bytes();
        for (layout, data) in [
            (Layout::Bgrx, [1, 128, 255, 0]),
            (Layout::Rgbx, [255, 128, 1, 0]),
            (Layout::Rgb10, ten(1023, 4)),
            (Layout::Bgr10, ten(4, 1023)),
        ] {
            let mut frame = CpuFrame::default();
            let picture = Picture {
                width: 1,
                height: 1,
                stride: 4,
                layout,
                data: &data,
            };
            convert(&picture, &mut frame);
            assert_eq!(frame.bgra[..3], [1, 128, 255], "{layout:?}");
        }
    }
}
