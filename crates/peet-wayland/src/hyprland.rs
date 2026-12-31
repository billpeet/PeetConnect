//! Hyprland's own socket, for what no Wayland protocol tells: where windows are, who has the
//! focus, whether the screen is locked. It is what `hyprctl` talks to.

use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use peet_proto::Rect;
use serde::Deserialize;

use crate::desktop::Error;

/// How long the compositor gets to answer. It does so between two frames.
const PATIENCE: Duration = Duration::from_secs(2);
/// A stream asks for its window many times a second; the compositor need not answer every time.
const FRESH: Duration = Duration::from_millis(50);

#[derive(Debug)]
pub(crate) struct Hyprland {
    socket: PathBuf,
    clients: Mutex<Option<(Instant, Vec<Client>)>>,
}

/// A window, as `hyprctl clients -j` describes it. In logical units.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Client {
    address: String,
    /// Not shown: behind another window of its group.
    #[serde(default)]
    pub hidden: bool,
    at: (i32, i32),
    size: (i32, i32),
    #[serde(default)]
    pub class: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub pid: i32,
    /// 0 for the window that has the focus, 1 for the one before it, -1 for never.
    #[serde(rename = "focusHistoryID", default)]
    focus_history: i64,
    /// What `ext_foreign_toplevel_list_v1` calls the window.
    stable_id: String,
}

impl Client {
    pub fn id(&self) -> Option<u64> {
        window_id(&self.stable_id)
    }

    pub fn frame(&self) -> Rect {
        Rect {
            x: self.at.0,
            y: self.at.1,
            width: self.size.0.max(0).cast_unsigned(),
            height: self.size.1.max(0).cast_unsigned(),
        }
    }

    /// Hyprland tells only who had the focus last, which is as close to front to back as a
    /// tiled desktop gets.
    pub fn depth(&self) -> u64 {
        u64::try_from(self.focus_history).unwrap_or(u64::MAX)
    }

    pub fn active(&self) -> bool {
        self.focus_history == 0
    }
}

/// The number behind a window's `stableId`.
pub(crate) fn window_id(stable: &str) -> Option<u64> {
    u64::from_str_radix(stable, 16).ok()
}

/// What new keyboards should start with.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) struct KeyboardState {
    pub layout: u32,
    pub caps_lock: bool,
    pub num_lock: bool,
}

#[derive(Deserialize)]
struct Devices {
    keyboards: Vec<Keyboard>,
}

#[derive(Deserialize)]
struct Keyboard {
    #[serde(default)]
    name: String,
    /// A number, or "none".
    #[serde(default)]
    active_layout_index: serde_json::Value,
    #[serde(rename = "capsLock", default)]
    caps_lock: bool,
    #[serde(rename = "numLock", default)]
    num_lock: bool,
    /// The one last used.
    #[serde(default)]
    main: bool,
}

#[derive(Deserialize)]
struct Locked {
    locked: bool,
}

impl Hyprland {
    /// Finds the socket of the instance whose Wayland display we are connected to.
    pub fn find() -> Result<Self, Error> {
        let runtime = std::env::var_os("XDG_RUNTIME_DIR")
            .map(PathBuf::from)
            .ok_or_else(|| Error::Connect("XDG_RUNTIME_DIR is not set".into()))?;
        let display = std::env::var("WAYLAND_DISPLAY").unwrap_or_default();
        let signature = std::env::var("HYPRLAND_INSTANCE_SIGNATURE").ok();
        candidates(&runtime.join("hypr"), &display, signature.as_deref())
            .into_iter()
            .map(|dir| dir.join(".socket.sock"))
            // Instances that crashed leave their folders behind.
            .find(|socket| UnixStream::connect(socket).is_ok())
            .map(|socket| Self {
                socket,
                clients: Mutex::default(),
            })
            .ok_or_else(|| Error::Connect("Hyprland's socket was not found".into()))
    }

    fn request(&self, command: &str) -> Result<String, Error> {
        let answer = (|| -> std::io::Result<Vec<u8>> {
            let mut stream = UnixStream::connect(&self.socket)?;
            stream.set_read_timeout(Some(PATIENCE))?;
            stream.set_write_timeout(Some(PATIENCE))?;
            stream.write_all(command.as_bytes())?;
            let mut answer = Vec::new();
            stream.read_to_end(&mut answer)?;
            Ok(answer)
        })()
        .map_err(|e| Error::Refused(format!("Hyprland's socket: {e}")))?;
        Ok(String::from_utf8_lossy(&answer).into_owned())
    }

