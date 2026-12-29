//! Installing on Windows: the installer closes what runs, replaces it and starts it again. It
//! keeps nothing of the version before, so that is copied first.

use std::fs;
use std::path::Path;
use std::process::Command;
use std::time::Duration;

use anyhow::{Context, Result};

use super::{wait_until_works, Log, Plan};
use crate::store::Store;
use crate::system::{self, CLOSED_TRAYS};
use crate::{Installation, Scope, Verified};

/// What the installer replaces.
const FILES: [&str; 4] = [
    "peet-tray.exe",
    "peet-host.exe",
    "peet-viewer.exe",
    "peet.exe",
];

pub(super) fn start(installation: &Installation, store: &Store) -> Result<()> {
    let copy = store.staging().join("peet-apply.exe");
    let own = system::program(installation, "peet");
    fs::copy(&own, &copy).with_context(|| format!("copying {}", own.display()))?;
    system::detach(
        Command::new(copy)
            .args(["update", "--apply"])
            .arg(store.dir()),
    )
}

/// Installs. `Some` says why the new version did not work; the old one is back then.
pub(super) fn install(
    plan: &Plan,
    store: &Store,
    package: &Verified,
    log: &Log,
) -> Result<Option<String>> {
    let previous = store.staging().join("previous");
    let _ = fs::remove_dir_all(&previous);
    copy(&plan.dir, &previous).context("keeping the version before")?;

    let running = system::processes(&plan.dir);
    let trays: Vec<u32> = running
        .iter()
        .filter(|p| p.name.eq_ignore_ascii_case("peet-tray.exe"))
        .map(|p| p.pid)
        .collect();
    let before = Before {
        service: plan.scope == Scope::Machine && system::service_active(),
        tray: !trays.is_empty(),
        closed_trays: fs::read(store.staging().join(CLOSED_TRAYS)).ok(),
    };
    // A host someone started in a console does not come back.
    let host = peet_control::blocking_status().is_some_and(|host| {
        before.service
            || running
                .iter()
                .any(|p| p.pid == host.pid && trays.contains(&p.parent))
    });
    log.line(format_args!("{before:?}, host: {host}"));

    let installer_log = store.staging().join("install.log");
    let status = system::installer(package, plan.scope, plan.quiet, &installer_log)
        .status()
        .with_context(|| format!("starting {}", package.path.display()));
    let installed = status.and_then(|status| {
        anyhow::ensure!(
            status.success(),
            "the installer failed ({status}); its log is {}",
            installer_log.display()
        );
        Ok(())
    });
    let result = match installed {
        Ok(()) => {
            let works = try_out(&plan.dir, &package.version)
                .and_then(|()| wait_until_works(&package.version, host, || Ok(())));
            match works {
                Ok(()) => Ok(None),
                Err(err) => {
                    log.line(format_args!("does not work: {err:#}"));
                    go_back(plan, store, &previous, &before)?;
                    Ok(Some(format!("{err:#}")))
                }
            }
        }
        // Nothing wrong with the version: worth another try later.
        Err(err) => {
            go_back(plan, store, &previous, &before)?;
            Err(err)
        }
    };
    if plan.viewer {
        system::detach(&mut Command::new(plan.dir.join("peet-viewer.exe")))?;
    }
    result
}

/// What ran before.
#[derive(Debug)]
struct Before {
    service: bool,
    tray: bool,
    closed_trays: Option<Vec<u8>>,
}

fn go_back(plan: &Plan, store: &Store, previous: &Path, before: &Before) -> Result<()> {
    if before.service {
        service("Stop-Service")?;
    }
    // The last of them may need a moment to be gone.
    let mut tries = 0;
    loop {
        system::end_processes(&plan.dir);
        match copy(previous, &plan.dir) {
            Ok(()) => break,
            Err(err) if tries == 20 => return Err(err).context("putting the old version back"),
            Err(_) => tries += 1,
        }
        std::thread::sleep(Duration::from_millis(500));
    }
    system::set_listed_version(plan.scope, &plan.from);
    if before.service {
        // The service starts the trays that were closed for the update.
        if let Some(trays) = &before.closed_trays {
            fs::write(store.staging().join(CLOSED_TRAYS), trays)?;
        }
        service("Start-Service")?;
    } else if before.tray && plan.scope == Scope::User {
        system::detach(&mut Command::new(plan.dir.join("peet-tray.exe")))?;
    }
    Ok(())
}

fn copy(from: &Path, to: &Path) -> Result<()> {
    fs::create_dir_all(to).with_context(|| format!("creating {}", to.display()))?;
    for name in FILES {
        fs::copy(from.join(name), to.join(name))
            .with_context(|| format!("copying {name} to {}", to.display()))?;
    }
    Ok(())
}

/// Fails unless the console programs start and are `version`.
fn try_out(dir: &Path, version: &str) -> Result<()> {
    for name in ["peet", "peet-host"] {
        let mut command = Command::new(dir.join(format!("{name}.exe")));
        let output = system::hidden(&mut command)
            .arg("--version")
            .output()
            .with_context(|| format!("starting {name} {version}"))?;
        let text = String::from_utf8_lossy(&output.stdout);
        anyhow::ensure!(
            output.status.success() && text.split_whitespace().last() == Some(version),
            "{name} is not version {version}: {}",
            text.trim()
        );
    }
    Ok(())
}

/// Runs a PowerShell verb on the service; both wait until it is done.
fn service(verb: &str) -> Result<()> {
    let status = system::hidden(&mut Command::new("powershell.exe"))
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            verb,
            "PeetConnect",
        ])
        .status()
        .with_context(|| format!("running {verb}"))?;
    anyhow::ensure!(status.success(), "{verb} PeetConnect failed");
    Ok(())
}
