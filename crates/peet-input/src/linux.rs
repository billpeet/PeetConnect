//! Injection through KWin's fake input protocol, or Hyprland's virtual pointer and keyboard.

use std::collections::BTreeSet;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use peet_proto::{InputEvent, MouseButton};
use peet_wayland::{Desktop, FakeInput};

use crate::InputError;

/// Wheel distance of one notch: in our protocol, and in the compositor's units.
const PROTOCOL_NOTCH: f64 = 120.0;
const WAYLAND_NOTCH: f64 = 15.0;

/// How long applications get to follow a new keymap. X11 ones hear of it from Xwayland, and look
/// it up after the first key has already arrived.
const KEYMAP_SETTLES: Duration = Duration::from_millis(30);

/// Injectors that have a device, and so perhaps something pressed.
static HOLDING: AtomicUsize = AtomicUsize::new(0);

/// Waits until every injector has let go of what it held, for a process about to end: a key that
/// is down then may stay down. Hyprland does not release those of a program that went away.
pub fn wait_until_released(patience: Duration) {
    let deadline = Instant::now() + patience;
    while HOLDING.load(Ordering::Acquire) > 0 && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// Holds one virtual input device, and lets go of whatever is still pressed when dropped: a
/// viewer that vanishes mid-drag must not leave the desktop with a button stuck down.
#[derive(Debug, Default)]
pub struct LinuxInjector {
    device: Option<FakeInput>,
    keys: BTreeSet<u32>,
    buttons: BTreeSet<u32>,
}

impl LinuxInjector {
    pub fn inject(&mut self, event: &InputEvent, stop: &AtomicBool) -> Result<(), InputError> {
        match self.apply(event, stop) {
            // The compositor restarted. Nothing is pressed on the new one.
            Err(InputError::Compositor(peet_wayland::Error::Lost(_))) => {
                self.unplug();
                self.keys.clear();
                self.buttons.clear();
                self.apply(event, stop)
            }
            done => done,
        }
    }

    fn unplug(&mut self) {
        if self.device.take().is_some() {
            HOLDING.fetch_sub(1, Ordering::AcqRel);
        }
    }

    fn apply(&mut self, event: &InputEvent, stop: &AtomicBool) -> Result<(), InputError> {
        let device = match &mut self.device {
            Some(device) => device,
            empty => {
                let device = Desktop::get()?.fake_input()?;
                HOLDING.fetch_add(1, Ordering::AcqRel);
                empty.insert(device)
            }
        };
        match event {
            InputEvent::MouseMove { x, y } => device.move_to(*x, *y)?,
            InputEvent::MouseButton { button, pressed } => {
                let code = button_code(*button);
                if note(&mut self.buttons, code, *pressed) {
                    device.button(code, *pressed)?;
                }
            }
            InputEvent::MouseWheel { delta_x, delta_y } => {
                let notches = |delta: i32| f64::from(delta) / PROTOCOL_NOTCH * WAYLAND_NOTCH;
                // Positive is up in the protocol, down in Wayland.
                if *delta_y != 0 {
                    device.scroll(false, -notches(*delta_y))?;
                }
                if *delta_x != 0 {
                    device.scroll(true, notches(*delta_x))?;
                }
            }
            InputEvent::Key {
                scancode,
                extended,
                pressed,
            } => {
                let Some(code) = key_code(*scancode, *extended) else {
                    tracing::debug!(scancode, extended, "no such key here");
                    return Ok(());
                };
                // Applications repeat held keys by themselves, so repeats from the viewer
                // stop here.
                if note(&mut self.keys, code, *pressed) {
                    if device.prepare_keys()? {
                        std::thread::sleep(KEYMAP_SETTLES);
                    }
                    device.key(code, *pressed)?;
                }
            }
            InputEvent::Text { text } => {
                if !device.has_keysym() {
                    return Err(InputError::NoText);
                }
                let keysyms: Vec<u32> = text.chars().filter_map(keysym).collect();
                for keysyms in keysyms.chunks(FakeInput::KEYSYMS_AT_ONCE) {
                    if stop.load(Ordering::Relaxed) {
                        break;
                    }
                    if device.prepare_keysyms(keysyms)? {
                        std::thread::sleep(KEYMAP_SETTLES);
                    }
                    for keysym in keysyms {
                        if stop.load(Ordering::Relaxed) {
                            break;
                        }
                        device.keysym(*keysym, true)?;
                        device.keysym(*keysym, false)?;
                        // On KWin characters outside the keyboard layout each switch the keymap;
                        // give applications time to follow.
                        std::thread::sleep(Duration::from_millis(5));
                    }
                }
            }
        }
        Ok(())
    }
}

impl Drop for LinuxInjector {
    fn drop(&mut self) {
        if let Some(device) = &mut self.device {
            for key in &self.keys {
                let _ = device.key(*key, false);
            }
            for button in &self.buttons {
                let _ = device.button(*button, false);
            }
        }
        self.unplug();
    }
}

/// Tracks what is held. False when the event changes nothing.
fn note(held: &mut BTreeSet<u32>, code: u32, pressed: bool) -> bool {
    if pressed {
        held.insert(code)
    } else {
        held.remove(&code)
    }
}

/// Evdev codes from `linux/input-event-codes.h`.
fn button_code(button: MouseButton) -> u32 {
    match button {
        MouseButton::Left => 0x110,
        MouseButton::Right => 0x111,
        MouseButton::Middle => 0x112,
        MouseButton::Back => 0x113,
        MouseButton::Forward => 0x114,
    }
}

/// The evdev code of a set 1 scancode, which is what the protocol carries.
fn key_code(scancode: u16, extended: bool) -> Option<u32> {
    if !extended {
        return match scancode {
            // Evdev numbered its first keys after set 1.
            0x01..=0x53 | 0x56..=0x58 => Some(scancode.into()),
            0x64..=0x6E => Some(u32::from(scancode) - 0x64 + 183), // F13 to F23
            0x70 => Some(93),                                      // Katakana/Hiragana
            0x73 => Some(89),                                      // Ro
            0x76 => Some(194),                                     // F24
            0x79 => Some(92),                                      // Henkan
            0x7B => Some(94),                                      // Muhenkan
            0x7D => Some(124),                                     // Yen
            _ => None,
        };
    }
    Some(match scancode {
        0x10 => 165, // previous track
        0x19 => 163, // next track
        0x1C => 96,  // keypad Enter
        0x1D => 97,  // right Ctrl
        0x20 => 113, // mute
        0x21 => 140, // calculator
        0x22 => 164, // play/pause
        0x24 => 166, // stop
        0x2E => 114, // volume down
        0x30 => 115, // volume up
        0x32 => 172, // browser home
        0x35 => 98,  // keypad /
        0x37 => 99,  // Print Screen
        0x38 => 100, // right Alt
        0x45 => 69,  // Num Lock, which Windows reports as extended
        0x46 => 119, // Break (Ctrl+Pause)
        0x47 => 102, // Home
        0x48 => 103, // Up
        0x49 => 104, // Page Up
        0x4B => 105, // Left
        0x4D => 106, // Right
        0x4F => 107, // End
        0x50 => 108, // Down
        0x51 => 109, // Page Down
        0x52 => 110, // Insert
        0x53 => 111, // Delete
        0x5B => 125, // left Super
        0x5C => 126, // right Super
        0x5D => 127, // Menu
        0x65 => 217, // search
        0x6A => 158, // browser back
        0x69 => 159, // browser forward
        0x67 => 173, // browser refresh
        0x6C => 155, // mail
        _ => return None,
    })
}

/// The X keysym that types `c`. `None` for characters that are not typed.
fn keysym(c: char) -> Option<u32> {
    Some(match c {
        '\n' => 0xff0d,
        '\t' => 0xff09,
        '\u{8}' => 0xff08,
        c if c.is_control() => return None,
        // Latin-1 keysyms are the characters themselves; others are offset.
        c if u32::from(c) < 0x100 => c.into(),
        c => 0x0100_0000 + u32::from(c),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::keys;

    fn named(name: &str) -> Option<u32> {
        let key = keys::lookup(name).unwrap();
        key_code(key.scancode, key.extended)
    }

    #[test]
    fn named_keys_have_codes() {
        for (name, code) in [
            ("esc", 1),
            ("a", 30),
            ("enter", 28),
            ("lctrl", 29),
            ("rctrl", 97),
            ("altgr", 100),
            ("f10", 68),
            ("f11", 87),
            ("f12", 88),
            ("up", 103),
            ("delete", 111),
            ("win", 125),
            ("menu", 127),
        ] {
            assert_eq!(named(name), Some(code), "{name}");
        }
    }

    #[test]
    fn text_becomes_keysyms() {
        assert_eq!(keysym('a'), Some(0x61));
        assert_eq!(keysym('é'), Some(0xe9));
        assert_eq!(keysym('€'), Some(0x0100_20ac));
        assert_eq!(keysym('\n'), Some(0xff0d));
        assert_eq!(keysym('\r'), None);
        assert_eq!(keysym('😀'), Some(0x0101_f600));
    }

    #[test]
    fn repeats_and_strays_change_nothing() {
        let mut held = BTreeSet::new();
        assert!(!note(&mut held, 30, false));
        assert!(note(&mut held, 30, true));
        assert!(!note(&mut held, 30, true));
        assert!(note(&mut held, 30, false));
        assert!(held.is_empty());
    }
}
