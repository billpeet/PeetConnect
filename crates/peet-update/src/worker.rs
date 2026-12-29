//! When to look for an update, download it and install it.
//!
//! Every program that may be the only one running on a computer calls [`spawn`]: the tray, the
//! host (as the service on Windows), the viewer. One of them at a time is the updater, the one
//! that holds the store's lock; the others wait for it. What they show comes from the store's
//! report, and what they want done goes into its request, so it makes no difference which.
//!
//! It looks two minutes after starting and then every six hours or so. A download installs
//! once nothing is in use, unless that is switched off or the connection is metered.

use std::fs::File;
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender};
use std::time::{Duration, Instant};

use anyhow::Result;

use crate::apply::{self, Options};
use crate::store::{Outcome, Pending, Request, Settings, Store};
use crate::{
    download, installed_version, now_unix, offer, system, Channel, Installation, Manifest, Offer,
    Offered, Status, Verified, VERSION,
};

const FIRST_CHECK: Duration = Duration::from_mins(2);
const CHECK_INTERVAL: Duration = Duration::from_hours(6);
/// Spread checks over an extra hour so computers do not all ask at once.
const CHECK_JITTER_SECS: u64 = 60 * 60;
/// How often to look for requests and changed settings.
const POLL: Duration = Duration::from_secs(2);
/// How often a download looks for a moment when nothing is in use.
const IDLE_POLL: Duration = Duration::from_mins(10);
/// How long to wait before trying again to become the updater.
const LOCK_POLL: Duration = Duration::from_secs(30);
/// An installation that has not ended by then has failed.
const INSTALL_TIMEOUT: Duration = Duration::from_mins(10);
/// For how long a failed installation is the news.
const OUTCOME_IS_NEWS_SECS: u64 = 10 * 60;

/// What the program the updater runs in adds.
pub struct Hooks {
    /// What installing now would interrupt, besides viewers connected to the host.
    pub in_use: Box<dyn Fn() -> Vec<String> + Send>,
    /// Runs after the report says that an update installs, and before it does.
    pub before_install: Box<dyn Fn() + Send>,
    /// Runs when an update was not installed after `before_install`, and this program is still
    /// there.
    pub still_here: Box<dyn Fn() + Send>,
    /// Whether to install without asking, if nobody chose in the updater's own settings.
    pub automatic: bool,
    pub log: fn(&str),
}

impl std::fmt::Debug for Hooks {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Hooks").finish_non_exhaustive()
    }
}

impl Default for Hooks {
    fn default() -> Self {
        Self {
            in_use: Box::new(Vec::new),
            before_install: Box::new(|| ()),
            still_here: Box::new(|| ()),
            automatic: true,
            log: |_| (),
        }
    }
}

/// The updater's thread. It ends when this is dropped.
#[derive(Debug)]
pub struct Worker {
    leave: Sender<Sender<()>>,
}

impl Worker {
    /// For a program that is itself in the way of an update (the viewer on Windows) and now
    /// ends: installs what is ready, if that may happen by itself and nothing else is in use.
    pub fn leave(self) {
        let (done, wait) = std::sync::mpsc::channel();
        if self.leave.send(done).is_ok() {
            let _ = wait.recv_timeout(Duration::from_secs(5));
        }
    }
}

/// Starts the updater's thread for the copy this program belongs to.
pub fn spawn(installation: Installation, hooks: Hooks) -> std::io::Result<Worker> {
    let (leave, leaving) = std::sync::mpsc::channel();
    std::thread::Builder::new()
        .name("updater".into())
        .spawn(move || {
            let store = Store::of(&installation);
            let log = hooks.log;
            let Some(lock) = become_updater(&store, &leaving, log) else {
                return;
            };
            let updater = Updater {
                settings: store.settings(),
                store,
                installation,
                hooks,
                leaving,
                next_check: Instant::now() + FIRST_CHECK,
                next_idle: Instant::now(),
                asked: false,
                failing_since: None,
                ready: None,
                _lock: lock,
            };
            updater.run();
        })?;
    Ok(Worker { leave })
}

