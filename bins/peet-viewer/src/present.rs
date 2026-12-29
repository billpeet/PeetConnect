//! Putting decoded video on screen, beneath the GPUI window.
//!
//! GPUI leaves the video area of its window transparent, and a surface of our own sits below
//! it: a DirectComposition visual on Windows ([`windows`]), a Wayland subsurface on Linux
//! ([`linux`]). GPUI can still draw chrome over the video.
//!
//! Several sources (monitors, or one window) share the surface: each visible source has a tile,
//! and every present composites the latest picture of each.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use peet_proto::{MonitorInfo, Rect, SourceId, WindowInfo};

#[cfg(target_os = "linux")]
mod linux;
#[cfg(windows)]
mod windows;

#[cfg(target_os = "linux")]
pub use linux::{close_window, Decoder, NativeWindow, Presenter};
#[cfg(windows)]
pub use windows::{Decoder, NativeWindow, Presenter};

/// Where the video goes, in physical pixels relative to the window's client area. Written by
/// the UI thread on every layout, read by the presenter on every frame.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Placement {
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
    /// Physical pixels per logical unit of the window.
    pub scale: f32,
}

pub type SharedPlacement = Arc<Mutex<Placement>>;

/// A stream to show and where its picture sits in the host's virtual desktop.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct View {
    pub source: SourceId,
    pub bounds: Rect,
}

impl From<&MonitorInfo> for View {
    fn from(m: &MonitorInfo) -> Self {
        Self {
            source: SourceId::Monitor(m.id),
            bounds: m.bounds,
        }
    }
}

impl From<&WindowInfo> for View {
    fn from(w: &WindowInfo) -> Self {
        Self {
            source: SourceId::Window(w.id),
            bounds: w.bounds,
        }
    }
}

/// A rectangle by its edges, in physical pixels.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Edges {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
}

impl Edges {
    fn offset(self, x: i32, y: i32) -> Self {
        Self {
            left: self.left + x,
            top: self.top + y,
            right: self.right + x,
            bottom: self.bottom + y,
        }
    }
}

/// Where one source is drawn: `rect` in physical pixels relative to the window's client
/// area, `bounds` the source's rectangle in the host's virtual desktop. Published by the
/// presenter so the UI can map pointer positions and place the cursor.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Tile {
    pub source: SourceId,
    pub rect: Edges,
    pub bounds: Rect,
}

pub type SharedTiles = Arc<Mutex<Vec<Tile>>>;

/// The tiles of `visible`, placed at `rects` within a surface whose corner is at `offset`.
fn tiles(visible: &[View], rects: &HashMap<SourceId, Edges>, offset: (i32, i32)) -> Vec<Tile> {
    visible
        .iter()
        .filter_map(|v| {
            Some(Tile {
                source: v.source,
                rect: rects.get(&v.source)?.offset(offset.0, offset.1),
                bounds: v.bounds,
            })
        })
        .collect()
}

/// Lays the visible views out as they sit in the host's virtual desktop, scaled uniformly
/// to fit `out` and centred. With one view this is a plain letterbox.
fn layout(visible: &[View], out: (u32, u32)) -> HashMap<SourceId, Edges> {
    let mut rects = HashMap::new();
    if visible.is_empty() {
        return rects;
    }
    let min_x = visible.iter().map(|m| m.bounds.x).min().unwrap_or(0);
    let min_y = visible.iter().map(|m| m.bounds.y).min().unwrap_or(0);
    let max_x = visible
        .iter()
        .map(|m| i64::from(m.bounds.x) + i64::from(m.bounds.width))
        .max()
        .unwrap_or(1);
    let max_y = visible
        .iter()
        .map(|m| i64::from(m.bounds.y) + i64::from(m.bounds.height))
        .max()
        .unwrap_or(1);
    let bw = (max_x - i64::from(min_x)).max(1) as f64;
    let bh = (max_y - i64::from(min_y)).max(1) as f64;
    let (dw, dh) = (f64::from(out.0), f64::from(out.1));
    let scale = (dw / bw).min(dh / bh);
    let off_x = ((dw - bw * scale) / 2.0).round();
    let off_y = ((dh - bh * scale) / 2.0).round();
    for m in visible {
        let left = off_x + f64::from(m.bounds.x - min_x) * scale;
        let top = off_y + f64::from(m.bounds.y - min_y) * scale;
        let right = left + f64::from(m.bounds.width) * scale;
        let bottom = top + f64::from(m.bounds.height) * scale;
        rects.insert(
            m.source,
            Edges {
                left: left.round() as i32,
                top: top.round() as i32,
                right: right.round() as i32,
                bottom: bottom.round() as i32,
            },
        );
    }
    rects
}

#[cfg(test)]
mod tests {
    use super::*;
    use peet_proto::MonitorId;

    fn view(id: u32, x: i32, y: i32, width: u32, height: u32) -> View {
        View {
            source: SourceId::Monitor(MonitorId(id)),
            bounds: Rect {
                x,
                y,
                width,
                height,
            },
        }
    }

    #[test]
    fn one_view_is_letterboxed() {
        let views = [view(0, 1920, 0, 1920, 1080)];
        let rects = layout(&views, (1000, 1000));
        let edges = rects[&views[0].source];
        assert_eq!((edges.left, edges.right), (0, 1000));
        assert_eq!((edges.top, edges.bottom), (219, 782));
        let tiles = tiles(&views, &rects, (10, 40));
        assert_eq!((tiles[0].rect.left, tiles[0].rect.top), (10, 259));
    }

    #[test]
    fn monitors_sit_as_on_the_host() {
        let views = [view(0, 0, 0, 1920, 1080), view(1, -1280, 56, 1280, 1024)];
        let rects = layout(&views, (3200, 1080));
        let (a, b) = (rects[&views[0].source], rects[&views[1].source]);
        assert_eq!((a.left, a.top, a.right, a.bottom), (1280, 0, 3200, 1080));
        assert_eq!((b.left, b.top, b.right, b.bottom), (0, 56, 1280, 1080));
    }
}
