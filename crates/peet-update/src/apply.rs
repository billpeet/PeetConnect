//! Installing a download, from outside the programs it replaces, and going back when the new
//! version does not work.
//!
//! The updater writes a [`Plan`] and starts `peet update --apply <plan>`, which outlives it. From
//! before the first change until the outcome is known there is also an [`Unfinished`]. If this
//! program dies in between, say with the power, the next updater to start finds that and has it
//! finished ([`start_unfinished`]).

use std::fmt::Display;
use std::fs::{self, File};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::store::{self, Outcome, Store};
use crate::{now_unix, Installation, Manifest, Scope, Verified, VERSION};

#[cfg_attr(windows, path = "apply/windows.rs")]
#[cfg_attr(not(windows), path = "apply/linux.rs")]
mod system;

#[cfg(target_os = "linux")]
pub use system::restart_host;

/// How long a new host gets to answer.
const HOST_TIMEOUT: Duration = Duration::from_secs(90);
/// How long it must then stay.
const SETTLE: Duration = Duration::from_secs(10);
/// How long the version before gets to be back.
const BACK_TIMEOUT: Duration = Duration::from_secs(30);
/// How long the program that installs gets to start.
const START_TIMEOUT: Duration = Duration::from_secs(15);
/// A version that could not be installed this many times in a row is not tried again by itself.
const TRIES: u32 = 3;

/// What to install, and over what.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct Plan {
    /// Tells attempts apart.
    #[serde(default)]
    id: String,
    manifest: Manifest,
    from: String,
    scope: Scope,
    dir: PathBuf,
    /// Nobody asked for it just now: show nothing, and leave it if something is in use after
    /// all.
    quiet: bool,
    /// Open the viewer afterwards (Windows, where it has to be closed).
    viewer: bool,
}

/// How to install.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Options {
    /// Nobody asked for it just now, so show nothing.
    pub quiet: bool,
    /// Open the viewer afterwards, if installing closes it.
    pub viewer: bool,
}

/// What ran before, and has to run again.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct Before {
    service: bool,
    tray: bool,
    host: bool,
    /// The sessions whose trays the service closed for this (Windows).
    closed_trays: Option<String>,
}

/// An installation that has begun to change things.
#[derive(Debug, Serialize, Deserialize)]
struct Unfinished {
    plan: Plan,
    before: Before,
}

/// How an installation ended, other than by an error that says nothing about the version.
enum End {
    Works,
    /// Why it did not work. The version before is back.
    WentBack(String),
    /// Something is in use, so nothing was done.
    Postponed,
}

fn unfinished(store: &Store) -> PathBuf {
    store.staging().join("unfinished.json")
}

/// Starts installing what was downloaded into the store. Returns the attempt's ID, for [`wait`].
pub fn start(
    installation: &Installation,
    store: &Store,
    manifest: &Manifest,
    options: Options,
) -> Result<String> {
    anyhow::ensure!(!store.installing(), "another update is being installed");
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let plan = Plan {
        id: format!("{nanos}-{}", std::process::id()),
        manifest: manifest.clone(),
        from: VERSION.to_string(),
        scope: installation.scope,
        dir: installation.dir.clone(),
        quiet: options.quiet,
        viewer: options.viewer,
    };
    let path = store.staging().join(format!("apply-{}.json", plan.id));
    store::write(&path, &plan)?;
    system::start(installation, store, &path).inspect_err(|_| {
        let _ = fs::remove_file(&path);
    })?;
    Ok(plan.id)
}

/// Has an installation finished that stopped halfway, if there is one. Returns its ID.
pub(crate) fn start_unfinished(
    installation: &Installation,
    store: &Store,
) -> Result<Option<String>> {
    let path = unfinished(store);
    let Some(found) = store::read::<Unfinished>(&path) else {
        return Ok(None);
    };
    system::start(installation, store, &path)?;
    Ok(Some(found.plan.id))
}

/// Waits for an attempt to end. `pause` waits for as long as it is told, and returns false to
/// give up; the result is `None` then.
pub fn wait(
    store: &Store,
    id: &str,
    timeout: Duration,
    mut pause: impl FnMut(Duration) -> bool,
) -> Result<Option<Outcome>> {
    let started = Instant::now();
    let ended = || store.outcome().filter(|outcome| outcome.id == id);
    loop {
        if let Some(outcome) = ended() {
            return Ok(Some(outcome));
        }
        if started.elapsed() > START_TIMEOUT && !store.installing() {
            // It may have ended just now.
            if let Some(outcome) = ended() {
                return Ok(Some(outcome));
            }
            anyhow::bail!("installing stopped before it was done; {}", see_log(store));
        }
        anyhow::ensure!(
            started.elapsed() < timeout,
            "installing did not finish; {}",
            see_log(store)
        );
        if !pause(Duration::from_millis(500)) {
            return Ok(None);
        }
    }
}

fn see_log(store: &Store) -> String {
    format!("see {}", store.staging().join("apply.log").display())
}

