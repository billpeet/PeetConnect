//! Mapping between the compositor's logical coordinates and the pixel coordinates viewers use.
//!
//! Wayland places outputs in logical units and each has its own (possibly fractional) scale.
//! The wire protocol has one virtual desktop in pixels, where a monitor's rectangle is as big
//! as its picture, so that a position in a screenshot is a position to click. With one scale
//! everywhere that is just multiplication. With several, multiplying every origin by the
//! largest scale keeps rectangles from overlapping: an output is at most that much bigger in
//! pixels than in logical units. It can leave gaps beside the outputs with smaller scales.

use peet_proto::Rect;

/// One enabled output.
#[derive(Debug, Clone, PartialEq)]
pub struct Output {
    /// Connector name, e.g. `DP-3`.
    pub name: String,
    /// Maker and model.
    pub description: String,
    /// Position and size in the compositor's logical space.
    pub logical: Rect,
    /// Size of the picture in pixels, after rotation.
    pub pixels: (u32, u32),
    /// Position and size in the virtual desktop viewers see, in pixels. Set by [`place`].
    pub bounds: Rect,
    /// `wl_output.transform`: 0 to 3 are quarter turns, 4 to 7 the same flipped.
    pub transform: u32,
    pub primary: bool,
}

impl Output {
    /// Pixels per logical unit.
    pub fn scale(&self) -> f64 {
        f64::from(self.pixels.0) / f64::from(self.logical.width.max(1))
    }
}

/// Fills in every output's `bounds`.
pub fn place(outputs: &mut [Output]) {
    let scale = outputs.iter().map(Output::scale).fold(0.0, f64::max);
    for o in outputs {
        o.bounds = Rect {
            x: (f64::from(o.logical.x) * scale).round() as i32,
            y: (f64::from(o.logical.y) * scale).round() as i32,
            width: o.pixels.0,
            height: o.pixels.1,
        };
    }
}

/// The scale of the output at a virtual desktop pixel.
pub fn scale_at(outputs: &[Output], x: i32, y: i32) -> f64 {
    nearest(outputs, |o| o.bounds, f64::from(x), f64::from(y)).map_or(1.0, Output::scale)
}

/// The logical rectangle around every output.
pub fn extent(outputs: &[Output]) -> Rect {
    let edges = |start: fn(&Rect) -> i32, size: fn(&Rect) -> u32| {
        let rects = || outputs.iter().map(|o| &o.logical);
        let low = rects().map(start).min().unwrap_or(0);
        let high = rects().map(|r| start(r).saturating_add_unsigned(size(r)));
        (
            low,
            high.max()
                .unwrap_or(0)
                .saturating_sub(low)
                .max(0)
                .cast_unsigned(),
        )
    };
    let (x, width) = edges(|r| r.x, |r| r.width);
    let (y, height) = edges(|r| r.y, |r| r.height);
    Rect {
        x,
        y,
        width,
        height,
    }
}

/// Distance from a point to a rectangle, zero inside.
fn distance(r: Rect, x: f64, y: f64) -> f64 {
    let (left, top) = (f64::from(r.x), f64::from(r.y));
    let (right, bottom) = (left + f64::from(r.width), top + f64::from(r.height));
    let dx = (left - x).max(0.0).max(x - right);
    let dy = (top - y).max(0.0).max(y - bottom);
    dx.hypot(dy)
}

fn nearest(outputs: &[Output], rect: impl Fn(&Output) -> Rect, x: f64, y: f64) -> Option<&Output> {
    // Rectangles share edges, and a point on an edge belongs to the one it starts.
    let inside = |r: Rect| {
        x >= f64::from(r.x)
            && y >= f64::from(r.y)
            && x < f64::from(r.x) + f64::from(r.width)
            && y < f64::from(r.y) + f64::from(r.height)
    };
    outputs.iter().find(|o| inside(rect(o))).or_else(|| {
        outputs
            .iter()
            .min_by(|a, b| distance(rect(a), x, y).total_cmp(&distance(rect(b), x, y)))
    })
}

