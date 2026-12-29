//! Installing on Windows: the installer closes what runs, replaces it and starts it again. It
//! keeps nothing of the version before, so that is copied first.

use std::fs;
use std::path::Path;
use std::process::Command;
use std::time::Duration;

use anyhow::{Context, Result};

use super::{
    back_again, begin, look_at_host, wait_until_works, Before, End, Log, Plan, Unfinished,
};
use crate::store::Store;
use crate::system::{self, InstallProcess};
use crate::{Installation, Scope, Verified};

/// What the installer replaces.
const FILES: [&str; 4] = [
    "peet-tray.exe",
    "peet-host.exe",
    "peet-viewer.exe",
    "peet.exe",
];

pub(super) fn start(installation: &Installation, store: &Store, plan: &Path) -> Result<()> {
    let copy = store.staging().join("peet-apply.exe");
    let own = system::program(installation, "peet");
    // Not into a file that somebody may still have open.
    let _ = fs::remove_file(&copy);
    fs::copy(&own, &copy).with_context(|| format!("copying {}", own.display()))?;
    system::detach(Command::new(copy).args(["update", "--apply"]).arg(plan))
}

/// Installs.
pub(super) fn install(plan: &Plan, store: &Store, package: &Verified, log: &Log) -> Result<End> {
    let previous = store.staging().join("previous");
    let _ = fs::remove_dir_all(&previous);
    copy(&plan.dir, &previous).context("keeping the version before")?;

    let running = system::processes(&plan.dir);
    let trays = trays(&running);
    let service = plan.scope == Scope::Machine && system::service_active();
    // A host someone started in a console does not come back.
    let ours = |pid: Option<u32>| {
        service
            || pid.map_or(!trays.is_empty(), |pid| {
                running
                    .iter()
                    .any(|p| p.pid == pid && trays.contains(&p.parent))
            })
    };
    let Some(host) = look_at_host(plan.quiet, ours) else {
        return Ok(End::Postponed);
    };
    let before = Before {
        service,
        tray: !trays.is_empty(),
        host,
        closed_trays: fs::read_to_string(system::closed_trays(store)).ok(),
    };
    log.line(format_args!("{before:?}"));
    begin(plan, &before, store)?;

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
        Ok(()) => settle(plan, &before, store, log),
        // Nothing wrong with the version: worth another try later.
        Err(err) => {
            go_back(plan, &before, store)?;
            Err(err)
        }
    };
    if plan.viewer {
        system::detach(&mut Command::new(plan.dir.join("peet-viewer.exe")))?;
    }
    result
}

/// Finishes what [`install`] began, probably before the computer was started again.
pub(super) fn finish(unfinished: &Unfinished, store: &Store, log: &Log) -> Result<End> {
    let Unfinished { plan, before } = unfinished;
    // What runs now is what counts: nobody may have signed in since.
    let tray = !trays(&system::processes(&plan.dir)).is_empty();
    let before = Before {
        tray,
        host: before.host && (before.service || tray),
        ..before.clone()
    };
    log.line(format_args!("{before:?}"));
    let version = &plan.manifest.version;
    if let Err(err) = try_out(&plan.dir, version) {
        // The installer may have replaced some of the programs and not the others.
        log.line(format_args!("{err:#}"));
        go_back(plan, &before, store)?;
        anyhow::bail!("installing PeetConnect {version} was interrupted");
    }
    settle(plan, &before, store, log)
}

fn trays(running: &[InstallProcess]) -> Vec<u32> {
    running
        .iter()
        .filter(|p| p.name.eq_ignore_ascii_case("peet-tray.exe"))
        .map(|p| p.pid)
        .collect()
}

/// Goes back if the new version does not work.
fn settle(plan: &Plan, before: &Before, store: &Store, log: &Log) -> Result<End> {
    let version = &plan.manifest.version;
    let works = try_out(&plan.dir, version)
        .and_then(|()| wait_until_works(version, before.host, || Ok(())));
    let Err(err) = works else {
        return Ok(End::Works);
    };
    log.line(format_args!("does not work: {err:#}"));
    go_back(plan, before, store)?;
    Ok(back_again(&err, &plan.from, before.host))
}

fn go_back(plan: &Plan, before: &Before, store: &Store) -> Result<()> {
    let previous = store.staging().join("previous");
    if before.service {
        // If that fails, ending its process below does it.
        let _ = service("Stop-Service");
    }
    // The last of them may need a moment to be gone.
    let mut tries = 0;
    loop {
        system::end_processes(&plan.dir);
        match copy(&previous, &plan.dir) {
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
            fs::write(system::closed_trays(store), trays)?;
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
