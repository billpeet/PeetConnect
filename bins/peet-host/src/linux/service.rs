//! Running the host with the desktop session: a systemd user service.
//!
//! It runs as the user, inside their session, so it starts when they sign in and serves the
//! desktop from then on, locked or not. It cannot show the sign-in screen: before anyone has
//! signed in there is no session to run in.

use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result};

use crate::config::{self, FileConfig};
use crate::Cli;

pub const UNIT: &str = "peetconnect-host.service";

fn unit_path() -> Result<PathBuf> {
    Ok(dirs::config_dir()
        .context("no configuration folder")?
        .join("systemd/user")
        .join(UNIT))
}

/// Installs, enables and (re)starts the service. Settings given as flags become the
/// configuration file when there is none yet.
pub fn install(cli: &Cli) -> Result<()> {
    let exe = std::env::current_exe().context("finding this program")?;
    let config_path = match &cli.config {
        Some(path) => std::path::absolute(path)?,
        None => config::default_path(false).context("no configuration folder")?,
    };
    if !config_path.exists() {
        if let Some(dir) = config_path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        config::write_private(&config_path, &FileConfig::from_cli(cli).to_file_text()?)
            .with_context(|| format!("writing {}", config_path.display()))?;
        println!("Wrote {}.", config_path.display());
    }
    let path = unit_path()?;
    std::fs::create_dir_all(path.parent().context("no folder for the unit")?)?;
    let own_config = cli.config.as_ref().map(|_| config_path.as_path());
    std::fs::write(&path, unit_text(&exe, own_config))
        .with_context(|| format!("writing {}", path.display()))?;
    systemctl(&["daemon-reload"])?;
    systemctl(&["enable", UNIT])?;
    systemctl(&["restart", UNIT])?;
    // Installed over SSH, say. Its condition kept it from starting without a desktop.
    let running = systemctl(&["is-active", "--quiet", UNIT]).is_ok();
    let when = if running {
        "it runs now and whenever you sign in"
    } else {
        "it starts when you next sign in to the desktop"
    };
    println!(
        "Installed {UNIT}: {when}.\n\
         Status: systemctl --user status {UNIT}\n\
         Log:    journalctl --user -u {UNIT}\n\
         Settings: {}",
        config_path.display()
    );
    Ok(())
}

/// Stops and removes the service. Its configuration and pairings stay.
pub fn uninstall() -> Result<()> {
    let path = unit_path()?;
    anyhow::ensure!(path.exists(), "{UNIT} is not installed");
    systemctl(&["disable", "--now", UNIT])?;
    std::fs::remove_file(&path).with_context(|| format!("removing {}", path.display()))?;
    systemctl(&["daemon-reload"])?;
    println!("Removed {UNIT}.");
    Ok(())
}

fn unit_text(exe: &Path, config: Option<&Path>) -> String {
    let mut command = quoted(exe);
    command.push_str(" --console");
    if let Some(config) = config {
        command.push_str(" --config ");
        command.push_str(&quoted(config));
    }
    format!(
        "[Unit]
Description=PeetConnect host
Documentation=https://github.com/billpeet/peetconnect
PartOf=graphical-session.target
After=graphical-session.target
ConditionEnvironment=WAYLAND_DISPLAY

[Service]
ExecStart={command}
Restart=on-failure
RestartSec=5

[Install]
WantedBy=graphical-session.target
"
    )
}

/// A path as one word of `ExecStart`, where `%` and `$` mean something.
fn quoted(path: &Path) -> String {
    let text = path.to_string_lossy();
    let escaped = text
        .replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('%', "%%")
        .replace('$', "$$");
    format!("\"{escaped}\"")
}

fn systemctl(args: &[&str]) -> Result<()> {
    let output = Command::new("systemctl")
        .arg("--user")
        .args(args)
        .output()
        .context("running systemctl")?;
    anyhow::ensure!(
        output.status.success(),
        "systemctl --user {} failed: {}",
        args.join(" "),
        String::from_utf8_lossy(&output.stderr).trim()
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unit_quotes_paths() {
        let text = unit_text(
            Path::new("/opt/100% real/peet-host"),
            Some(Path::new("/home/a/$x.toml")),
        );
        assert!(text.contains(
            "ExecStart=\"/opt/100%% real/peet-host\" --console --config \"/home/a/$$x.toml\"\n"
        ));
        assert!(unit_text(Path::new("/usr/bin/peet-host"), None)
            .contains("ExecStart=\"/usr/bin/peet-host\" --console\n"));
    }
}
