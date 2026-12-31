//! Keeping the host's displays on while a viewer is connected. A display that is asleep is not
//! composed, so it delivers no pictures at all.

use std::sync::mpsc;

use peet_capture::linux::peet_wayland::Desktop;

/// Turns on displays that are asleep.
pub fn wake(_follow_desktop: bool) {
    match Desktop::get() {
        Ok(desktop) => {
            if desktop.wake_displays() {
                tracing::info!("woke the displays");
            }
        }
        Err(err) => tracing::debug!(%err, "could not wake the displays"),
    }
}

/// Keeps the displays on, the session unlocked and the machine awake until dropped. Shows up in
/// Plasma's battery widget as blocking sleep. On Hyprland it is hypridle that listens.
#[derive(Debug)]
pub struct KeepAwake {
    /// Dropping it ends the thread that holds the inhibition.
    _held: mpsc::Sender<()>,
}

impl KeepAwake {
    #[allow(clippy::unnecessary_wraps)] // the same signature as on Windows
    pub fn new() -> Option<Self> {
        let (held, released) = mpsc::channel();
        // The inhibition lasts as long as the bus connection that asked for it, which lives on
        // its own thread: this is called from async code, and must not wait for the answer.
        std::thread::Builder::new()
            .name("keep-awake".into())
            .spawn(move || match inhibit() {
                Ok(_connection) => {
                    let _ = released.recv();
                }
                // Hyprland has no such service until an idle daemon brings one, and without one
                // nothing turns displays off.
                Err(zbus::Error::MethodError(name, ..))
                    if name.as_str() == "org.freedesktop.DBus.Error.ServiceUnknown" =>
                {
                    tracing::debug!("nothing here turns displays off");
                }
                Err(err) => tracing::warn!(%err, "cannot hold off sleep; displays may turn off"),
            })
            .ok()?;
        Some(Self { _held: held })
    }
}

fn inhibit() -> zbus::Result<zbus::blocking::Connection> {
    let connection = zbus::blocking::Connection::session()?;
    let reason = ("PeetConnect", "Remote session");
    let service = "org.freedesktop.ScreenSaver";
    connection.call_method(
        Some(service),
        "/ScreenSaver",
        Some(service),
        "Inhibit",
        &reason,
    )?;
    Ok(connection)
}
