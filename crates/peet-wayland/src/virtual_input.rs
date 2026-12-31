//! A pointer and keyboards of our own, through `zwlr_virtual_pointer_v1` and
//! `zwp_virtual_keyboard_v1`.
//!
//! A virtual keyboard brings its own keymap, and has to say itself which modifiers its keys
//! hold. There are two: one with the computer's layout, whose keys mean what the same keys on
//! the real keyboard mean, and one for typing text, whose keymap has ASCII and whatever other
//! characters are needed.
//!
//! Every program is sent the keymap of the keyboard in use, focused or not. That is why ASCII is
//! always in it: what it holds would otherwise tell them which characters a password has. Other
//! characters do show up there while they are typed.

use std::fmt::Write as _;
use std::io::Write as _;
use std::os::fd::{AsFd, OwnedFd};
use std::os::unix::fs::FileExt;
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use wayland_client::protocol::wl_pointer::{Axis, AxisSource, ButtonState};
use wayland_protocols_misc::zwp_virtual_keyboard_v1::client::zwp_virtual_keyboard_v1::ZwpVirtualKeyboardV1;
use wayland_protocols_wlr::virtual_pointer::v1::client::zwlr_virtual_pointer_v1::ZwlrVirtualPointerV1;
use xkbcommon::xkb;

use crate::desktop::Error;
use crate::hyprland::KeyboardState;
use crate::layout::{self, Output};

/// Positions are sent as fractions of the desktop with this many steps to a logical unit.
const STEPS: f64 = 256.0;
/// Wheel distance of one notch.
const NOTCH: f64 = 15.0;
/// XKB numbers keys 8 higher than evdev.
const XKB_OFFSET: u32 = 8;
/// `wl_keyboard.keymap_format.xkb_v1`.
const XKB_V1: u32 = 1;
/// Marks the text keyboard's keymaps, so that they are never taken for the computer's layout.
const OURS: &str = "peetconnect_text";

/// Evdev codes that type a character on every keyboard. Programs that look at the code rather
/// than at what it types, as Chromium does, would take others for Escape or a volume key.
const TEXT_KEYS: [std::ops::RangeInclusive<u32>; 5] = [2..=13, 16..=27, 30..=41, 43..=43, 44..=53];
/// What those keys type on a US keyboard, without and with Shift.
const ASCII: [&str; 2] = [
    "1234567890-=qwertyuiop[]asdfghjkl;'`\\zxcvbnm,./",
    "!@#$%^&*()_+QWERTYUIOP{}ASDFGHJKL:\"~|ZXCVBNM<>?",
];
/// Different characters beyond ASCII one keymap of the text keyboard can hold: one on each key,
/// with AltGr.
pub(crate) const TEXT_KEY_COUNT: usize = 47;
/// How long after its last key a keyboard is taken to still be the one in use.
const IN_USE: Duration = Duration::from_millis(500);

/// Milliseconds on a clock of our own, as input events carry.
fn now() -> u32 {
    static START: OnceLock<Instant> = OnceLock::new();
    START.get_or_init(Instant::now).elapsed().as_millis() as u32
}

#[derive(Debug)]
pub(crate) struct VirtualPointer(pub ZwlrVirtualPointerV1);

impl VirtualPointer {
    /// Moves to a logical position.
    pub fn move_to(&self, outputs: &[Output], x: f64, y: f64) {
        let area = layout::extent(outputs);
        let steps = |v: f64, start: i32, size: u32| {
            let along = (v - f64::from(start)).clamp(0.0, f64::from(size));
            (along * STEPS).round() as u32
        };
        let whole = |size: u32| (f64::from(size.max(1)) * STEPS) as u32;
        self.0.motion_absolute(
            now(),
            steps(x, area.x, area.width),
            steps(y, area.y, area.height),
            whole(area.width),
            whole(area.height),
        );
        self.0.frame();
    }

    pub fn button(&self, button: u32, pressed: bool) {
        let state = if pressed {
            ButtonState::Pressed
        } else {
            ButtonState::Released
        };
        self.0.button(now(), button, state);
        self.0.frame();
    }

    pub fn scroll(&self, horizontal: bool, amount: f64) {
        let axis = if horizontal {
            Axis::HorizontalScroll
        } else {
            Axis::VerticalScroll
        };
        let notches = amount / NOTCH;
        // Programs that scroll line by line need whole notches told as such.
        if notches.fract() == 0.0 {
            self.0.axis_discrete(now(), axis, amount, notches as i32);
        } else {
            self.0.axis(now(), axis, amount);
        }
        // After the axis, whose source it is.
        self.0.axis_source(AxisSource::Wheel);
        self.0.frame();
    }
}

