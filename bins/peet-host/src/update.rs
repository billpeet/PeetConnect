//! Updates, as far as the host has a part in them.
//!
//! On Windows the service updates a copy that is installed for everyone; in a user's own copy
//! the tray does. Before installing, the service notes which sessions have a tray and says so in
//! the updater's report, which makes those trays quit. The new service starts them again
//! ([`start_trays`]).
//!
//! On Linux the host is one of the programs that can be the updater, for computers without a
//! tray.

use peet_update::worker::{self, Hooks, Worker};

/// Starts the updater, if this copy is one that the host updates. It runs until dropped.
///
/// `launch`: starts a program in a session.
pub fn spawn(
    automatic: bool,
    #[cfg(windows)] launch: fn(u32, &std::path::Path) -> anyhow::Result<()>,
) -> Option<Worker> {
    let ours = if cfg!(windows) {
        peet_update::Scope::Machine
    } else {
        peet_update::Scope::User
    };
    let Some(installation) = peet_update::installation().filter(|i| i.scope == ours) else {
        tracing::info!("the host does not update this copy");
        return None;
    };
    let hooks = Hooks {
        automatic,
        log: |text| tracing::info!("updater: {text}"),
        #[cfg(windows)]
        before_install: Box::new({
            let installation = installation.clone();
            move || windows::close_trays(&installation)
        }),
        #[cfg(windows)]
        still_here: Box::new(move || windows::start_trays(launch)),
        ..Hooks::default()
    };
    worker::spawn(installation, hooks)
        .inspect_err(|err| tracing::warn!("no updates: {err}"))
        .ok()
}

#[cfg(windows)]
pub use windows::start_trays;

#[cfg(windows)]
mod windows {
    use std::path::Path;
    use std::time::{Duration, Instant};

    use anyhow::Result;
    use peet_update::store::Store;
    use peet_update::{closed_trays, Installation, Scope, Status};

    /// How long trays get to quit (they read the report every 2 s) before the installer closes
    /// whatever is left.
    const TRAY_GRACE: Duration = Duration::from_secs(15);

    fn trays(installation: &Installation) -> Vec<u32> {
        peet_update::processes(&installation.dir)
            .into_iter()
            .filter(|p| p.name.eq_ignore_ascii_case("peet-tray.exe"))
            .map(|p| p.session)
            .collect()
    }

    /// Notes the sessions with a tray and waits for the trays to quit.
    pub fn close_trays(installation: &Installation) {
        let path = closed_trays(&Store::of(installation));
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        let written = serde_json::to_vec(&trays(installation))
            .map_err(anyhow::Error::from)
            .and_then(|text| Ok(std::fs::write(&path, text)?));
        if let Err(err) = written {
            tracing::warn!("the trays will not start again: {err:#}");
        }
        let deadline = Instant::now() + TRAY_GRACE;
        while Instant::now() < deadline && !trays(installation).is_empty() {
            std::thread::sleep(Duration::from_millis(500));
        }
    }

    /// Run once the service is up, and when an update did not happen: starts the trays an update closed, in the sessions they ran
    /// in.
    pub fn start_trays(launch: impl Fn(u32, &Path) -> Result<()>) {
        let Some(installation) = peet_update::installation().filter(|i| i.scope == Scope::Machine)
        else {
            return;
        };
        let store = Store::of(&installation);
        let path = closed_trays(&store);
        let Ok(text) = std::fs::read(&path) else {
            return;
        };
        let _ = std::fs::remove_file(&path);
        let Ok(sessions) = serde_json::from_slice::<Vec<u32>>(&text) else {
            return;
        };
        // It still says that an update is being installed, and trays quit when they read that.
        if let Err(err) = store.set_report(&Status::Unknown, None) {
            tracing::warn!("{err:#}");
        }
        let tray = peet_update::program(&installation, "peet-tray");
        for session in sessions {
            match launch(session, &tray) {
                Ok(()) => tracing::info!(session, "started the tray again after the update"),
                Err(err) => {
                    tracing::warn!(session, "could not start the tray again: {err:#}");
                }
            }
        }
    }
}