    fn ask<T: serde::de::DeserializeOwned>(&self, what: &str) -> Result<T, Error> {
        serde_json::from_str(&self.request(&format!("j/{what}"))?)
            .map_err(|e| Error::Refused(format!("Hyprland's answer about {what}: {e}")))
    }

    pub fn clients(&self) -> Result<Vec<Client>, Error> {
        let mut known = self.clients.lock().expect("clients poisoned");
        if let Some((at, clients)) = known.as_ref() {
            if at.elapsed() < FRESH {
                return Ok(clients.clone());
            }
        }
        let clients: Vec<Client> = self.ask("clients")?;
        *known = Some((Instant::now(), clients.clone()));
        Ok(clients)
    }

    fn client(&self, id: u64) -> Result<Client, Error> {
        self.clients()?
            .into_iter()
            .find(|c| c.id() == Some(id))
            .ok_or_else(|| Error::NotFound(format!("window {id:#x}")))
    }

    pub fn locked(&self) -> Result<bool, Error> {
        Ok(self.ask::<Locked>("locked")?.locked)
    }

    /// The layout and locks of the computer's own keyboard.
    pub fn keyboard(&self) -> KeyboardState {
        match self.ask::<Devices>("devices") {
            Ok(devices) => keyboard_state(&devices.keyboards),
            Err(err) => {
                tracing::debug!(%err, "cannot tell the keyboard's state");
                KeyboardState::default()
            }
        }
    }

    pub fn focus(&self, id: u64) -> Result<(), Error> {
        let client = self.client(id)?;
        if client.active() {
            return Ok(());
        }
        let window = selector(&client.address)?;
        self.dispatch(
            &format!("hl.dsp.focus({{ window = \"{window}\" }})"),
            &format!("focuswindow {window}"),
        )
    }

    /// Resizes a window to a logical size. A tiled one takes what its neighbours can give.
    pub fn resize(&self, id: u64, width: u32, height: u32) -> Result<(), Error> {
        let window = selector(&self.client(id)?.address)?;
        self.dispatch(
            &format!(
                "hl.dsp.window.resize({{ x = {width}, y = {height}, window = \"{window}\" }})"
            ),
            &format!("resizewindowpixel exact {width} {height},{window}"),
        )
    }

    /// Runs a dispatcher. Which of the two languages Hyprland takes depends on its version and
    /// on its configuration file; it refuses the other without doing anything.
    fn dispatch(&self, lua: &str, classic: &str) -> Result<(), Error> {
        let mut first = None;
        for command in [lua, classic] {
            let answer = self.request(&format!("dispatch {command}"))?;
            if answer.trim() == "ok" {
                *self.clients.lock().expect("clients poisoned") = None;
                return Ok(());
            }
            first.get_or_insert(answer);
        }
        let answer = first.unwrap_or_default();
        Err(Error::Refused(answer.trim().to_string()))
    }
}

/// Folders of running instances, likeliest first: the one that serves `display` (its lock file
/// says so), then the one the environment names.
fn candidates(hypr: &Path, display: &str, signature: Option<&str>) -> Vec<PathBuf> {
    let mut found: Vec<PathBuf> = std::fs::read_dir(hypr)
        .into_iter()
        .flatten()
        .flatten()
        .map(|entry| entry.path())
        .filter(|dir| {
            // The process, then the name of its Wayland socket.
            std::fs::read_to_string(dir.join("hyprland.lock")).is_ok_and(|lock| {
                lock.lines()
                    .nth(1)
                    .is_some_and(|socket| !socket.is_empty() && display.ends_with(socket.trim()))
            })
        })
        .collect();
    // One left behind by a crash can name the same display.
    let named = signature.map(|s| hypr.join(s));
    found.sort_by_key(|dir| Some(dir) != named.as_ref());
    if let Some(named) = named.filter(|n| !found.contains(n)) {
        found.push(named);
    }
    found
}