/// Waits until no other program is the updater and nothing is being installed.
fn become_updater(store: &Store, leaving: &Receiver<Sender<()>>, log: fn(&str)) -> Option<File> {
    let mut complained = false;
    let lock = loop {
        match store.lock() {
            Ok(Some(lock)) => break lock,
            Err(err) if !complained => {
                complained = true;
                log(&format!("no updates: {err:#}"));
            }
            Ok(None) | Err(_) => {}
        }
        if !matches!(
            leaving.recv_timeout(LOCK_POLL),
            Err(RecvTimeoutError::Timeout)
        ) {
            return None;
        }
    };
    while store.installing() {
        if !matches!(leaving.recv_timeout(POLL), Err(RecvTimeoutError::Timeout)) {
            return None;
        }
    }
    Some(lock)
}

struct Ready {
    manifest: Manifest,
    since: u64,
    /// Keeps the download from being changed.
    _package: Verified,
}

struct Updater {
    installation: Installation,
    store: Store,
    hooks: Hooks,
    settings: Settings,
    leaving: Receiver<Sender<()>>,
    next_check: Instant,
    next_idle: Instant,
    /// A person wants the next check.
    asked: bool,
    failing_since: Option<u64>,
    ready: Option<Ready>,
    _lock: File,
}

impl Updater {
    fn run(mut self) {
        self.resume();
        // What to do as soon as there is something to install.
        let mut install = None;
        loop {
            match self.leaving.recv_timeout(POLL) {
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => return,
                Ok(done) => {
                    self.leave();
                    let _ = done.send(());
                    return;
                }
            }
            if installed_version(&self.installation) != VERSION {
                // Somebody else updated. The programs of that version take over.
                return;
            }
            self.read_settings();
            match self.store.take_request() {
                Some(Request::Install { viewer }) => {
                    install = Some(Options {
                        quiet: false,
                        viewer,
                    });
                    if self.ready.is_none() {
                        self.asked = true;
                        self.next_check = Instant::now();
                    }
                }
                Some(Request::Check) => {
                    self.asked = true;
                    self.next_check = Instant::now();
                }
                None => {}
            }
            if Instant::now() >= self.next_check {
                self.check(install.is_some());
                self.asked = false;
                self.next_idle = Instant::now();
                self.next_check = Instant::now() + CHECK_INTERVAL + jitter();
                // Someone may have changed their mind during the download.
                self.read_settings();
                if self.ready.is_none() {
                    install = None;
                }
            }
            if self.ready.is_some() && (install.is_some() || Instant::now() >= self.next_idle) {
                self.next_idle = Instant::now() + IDLE_POLL;
                if self.install_or_wait(install.take()) {
                    return;
                }
            }
        }
    }

    /// Takes in what a person chose. Another channel means another download.
    fn read_settings(&mut self) {
        let settings = self.store.settings();
        if settings == self.settings {
            return;
        }
        if settings.channel() != self.settings.channel() {
            self.forget();
            self.next_check = Instant::now();
            self.asked = true;
        }
        self.settings = settings;
        self.next_idle = Instant::now();
    }

    fn log(&self, text: &str) {
        (self.hooks.log)(text);
    }

    fn report(&self, status: &Status) {
        if let Err(err) = self.store.set_report(status, Some(self.automatic())) {
            self.log(&format!("{err:#}"));
        }
    }

    fn automatic(&self) -> bool {
        self.settings.automatic.unwrap_or(self.hooks.automatic)
    }

