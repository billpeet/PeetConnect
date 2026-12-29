//! `cargo xtask install-linux` and `uninstall-linux`: put PeetConnect where a Linux desktop
//! finds it.
//!
//! Installs the four binaries, their desktop entries and the icon under a prefix, by default
//! `~/.local`, which needs no root. The entries matter for more than the menu: earlier
//! Plasma 6 releases let a program capture the screen and send input only when an entry with
//! that program's path asks for it.
//!
//! Flags: `--no-build` installs whatever is in `target/release`; `--prefix <dir>` installs
//! elsewhere; `--destdir <dir>` puts the files under another root, for building a package.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{bail, ensure, Context, Result};

use crate::dist::{build_release, BINARIES};
use crate::{load_svg, render, repo_root, SMALL_MAX};

const ENTRIES: [&str; 3] = [
    "peetconnect.desktop",
    "peetconnect-host.desktop",
    "peetconnect-tray.desktop",
];
const ICON_SIZES: [u32; 8] = [16, 22, 24, 32, 48, 64, 128, 256];

struct Options {
    build: bool,
    /// Where the files will live.
    prefix: PathBuf,
    /// Where to write them, when that is not where they will live.
    destdir: Option<PathBuf>,
}

impl Options {
    fn parse(args: &[String]) -> Result<Self> {
        let mut options = Self {
            build: true,
            prefix: std::env::home_dir()
                .context("no home folder")?
                .join(".local"),
            destdir: None,
        };
        let mut args = args.iter();
        while let Some(arg) = args.next() {
            let mut value = || args.next().with_context(|| format!("{arg} needs a folder"));
            match arg.as_str() {
                "--no-build" => options.build = false,
                "--prefix" => options.prefix = std::path::absolute(value()?)?,
                "--destdir" => options.destdir = Some(std::path::absolute(value()?)?),
                other => bail!(
                    "unknown flag {other}; flags: [--no-build] [--prefix <dir>] [--destdir <dir>]"
                ),
            }
        }
        Ok(options)
    }

    /// Where to write what will live at `<prefix>/<path>`.
    fn target(&self, path: impl AsRef<Path>) -> PathBuf {
        let installed = self.prefix.join(path);
        match &self.destdir {
            Some(root) => root.join(installed.strip_prefix("/").unwrap_or(&installed)),
            None => installed,
        }
    }

    /// Everything installed.
    fn files(&self) -> Vec<PathBuf> {
        let binaries = BINARIES.iter().map(|bin| self.target("bin").join(bin));
        let entries = ENTRIES
            .iter()
            .map(|entry| self.target("share/applications").join(entry));
        let icons = ICON_SIZES.iter().map(|size| self.target(icon(*size)));
        binaries.chain(entries).chain(icons).collect()
    }
}

fn icon(size: u32) -> String {
    format!("share/icons/hicolor/{size}x{size}/apps/peetconnect.png")
}

pub fn install(args: &[String]) -> Result<()> {
    let options = Options::parse(args)?;
    let bin = options.prefix.join("bin");
    let bin = bin.to_str().context("the prefix is not valid text")?;
    // Desktop entries have quoting rules of their own; these need none.
    ensure!(
        bin.chars()
            .all(|c| c.is_alphanumeric() || "/._-+".contains(c)),
        "{bin}: choose a --prefix of plain letters, digits and ./_-+"
    );
    let root = repo_root();
    if options.build {
        build_release(&root)?;
    }

    for name in BINARIES {
        let from = root.join("target/release").join(name);
        ensure!(from.exists(), "{} is not built", from.display());
        let to = options.target("bin").join(name);
        // A running program cannot be written to, but its file can be replaced.
        let new = to.with_file_name(format!(".{name}.new"));
        write(&new, &fs::read(&from)?)?;
        fs::set_permissions(&new, fs::metadata(&from)?.permissions())?;
        fs::rename(&new, &to).with_context(|| format!("writing {}", to.display()))?;
    }
    for entry in ENTRIES {
        let text = fs::read_to_string(root.join("packaging/linux").join(entry))
            .with_context(|| format!("reading {entry}"))?;
        let to = options.target("share/applications").join(entry);
        write(&to, text.replace("@BIN@", bin).as_bytes())?;
    }
    let full = load_svg(&root.join("assets/icon.svg"))?;
    let small = load_svg(&root.join("assets/icon-small.svg"))?;
    for size in ICON_SIZES {
        let art = if size <= SMALL_MAX { &small } else { &full };
        let image = ico::IconImage::from_rgba_data(size, size, render(art, size)?);
        let mut png = Vec::new();
        image.write_png(&mut png).context("encoding the icon")?;
        write(&options.target(icon(size)), &png)?;
    }
    if options.destdir.is_some() {
        return Ok(());
    }
    refresh_menu();
    println!("Installed in {}:", options.prefix.display());
    for file in options.files() {
        println!("  {}", file.display());
    }
    println!(
        "\nPeetConnect is in the application menu. To share this computer:\n  \
         {bin}/peet-host --install --allow-user <your Tailscale login>\n\
         and start PeetConnect Tray from the menu."
    );
    Ok(())
}

pub fn uninstall(args: &[String]) -> Result<()> {
    let options = Options::parse(args)?;
    let config = match std::env::var_os("XDG_CONFIG_HOME").map(PathBuf::from) {
        Some(dir) if dir.is_absolute() => dir,
        _ => std::env::home_dir()
            .context("no home folder")?
            .join(".config"),
    };
    let unit = config.join("systemd/user/peetconnect-host.service");
    let host = options.prefix.join("bin/peet-host");
    if options.destdir.is_none()
        && fs::read_to_string(&unit).is_ok_and(|text| text.contains(&*host.to_string_lossy()))
    {
        bail!(
            "the host's service still uses these files; first run\n  {} --uninstall",
            host.display()
        );
    }
    let mut files = options.files();
    // The tray's entry for starting at sign-in, if it starts this tray.
    let autostart = config.join("autostart/peetconnect-tray.desktop");
    let tray = options.prefix.join("bin/peet-tray");
    if options.destdir.is_none()
        && fs::read_to_string(&autostart).is_ok_and(|text| text.contains(&*tray.to_string_lossy()))
    {
        files.push(autostart);
    }
    for file in files {
        match fs::remove_file(&file) {
            Ok(()) => println!("removed {}", file.display()),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => return Err(err).with_context(|| format!("removing {}", file.display())),
        }
    }
    refresh_menu();
    println!("Settings and pairings stay in ~/.config/PeetConnect and ~/.local/share/PeetConnect.");
    Ok(())
}

fn write(path: &Path, data: &[u8]) -> Result<()> {
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    }
    fs::write(path, data).with_context(|| format!("writing {}", path.display()))
}

/// Tells Plasma about new and gone entries now. It would notice by itself, only later.
fn refresh_menu() {
    let _ = Command::new("kbuildsycoca6").output();
}