/// A virtual desktop pixel to the logical position of its centre, clamped to the nearest output.
pub fn to_logical(outputs: &[Output], x: i32, y: i32) -> Option<(f64, f64)> {
    let o = nearest(outputs, |o| o.bounds, f64::from(x), f64::from(y))?;
    let along = |v: i32, start: i32, pixels: u32, logical: u32| {
        let offset = (f64::from(v) - f64::from(start)).clamp(0.0, f64::from(pixels.max(1) - 1));
        (offset + 0.5) * f64::from(logical) / f64::from(pixels.max(1))
    };
    Some((
        f64::from(o.logical.x) + along(x, o.bounds.x, o.bounds.width, o.logical.width),
        f64::from(o.logical.y) + along(y, o.bounds.y, o.bounds.height, o.logical.height),
    ))
}

/// A logical rectangle (a window) to virtual desktop pixels, at the scale of the output under
/// its centre.
pub fn to_pixels(outputs: &[Output], r: Rect) -> Rect {
    let cx = f64::from(r.x) + f64::from(r.width) / 2.0;
    let cy = f64::from(r.y) + f64::from(r.height) / 2.0;
    let Some(o) = nearest(outputs, |o| o.logical, cx, cy) else {
        return r;
    };
    let scale = o.scale();
    Rect {
        x: o.bounds.x + (f64::from(r.x - o.logical.x) * scale).round() as i32,
        y: o.bounds.y + (f64::from(r.y - o.logical.y) * scale).round() as i32,
        width: (f64::from(r.width) * scale).round() as u32,
        height: (f64::from(r.height) * scale).round() as u32,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn output(name: &str, logical: (i32, i32, u32, u32), pixels: (u32, u32)) -> Output {
        Output {
            name: name.into(),
            description: String::new(),
            logical: Rect {
                x: logical.0,
                y: logical.1,
                width: logical.2,
                height: logical.3,
            },
            pixels,
            bounds: Rect {
                x: 0,
                y: 0,
                width: 0,
                height: 0,
            },
            transform: 0,
            primary: false,
        }
    }

    #[test]
    fn unscaled_outputs_map_one_to_one() {
        let mut o = [
            output("a", (0, 0, 1920, 1080), (1920, 1080)),
            output("b", (1920, 0, 1920, 1080), (1920, 1080)),
        ];
        place(&mut o);
        assert_eq!((o[1].bounds.x, o[1].bounds.y), (1920, 0));
        assert_eq!(to_logical(&o, 1919, 0), Some((1919.5, 0.5)));
        assert_eq!(to_logical(&o, 1920, 10), Some((1920.5, 10.5)));
        // Off every output: clamped to the nearest one's edge.
        assert_eq!(to_logical(&o, 9000, -5), Some((3839.5, 0.5)));
    }

    #[test]
    fn the_extent_covers_every_output() {
        let o = [
            output("a", (0, 0, 1920, 1080), (1920, 1080)),
            output("b", (-1440, 200, 1440, 900), (1920, 1200)),
        ];
        let r = extent(&o);
        assert_eq!((r.x, r.y, r.width, r.height), (-1440, 0, 3360, 1100));
        assert_eq!(extent(&[]).width, 0);
    }

    #[test]
    fn mixed_scales_never_overlap_and_round_trip() {
        // A 4K panel at 150 % left of a 1080p one at 100 %.
        let mut o = [
            output("a", (0, 0, 2560, 1440), (3840, 2160)),
            output("b", (2560, 0, 1920, 1080), (1920, 1080)),
        ];
        place(&mut o);
        assert_eq!(o[0].bounds.width, 3840);
        assert_eq!(o[1].bounds.x, 3840);
        let (x, y) = to_logical(&o, 1920, 1080).unwrap();
        assert!((x - 1280.33).abs() < 0.01 && (y - 720.33).abs() < 0.01);
        // A window on the second output keeps that output's scale.
        let window = Rect {
            x: 2660,
            y: 50,
            width: 800,
            height: 600,
        };
        assert_eq!(
            to_pixels(&o, window),
            Rect {
                x: 3940,
                y: 50,
                width: 800,
                height: 600
            }
        );
    }
}