    /// Picks up where the last updater stopped.
    fn resume(&mut self) {
        // From before; whoever asked has seen that nothing came of it.
        let _ = self.store.take_request();
        self.finish();
        if let Some(outcome) = self
            .store
            .outcome()
            .filter(|o| o.from == VERSION && now_unix().saturating_sub(o.at) < OUTCOME_IS_NEWS_SECS)
        {
            if outcome.error.is_some() && !outcome.went_back {
                // Installing failed, and that started this program again. Not at once, or it
                // would go on like that.
                self.next_check = Instant::now() + CHECK_INTERVAL + jitter();
            }
            if let Some(message) = outcome.error {
                self.report(&Status::Failed {
                    message,
                    since: outcome.at,
                    went_back: outcome.went_back,
                });
                return;
            }
        }
        self.report(&Status::Unknown);
        let Some(Pending { manifest, since }) = self.store.pending() else {
            return;
        };
        let wanted = manifest.channel == self.settings.channel()
            && self.settings.skip.as_ref() != Some(&manifest.version)
            && offer(VERSION, manifest.channel, &manifest.version) == Offer::Update;
        let path = self.store.staging().join(manifest.file_name());
        let package = manifest
            .package()
            .filter(|_| wanted)
            .and_then(|p| Verified::open(&path, &manifest.version, p).ok());
        match package {
            Some(package) => {
                self.ready = Some(Ready {
                    manifest,
                    since,
                    _package: package,
                });
                // Just started: something may be about to connect.
                self.next_idle = Instant::now() + FIRST_CHECK;
                self.show_ready(Vec::new());
            }
            None => self.forget(),
        }
    }

    /// Has an update finished that was interrupted, for example by a power cut.
    fn finish(&mut self) {
        let finished = apply::start_unfinished(&self.installation, &self.store)
            .and_then(|id| id.map_or(Ok(None), |id| self.wait(&id)));
        match finished {
            Ok(Some(outcome)) => self.log(&format!(
                "finished an interrupted update to {}: {}",
                outcome.to,
                outcome.error.as_deref().unwrap_or("it works")
            )),
            Ok(None) => {}
            Err(err) => self.log(&format!("could not finish an interrupted update: {err:#}")),
        }
    }

    fn forget(&mut self) {
        self.ready = None;
        let _ = self.store.set_pending(None);
    }

    fn check(&mut self, install: bool) {
        if self.asked {
            self.report(&Status::Checking);
        }
        match self.look(install) {
            Ok(status) => {
                self.failing_since = None;
                if let Some(status) = status {
                    self.report(&status);
                }
            }
            Err(err) => {
                self.log(&format!("update check failed: {err:#}"));
                let since = *self.failing_since.get_or_insert_with(now_unix);
                if self.ready.is_none() || self.asked {
                    self.report(&Status::Failed {
                        message: format!("{err:#}"),
                        since,
                        went_back: false,
                    });
                }
            }
        }
    }

    /// Asks the channel and downloads what it has. Returns what to show, or `None` when there
    /// is something to install. A version that was undone comes back only when someone asks to
    /// `install`, not just to check.
    fn look(&mut self, install: bool) -> Result<Option<Status>> {
        let channel = self.settings.channel();
        let manifest = match download::check(VERSION, channel)? {
            Offered::Update(manifest) => *manifest,
            other => {
                // Also when what was ready has been withdrawn.
                self.forget();
                return Ok(Some(match other {
                    Offered::WaitForStable => Status::WaitingForStable,
                    _ => Status::UpToDate {
                        checked: now_unix(),
                    },
                }));
            }
        };
        let version = manifest.version.clone();
        if !install && self.settings.skip.as_ref() == Some(&version) {
            self.forget();
            return Ok(Some(match self.store.outcome() {
                Some(outcome) if outcome.went_back && outcome.to == version => Status::Failed {
                    message: outcome.error.unwrap_or_default(),
                    since: outcome.at,
                    went_back: true,
                },
                _ => Status::UpToDate {
                    checked: now_unix(),
                },
            }));
        }
        if self
            .ready
            .as_ref()
            .is_some_and(|r| r.manifest.version == version)
        {
            return Ok(None);
        }
        if !self.asked && system::metered() {
            return Ok(Some(Status::Available { version }));
        }
        let total = manifest.package().map_or(0, |p| p.size);
        let show = |done| {
            self.report(&Status::Downloading {
                version: version.clone(),
                done,
                total,
            });
        };
        show(0);
        let mut shown = Instant::now();
        let package = download::download(&manifest, &self.store.staging(), |done| {
            if shown.elapsed() > Duration::from_millis(500) {
                shown = Instant::now();
                show(done);
            }
            !matches!(
                self.leaving.try_recv(),
                Err(std::sync::mpsc::TryRecvError::Disconnected)
            )
        })?;
        self.log(&format!("downloaded and verified {version}"));
        let since = now_unix();
        self.store.set_pending(Some(&Pending {
            manifest: manifest.clone(),
            since,
        }))?;
        self.ready = Some(Ready {
            manifest,
            since,
            _package: package,
        });
        Ok(None)
    }

