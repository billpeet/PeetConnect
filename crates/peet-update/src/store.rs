//! What the updater keeps on disk, for every program of an installation to see.
//!
//! In a user's own copy that is `%LOCALAPPDATA%\PeetConnect` or `~/.local/share/PeetConnect`. In
//! a copy for everyone on a Windows computer it is `%ProgramData%\PeetConnect`, which only
//! administrators and the service can write to, and `updates/` is in the program's own folder: what
//! is in there gets run as SYSTEM, and anybody could have made a folder in `%ProgramData%` first.
//!
//! | File | |
//! | --- | --- |
//! | `update-settings.json` | [`Settings`] |
//! | `update.json` | [`Report`], what the updater is doing |
//! | `update-request` | something a person asked for ([`Request`]), taken by the updater |
//! | `update.lock` | held by the one program that is the updater |
//! | `updates/` | the download, and what [`crate::apply`] needs |

use std::fs::{self, File, TryLockError};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use crate::{system, Channel, Installation, Manifest, Scope, Status, VERSION};

/// What a person can choose.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    /// `None` until someone chooses: the channel of the version that is installed.
    pub channel: Option<Channel>,
    /// Install without asking once nothing is in use. `None`: yes, unless the program that
    /// updates has a setting of its own for it.
    pub automatic: Option<bool>,
    /// A version that did not work here; the updater does not try it again by itself.
    pub skip: Option<String>,
}

impl Settings {
    pub fn channel(&self) -> Channel {
        self.channel.unwrap_or_else(|| Channel::of(VERSION))
    }

    pub fn automatic(&self) -> bool {
        self.automatic.unwrap_or(true)
    }
}

/// The updater's state.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Report {
    /// The version that wrote this.
    #[serde(default)]
    pub current: String,
    pub status: Status,
    /// Whether the updater installs without asking, as it sees it.
    #[serde(default)]
    pub automatic: Option<bool>,
    /// Unix seconds.
    #[serde(default)]
    pub at: u64,
}

/// Something to do now.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Request {
    /// Look for a new version, and download it even over a metered connection.
    Check,
    /// Install what is ready, whatever is in use; look first if nothing is.
    Install {
        /// Open the viewer afterwards, if installing closes it.
        viewer: bool,
    },
}

/// A download that is waiting, so that it need not be fetched again after a restart.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Pending {
    pub manifest: Manifest,
    /// Unix seconds when it was downloaded.
    pub since: u64,
}

/// How the last installation went.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Outcome {
    /// Of the attempt ([`crate::apply::start`]).
    #[serde(default)]
    pub id: String,
    pub from: String,
    pub to: String,
    /// Why it failed.
    pub error: Option<String>,
    /// It was installed, and did not work. The version before is back.
    pub went_back: bool,
    /// Nothing was done: something was in use after all.
    #[serde(default)]
    pub postponed: bool,
    /// How many times in a row this version could not be installed.
    #[serde(default)]
    pub failures: u32,
    /// Unix seconds.
    pub at: u64,
}

/// The files of one installation.
#[derive(Debug, Clone)]
pub struct Store {
    dir: PathBuf,
    staging: PathBuf,
    /// For what this user was told.
    told: PathBuf,
    scope: Scope,
}

impl Store {
    pub fn of(installation: &Installation) -> Self {
        let dir = system::data_dir(installation.scope);
        Self {
            staging: match installation.scope {
                Scope::User => dir.join("updates"),
                Scope::Machine => installation.dir.join("updates"),
            },
            told: system::data_dir(Scope::User),
            dir,
            scope: installation.scope,
        }
    }