/// `peet update --apply <plan>`.
pub fn run(path: &Path) -> Result<()> {
    let again: Option<Unfinished> = store::read(path);
    let plan = match &again {
        Some(unfinished) => unfinished.plan.clone(),
        None => store::read(path)
            .with_context(|| format!("no update to install in {}", path.display()))?,
    };
    let store = Store::of(&Installation {
        scope: plan.scope,
        dir: plan.dir.clone(),
    });
    let _lock = lock(&store)?;
    let version = plan.manifest.version.clone();
    let log = Log::open(&store.staging().join("apply.log"));
    let result = if let Some(unfinished) = &again {
        // Somebody else may have finished it while we waited for the lock.
        if !path.exists() {
            return Ok(());
        }
        log.line(format_args!("finishing {version} over {}", plan.from));
        system::finish(unfinished, &store, &log)
    } else {
        let _ = fs::remove_file(path);
        log.line(format_args!("installing {version} over {}", plan.from));
        plan.manifest
            .package()
            .context("no package")
            .and_then(|package| {
                let file = store.staging().join(plan.manifest.file_name());
                Verified::open(&file, &version, package)
            })
            .and_then(|package| system::install(&plan, &store, &package, &log))
    };
    let failures = match &result {
        Err(_) => store
            .outcome()
            .filter(|last| last.to == version)
            .map_or(1, |last| last.failures + 1),
        Ok(_) => 0,
    };
    if failures >= TRIES || matches!(result, Ok(End::WentBack(_))) {
        // Not again by itself: it would only fail again.
        if let Err(err) = store.change(|settings| settings.skip = Some(version.clone())) {
            log.line(format_args!("{err:#}"));
        }
    }
    let error = match &result {
        Ok(End::Works | End::Postponed) => None,
        Ok(End::WentBack(why)) => Some(format!(
            "PeetConnect {version} did not work here, so {} is back: {why}",
            plan.from
        )),
        Err(err) => Some(format!("{err:#}")),
    };
    let postponed = matches!(result, Ok(End::Postponed));
    match &error {
        None if postponed => log.line("something is in use; not now"),
        None => log.line(format_args!("{version} works")),
        Some(error) => log.line(error),
    }
    store.set_outcome(&Outcome {
        id: plan.id,
        from: plan.from,
        to: version,
        went_back: matches!(result, Ok(End::WentBack(_))),
        postponed,
        failures,
        error,
        at: now_unix(),
    })?;
    let _ = fs::remove_file(unfinished(&store));
    Ok(())
}

/// Others look whether the lock is free by taking it for a moment, so one try is not enough.
fn lock(store: &Store) -> Result<File> {
    for _ in 0..30 {
        if let Some(lock) = store.lock_apply()? {
            return Ok(lock);
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    anyhow::bail!("another update is being installed")
}

/// Notes that things are about to change.
fn begin(plan: &Plan, before: &Before, store: &Store) -> Result<()> {
    store::write(
        &unfinished(store),
        &Unfinished {
            plan: plan.clone(),
            before: before.clone(),
        },
    )
}

/// Whether a host runs, and is one that `ours` says comes back. One that does not answer counts.
/// `None` when an installation nobody is waiting for would interrupt someone.
fn look_at_host(quiet: bool, ours: impl Fn(Option<u32>) -> bool) -> Option<bool> {
    match peet_control::blocking_status() {
        Ok(None) => Some(false),
        Ok(Some(host)) if quiet && !host.sessions.is_empty() => None,
        Ok(Some(host)) => Some(ours(Some(host.pid))),
        Err(_) if quiet => None,
        Err(_) => Some(ours(None)),
    }
}

/// Waits until the new version is seen to work. `host`: a host has to answer. `others`: what else
/// has to be so.
fn wait_until_works(version: &str, host: bool, others: impl Fn() -> Result<()>) -> Result<()> {
    // The host's process, to see whether it is still the same one later.
    let look = || -> Result<Option<u32>> {
        others()?;
        if host {
            host_of(version).map(Some)
        } else {
            Ok(None)
        }
    };
    let first = until(HOST_TIMEOUT, look)?;
    std::thread::sleep(SETTLE);
    let second = look().context("it stopped again")?;
    anyhow::ensure!(first == second, "the host stopped and started again");
    Ok(())
}

/// Says so, in the reason for going back, if the host of the version before is not there again.
fn back_again(why: &anyhow::Error, version: &str, host: bool) -> End {
    let mut text = format!("{why:#}");
    if host {
        if let Err(err) = until(BACK_TIMEOUT, || host_of(version)) {
            text = format!("{text}. The host is not running again: {err:#}");
        }
    }
    End::WentBack(text)
}

/// The process of the running host, which has to be `version`.
fn host_of(version: &str) -> Result<u32> {
    let status = peet_control::blocking_status()
        .ok()
        .flatten()
        .context("the host does not answer")?;
    anyhow::ensure!(
        status.version == version,
        "the host is still version {}",
        status.version
    );
    Ok(status.pid)
}

fn until<T>(timeout: Duration, look: impl Fn() -> Result<T>) -> Result<T> {
    let deadline = Instant::now() + timeout;
    loop {
        match look() {
            Err(_) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(500));
            }
            result => return result,
        }
    }
}

/// What happened, for whoever has to find out why.
struct Log(Option<File>);

impl Log {
    fn open(path: &Path) -> Self {
        if fs::metadata(path).is_ok_and(|m| m.len() > 1024 * 1024) {
            let _ = fs::remove_file(path);
        }
        Self(File::options().create(true).append(true).open(path).ok())
    }

    fn line(&self, text: impl Display) {
        if let Some(mut file) = self.0.as_ref() {
            let _ = writeln!(file, "{} {text}", now_unix());
        }
    }
}