impl Drop for VirtualPointer {
    fn drop(&mut self) {
        self.0.destroy();
    }
}

/// A virtual keyboard, which is unplugged when dropped.
#[derive(Debug)]
pub(crate) struct Keyboard(pub ZwpVirtualKeyboardV1);

impl Drop for Keyboard {
    fn drop(&mut self) {
        self.0.destroy();
    }
}

/// The keyboard with the computer's own layout.
pub(crate) struct Keys {
    keyboard: Keyboard,
    state: xkb::State,
    /// The modifiers as last sent.
    sent: Option<(u32, u32, u32, u32)>,
    used: Instant,
}

// SAFETY: the state holds the only references to its keymap and context (`Keys::new` makes and
// drops the others on one thread), so their counts are never changed from two threads.
unsafe impl Send for Keys {}

impl std::fmt::Debug for Keys {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Keys")
            .field("modifiers", &self.sent)
            .finish_non_exhaustive()
    }
}

impl Keys {
    pub fn new(keyboard: Keyboard, keymap: &str, start: KeyboardState) -> Result<Self, Error> {
        let parsed = parse(keymap)
            .ok_or_else(|| Error::Refused("the keyboard's layout cannot be read".into()))?;
        send_keymap(&keyboard.0, keymap)?;
        let mut state = xkb::State::new(&parsed);
        let mut locked = 0;
        for (on, name) in [
            (start.caps_lock, xkb::MOD_NAME_CAPS),
            (start.num_lock, xkb::MOD_NAME_NUM),
        ] {
            let index = parsed.mod_get_index(name);
            if on && index < 32 {
                locked |= 1 << index;
            }
        }
        let layout = if start.layout < parsed.num_layouts() {
            start.layout
        } else {
            0
        };
        state.update_mask(0, 0, locked, 0, 0, layout);
        let mut keys = Self {
            keyboard,
            state,
            sent: None,
            used: Instant::now(),
        };
        keys.send_modifiers();
        Ok(keys)
    }

    /// Makes this the current keyboard again, after another one was used. Hyprland switches by
    /// itself, but leaves programs with the other one's layout group, Caps Lock and the like.
    pub fn resume(&mut self) {
        self.sent = None;
        self.send_modifiers();
    }

    pub fn key(&mut self, key: u32, pressed: bool) {
        // Whether another one was used meanwhile, on the computer itself say, we are not told.
        if self.used.elapsed() >= IN_USE {
            self.resume();
        }
        self.used = Instant::now();
        let direction = if pressed {
            xkb::KeyDirection::Down
        } else {
            xkb::KeyDirection::Up
        };
        self.keyboard.0.key(now(), key, u32::from(pressed));
        self.state.update_key((key + XKB_OFFSET).into(), direction);
        self.send_modifiers();
    }

    fn send_modifiers(&mut self) {
        let current = (
            self.state.serialize_mods(xkb::STATE_MODS_DEPRESSED),
            self.state.serialize_mods(xkb::STATE_MODS_LATCHED),
            self.state.serialize_mods(xkb::STATE_MODS_LOCKED),
            self.state.serialize_layout(xkb::STATE_LAYOUT_EFFECTIVE),
        );
        if self.sent != Some(current) {
            self.sent = Some(current);
            let (depressed, latched, locked, layout) = current;
            self.keyboard
                .0
                .modifiers(depressed, latched, locked, layout);
        }
    }
}

/// The keyboard that types text.
#[derive(Debug)]
pub(crate) struct TextKeys {
    keyboard: Keyboard,
    /// The characters beyond ASCII in the keymap it has now. `None` before the first one.
    keymap: Option<Vec<u32>>,
    used: Instant,
}

/// A key, and the modifiers it needs.
type Press = (u32, u32);

impl TextKeys {
    pub fn new(keyboard: Keyboard) -> Self {
        Self {
            keyboard,
            keymap: None,
            used: Instant::now(),
        }
    }

