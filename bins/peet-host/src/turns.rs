//! Whose input goes next.
//!
//! Every session injects from a thread of its own, but they all share one keyboard focus.
//! Typing takes a while (Windows loses characters when they come too fast), so the next
//! session's keys could land in the middle of it: `peet type` followed at once by `peet key`
//! came out jumbled. So input is taken a turn at a time, in the order it arrived at the host.
//!
//! Plain pointer moves need no turn. They do not disturb typing, and someone watching keeps a
//! pointer that follows their hand while an agent types. But the pointer can then be elsewhere
//! by the time a click has its turn, so clicks bring it back first: see [`Pointer`].

use std::collections::BTreeSet;
use std::sync::{Condvar, Mutex};

use peet_proto::InputEvent;

/// The turns of the whole process: there is one desktop to type into.
pub static INPUT: Turns = Turns::new();

#[derive(Debug, Default)]
pub struct Turns {
    queue: Mutex<Queue>,
    changed: Condvar,
}

#[derive(Debug, Default)]
struct Queue {
    next: u64,
    /// Turns taken and not finished, the oldest first.
    open: BTreeSet<u64>,
}

impl Turns {
    pub const fn new() -> Self {
        Self {
            queue: Mutex::new(Queue {
                next: 0,
                open: BTreeSet::new(),
            }),
            changed: Condvar::new(),
        }
    }

    /// Joins the queue. The turn is over, or given up, when the result is dropped.
    pub fn take(&self) -> Turn<'_> {
        let mut queue = self.queue.lock().expect("turns poisoned");
        let number = queue.next;
        queue.next += 1;
        queue.open.insert(number);
        Turn {
            turns: self,
            number,
        }
    }
}

/// A place in the queue.
#[derive(Debug)]
pub struct Turn<'a> {
    turns: &'a Turns,
    number: u64,
}

impl Turn<'_> {
    /// Blocks until every earlier turn is over.
    pub fn wait(&self) {
        let queue = self.turns.queue.lock().expect("turns poisoned");
        let _queue = self
            .turns
            .changed
            .wait_while(queue, |q| q.open.first() != Some(&self.number))
            .expect("turns poisoned");
    }
}

impl Drop for Turn<'_> {
    fn drop(&mut self) {
        if let Ok(mut queue) = self.turns.queue.lock() {
            queue.open.remove(&self.number);
        }
        self.turns.changed.notify_all();
    }
}

/// Keeps other sessions from moving the pointer between a click's own move and the click.
static POINTER: Mutex<()> = Mutex::new(());

/// Where one input stream last put the pointer.
#[derive(Debug, Default)]
pub struct Pointer(Option<InputEvent>);

impl Pointer {
    /// Passes `event` to `inject`, for clicks and the wheel after a move to where this stream
    /// means them to go.
    pub fn inject<E>(
        &mut self,
        event: InputEvent,
        mut inject: impl FnMut(&InputEvent) -> Result<(), E>,
    ) -> Result<(), E> {
        match event {
            InputEvent::MouseMove { .. } => {
                let _alone = POINTER.lock().expect("pointer poisoned");
                inject(self.0.insert(event))
            }
            InputEvent::MouseButton { .. } | InputEvent::MouseWheel { .. } => {
                let _alone = POINTER.lock().expect("pointer poisoned");
                if let Some(back) = &self.0 {
                    inject(back)?;
                }
                inject(&event)
            }
            InputEvent::Key { .. } | InputEvent::Text { .. } => inject(&event),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use peet_proto::MouseButton;
    use std::sync::Arc;
    use std::time::Duration;

    #[test]
    fn turns_come_in_the_order_they_were_taken() {
        let turns = Turns::new();
        let typed = Mutex::new(Vec::new());
        std::thread::scope(|scope| {
            let mut all: Vec<_> = (0..8).map(|i| (i, turns.take())).collect();
            // Start the last first, so that only the queue can put them right.
            while let Some((i, turn)) = all.pop() {
                let typed = &typed;
                scope.spawn(move || {
                    turn.wait();
                    for _ in 0..3 {
                        typed.lock().unwrap().push(i);
                        std::thread::sleep(Duration::from_millis(1));
                    }
                });
            }
        });
        let wanted: Vec<i32> = (0..8).flat_map(|i| [i; 3]).collect();
        assert_eq!(typed.into_inner().unwrap(), wanted);
    }

    #[test]
    fn a_click_lands_where_its_own_stream_pointed() {
        let (mut agent, mut person) = (Pointer::default(), Pointer::default());
        let (mut at, mut clicked) = (0, Vec::new());
        let mut desktop = |event: &InputEvent| {
            match event {
                InputEvent::MouseMove { x, .. } => at = *x,
                _ => clicked.push(at),
            }
            Ok::<(), ()>(())
        };
        let click = InputEvent::MouseButton {
            button: MouseButton::Left,
            pressed: true,
        };
        // Without a position of its own a click goes where the pointer is.
        person
            .inject(InputEvent::MouseMove { x: 5, y: 0 }, &mut desktop)
            .unwrap();
        agent.inject(click.clone(), &mut desktop).unwrap();
        agent
            .inject(InputEvent::MouseMove { x: 100, y: 0 }, &mut desktop)
            .unwrap();
        // While the agent's click waits for its turn, somebody moves the mouse.
        person
            .inject(InputEvent::MouseMove { x: 777, y: 0 }, &mut desktop)
            .unwrap();
        agent.inject(click, &mut desktop).unwrap();
        assert_eq!(clicked, [5, 100]);
    }

    #[test]
    fn a_turn_given_up_holds_nobody_back() {
        let turns = Arc::new(Turns::new());
        let first = turns.take();
        let second = turns.take();
        let third = turns.take();
        drop(second);
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::scope(|scope| {
            scope.spawn(move || {
                third.wait();
                tx.send(()).unwrap();
            });
            assert!(rx.recv_timeout(Duration::from_millis(50)).is_err());
            drop(first);
            rx.recv_timeout(Duration::from_secs(5)).unwrap();
        });
    }
}
