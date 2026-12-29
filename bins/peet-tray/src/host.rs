//! Things the tray does outside its menu: run a console host, open files, and start itself
//! at sign-in.

use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};

#[cfg_attr(windows, path = "host/windows.rs")]
#[cfg_attr(target_os = "linux", path = "host/linux.rs")]
mod platform;
pub use platform::*;

/// Where a tray-started host writes its log (truncated on every start).
pub fn log_path() -> Option<PathBuf> {
    dirs::data_local_dir().map(|d| d.join("PeetConnect").join("host.log"))
}

/// Default host configuration file, as `peet-host` resolves it.
pub fn default_config_path() -> Option<PathBuf> {
    dirs::config_dir().map(|d| d.join("PeetConnect").join("host.toml"))
}

/// Starts `peet-host --console` from next to this executable, windowless, logging to
/// [`log_path`].
pub fn start() -> Result<Child> {
    let exe = std::env::current_exe().context("locating this program")?;
    let host = exe.with_file_name(format!("peet-host{}", std::env::consts::EXE_SUFFIX));
    anyhow::ensure!(host.exists(), "{} not found", host.display());
    let log = log_path().context("no local app data folder")?;
    if let Some(dir) = log.parent() {
        fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    }
    let log_file = fs::File::create(&log).with_context(|| format!("creating {}", log.display()))?;
    let mut command = Command::new(&host);
    command
        .arg("--console")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(log_file);
    platform::windowless(&mut command);
    command
        .spawn()
        .with_context(|| format!("starting {}", host.display()))
}

/// Waits up to `timeout` for `child` to exit, then kills it.
pub fn wait_or_kill(child: &mut Child, timeout: Duration) {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if !matches!(child.try_wait(), Ok(None)) {
            return;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    let _ = child.kill();
    let _ = child.wait();
}

/// Creates the host configuration file with a commented template if it does not exist yet.
pub fn ensure_config(path: &Path) -> Result<()> {
    if path.exists() {
        return Ok(());
    }
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    }
    let mut options = fs::File::options();
    options.write(true).create_new(true);
    // It may come to hold a PIN.
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    options
        .open(path)
        .and_then(|mut file| file.write_all(CONFIG_TEMPLATE.as_bytes()))
        .with_context(|| format!("writing {}", path.display()))
}

const CONFIG_TEMPLATE: &str = r#"# PeetConnect host configuration.
# Restart the host after editing (tray menu: Restart host).

# Optional extra secret viewers must enter on top of their Tailscale identity.
# pin = "1234"

# Who may connect. Nobody can until at least one rule is set.
[allow]
# users = ["you@example.com"]   # Tailscale logins
# tags = ["tag:admin"]          # ACL tags
# nodes = ["laptop"]            # MagicDNS names or node IDs
# any_tailnet = false           # every device on the tailnet

[video]
# fps = 60
# max_bitrate_kbps = 12000
"#;
