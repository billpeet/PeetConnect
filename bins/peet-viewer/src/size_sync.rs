//! Keeping the viewer and a shown host window the same size.
//!
//! The host's window resizing (or being picked) resizes the viewer to show it 1:1; the user
//! resizing the viewer resizes the host window once the drag settles. Changes the viewer makes
//! itself are never sent back, so the two cannot chase each other.

use std::time::{Duration, Instant};

use peet_proto::WindowId;

type Size = (u32, u32);

/// A viewer resize by the user is sent to the host once it has held this long.
const SETTLE: Duration = Duration::from_millis(400);
/// Video-area changes this soon after the viewer resized itself are its own doing.
const SELF_RESIZE_GRACE: Duration = Duration::from_millis(700);
/// How long the host gets to resize its window when asked. Until then its window's size is old
/// news. A window that will not take the size (it has a minimum, or is fixed) keeps its own, and
/// the viewer goes back to that.
const HOST_ANSWERS: Duration = Duration::from_millis(1500);

/// What to do next.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Step {
    Nothing,
    /// Ask the host to give its window this size.
    ResizeHost(Size),
    /// Give the viewer's video area this size.
    ResizeViewer(Size),
}

/// All sizes are in physical pixels.
#[derive(Debug, Default)]
pub struct SizeSync {
    /// Video area as last seen.
    last_area: Size,
    /// When the user last changed the video area, until that is sent.
    changed_at: Option<Instant>,
    /// Until then, video-area changes come from the viewer's own resize.
    self_resize_until: Option<Instant>,
    /// The window and remote size the two were last matched at.
    fitted: Option<(WindowId, Size)>,
    /// The size the host was asked for, and when, until it answers.
    asked: Option<(Size, Instant)>,
}

impl SizeSync {
    /// Not matching now. The next [`step`](Self::step) starts from the sizes it finds.
    pub fn pause(&mut self) {
        self.fitted = None;
        self.changed_at = None;
        self.asked = None;
    }

    /// Call on every frame while `window` is shown, with the video area and the window's size.
    pub fn step(&mut self, now: Instant, area: Size, window: WindowId, remote: Size) -> Step {
        if self.fitted.is_none_or(|(id, _)| id != window) {
            // Newly shown window (or matching just switched on): the viewer's current size is
            // where we start, not a resize to pass on.
            self.pause();
            self.last_area = area;
        }
        if area != self.last_area {
            self.last_area = area;
            if self.self_resize_until.is_none_or(|t| now >= t) {
                self.changed_at = Some(now);
            }
        }
        if let Some(changed) = self.changed_at {
            if now.duration_since(changed) < SETTLE {
                return Step::Nothing;
            }
            self.changed_at = None;
            self.asked = None;
            self.fitted = Some((window, area));
            if near(area, remote) {
                return Step::Nothing;
            }
            self.asked = Some((area, now));
            return Step::ResizeHost(area);
        }
        if let Some((size, at)) = self.asked {
            if !near(size, remote) && now.duration_since(at) < HOST_ANSWERS {
                return Step::Nothing;
            }
            self.asked = None;
        }
        if self.fitted == Some((window, remote)) {
            return Step::Nothing;
        }
        self.fitted = Some((window, remote));
        if near(area, remote) {
            return Step::Nothing;
        }
        self.self_resize_until = Some(now + SELF_RESIZE_GRACE);
        Step::ResizeViewer(remote)
    }
}

/// Sizes within a couple of pixels count as equal (DPI rounding).
fn near(a: Size, b: Size) -> bool {
    a.0.abs_diff(b.0) <= 2 && a.1.abs_diff(b.1) <= 2
}

#[cfg(test)]
mod tests {
    use super::*;

    const WINDOW: WindowId = WindowId(1);
    const OLD: Size = (800, 600);
    const NEW: Size = (1000, 700);

    fn after(start: Instant, ms: u64) -> Instant {
        start + Duration::from_millis(ms)
    }

