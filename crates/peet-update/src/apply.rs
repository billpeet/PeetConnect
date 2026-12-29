//! Installs a downloaded version from outside the programs it replaces, sees whether it works,
//! and puts the version before it back if not.
//!
//! [`start`] writes a [`Plan`] and starts `peet update --apply <folder>` on its own, from the
//! version in use; that is [`run`]. On Windows it runs from a copy, as the installer has to
//! replace `peet.exe` too.
//!
//! The new version works when its programs start and, if a host was running that comes back by
//! itself, that host answers with the new version and is still there ten seconds later.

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
#[cfg(not(windows))]
pub use system::restart_host;

/// How long a new host gets to answer.
const HOST_TIMEOUT: Duration = Duration::from_secs(90);
/// How long it then has to keep running.
const SETTLE: Duration = Duration::from_secs(10);

/// What to install, and where.
#[derive(Debug, Serialize, Deserialize)]
struct Plan {
    manifest: Manifest,
    from: String,
    scope: Scope,
    dir: PathBuf,
    /// Show nothing (Windows; otherwise the installer's progress window).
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

/// Starts installing what was downloaded into the store. Whether it worked ends up in
/// [`Store::outcome`].
pub fn start(
    installation: &Installation,
    store: &Store,
    manifest: &Manifest,
    options: Options,
) -> Result<()> {
    let plan = Plan {
        manifest: manifest.clone(),
        from: VERSION.to_string(),
        scope: installation.scope,
        dir: installation.dir.clone(),
        quiet: options.quiet,
        viewer: options.viewer,
    };
    store::write(&store.staging().join("apply.json"), &plan)?;
    system::start(installation, store)
}

/// `peet update --apply <folder>`.
pub fn run(dir: &Path) -> Result<()> {
    let plan: Plan = store::read(&dir.join("updates").join("apply.json"))
        .with_context(|| format!("no update to install in {}", dir.display()))?;
    let store = Store::at(dir, plan.scope);
    let Some(_lock) = store.lock_apply()? else {
        anyhow::bail!("another update is being installed");
    };
    let version = plan.manifest.version.clone();
    let log = Log::open(&store.staging().join("apply.log"));
    log.line(format_args!("installing {version} over {}", plan.from));
    let result = Verified::open(
        &store.staging().join(plan.manifest.file_name()),
        &version,
        plan.manifest.package().context("no package")?,
    )
    .and_then(|package| system::install(&plan, &store, &package, &log));
    let error = match &result {
        Ok(None) => None,
        Ok(Some(why)) => {
            // Not again by itself: it would only fail again.
            store.change(|settings| settings.skip = Some(version.clone()))?;
            Some(format!(
                "PeetConnect {version} did not work here, so {} is back: {why}",
                plan.from
            ))
        }
        Err(err) => Some(format!("{err:#}")),
    };
    match &error {
        None => log.line(format_args!("{version} works")),
        Some(error) => log.line(error),
    }
    store.set_outcome(&Outcome {
        from: plan.from,
        to: version,
        went_back: matches!(result, Ok(Some(_))),
        error,
        at: now_unix(),
    })
}

/// Waits until the new version is seen to work. `host`: a host has to answer. `others`: what else
/// has to be so.
fn wait_until_works(version: &str, host: bool, others: impl Fn() -> Result<()>) -> Result<()> {
    // The host's process, to see whether it is still the same one later.
    let look = || -> Result<Option<u32>> {
        others()?;
        if !host {
            return Ok(None);
        }
        let status = peet_control::blocking_status().context("the host does not answer")?;
        anyhow::ensure!(
            status.version == version,
            "the host is still version {}",
            status.version
        );
        Ok(Some(status.pid))
    };
    let deadline = Instant::now() + HOST_TIMEOUT;
    let first = loop {
        match look() {
            Ok(pid) => break pid,
            Err(err) if Instant::now() > deadline => return Err(err),
            Err(_) => std::thread::sleep(Duration::from_millis(500)),
        }
    };
    std::thread::sleep(SETTLE);
    let second = look().context("it stopped again")?;
    anyhow::ensure!(first == second, "the host stopped and started again");
    Ok(())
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