    /// What installing now would interrupt.
    fn in_use(&self) -> Vec<String> {
        let viewers =
            peet_control::blocking_status().map(|host| host.map_or(0, |h| h.sessions.len()));
        let mut found = match viewers {
            Ok(0) => Vec::new(),
            Ok(1) => vec!["a connected viewer".to_string()],
            Ok(n) => vec![format!("{n} connected viewers")],
            // Somebody may be connected to it.
            Err(_) => vec!["a host that does not answer".to_string()],
        };
        found.extend(system::blockers(&self.installation));
        for other in (self.hooks.in_use)() {
            if !found.contains(&other) {
                found.push(other);
            }
        }
        found
    }

    fn show_ready(&self, waiting_for: Vec<String>) {
        if let Some(ready) = &self.ready {
            self.report(&Status::Ready {
                version: ready.manifest.version.clone(),
                automatic: self.automatic(),
                since: ready.since,
                waiting_for,
            });
        }
    }

    /// Installs what is ready if someone asked for it or nothing is in use. Returns whether
    /// this program's version is no longer the installed one.
    fn install_or_wait(&mut self, asked: Option<Options>) -> bool {
        let options = if let Some(options) = asked {
            options
        } else {
            let in_use = self.in_use();
            if !self.automatic() || !in_use.is_empty() {
                self.show_ready(in_use);
                return false;
            }
            Options {
                quiet: true,
                viewer: false,
            }
        };
        let result = self.start(options).and_then(|id| self.wait(&id));
        let (message, went_back) = match result {
            Ok(Some(outcome)) if outcome.postponed => {
                (self.hooks.still_here)();
                self.show_ready(self.in_use());
                return false;
            }
            Ok(Some(Outcome {
                error: Some(error),
                went_back,
                ..
            })) => (error, went_back),
            Ok(_) => return true,
            Err(err) => (format!("{err:#}"), false),
        };
        self.log(&format!("not updated: {message}"));
        (self.hooks.still_here)();
        // The download is still there, for the next check or for whoever asks again.
        self.ready = None;
        self.report(&Status::Failed {
            message,
            since: now_unix(),
            went_back,
        });
        false
    }

    /// Returns the attempt's ID.
    fn start(&self, options: Options) -> Result<String> {
        let Some(ready) = &self.ready else {
            anyhow::bail!("nothing to install");
        };
        self.log(&format!("installing {}", ready.manifest.version));
        self.report(&Status::Installing {
            version: ready.manifest.version.clone(),
        });
        (self.hooks.before_install)();
        apply::start(&self.installation, &self.store, &ready.manifest, options)
    }

    /// Waits for the installation to end. Usually it ends this program first. `None` when
    /// something else does.
    fn wait(&self, id: &str) -> Result<Option<Outcome>> {
        apply::wait(&self.store, id, INSTALL_TIMEOUT, |pause| {
            !matches!(
                self.leaving.recv_timeout(pause),
                Err(RecvTimeoutError::Disconnected)
            )
        })
    }