    /// Makes sure that `keysyms` can be typed. Returns whether programs may only now be hearing
    /// of the keymap, which they need a moment to follow.
    pub fn prepare(&mut self, keysyms: &[u32]) -> Result<bool, Error> {
        let mut wanted: Vec<u32> = keysyms
            .iter()
            .copied()
            .filter(|k| press_of(&[], *k).is_none())
            .collect();
        wanted.sort_unstable();
        wanted.dedup();
        wanted.truncate(TEXT_KEY_COUNT);
        let known = |have: &Vec<u32>| wanted.iter().all(|k| have.contains(k));
        if self.keymap.as_ref().is_some_and(known) {
            if self.used.elapsed() < IN_USE {
                return Ok(false);
            }
        } else {
            let keymap = text_keymap(&wanted);
            // A keymap the compositor cannot read ends our connection to it.
            if parse(&keymap).is_none() {
                return Err(Error::Refused("the text cannot be typed".into()));
            }
            send_keymap(&self.keyboard.0, &keymap)?;
            self.keymap = Some(wanted);
        }
        // Makes this the current keyboard. Hyprland would otherwise tell programs of the keymap
        // together with the first key, which X11 ones then look up in the old one.
        self.keyboard.0.modifiers(0, 0, 0, 0);
        self.used = Instant::now();
        Ok(true)
    }

    pub fn keysym(&mut self, keysym: u32, pressed: bool) {
        let Some((key, modifiers)) = self.keymap.as_ref().and_then(|k| press_of(k, keysym)) else {
            return;
        };
        if pressed && modifiers != 0 {
            self.keyboard.0.modifiers(modifiers, 0, 0, 0);
        }
        self.keyboard.0.key(now(), key, u32::from(pressed));
        if !pressed && modifiers != 0 {
            self.keyboard.0.modifiers(0, 0, 0, 0);
        }
        self.used = Instant::now();
    }
}

/// Keys that every keymap has, where programs expect them.
const FIXED_KEYS: [(u32, u32); 4] = [
    (0xff08, 14), // BackSpace
    (0xff09, 15), // Tab
    (0xff0d, 28), // Return
    (0x20, 57),   // space
];
/// The real modifiers behind Shift and AltGr in the text keyboard's keymaps.
const SHIFT: u32 = 1;
const ALTGR: u32 = 1 << 7;

/// How to type `keysym` with a keymap that holds `extra`.
fn press_of(extra: &[u32], keysym: u32) -> Option<Press> {
    let nth = |i| TEXT_KEYS.into_iter().flatten().nth(i);
    if let Some((_, code)) = FIXED_KEYS.iter().find(|(k, _)| *k == keysym) {
        return Some((*code, 0));
    }
    // ASCII keysyms are the characters themselves.
    for (row, modifiers) in ASCII.into_iter().zip([0, SHIFT]) {
        if let Some(i) = row.bytes().position(|b| u32::from(b) == keysym) {
            return Some((nth(i)?, modifiers));
        }
    }
    let i = extra.iter().position(|k| *k == keysym)?;
    Some((nth(i)?, ALTGR))
}

/// XKB's name for one of [`TEXT_KEYS`]: by row, then from left to right.
fn key_name(code: u32) -> String {
    match code {
        2..=13 => format!("AE{:02}", code - 1),
        16..=27 => format!("AD{:02}", code - 15),
        30..=40 => format!("AC{:02}", code - 29),
        41 => "TLDE".into(),
        43 => "BKSL".into(),
        _ => format!("AB{:02}", code - 43),
    }
}

/// A US keymap that has `extra` too, one on each key with AltGr.
///
/// It is a complete one: a keymap with nothing but the keys for the text loses all it does not
/// use on its way through the compositor, and the X server does not take what is left.
fn text_keymap(extra: &[u32]) -> String {
    let mut symbols = String::new();
    for (i, code) in TEXT_KEYS.into_iter().flatten().enumerate() {
        let name = |keysym: u32| xkb::keysym_get_name(keysym.into());
        let _ = writeln!(
            symbols,
            "replace key <{}> {{ type = \"FOUR_LEVEL\", [ {}, {}, {}, NoSymbol ] }};",
            key_name(code),
            name(ASCII[0].as_bytes()[i].into()),
            name(ASCII[1].as_bytes()[i].into()),
            extra.get(i).map_or("NoSymbol".into(), |k| name(*k)),
        );
    }
    format!(
        "xkb_keymap {{
xkb_keycodes \"{OURS}\" {{ include \"evdev+aliases(qwerty)\" }};
xkb_types \"{OURS}\" {{ include \"complete\" }};
xkb_compatibility \"{OURS}\" {{ include \"complete\" }};
xkb_symbols \"{OURS}\" {{
include \"pc+us+inet(evdev)+level3(ralt_switch)\"
{symbols}}};
}};
"
    )
}