    /// Matched at `OLD`; then the user drags the viewer to `NEW`, which is sent at 500 ms.
    fn resized() -> (SizeSync, Instant) {
        let (mut sync, t) = (SizeSync::default(), Instant::now());
        assert_eq!(sync.step(t, OLD, WINDOW, OLD), Step::Nothing);
        assert_eq!(sync.step(after(t, 100), NEW, WINDOW, OLD), Step::Nothing);
        assert_eq!(sync.step(after(t, 400), NEW, WINDOW, OLD), Step::Nothing);
        let sent = after(t, 500);
        assert_eq!(sync.step(sent, NEW, WINDOW, OLD), Step::ResizeHost(NEW));
        (sync, sent)
    }

    #[test]
    fn a_picked_window_sizes_the_viewer() {
        let (mut sync, t) = (SizeSync::default(), Instant::now());
        assert_eq!(sync.step(t, NEW, WINDOW, OLD), Step::ResizeViewer(OLD));
        // The viewer's own resize is not sent back.
        assert_eq!(sync.step(after(t, 50), OLD, WINDOW, OLD), Step::Nothing);
        assert_eq!(sync.step(after(t, 900), OLD, WINDOW, OLD), Step::Nothing);
        // Another window starts over.
        let other = WindowId(2);
        assert_eq!(
            sync.step(after(t, 1000), OLD, other, NEW),
            Step::ResizeViewer(NEW)
        );
    }

    #[test]
    fn a_resize_by_the_user_holds_while_the_host_catches_up() {
        let (mut sync, sent) = resized();
        // The host's window still has its old size for a while.
        assert_eq!(sync.step(after(sent, 16), NEW, WINDOW, OLD), Step::Nothing);
        assert_eq!(sync.step(after(sent, 900), NEW, WINDOW, OLD), Step::Nothing);
        assert_eq!(sync.step(after(sent, 916), NEW, WINDOW, NEW), Step::Nothing);
        assert_eq!(
            sync.step(after(sent, 5000), NEW, WINDOW, NEW),
            Step::Nothing
        );
    }

    #[test]
    fn sizes_on_the_way_are_ignored() {
        let (mut sync, sent) = resized();
        let between = (900, 650);
        assert_eq!(
            sync.step(after(sent, 100), NEW, WINDOW, between),
            Step::Nothing
        );
        // Close enough: the host rounds for its own scale.
        let rounded = (999, 701);
        assert_eq!(
            sync.step(after(sent, 200), NEW, WINDOW, rounded),
            Step::Nothing
        );
        assert_eq!(
            sync.step(after(sent, 5000), NEW, WINDOW, rounded),
            Step::Nothing
        );
    }

    #[test]
    fn a_window_that_keeps_its_size_wins() {
        for kept in [OLD, (900, 700)] {
            let (mut sync, sent) = resized();
            assert_eq!(
                sync.step(after(sent, 1400), NEW, WINDOW, kept),
                Step::Nothing
            );
            assert_eq!(
                sync.step(after(sent, 1500), NEW, WINDOW, kept),
                Step::ResizeViewer(kept)
            );
            assert_eq!(
                sync.step(after(sent, 1550), kept, WINDOW, kept),
                Step::Nothing
            );
        }
    }

    #[test]
    fn a_second_drag_replaces_the_first() {
        let (mut sync, sent) = resized();
        let newer = (1200, 800);
        assert_eq!(
            sync.step(after(sent, 100), newer, WINDOW, OLD),
            Step::Nothing
        );
        assert_eq!(
            sync.step(after(sent, 500), newer, WINDOW, OLD),
            Step::ResizeHost(newer)
        );
        // The answer to the first drag comes late.
        assert_eq!(
            sync.step(after(sent, 600), newer, WINDOW, NEW),
            Step::Nothing
        );
        assert_eq!(
            sync.step(after(sent, 700), newer, WINDOW, newer),
            Step::Nothing
        );
    }

    #[test]
    fn the_host_resizing_its_window_resizes_the_viewer() {
        let (mut sync, sent) = resized();
        assert_eq!(sync.step(after(sent, 100), NEW, WINDOW, NEW), Step::Nothing);
        assert_eq!(
            sync.step(after(sent, 200), NEW, WINDOW, OLD),
            Step::ResizeViewer(OLD)
        );
    }

    #[test]
    fn pausing_forgets_a_resize() {
        let (mut sync, sent) = resized();
        sync.pause();
        assert_eq!(
            sync.step(after(sent, 100), NEW, WINDOW, OLD),
            Step::ResizeViewer(OLD)
        );
    }
}