    #[cfg(test)]
    pub(crate) fn at(dir: &Path, scope: Scope) -> Self {
        Self {
            dir: dir.to_path_buf(),
            staging: dir.join("updates"),
            told: dir.to_path_buf(),
            scope,
        }
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Where downloads go.
    pub fn staging(&self) -> PathBuf {
        self.staging.clone()
    }

    /// Whether this program may install updates, which for a copy for everyone takes an
    /// administrator.
    pub fn can_install(&self) -> bool {
        let probe = self
            .staging
            .join(format!("probe-{}.tmp", std::process::id()));
        fs::create_dir_all(&self.staging)
            .and_then(|()| fs::write(&probe, []))
            .and_then(|()| fs::remove_file(&probe))
            .is_ok()
    }

    pub fn settings(&self) -> Settings {
        let path = self.dir.join("update-settings.json");
        let mut settings: Settings = read(&path).unwrap_or_default();
        if settings.automatic.is_none() && self.scope == Scope::User {
            settings.automatic = system::earlier_automatic();
        }
        settings
    }

    /// Changes the settings. In a copy for everyone that takes an administrator.
    pub fn change(&self, change: impl FnOnce(&mut Settings)) -> Result<()> {
        let mut settings = self.settings();
        change(&mut settings);
        write(&self.dir.join("update-settings.json"), &settings)
    }

    /// What the updater is doing.
    pub fn report(&self) -> Report {
        read(&self.dir.join("update.json")).unwrap_or_default()
    }

    pub fn set_report(&self, status: &Status, automatic: Option<bool>) -> Result<()> {
        write(
            &self.dir.join("update.json"),
            &Report {
                current: VERSION.to_string(),
                status: status.clone(),
                automatic,
                at: crate::now_unix(),
            },
        )
    }

    /// Asks whichever program is the updater to do something.
    pub fn request(&self, request: Request) -> Result<()> {
        write(&self.dir.join("update-request"), &request)
    }

    pub(crate) fn take_request(&self) -> Option<Request> {
        let path = self.dir.join("update-request");
        let request = read(&path);
        if request.is_some() {
            let _ = fs::remove_file(&path);
        }
        request
    }

    pub(crate) fn pending(&self) -> Option<Pending> {
        read(&self.staging().join("pending.json"))
    }

    pub(crate) fn set_pending(&self, pending: Option<&Pending>) -> Result<()> {
        let path = self.staging().join("pending.json");
        if let Some(pending) = pending {
            write(&path, pending)
        } else {
            let _ = fs::remove_file(path);
            Ok(())
        }
    }

    /// How the last installation went.
    pub fn outcome(&self) -> Option<Outcome> {
        read(&self.staging().join("outcome.json"))
    }

    pub(crate) fn set_outcome(&self, outcome: &Outcome) -> Result<()> {
        write(&self.staging().join("outcome.json"), outcome)
    }

    /// Makes this program the updater until the lock is dropped, if no other is.
    pub(crate) fn lock(&self) -> Result<Option<File>> {
        self.lock_file("update.lock")
    }

    /// Held while an update is being installed.
    pub(crate) fn lock_apply(&self) -> Result<Option<File>> {
        self.lock_file("apply.lock")
    }

    /// Whether an update is being installed, or has not proved itself yet.
    pub fn installing(&self) -> bool {
        matches!(self.lock_apply(), Ok(None))
    }

    fn lock_file(&self, name: &str) -> Result<Option<File>> {
        fs::create_dir_all(&self.dir)
            .with_context(|| format!("creating {}", self.dir.display()))?;
        let path = self.dir.join(name);
        let file = File::options()
            .create(true)
            .truncate(false)
            .write(true)
            .open(&path)
            .with_context(|| format!("opening {}", path.display()))?;
        match file.try_lock() {
            Ok(()) => Ok(Some(file)),
            Err(TryLockError::WouldBlock) => Ok(None),
            Err(TryLockError::Error(err)) => {
                Err(err).with_context(|| format!("locking {}", path.display()))
            }
        }
    }

    /// Notes this version as the one last run, and returns the version before it if that was
    /// another, so that a program can say once what it was updated from.
    pub fn take_upgrade(&self) -> Option<String> {
        // In a copy for everyone each user is told, and may not write to its folder.
        let path = self.told.join("last-version");
        let before = fs::read_to_string(&path).ok();
        let before = before.as_deref().map(str::trim);
        if before != Some(VERSION) {
            let _ = fs::create_dir_all(&self.told);
            let _ = fs::write(&path, VERSION);
        }
        before.filter(|b| *b != VERSION).map(str::to_string)
    }
}

pub(crate) fn read<T: DeserializeOwned>(path: &Path) -> Option<T> {
    serde_json::from_slice(&fs::read(path).ok()?).ok()
}

/// Writes beside the file and renames, so nobody reads half of it.
pub(crate) fn write(path: &Path, value: &impl Serialize) -> Result<()> {
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    }
    let temporary = path.with_extension(format!("{}.tmp", std::process::id()));
    fs::write(&temporary, serde_json::to_vec_pretty(value)?)
        .and_then(|()| fs::rename(&temporary, path))
        .with_context(|| format!("writing {}", path.display()))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// A store in a folder of its own, removed afterwards.
    pub struct Temporary(pub Store);

    impl Temporary {
        pub fn new(name: &str) -> Self {
            let dir = std::env::temp_dir().join(format!("peet-{name}-{}", std::process::id()));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).unwrap();
            // Not the user's own scope, which can bring a setting of theirs along.
            Self(Store::at(&dir, Scope::Machine))
        }
    }

    impl Drop for Temporary {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0.dir);
        }
    }

    #[test]
    fn settings_survive_and_default() {
        let store = &Temporary::new("settings").0;
        assert_eq!(store.settings(), Settings::default());
        assert!(store.settings().automatic());
        store.change(|s| s.channel = Some(Channel::Canary)).unwrap();
        store.change(|s| s.automatic = Some(false)).unwrap();
        let settings = store.settings();
        assert_eq!(settings.channel(), Channel::Canary);
        assert!(!settings.automatic());
    }

    #[test]
    fn one_updater_and_requests_are_taken_once() {
        let store = &Temporary::new("lock").0;
        let held = store.lock().unwrap();
        assert!(held.is_some());
        assert!(store.lock().unwrap().is_none());
        drop(held);
        assert!(store.lock().unwrap().is_some());

        assert_eq!(store.take_request(), None);
        store.request(Request::Install { viewer: true }).unwrap();
        assert_eq!(
            store.take_request(),
            Some(Request::Install { viewer: true })
        );
        assert_eq!(store.take_request(), None);
    }

    #[test]
    fn an_upgrade_is_told_once() {
        let store = &Temporary::new("upgrade").0;
        assert_eq!(store.take_upgrade(), None);
        fs::write(store.dir().join("last-version"), "0.0.1").unwrap();
        assert_eq!(store.take_upgrade().as_deref(), Some("0.0.1"));
        assert_eq!(store.take_upgrade(), None);
    }
}