/// `None` for an address that is not one, which must not get into a script.
fn selector(address: &str) -> Result<String, Error> {
    let digits = address.strip_prefix("0x").unwrap_or_default();
    if digits.is_empty() || !digits.chars().all(|c| c.is_ascii_hexdigit()) {
        return Err(Error::Refused(
            "the window has an unexpected address".into(),
        ));
    }
    Ok(format!("address:{address}"))
}

fn keyboard_state(keyboards: &[Keyboard]) -> KeyboardState {
    // Virtual keyboards, ours among them, are not where somebody switched the layout.
    let real = || {
        keyboards
            .iter()
            .filter(|k| !k.name.contains("virtual-keyboard"))
    };
    let layout =
        |k: &Keyboard| u32::try_from(k.active_layout_index.as_u64().unwrap_or(0)).unwrap_or(0);
    // After a virtual one was used, none of the real ones is marked.
    real()
        .find(|k| k.main)
        .or_else(|| real().find(|k| layout(k) > 0))
        .or_else(|| real().next())
        .map(|k| KeyboardState {
            layout: layout(k),
            caps_lock: k.caps_lock,
            num_lock: k.num_lock,
        })
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_what_hyprland_says_about_windows() {
        // From Hyprland 0.57.2, shortened.
        let clients: Vec<Client> = serde_json::from_str(
            r#"[{
    "address": "0x557f8f8fdc80", "mapped": true, "hidden": false, "visible": true,
    "at": [8, 38], "size": [1424, 854],
    "workspace": { "address": "1", "id": 1, "type": "normal", "name": "Main" },
    "class": "com.mitchellh.ghostty", "title": "~", "pid": 33789,
    "focusHistoryID": 0, "stableId": "18000002"
}]"#,
        )
        .unwrap();
        let c = &clients[0];
        assert_eq!(c.id(), Some(0x1800_0002));
        assert!(c.active() && !c.hidden);
        assert_eq!((c.frame().x, c.frame().width), (8, 1424));
    }

    #[test]
    fn only_addresses_get_into_commands() {
        assert_eq!(selector("0x55af").unwrap(), "address:0x55af");
        for bad in ["", "0x", "55af", "0x1\" }) evil(", "0x1,0x2"] {
            assert!(selector(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn the_layout_is_that_of_the_real_keyboard() {
        let devices =
            |json: &str| keyboard_state(&serde_json::from_str::<Devices>(json).unwrap().keyboards);
        let state = devices(
            r#"{"keyboards": [
                {"name": "power-button", "active_layout_index": 0, "main": false},
                {"name": "usb-keyboard", "active_layout_index": 1, "numLock": true, "main": true},
                {"name": "hl-virtual-keyboard-peet-host", "active_layout_index": 0}]}"#,
        );
        assert_eq!((state.layout, state.num_lock), (1, true));
        // Nothing but the virtual one is marked once that was used.
        let state = devices(
            r#"{"keyboards": [
                {"name": "power-button", "active_layout_index": "none", "main": false},
                {"name": "usb-keyboard", "active_layout_index": 2, "main": false},
                {"name": "hl-virtual-keyboard-peet-host", "active_layout_index": 0, "main": true}]}"#,
        );
        assert_eq!(state.layout, 2);
        assert_eq!(devices(r#"{"keyboards": []}"#), KeyboardState::default());
    }

    #[test]
    fn finds_the_instance_behind_the_display() {
        let hypr = std::env::temp_dir().join(format!("peet-hypr-{}", std::process::id()));
        for (name, lock) in [
            ("a", "12\nwayland-1\n"),
            ("b", "13\nwayland-2\n"),
            ("c", ""),
        ] {
            std::fs::create_dir_all(hypr.join(name)).unwrap();
            std::fs::write(hypr.join(name).join("hyprland.lock"), lock).unwrap();
        }
        let names = |display: &str, signature| -> Vec<String> {
            candidates(&hypr, display, signature)
                .iter()
                .map(|d| d.file_name().unwrap().to_string_lossy().into_owned())
                .collect()
        };
        // A signature from another session does not mislead us.
        assert_eq!(names("wayland-2", Some("a")), ["b", "a"]);
        assert_eq!(names("/run/user/1/wayland-1", None), ["a"]);
        assert_eq!(names("wayland-9", Some("c")), ["c"]);
        std::fs::remove_dir_all(&hypr).unwrap();
    }
}
