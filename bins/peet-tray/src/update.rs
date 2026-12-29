//! The tray's part in updates: it is one of the programs that can be the updater
//! (`peet_update::worker`), shows what the updater reports, and passes on what the menu asks for.
//!
//! In a copy for everyone on a Windows computer the service is the updater. The tray then only
//! shows its state, quits when the service starts an installation (the service starts it again
//! afterwards), and asks for an administrator to do anything else.
//!
//! On Linux an update replaces the tray's files while it runs; it notices and starts over.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::Result;
use peet_update::store::{Report, Request, Settings, Store};
use peet_update::worker::{self, Hooks, Notices, Worker};
use peet_update::{Channel, Installation, Scope, Status, VERSION};

use crate::link::Shared;

/// How often to look at the updater's report.
const POLL: Duration = Duration::from_secs(2);

#[derive(Debug)]
pub struct Updates {
    #[cfg(windows)]
    installation: Installation,
    store: Store,
    shared: Arc<Mutex<Shared>>,
    notices: Arc<Mutex<Notices>>,
    _worker: Option<Worker>,
}

/// Starts updates for the copy this tray belongs to; `None` for one that does not update
/// itself. `wake` is called after every change to [`Shared`].
pub fn spawn(shared: &Arc<Mutex<Shared>>, wake: impl Fn() + Send + 'static) -> Option<Updates> {
    let installation = peet_update::installation()?;
    let store = Store::of(&installation);
    let worker = (installation.scope == Scope::User).then(|| {
        let hooks = Hooks {
            log,
            ..Hooks::default()
        };
        worker::spawn(installation.clone(), hooks)
    });
    let worker = worker.and_then(|started| {
        started
            .inspect_err(|err| log(&format!("no updates: {err}")))
            .ok()
    });
    let notices = Arc::new(Mutex::new(Notices::default()));
    let watch = Watch {
        installation: installation.clone(),
        store: store.clone(),
        shared: shared.clone(),
        notices: notices.clone(),
        wake: Box::new(wake),
    };
    std::thread::Builder::new()
        .name("update-watch".into())
        .spawn(move || watch.run())
        .ok()?;
    Some(Updates {
        #[cfg(windows)]
        installation,
        store,
        shared: shared.clone(),
        notices,
        _worker: worker,
    })
}

impl Updates {
    /// Whether this user can change things without an administrator.
    #[cfg(windows)]
    pub fn own(&self) -> bool {
        self.installation.scope == Scope::User
    }

    pub fn settings(&self) -> Settings {
        self.store.settings()
    }

    pub fn status(&self) -> Status {
        self.shared.lock().expect("shared poisoned").update.clone()
    }

    pub fn check(&self) -> Result<()> {
        self.notices.lock().expect("notices poisoned").ask();
        self.store.request(Request::Check)
    }

    /// Installs now, whatever is in use.
    pub fn install(&self) -> Result<()> {
        #[cfg(windows)]
        if !self.own() {
            let channel = self.settings().channel();
            let shared = self.shared.clone();
            std::thread::spawn(move || {
                if let Err(err) = peet_update::install_for_everyone(channel, |_| true) {
                    log(&format!("could not update: {err:#}"));
                    shared
                        .lock()
                        .expect("shared poisoned")
                        .update_notices
                        .push(("PeetConnect could not update".into(), format!("{err:#}")));
                }
            });
            return Ok(());
        }
        self.store.request(Request::Install { viewer: false })
    }

    pub fn set_automatic(&self, automatic: bool) -> Result<()> {
        self.store.change(|s| s.automatic = Some(automatic))
    }

    pub fn set_channel(&self, channel: Channel) -> Result<()> {
        #[cfg(windows)]
        if !self.own() {
            peet_update::run_elevated(
                &peet_update::program(&self.installation, "peet"),
                &format!("update --check --channel {}", channel.name()),
            );
            return Ok(());
        }
        self.store.change(|s| s.channel = Some(channel))
    }
}

/// What the channels are, for a menu.
pub fn channel_label(channel: Channel) -> &'static str {
    match channel {
        Channel::Stable => "Stable: finished releases",
        Channel::Canary => "Canary: every change as soon as it is built",
    }
}

struct Watch {
    installation: Installation,
    store: Store,
    shared: Arc<Mutex<Shared>>,
    notices: Arc<Mutex<Notices>>,
    wake: Box<dyn Fn() + Send>,
}

impl Watch {
    fn run(self) {
        let mut welcomed = false;
        loop {
            let report = self.store.report();
            // Only from the version that is running: the last word of the one before was that
            // it installs this one.
            let current = report.current == VERSION;
            let quit = current
                && self.installation.scope == Scope::Machine
                && matches!(report.status, Status::Installing { .. });
            let replaced = peet_update::installed_version(&self.installation) != VERSION;
            if quit || replaced {
                log("making way for another version");
                let mut shared = self.shared.lock().expect("shared poisoned");
                shared.quit = quit;
                shared.replaced = replaced;
                drop(shared);
                (self.wake)();
                return;
            }
            // Not before the new version has proved itself: it may still be undone.
            if !welcomed && !self.store.installing() {
                welcomed = true;
                if self.welcome() {
                    (self.wake)();
                }
            }
            if current && self.show(report) {
                (self.wake)();
            }
            std::thread::sleep(POLL);
        }
    }

    /// Says so when this is another version than last time. Returns whether it is.
    fn welcome(&self) -> bool {
        let Some(before) = self.store.take_upgrade() else {
            return false;
        };
        let title = if peet_update::is_newer(VERSION, &before) {
            format!("PeetConnect updated to {VERSION}")
        } else {
            format!("PeetConnect is back to {VERSION}")
        };
        let mut shared = self.shared.lock().expect("shared poisoned");
        shared
            .update_notices
            .push((title, format!("It was {before}.")));
        true
    }

    /// Takes in a report. Returns whether it says something new.
    fn show(&self, report: Report) -> bool {
        let channel = self.store.settings().channel();
        let notice = self
            .notices
            .lock()
            .expect("notices poisoned")
            .next(&report.status, channel);
        let mut shared = self.shared.lock().expect("shared poisoned");
        let changed = shared.update != report.status || notice.is_some();
        shared.update = report.status;
        shared.update_notices.extend(notice);
        changed
    }
}

/// Appends a line to `tray.log` beside the host's log, starting it afresh past 1 MB.
pub fn log(message: &str) {
    use std::io::Write as _;
    let Some(path) = crate::host::log_path().map(|p| p.with_file_name("tray.log")) else {
        return;
    };
    if std::fs::metadata(&path).is_ok_and(|m| m.len() > 1024 * 1024) {
        let _ = std::fs::remove_file(&path);
    }
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    if let Ok(mut file) = std::fs::File::options()
        .create(true)
        .append(true)
        .open(&path)
    {
        let _ = writeln!(file, "{} {message}", peet_update::now_unix());
    }
}
