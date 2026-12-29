//! Installing on Linux: two folders change places, and what runs from there starts again.
//!
//! The host's service is restarted from here. The tray notices by itself that it is no longer
//! the version that is installed and starts over, together with a host it started.

use std::fs;
use std::os::unix::process::CommandExt as _;
use std::path::Path;
use std::process::{Command, Stdio};

use anyhow::{Context, Result};

use super::{
    back_again, begin, look_at_host, wait_until_works, Before, End, Log, Plan, Unfinished,
};
use crate::store::Store;
use crate::system::{self, UNIT};
use crate::{Installation, Verified};

/// What a program started by the user's systemd would not know otherwise.
const PASS_ON: [&str; 5] = [
    "PATH",
    "XDG_CONFIG_HOME",
    "XDG_DATA_HOME",
    "PEETCONNECT_CONTROL_PIPE",
    "PEETCONNECT_UPDATE_MANIFEST",
];

pub(super) fn start(installation: &Installation, _: &Store, plan: &Path) -> Result<()> {
    let mut command = Command::new(system::program(installation, "peet"));
    command.args(["update", "--apply"]).arg(plan);
    detach(&command)
}

/// Starts a program outside the service or program that this one belongs to, which may be
/// about to be stopped.
fn detach(command: &Command) -> Result<()> {
    let mut run = Command::new("systemd-run");
    run.args(["--user", "--collect", "--quiet"]);
    for name in PASS_ON {
        if let Ok(value) = std::env::var(name) {
            run.arg(format!("--setenv={name}={value}"));
        }
    }
    run.arg("--")
        .arg(command.get_program())
        .args(command.get_args());
    if run
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
    {
        return Ok(());
    }
    // It would end with the service, which it restarts, and leave things halfway.
    let group = fs::read_to_string("/proc/self/cgroup").unwrap_or_default();
    anyhow::ensure!(
        !group.contains(UNIT),
        "systemd-run could not start {}",
        command.get_program().to_string_lossy()
    );
    // Probably there is no systemd for the user: then no service either.
    let mut child = Command::new(command.get_program())
        .args(command.get_args())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .process_group(0)
        .spawn()
        .with_context(|| format!("starting {}", command.get_program().to_string_lossy()))?;
    std::thread::spawn(move || child.wait());
    Ok(())
}

/// Installs.
pub(super) fn install(plan: &Plan, store: &Store, package: &Verified, log: &Log) -> Result<End> {
    let root = &plan.dir;
    let next = root.join("next");
    system::unpack(package, &next)?;
    if let Err(err) = system::try_out(&next, &package.version) {
        let _ = fs::remove_dir_all(&next);
        return Ok(End::WentBack(format!("{err:#}")));
    }

    let (service, tray) = (service_active(), trays(root) > 0);
    // A host someone started in a terminal is left alone.
    let ours = |pid: Option<u32>| service || pid.map_or(tray, started_by_tray);
    let Some(host) = look_at_host(plan.quiet, ours) else {
        let _ = fs::remove_dir_all(&next);
        return Ok(End::Postponed);
    };
    let before = Before {
        service,
        tray,
        host,
        closed_trays: None,
    };
    log.line(format_args!("{before:?}"));
    begin(plan, &before, store)?;
    system::put_in_use(root, &next)?;
    refresh(root, log);
    let works = restart(service).and_then(|()| works(plan, &before));
    settle(plan, &before, works, log)
}