    /// This program ends, and it was what kept the update waiting.
    fn leave(&mut self) {
        self.read_settings();
        if !self.automatic() || self.ready.is_none() {
            return;
        }
        let idle = peet_control::blocking_status()
            .is_ok_and(|host| host.is_none_or(|host| host.sessions.is_empty()));
        if idle && system::blockers(&self.installation).is_empty() {
            let result = self.start(Options {
                quiet: true,
                viewer: false,
            });
            if let Err(err) = result {
                self.log(&format!("not updated: {err:#}"));
            }
        }
    }
}

fn jitter() -> Duration {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| u64::from(d.subsec_nanos()));
    Duration::from_secs(nanos % CHECK_JITTER_SECS)
}

/// Turns reports into the few things worth a notification.
#[derive(Debug, Default)]
pub struct Notices {
    /// Someone wants to know how the check that runs now ends.
    asked: bool,
    /// What was told already, by version or by the time it began.
    told: Option<String>,
}

/// After this long waiting, say what is in the way.
const NAG_AFTER_SECS: u64 = 3 * 24 * 60 * 60;
/// Failures are quiet until they have lasted this long.
const FAILURE_AFTER_SECS: u64 = 24 * 60 * 60;

impl Notices {
    /// Someone asked for a check: tell them how it ends.
    pub fn ask(&mut self) {
        self.asked = true;
    }

