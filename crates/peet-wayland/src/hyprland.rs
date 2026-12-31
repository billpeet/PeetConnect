//! Hyprland's own socket, for what no Wayland protocol tells: where windows are, who has the
//! focus, whether the screen is locked. It is what `hyprctl` talks to.

use std::io::{ErrorKind, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use peet_proto::Rect;
use serde::Deserialize;

use crate::desktop::Error;

/// How long the compositor gets to answer, all in all. It does so between two frames.
const PATIENCE: Duration = Duration::from_secs(1);
/// Longer than any answer to what we ask.
const MAX_ANSWER: u64 = 16 * 1024 * 1024;
/// The first version whose capture can be used. 0.54 may still write into a picture it has
/// declared finished, and up to 0.56 a rotated display comes out unrotated and capturing a window
/// that changes displays can crash the compositor.
const OLDEST: (u32, u32) = (0, 57);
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

#[derive(Deserialize)]
struct Version {
    #[serde(default)]
    version: String,
    /// `v0.57.2`, with more behind it for a build between two releases.
    #[serde(default)]
    tag: String,
}

/// The window that has the focus; nothing when none has.
#[derive(Deserialize)]
struct Active {
    #[serde(rename = "stableId")]
    stable_id: Option<String>,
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
            .find(|socket| connect(socket, Instant::now() + PATIENCE).is_ok())
            .map(|socket| Self {
                socket,
                clients: Mutex::default(),
            })
            .ok_or_else(|| Error::Connect("Hyprland's socket was not found".into()))
    }

    fn request(&self, command: &str) -> Result<String, Error> {
        let deadline = Instant::now() + PATIENCE;
        let answer = (|| -> std::io::Result<Vec<u8>> {
            let left = || {
                Some(deadline.saturating_duration_since(Instant::now()))
                    .filter(|left| !left.is_zero())
                    .ok_or(std::io::Error::from(ErrorKind::TimedOut))
            };
            let mut stream = connect(&self.socket, deadline)?;
            stream.set_write_timeout(Some(left()?))?;
            stream.write_all(command.as_bytes())?;
            let mut answer = Vec::new();
            let mut chunk = vec![0; 64 * 1024];
            loop {
                stream.set_read_timeout(Some(left()?))?;
                match stream.read(&mut chunk) {
                    Ok(0) => return Ok(answer),
                    Ok(n) => answer.extend_from_slice(&chunk[..n]),
                    Err(err) if err.kind() == ErrorKind::Interrupted => {}
                    Err(err) => return Err(err),
                }
                if answer.len() as u64 > MAX_ANSWER {
                    return Err(ErrorKind::InvalidData.into());
                }
            }
        })()
        .map_err(|e| Error::Refused(format!("Hyprland's socket: {e}")))?;
        Ok(String::from_utf8_lossy(&answer).into_owned())
    }

    fn ask<T: serde::de::DeserializeOwned>(&self, what: &str) -> Result<T, Error> {
        serde_json::from_str(&self.request(&format!("j/{what}"))?)
            .map_err(|e| Error::Refused(format!("Hyprland's answer about {what}: {e}")))
    }

    /// Every window. What was known before when Hyprland does not answer: it is busy, and that
    /// does not mean that its windows are gone.
    pub fn clients(&self) -> Result<Vec<Client>, Error> {
        let known = || self.clients.lock().expect("clients poisoned");
        if let Some((at, clients)) = known().as_ref() {
            if at.elapsed() < FRESH {
                return Ok(clients.clone());
            }
        }
        // Not locked meanwhile, so that nobody waits for more than an answer of their own.
        match self.ask::<Vec<Client>>("clients") {
            Ok(clients) => {
                *known() = Some((Instant::now(), clients.clone()));
                Ok(clients)
            }
            Err(err) => {
                let clients = known().as_ref().map(|(_, clients)| clients.clone());
                tracing::debug!(%err, "no news of the windows");
                clients.ok_or(err)
            }
        }
    }

    /// Fails for a version that is too old to be used.
    pub fn check_version(&self) -> Result<(), Error> {
        let version: Version = self.ask("version")?;
        match too_old(&version) {
            Some(version) => Err(Error::TooOld(version)),
            None => Ok(()),
        }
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

    /// The window that has the focus.
    pub fn active(&self) -> Result<Option<u64>, Error> {
        let active: Active = self.ask("activewindow")?;
        Ok(active.stable_id.as_deref().and_then(window_id))
    }

    pub fn focus(&self, id: u64) -> Result<(), Error> {
        let window = selector(&self.client(id)?.address)?;
        // Not from the list: it tells who had the focus last, even if nobody has it now.
        if self.active()? == Some(id) {
            return Ok(());
        }
        self.dispatch(&format!("hl.dsp.focus({{ window = \"{window}\" }})"))
    }

    /// Resizes a window to a logical size. A tiled one takes what its neighbours can give.
    pub fn resize(&self, id: u64, width: u32, height: u32) -> Result<(), Error> {
        let window = selector(&self.client(id)?.address)?;
        self.dispatch(&format!(
            "hl.dsp.window.resize({{ x = {width}, y = {height}, window = \"{window}\" }})"
        ))
    }

    fn dispatch(&self, lua: &str) -> Result<(), Error> {
        let answer = self.request(&format!("dispatch {lua}"))?;
        if answer.trim() != "ok" {
            return Err(Error::Refused(answer.trim().to_string()));
        }
        *self.clients.lock().expect("clients poisoned") = None;
        Ok(())
    }
}

/// Connects, but does not wait for ever for a compositor that takes no connections.
fn connect(socket: &Path, deadline: Instant) -> std::io::Result<UnixStream> {
    use rustix::net::{
        connect, socket_with, AddressFamily, SocketAddrUnix, SocketFlags, SocketType,
    };
    let stream = socket_with(
        AddressFamily::UNIX,
        SocketType::STREAM,
        SocketFlags::CLOEXEC | SocketFlags::NONBLOCK,
        None,
    )?;
    let address = SocketAddrUnix::new(socket)?;
    loop {
        match connect(&stream, &address) {
            Ok(()) => break,
            // Its queue is full.
            Err(rustix::io::Errno::AGAIN) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(5));
            }
            Err(rustix::io::Errno::INTR) => {}
            Err(err) => return Err(err.into()),
        }
    }
    let stream = UnixStream::from(stream);
    stream.set_nonblocking(false)?;
    Ok(stream)
}