/// Finishes what [`install`] began, probably before the computer was started again.
pub(super) fn finish(unfinished: &Unfinished, _: &Store, log: &Log) -> Result<End> {
    let Unfinished { plan, before } = unfinished;
    let root = &plan.dir;
    let version = &plan.manifest.version;
    if system::version_in(&system::app(root)).as_ref() != Some(version) {
        let _ = fs::remove_dir_all(root.join("next"));
        anyhow::bail!("installing PeetConnect {version} was interrupted");
    }
    system::keep_previous(root, &plan.from)?;
    refresh(root, log);
    // What runs now is what counts: nobody may have signed in since.
    let service = service_active() || (before.service && service_state() == "failed");
    let tray = trays(root) > 0;
    let before = Before {
        service,
        tray,
        host: before.host && (service || tray),
        closed_trays: None,
    };
    log.line(format_args!("{before:?}"));
    // It may have stopped before it got to the service, which then still runs the old version.
    let old = peet_control::blocking_status()
        .is_ok_and(|host| host.is_some_and(|host| host.version != *version));
    let works = restart(service && old).and_then(|()| works(plan, &before));
    settle(plan, &before, works, log)
}

fn works(plan: &Plan, before: &Before) -> Result<()> {
    let app = system::app(&plan.dir);
    wait_until_works(&plan.manifest.version, before.host, || {
        anyhow::ensure!(!before.tray || trays(&app) > 0, "the tray does not start");
        Ok(())
    })
}

/// Goes back if it does not work.
fn settle(plan: &Plan, before: &Before, works: Result<()>, log: &Log) -> Result<End> {
    let Err(err) = works else {
        return Ok(End::Works);
    };
    let root = &plan.dir;
    log.line(format_args!("does not work: {err:#}"));
    system::go_back(root)?;
    refresh(root, log);
    if let Err(err) = restart(before.service) {
        log.line(format_args!("{err:#}"));
    }
    if before.tray && trays(root) == 0 {
        detach(&Command::new(system::app(root).join("bin/peet-tray")))?;
    }
    Ok(back_again(&err, &plan.from, before.host))
}

/// Has the version in use point links and menu entries at itself.
fn refresh(root: &Path, log: &Log) {
    let peet = system::app(root).join("bin/peet");
    match Command::new(peet).args(["setup", "--refresh"]).output() {
        Ok(out) if out.status.success() => {}
        Ok(out) => log.line(String::from_utf8_lossy(&out.stderr)),
        Err(err) => log.line(format_args!("peet setup --refresh: {err}")),
    }
}

/// Whether systemd runs the host, or is about to again.
fn service_active() -> bool {
    matches!(
        service_state().as_str(),
        "active" | "activating" | "reloading"
    )
}

fn service_state() -> String {
    Command::new("systemctl")
        .args(["--user", "show", "-P", "ActiveState", UNIT])
        .stderr(Stdio::null())
        .output()
        .map(|out| String::from_utf8_lossy(&out.stdout).trim().to_string())
        .unwrap_or_default()
}

fn restart(service: bool) -> Result<()> {
    if !service {
        return Ok(());
    }
    let output = Command::new("systemctl")
        .args(["--user", "restart", UNIT])
        .output()
        .context("running systemctl")?;
    anyhow::ensure!(
        output.status.success(),
        "restarting the host's service: {}",
        String::from_utf8_lossy(&output.stderr).trim()
    );
    Ok(())
}

/// Restarts the host's service if it runs, for it to be the version now in use.
pub fn restart_host() -> Result<()> {
    restart(service_active())
}

/// How many trays run from below `dir`.
fn trays(dir: &Path) -> usize {
    fs::read_dir("/proc")
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|process| fs::read_link(process.path().join("exe")).ok())
        .filter(|exe| {
            exe.starts_with(dir)
                && exe
                    .file_name()
                    .is_some_and(|name| name.to_string_lossy().starts_with("peet-tray"))
        })
        .count()
}

fn started_by_tray(pid: u32) -> bool {
    let parent = || {
        let status = fs::read_to_string(format!("/proc/{pid}/status")).ok()?;
        let parent = status.lines().find_map(|l| l.strip_prefix("PPid:"))?;
        fs::read_to_string(format!("/proc/{}/comm", parent.trim())).ok()
    };
    parent().is_some_and(|name| name.trim() == "peet-tray")
}