    /// A title and text, if `status` is worth one. Call it whenever the report changes.
    pub fn next(&mut self, status: &Status, channel: Channel) -> Option<(String, String)> {
        let now = now_unix();
        let asked = self.asked;
        if !matches!(
            status,
            Status::Checking | Status::Downloading { .. } | Status::Unknown
        ) {
            self.asked = false;
        }
        let (key, title, text) = match status {
            Status::UpToDate { .. } if asked => {
                return Some((
                    "PeetConnect is up to date".into(),
                    format!(
                        "{VERSION} is the newest version on the {} channel.",
                        channel.title()
                    ),
                ))
            }
            Status::WaitingForStable if asked => {
                return Some((
                    "PeetConnect stays on this version for now".into(),
                    format!(
                    "{VERSION} is newer than the last stable release. It moves to the next one."
                ),
                ))
            }
            Status::Failed {
                message,
                since,
                went_back,
            } => {
                let lasting = now.saturating_sub(*since);
                let news = if *went_back {
                    lasting < OUTCOME_IS_NEWS_SECS
                } else {
                    lasting > FAILURE_AFTER_SECS
                };
                if !news && !asked {
                    return None;
                }
                (
                    format!("failed {since}"),
                    "PeetConnect could not update".to_string(),
                    message.clone(),
                )
            }
            Status::Ready {
                version,
                automatic: true,
                since,
                waiting_for,
            } if !waiting_for.is_empty() && now.saturating_sub(*since) > NAG_AFTER_SECS => (
                format!("waiting {version}"),
                format!("PeetConnect {version} is waiting to install"),
                format!(
                    "It installs once nothing is in use, but {} has been running for days. \
                     Choose \"Install now\" in the tray menu to update anyway.",
                    waiting_for.join(" and ")
                ),
            ),
            Status::Ready {
                version,
                automatic: false,
                ..
            } => (
                format!("ready {version}"),
                format!("PeetConnect {version} is ready to install"),
                "Choose \"Install now\" in the tray menu when it suits you.".to_string(),
            ),
            _ => return None,
        };
        if self.told.as_ref() == Some(&key) && !asked {
            return None;
        }
        self.told = Some(key);
        Some((title, text))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn notices_are_few() {
        let mut notices = Notices::default();
        let mut next = |status: &Status| {
            notices
                .next(status, Channel::Stable)
                .map(|(title, _)| title)
        };
        let failed = |ago, went_back| Status::Failed {
            message: "no network".into(),
            since: now_unix() - ago,
            went_back,
        };
        assert_eq!(next(&Status::UpToDate { checked: 1 }), None);
        assert_eq!(next(&failed(60, false)), None);
        let long = failed(2 * 24 * 60 * 60, false);
        assert!(next(&long).is_some());
        assert_eq!(next(&long), None);
        assert!(next(&failed(5, true)).is_some());

        let waiting = |days: u64| Status::Ready {
            version: "9.0.0".into(),
            automatic: true,
            since: now_unix() - days * 24 * 60 * 60,
            waiting_for: vec!["the viewer".into()],
        };
        assert_eq!(next(&waiting(1)), None);
        assert!(next(&waiting(4)).is_some());
        assert_eq!(next(&waiting(4)), None);
    }

    #[test]
    fn whoever_asks_is_answered_once() {
        let mut notices = Notices::default();
        notices.ask();
        let mut next = |status: &Status| notices.next(status, Channel::Stable);
        assert_eq!(next(&Status::Checking), None);
        assert!(next(&Status::UpToDate { checked: 1 }).is_some());
        assert_eq!(next(&Status::UpToDate { checked: 2 }), None);
    }

    fn updater(store: &Store) -> (Updater, Sender<Sender<()>>) {
        let (leave, leaving) = std::sync::mpsc::channel();
        let updater = Updater {
            installation: Installation {
                scope: crate::Scope::User,
                dir: store.dir().to_path_buf(),
            },
            hooks: Hooks::default(),
            settings: store.settings(),
            leaving,
            next_check: Instant::now() + FIRST_CHECK,
            next_idle: Instant::now(),
            asked: false,
            failing_since: None,
            ready: None,
            _lock: store.lock().unwrap().unwrap(),
            store: store.clone(),
        };
        (updater, leave)
    }

    fn failed(went_back: bool) -> Outcome {
        Outcome {
            id: "1".into(),
            from: VERSION.into(),
            to: "9.9.9".into(),
            error: Some("no room".into()),
            went_back,
            postponed: false,
            failures: u32::from(!went_back),
            at: now_unix(),
        }
    }

    #[test]
    fn a_failed_installation_is_not_tried_again_at_once() {
        let temporary = crate::store::tests::Temporary::new("again");
        let store = &temporary.0;
        let (mut updater, _leave) = updater(store);
        store.set_outcome(&failed(false)).unwrap();
        updater.resume();
        assert!(updater.next_check > Instant::now() + CHECK_INTERVAL / 2);
        assert!(matches!(
            store.report().status,
            Status::Failed {
                went_back: false,
                ..
            }
        ));
    }

    #[test]
    fn another_channel_drops_what_was_ready() {
        let temporary = crate::store::tests::Temporary::new("channel");
        let store = &temporary.0;
        let (mut updater, _leave) = updater(store);
        let package = store.dir().join("package");
        std::fs::write(&package, b"hello").unwrap();
        let about = crate::Package {
            url: String::new(),
            sha256: "2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824".into(),
            size: 5,
        };
        updater.ready = Some(Ready {
            manifest: Manifest {
                version: "9.9.9".into(),
                published: String::new(),
                notes: String::new(),
                channel: Channel::Stable,
                installer: about.clone(),
                linux: Some(about.clone()),
            },
            since: 0,
            _package: Verified::open(&package, "9.9.9", &about).unwrap(),
        });
        store.change(|s| s.automatic = Some(false)).unwrap();
        updater.read_settings();
        assert!(updater.ready.is_some() && !updater.automatic());
        store.change(|s| s.channel = Some(Channel::Canary)).unwrap();
        updater.read_settings();
        assert!(updater.ready.is_none());
        assert!(updater.asked && updater.next_check <= Instant::now());
    }
}
