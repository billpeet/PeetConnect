//! Follows the monitor layout during a session: resolution, scale, position, and monitors
//! that come and go.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use peet_capture::platform::enumerate_monitors;
use peet_capture::MonitorDesc;
use peet_proto::MonitorId;
use tokio::sync::mpsc;

const POLL: Duration = Duration::from_millis(250);

/// How long a new layout must hold. A change arrives in pieces.
const SETTLE: Duration = Duration::from_millis(400);

/// How long a monitor must be gone. Displays waking from sleep drop out for a few seconds, and
/// the viewer should not jump to another one for that.
const GONE: Duration = Duration::from_secs(5);

/// Reports layouts that differ from `known` until told to stop. After a time without any
/// monitors it reports the layout even if it is the same: streams may have given up meanwhile.
pub fn watch(known: Vec<MonitorDesc>, tx: &mpsc::Sender<Vec<MonitorDesc>>, stop: &AtomicBool) {
    let mut watcher = Watcher::new(known);
    while !stop.load(Ordering::Relaxed) {
        std::thread::sleep(POLL);
        let seen = match enumerate_monitors() {
            Ok(seen) => seen,
            Err(err) => {
                tracing::debug!(%err, "could not list the monitors");
                Vec::new()
            }
        };
        if let Some(layout) = watcher.observe(seen, Instant::now()) {
            if tx.blocking_send(layout).is_err() {
                break;
            }
        }
    }
}

struct Watcher {
    reported: Vec<MonitorDesc>,
    /// A different layout, and when it was first seen.
    candidate: Option<(Vec<MonitorDesc>, Instant)>,
    /// There were no monitors since the last report.
    blank: bool,
    /// The ID each monitor had first. The system numbers monitors by their place in a list, so
    /// one that is unplugged would pass its number on to another.
    ids: HashMap<String, MonitorId>,
}

impl Watcher {
    fn new(known: Vec<MonitorDesc>) -> Self {
        Self {
            ids: known.iter().map(|m| (m.name.clone(), m.id)).collect(),
            reported: known,
            candidate: None,
            blank: false,
        }
    }

    /// Takes the current layout, and returns it once it is new, or back, and has settled.
    fn observe(&mut self, mut seen: Vec<MonitorDesc>, now: Instant) -> Option<Vec<MonitorDesc>> {
        self.number(&mut seen);
        // No monitors at all is a moment between two layouts, or all of them asleep.
        self.blank |= seen.is_empty();
        if seen.is_empty() || (seen == self.reported && !self.blank) {
            self.candidate = None;
            return None;
        }
        let since = match &self.candidate {
            Some((layout, since)) if *layout == seen => *since,
            _ => {
                self.candidate = Some((seen, now));
                return None;
            }
        };
        let lost = self
            .reported
            .iter()
            .any(|old| seen.iter().all(|m| m.id != old.id));
        if now.duration_since(since) < if lost { GONE } else { SETTLE } {
            return None;
        }
        self.candidate = None;
        self.blank = false;
        self.reported.clone_from(&seen);
        Some(seen)
    }

    fn number(&mut self, monitors: &mut [MonitorDesc]) {
        for monitor in monitors {
            if let Some(id) = self.ids.get(&monitor.name) {
                monitor.id = *id;
                continue;
            }
            if self.ids.values().any(|id| *id == monitor.id) {
                let last = self.ids.values().map(|id| id.0).max().unwrap_or(0);
                monitor.id = MonitorId(last + 1);
            }
            self.ids.insert(monitor.name.clone(), monitor.id);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use peet_capture::Rotation;
    use peet_proto::Rect;

    fn monitor(index: u32, name: &str, x: i32, width: u32) -> MonitorDesc {
        MonitorDesc {
            id: MonitorId(index),
            name: name.into(),
            bounds: Rect {
                x,
                y: 0,
                width,
                height: 1080,
            },
            scale_percent: 100,
            primary: index == 0,
            rotation: Rotation::Identity,
            adapter_name: String::new(),
            adapter_index: 0,
            output_index: index,
        }
    }

    fn ids(monitors: &[MonitorDesc]) -> Vec<(&str, u32)> {
        monitors.iter().map(|m| (m.name.as_str(), m.id.0)).collect()
    }

    #[test]
    fn a_new_resolution_is_reported_once_it_holds() {
        let start = Instant::now();
        let mut watcher = Watcher::new(vec![monitor(0, "A", 0, 1920)]);
        let halfway = vec![monitor(0, "A", 0, 1600)];
        let new = vec![monitor(0, "A", 0, 1280)];
        assert_eq!(watcher.observe(halfway, start), None);
        let later = start + SETTLE;
        assert_eq!(watcher.observe(new.clone(), later), None);
        assert_eq!(watcher.observe(new.clone(), later + SETTLE / 2), None);
        let report = watcher.observe(new.clone(), later + SETTLE);
        assert_eq!(report.as_ref(), Some(&new));
        assert_eq!(watcher.observe(new, later + SETTLE * 3), None);
    }

    #[test]
    fn a_monitor_that_drops_out_for_a_moment_is_not_missed() {
        let start = Instant::now();
        let both = vec![monitor(0, "A", 0, 1920), monitor(1, "B", 1920, 1920)];
        let mut watcher = Watcher::new(both.clone());
        let one = vec![monitor(0, "B", 0, 1920)];
        assert_eq!(watcher.observe(one.clone(), start), None);
        assert_eq!(watcher.observe(one, start + GONE / 2), None);
        assert_eq!(watcher.observe(Vec::new(), start + GONE), None);
        assert_eq!(watcher.observe(both, start + GONE * 2), None);
    }

    #[test]
    fn the_same_monitors_are_reported_when_all_were_gone() {
        let start = Instant::now();
        let one = vec![monitor(0, "A", 0, 1920)];
        let mut watcher = Watcher::new(one.clone());
        assert_eq!(watcher.observe(Vec::new(), start), None);
        let back = start + GONE * 4;
        assert_eq!(watcher.observe(one.clone(), back), None);
        let report = watcher.observe(one.clone(), back + SETTLE);
        assert_eq!(report.as_ref(), Some(&one));
        assert_eq!(watcher.observe(one, back + SETTLE * 3), None);
    }

    #[test]
    fn monitors_keep_their_ids() {
        let start = Instant::now();
        let mut watcher = Watcher::new(vec![monitor(0, "A", 0, 1920), monitor(1, "B", 1920, 1920)]);
        // A is unplugged, so B becomes the first in the list.
        let one = vec![monitor(0, "B", 0, 1920)];
        assert_eq!(watcher.observe(one.clone(), start), None);
        let report = watcher.observe(one, start + GONE).unwrap();
        assert_eq!(ids(&report), [("B", 1)]);
        // C takes A's place, then A returns.
        let two = vec![monitor(0, "C", 0, 1920), monitor(1, "B", 1920, 1920)];
        assert_eq!(watcher.observe(two.clone(), start), None);
        let report = watcher.observe(two, start + SETTLE).unwrap();
        assert_eq!(ids(&report), [("C", 2), ("B", 1)]);
        let three = vec![
            monitor(0, "A", 0, 1920),
            monitor(1, "C", 1920, 1920),
            monitor(2, "B", 3840, 1920),
        ];
        assert_eq!(watcher.observe(three.clone(), start), None);
        let report = watcher.observe(three, start + SETTLE).unwrap();
        assert_eq!(ids(&report), [("A", 0), ("C", 2), ("B", 1)]);
    }
}
