//! Installing on Linux: two folders change places, and what runs from there starts again.
//!
//! The host's service is restarted from here. The tray notices by itself that it is no longer
//! the version that is installed and starts over, together with a host it started.

use std::fs;
use std::os::unix::process::CommandExt as _;
use std::path::Path;
use std::process::{Command, Stdio};

use anyhow::{Context, Result};

use super::{wait_until_works, Log, Plan};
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

pub(super) fn start(installation: &Installation, store: &Store) -> Result<()> {
    let mut command = Command::new(system::program(installation, "peet"));
    command.args(["update", "--apply"]).arg(store.dir());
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
    // No systemd for the user: then no service either.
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

/// Installs. `Some` says why the new version did not work; the old one is back then.
pub(super) fn install(
    plan: &Plan,
    _: &Store,
    package: &Verified,
    log: &Log,
) -> Result<Option<String>> {
    let root = &plan.dir;
    let next = root.join("next");
    system::unpack(package, &next)?;
    if let Err(err) = system::try_out(&next, &package.version) {
        let _ = fs::remove_dir_all(&next);
        return Ok(Some(format!("{err:#}")));
    }

    let service = service_active();
    let tray = trays(root) > 0;
    // A host someone started in a terminal is left alone.
    let host =
        peet_control::blocking_status().is_some_and(|host| service || started_by_tray(host.pid));
    log.line(format_args!(
        "service: {service}, tray: {tray}, host: {host}"
    ));
    system::put_in_use(root, &next)?;
    refresh(root, log);
    let works = restart(service).and_then(|()| {
        wait_until_works(&package.version, host, || {
            anyhow::ensure!(
                !tray || trays(&system::app(root)) > 0,
                "the tray does not start"
            );
            Ok(())
        })
    });
    let Err(err) = works else {
        return Ok(None);
    };

    log.line(format_args!("does not work: {err:#}"));
    system::go_back(root)?;
    refresh(root, log);
    if let Err(err) = restart(service) {
        log.line(format_args!("{err:#}"));
    }
    if tray && trays(root) == 0 {
        detach(&Command::new(system::app(root).join("bin/peet-tray")))?;
    }
    Ok(Some(format!("{err:#}")))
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

fn service_active() -> bool {
    Command::new("systemctl")
        .args(["--user", "is-active", "--quiet", UNIT])
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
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