/// The version, if it is one before [`OLDEST`]. A build that does not tell is taken to be new.
fn too_old(version: &Version) -> Option<String> {
    let text = if version.version.is_empty() {
        &version.tag
    } else {
        &version.version
    };
    let mut parts = text.trim_start_matches('v').split(['.', '-']);
    let mut number = || parts.next()?.parse::<u32>().ok();
    let found = (number()?, number()?);
    (found < OLDEST).then(|| text.clone())
}

/// Folders of running instances, likeliest first: those that serve `display`, as their lock file
/// says, and one the environment names if it does not say.
fn candidates(hypr: &Path, display: &str, signature: Option<&str>) -> Vec<PathBuf> {
    // `WAYLAND_DISPLAY` may be a path.
    let display = Path::new(display).file_name();
    // The lock file has the process, then the name of its Wayland socket.
    let served = |dir: &Path| {
        let lock = std::fs::read_to_string(dir.join("hyprland.lock")).ok()?;
        let socket = lock.lines().nth(1)?.trim().to_string();
        (!socket.is_empty()).then_some(socket)
    };
    let named = signature.map(|s| hypr.join(s));
    let mut found: Vec<PathBuf> = std::fs::read_dir(hypr)
        .into_iter()
        .flatten()
        .flatten()
        .map(|entry| entry.path())
        .filter(|dir| match served(dir) {
            Some(socket) => display == Some(socket.as_ref()),
            None => Some(dir) == named.as_ref(),
        })
        .collect();
    // One left behind by a crash can name the same display.
    found.sort_by_key(|dir| Some(dir) != named.as_ref());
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
    let state = |k: &Keyboard| KeyboardState {
        layout: layout(k),
        caps_lock: k.caps_lock,
        num_lock: k.num_lock,
    };
    if let Some(main) = real().find(|k| k.main) {
        return state(main);
    }
    // None of them is marked once a virtual one was used. Power buttons and the like count as
    // keyboards, so take whatever is switched on at any.
    real()
        .map(state)
        .fold(KeyboardState::default(), |a, b| KeyboardState {
            layout: a.layout.max(b.layout),
            caps_lock: a.caps_lock || b.caps_lock,
            num_lock: a.num_lock || b.num_lock,
        })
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
                {"name": "usb-keyboard", "active_layout_index": 2, "numLock": true, "main": false},
                {"name": "hl-virtual-keyboard-peet-host", "active_layout_index": 0, "main": true}]}"#,
        );
        assert_eq!((state.layout, state.num_lock), (2, true));
        assert_eq!(devices(r#"{"keyboards": []}"#), KeyboardState::default());
    }

    #[test]
    fn only_versions_that_work_are_used() {
        let old = |version: &str, tag: &str| {
            too_old(&Version {
                version: version.into(),
                tag: tag.into(),
            })
        };
        assert_eq!(old("0.57.2", "v0.57.2"), None);
        assert_eq!(old("1.0.0", ""), None);
        assert_eq!(old("0.56.2", "").as_deref(), Some("0.56.2"));
        assert_eq!(
            old("", "v0.54.0-12-gabc").as_deref(),
            Some("v0.54.0-12-gabc")
        );
        assert_eq!(old("", "unknown"), None);
    }

    #[test]
    fn a_compositor_that_does_not_answer_is_not_waited_for() {
        let path = std::env::temp_dir().join(format!("peet-stuck-{}", std::process::id()));
        // Never accepts, so its queue fills up.
        let listener = std::os::unix::net::UnixListener::bind(&path).unwrap();
        rustix::net::listen(&listener, 1).unwrap();
        let mut held = Vec::new();
        let soon = || Instant::now() + Duration::from_millis(20);
        while let Ok(stream) = connect(&path, soon()) {
            held.push(stream);
            assert!(held.len() < 10);
        }
        let hyprland = Hyprland {
            socket: path.clone(),
            clients: Mutex::default(),
        };
        let began = Instant::now();
        assert!(hyprland.locked().is_err());
        assert!(began.elapsed() < PATIENCE * 2);
        held.clear();
        std::fs::remove_file(&path).unwrap();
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
        assert_eq!(names("wayland-2", Some("a")), ["b"]);
        assert_eq!(names("d-1", Some("a")), [""; 0]);
        assert_eq!(names("/run/user/1/wayland-1", None), ["a"]);
        assert_eq!(names("wayland-9", Some("c")), ["c"]);
        std::fs::remove_dir_all(&hypr).unwrap();
    }
}
