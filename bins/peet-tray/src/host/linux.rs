//! Opening files, starting at sign-in and the systemd service, on Linux.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use anyhow::{Context, Result};

/// The user service `peet-host --install` sets up.
const UNIT: &str = "peetconnect-host.service";

/// There are no console windows to keep away.
pub(super) fn windowless(_: &mut Command) {}

/// Starts a program that lives on without us, and collects its exit status when it ends.
pub fn launch(command: &mut Command) -> Result<()> {
    let mut child = command
        .stdin(Stdio::null())
        .spawn()
        .with_context(|| format!("starting {}", command.get_program().to_string_lossy()))?;
    std::thread::spawn(move || child.wait());
    Ok(())
}

/// Opens `path` with its associated program.
pub fn open(path: &Path) -> Result<()> {
    launch(Command::new("xdg-open").arg(path))
}

/// Whether systemd runs the host, as `peet-host --install` sets it up to.
pub fn service_installed() -> bool {
    Command::new("systemctl")
        .args(["--user", "show", "-P", "LoadState", UNIT])
        .output()
        .is_ok_and(|out| out.stdout.trim_ascii() == b"loaded")
}

/// Runs `systemctl --user <verb>` on the host's service.
pub fn service(verb: &str) -> Result<()> {
    let output = Command::new("systemctl")
        .args(["--user", verb, UNIT])
        .output()
        .context("running systemctl")?;
    anyhow::ensure!(
        output.status.success(),
        "systemctl --user {verb} {UNIT}: {}",
        String::from_utf8_lossy(&output.stderr).trim()
    );
    Ok(())
}

/// Copies the end of the service's journal into a file, for the text viewer to show.
pub fn service_log() -> Result<PathBuf> {
    let output = Command::new("journalctl")
        .args(["--user", "--no-pager", "-n", "5000", "-u", UNIT])
        .output()
        .context("running journalctl")?;
    let path = super::log_path()
        .context("no data folder")?
        .with_file_name("service.log");
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir)?;
    }
    fs::write(&path, output.stdout).with_context(|| format!("writing {}", path.display()))?;
    Ok(path)
}

fn autostart_path() -> Option<PathBuf> {
    dirs::config_dir().map(|d| d.join("autostart").join("peetconnect-tray.desktop"))
}

/// True when the desktop starts the tray at sign-in.
pub fn autostart_enabled() -> bool {
    autostart_path().is_some_and(|p| p.exists())
}

/// Adds or removes the entry that starts this program at sign-in.
pub fn set_autostart(enabled: bool) -> Result<()> {
    let path = autostart_path().context("no configuration folder")?;
    if !enabled {
        return fs::remove_file(&path).with_context(|| format!("removing {}", path.display()));
    }
    let exe = installed(std::env::current_exe().context("locating this program")?);
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir)?;
    }
    fs::write(&path, autostart_entry(&exe)).with_context(|| format!("writing {}", path.display()))
}

/// Where a program is after an update replaced its file while it ran: Linux then adds a note to
/// the path.
fn installed(exe: PathBuf) -> PathBuf {
    match exe.to_str().and_then(|p| p.strip_suffix(" (deleted)")) {
        Some(path) => path.into(),
        None => exe,
    }
}

fn autostart_entry(exe: &Path) -> String {
    format!(
        "[Desktop Entry]\nType=Application\nName=PeetConnect Tray\nExec={}\nIcon=peetconnect\n\
         Terminal=false\n",
        exec_word(exe)
    )
}

/// A path as one word of a desktop entry's `Exec`. The value goes through two rounds of
/// unescaping, the entry's own and then the command line's.
fn exec_word(path: &Path) -> String {
    let mut word = String::from("\"");
    for c in path.to_string_lossy().chars() {
        match c {
            '"' | '`' | '$' => word.extend(["\\\\", c.encode_utf8(&mut [0; 4])]),
            '\\' => word.push_str("\\\\\\\\"),
            '%' => word.push_str("%%"),
            c => word.push(c),
        }
    }
    word.push('"');
    word
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn autostart_entry_quotes_the_path() {
        assert!(autostart_entry(Path::new("/opt/My Apps/100%/peet-tray"))
            .contains("\nExec=\"/opt/My Apps/100%%/peet-tray\"\n"));
        assert_eq!(
            installed("/opt/peet-tray (deleted)".into()),
            Path::new("/opt/peet-tray")
        );
        assert_eq!(exec_word(Path::new("/a$b")), r#""/a\\$b""#);
    }
}