fn parse(keymap: &str) -> Option<xkb::Keymap> {
    let context = xkb::Context::new(xkb::CONTEXT_NO_FLAGS);
    xkb::Keymap::new_from_string(
        &context,
        keymap.to_string(),
        xkb::KEYMAP_FORMAT_TEXT_V1,
        xkb::KEYMAP_COMPILE_NO_FLAGS,
    )
}

fn send_keymap(proxy: &ZwpVirtualKeyboardV1, keymap: &str) -> Result<(), Error> {
    let failed = |e: std::io::Error| Error::Refused(format!("sharing a keymap: {e}"));
    let fd = rustix::fs::memfd_create("peetconnect-keymap", rustix::fs::MemfdFlags::CLOEXEC)
        .map_err(|e| failed(e.into()))?;
    let mut file = std::fs::File::from(fd);
    // It is read as a C string.
    file.write_all(keymap.as_bytes()).map_err(failed)?;
    file.write_all(&[0]).map_err(failed)?;
    proxy.keymap(XKB_V1, file.as_fd(), keymap.len() as u32 + 1);
    Ok(())
}

/// Reads a keymap the compositor sent. `None` for one of our own made-up ones.
pub(crate) fn read_keymap(fd: OwnedFd, size: u32) -> Option<String> {
    let mut bytes = vec![0; size as usize];
    // Every program gets the same file, so its position is not ours to move.
    std::fs::File::from(fd).read_exact_at(&mut bytes, 0).ok()?;
    let end = bytes.iter().position(|b| *b == 0).unwrap_or(bytes.len());
    bytes.truncate(end);
    String::from_utf8(bytes).ok().filter(|k| !k.contains(OURS))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What a program makes of typing `keysym`, as a character.
    fn typed(keymap: &xkb::Keymap, extra: &[u32], keysym: u32) -> u32 {
        let (key, modifiers) = press_of(extra, keysym).unwrap();
        let mut state = xkb::State::new(keymap);
        state.update_mask(modifiers, 0, 0, 0, 0, 0);
        xkb::keysym_to_utf32(state.key_get_one_sym((key + XKB_OFFSET).into()))
    }

    #[test]
    fn every_character_gets_a_key_that_types_it() {
        assert_eq!(TEXT_KEYS.into_iter().flatten().count(), TEXT_KEY_COUNT);
        assert!(ASCII.iter().all(|row| row.len() == TEXT_KEY_COUNT));
        let extra = [0xe9, 0x0100_20ac, 0x0101_f600];
        let keymap = parse(&text_keymap(&extra)).expect("a valid keymap");
        for keysym in (0x20..0x7f).chain(extra).chain([0xff0d, 0xff09]) {
            // Compared as characters: the euro sign, say, has a name of its own as well.
            let wanted = xkb::keysym_to_utf32(keysym.into());
            assert_eq!(typed(&keymap, &extra, keysym), wanted, "{keysym:#x}");
        }
        assert_eq!(press_of(&extra, 0xe8), None);
    }

    #[test]
    fn a_full_keymap_is_valid() {
        let extra: Vec<u32> = (0..TEXT_KEY_COUNT as u32)
            .map(|i| 0x0100_0400 + i)
            .collect();
        let keymap = parse(&text_keymap(&extra)).unwrap();
        for keysym in &extra {
            assert_eq!(typed(&keymap, &extra, *keysym), keysym & 0xff_ffff);
        }
    }

    #[test]
    fn a_keymap_does_not_tell_which_ascii_was_typed() {
        assert!((0x20..0x7f).all(|k| press_of(&[], k).is_some()));
    }

    #[test]
    fn our_own_keymaps_are_not_the_computers() {
        let share = |text: &str| {
            let fd = rustix::fs::memfd_create("test", rustix::fs::MemfdFlags::CLOEXEC).unwrap();
            let mut file = std::fs::File::from(fd);
            file.write_all(text.as_bytes()).unwrap();
            file.write_all(&[0]).unwrap();
            (OwnedFd::from(file), text.len() as u32 + 1)
        };
        let (fd, size) = share("xkb_keymap { }");
        assert_eq!(read_keymap(fd, size).as_deref(), Some("xkb_keymap { }"));
        // As the compositor hands it out again.
        let compiled = parse(&text_keymap(&[0x61]))
            .unwrap()
            .get_as_string(xkb::KEYMAP_FORMAT_TEXT_V1);
        let (fd, size) = share(&compiled);
        assert_eq!(read_keymap(fd, size), None);
    }
}
