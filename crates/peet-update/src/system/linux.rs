//! The Linux side: where the download lives, and how the desktop finds it.
//!
//! ```text
//! ~/.local/opt/peetconnect/app/        the version in use: bin, lib (FFmpeg), share, VERSION
//! ~/.local/opt/peetconnect/previous/   the one before it
//! ~/.local/bin/peet…                   links into app/bin
//! ```
//!
//! An update swaps two folders, so the paths of the programs stay the same: earlier Plasma 6
//! releases give screen capture only to the program at the path in a desktop entry.
//!
//! Copies installed any other way (a package, `cargo xtask install-linux`) are not touched.

use std::fs::{self, File};
use std::io::ErrorKind;
use std::path::{Component, Path, PathBuf};
use std::process::Command;
use std::sync::OnceLock;

use anyhow::{Context, Result};
use rustix::fs::{renameat_with, RenameFlags, CWD};

use crate::{Installation, Scope, Verified, VERSION};

/// The programs in the download.
pub const PROGRAMS: [&str; 4] = ["peet", "peet-host", "peet-viewer", "peet-tray"];

/// The host's service, as `peet-host --install` sets it up.
pub(crate) const UNIT: &str = "peetconnect-host.service";

/// Where the download is installed.
pub fn root() -> Result<PathBuf> {
    Ok(dirs::home_dir()
        .context("no home folder")?
        .join(".local/opt/peetconnect"))
}

/// The version in use.
pub fn app(root: &Path) -> PathBuf {
    root.join("app")
}

/// The installation this program runs from. `None` for a development build and for copies
/// installed another way, which never update themselves.
pub fn installation() -> Option<Installation> {
    // The first answer holds: an update moves the folder of a running program.
    static FOUND: OnceLock<Option<Installation>> = OnceLock::new();
    FOUND
        .get_or_init(|| {
            let root = root().ok()?;
            let app = fs::canonicalize(app(&root)).ok()?;
            let ours = std::env::current_exe().ok()?.parent()? == app.join("bin")
                && app.join("VERSION").exists();
            ours.then_some(Installation {
                scope: Scope::User,
                dir: root,
            })
        })
        .clone()
}

/// The version that starts from now on. Another than this program's when an update came in
/// while it ran.
pub fn installed_version(installation: &Installation) -> String {
    version_in(&app(&installation.dir)).unwrap_or_else(|| VERSION.to_string())
}

pub(crate) fn version_in(app: &Path) -> Option<String> {
    let text = fs::read_to_string(app.join("VERSION")).ok()?;
    Some(text.trim().to_string())
}

/// A program of the version in use.
pub fn program(installation: &Installation, name: &str) -> PathBuf {
    app(&installation.dir).join("bin").join(name)
}

pub(crate) fn data_dir(_: Scope) -> PathBuf {
    dirs::data_local_dir()
        .unwrap_or_else(std::env::temp_dir)
        .join("PeetConnect")
}

/// There were no updates here before there was a settings file.
pub(crate) fn earlier_automatic() -> Option<bool> {
    None
}

pub(crate) fn open_locked(path: &Path) -> std::io::Result<File> {
    File::open(path)
}

/// Programs that would be interrupted, besides the viewers connected to the host: none. A
/// running program keeps the files it was started from.
pub(crate) fn blockers(_: &Installation) -> Vec<String> {
    Vec::new()
}

/// Whether NetworkManager says that data costs money here, or guesses so.
pub(crate) fn metered() -> bool {
    let nm = "org.freedesktop.NetworkManager";
    Command::new("busctl")
        .args(["--system", "--timeout=5", "get-property", nm])
        .args(["/org/freedesktop/NetworkManager", nm, "Metered"])
        .output()
        // 1 is yes, 3 is a guess that says yes.
        .is_ok_and(|out| matches!(out.stdout.trim_ascii(), b"u 1" | b"u 3"))
}

/// Unpacks the download into `to`, without the folder everything in it is in.
pub(crate) fn unpack(package: &Verified, to: &Path) -> Result<()> {
    remove_dir(to)?;
    fs::create_dir_all(to).with_context(|| format!("creating {}", to.display()))?;
    let mut archive = tar::Archive::new(flate2::read::GzDecoder::new(&package.file));
    for entry in archive.entries().context("reading the download")? {
        let mut entry = entry.context("reading the download")?;
        let path = entry.path()?.into_owned();
        let inside: PathBuf = path.components().skip(1).collect();
        if inside.as_os_str().is_empty() {
            continue;
        }
        anyhow::ensure!(
            inside
                .components()
                .all(|c| matches!(c, Component::Normal(_))),
            "the download has a file with a bad name: {}",
            path.display()
        );
        // Links could lead out of the folder, and there are none in it.
        let kind = entry.header().entry_type();
        anyhow::ensure!(
            kind.is_file() || kind.is_dir(),
            "the download has something other than a file: {}",
            path.display()
        );
        let target = to.join(&inside);
        if let Some(dir) = target.parent() {
            fs::create_dir_all(dir)?;
        }
        entry
            .unpack(&target)
            .with_context(|| format!("unpacking {}", inside.display()))?;
    }
    sync(to)
}

/// Has everything written so far reach the disk, so that a power cut after two folders changed
/// places does not leave empty files in one.
fn sync(dir: &Path) -> Result<()> {
    File::open(dir)
        .and_then(|dir| Ok(rustix::fs::syncfs(dir)?))
        .with_context(|| format!("writing {}", dir.display()))
}

/// Fails unless every program in `app` starts here and is `version`. One built for a newer
/// system, or that misses a library, does not get as far as printing it.
pub(crate) fn try_out(app: &Path, version: &str) -> Result<()> {
    for name in PROGRAMS {
        let output = Command::new(app.join("bin").join(name))
            .arg("--version")
            .output()
            .with_context(|| format!("starting {name} {version}"))?;
        let text = String::from_utf8_lossy(&output.stdout);
        anyhow::ensure!(
            output.status.success() && text.split_whitespace().last() == Some(version),
            "{name} {version} does not run on this computer: {}{}",
            text.trim(),
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(())
}

/// Puts `next` in use and what was in use into `previous`.
pub(crate) fn put_in_use(root: &Path, next: &Path) -> Result<()> {
    let (app, previous) = (app(root), root.join("previous"));
    if app.exists() {
        exchange(next, &app)?;
        remove_dir(&previous)?;
        fs::rename(next, &previous).context("keeping the version before")
    } else {
        fs::rename(next, &app).with_context(|| format!("creating {}", app.display()))
    }
}

/// Finishes [`put_in_use`] if it stopped halfway: `version` was in use before.
pub(crate) fn keep_previous(root: &Path, version: &str) -> Result<()> {
    let (next, previous) = (root.join("next"), root.join("previous"));
    // With a swap in three steps it can also be here.
    for left in [next, app(root).with_extension("swap")] {
        if version_in(&left).as_deref() == Some(version) {
            remove_dir(&previous)?;
            fs::rename(left, &previous)?;
        }
    }
    anyhow::ensure!(
        version_in(&previous).as_deref() == Some(version),
        "version {version} is gone"
    );
    Ok(())
}

/// Puts the previous version back in use and drops the other.
pub(crate) fn go_back(root: &Path) -> Result<()> {
    let previous = root.join("previous");
    exchange(&previous, &app(root))?;
    remove_dir(&previous)
}

/// Swaps two folders in one step, or in three on a file system that cannot.
fn exchange(a: &Path, b: &Path) -> Result<()> {
    if renameat_with(CWD, a, CWD, b, RenameFlags::EXCHANGE).is_ok() {
        return Ok(());
    }
    let aside = b.with_extension("swap");
    remove_dir(&aside)?;
    fs::rename(b, &aside)
        .and_then(|()| {
            fs::rename(a, b).inspect_err(|_| {
                let _ = fs::rename(&aside, b);
            })
        })
        .and_then(|()| fs::rename(&aside, a))
        .with_context(|| format!("swapping {} and {}", a.display(), b.display()))
}

fn remove_dir(path: &Path) -> Result<()> {
    match fs::remove_dir_all(path) {
        Err(err) if err.kind() != ErrorKind::NotFound => {
            Err(err).with_context(|| format!("removing {}", path.display()))
        }
        _ => Ok(()),
    }
}

/// `peet setup`, run from the unpacked download: installs it, or puts it in the place of the
/// version there. Returns that version.
pub fn set_up() -> Result<Option<String>> {
    let exe = fs::canonicalize(std::env::current_exe().context("finding this program")?)?;
    let from = exe
        .parent()
        .and_then(Path::parent)
        .filter(|dir| dir.join("VERSION").exists())
        .context(
            "run this from the unpacked download; get it from \
             https://github.com/billpeet/PeetConnect/releases",
        )?;
    try_out(from, VERSION)?;
    let root = root()?;
    let _lock = lock(&root)?;
    let before = version_in(&app(&root));
    let next = root.join("next");
    remove_dir(&next)?;
    copy_dir(from, &next)?;
    sync(&next)?;
    put_in_use(&root, &next)?;
    keep_others(&root)?;
    integrate()?;
    Ok(before)
}

/// Keeps updates away while the files change.
fn lock(root: &Path) -> Result<File> {
    crate::store::Store::of(&Installation {
        scope: Scope::User,
        dir: root.to_path_buf(),
    })
    .lock_apply()?
    .context("an update is being installed; try again in a minute")
}

/// Renames programs in `~/.local/bin` that are not ours but have the names of ours, such as those
/// of `cargo xtask install-linux`.
fn keep_others(root: &Path) -> Result<()> {
    for (link, target) in Integration::plan(root)?.links {
        if fs::symlink_metadata(&link).is_ok() && !is_link_to(&link, &target) {
            let old = (1..1000)
                .map(|n| link.with_extension(format!("old{n}")))
                .find(|old| fs::symlink_metadata(old).is_err())
                .context("no free name")?;
            fs::rename(&link, &old).with_context(|| format!("renaming {}", link.display()))?;
            eprintln!(
                "{} was there already; it is {} now.",
                link.display(),
                old.display()
            );
        }
    }
    Ok(())
}

fn is_link_to(link: &Path, target: &Path) -> bool {
    fs::read_link(link).is_ok_and(|to| to == target)
}

fn copy_dir(from: &Path, to: &Path) -> Result<()> {
    fs::create_dir_all(to).with_context(|| format!("creating {}", to.display()))?;
    for entry in fs::read_dir(from).with_context(|| format!("reading {}", from.display()))? {
        let entry = entry?;
        let target = to.join(entry.file_name());
        let kind = entry.file_type()?;
        if kind.is_dir() {
            copy_dir(&entry.path(), &target)?;
        } else if kind.is_symlink() {
            std::os::unix::fs::symlink(fs::read_link(entry.path())?, &target)?;
        } else {
            fs::copy(entry.path(), &target)
                .with_context(|| format!("writing {}", target.display()))?;
        }
    }
    Ok(())
}

/// Links, menu entries and icons for the version in use.
struct Integration {
    /// Link and what it points to.
    links: Vec<(PathBuf, PathBuf)>,
    /// Menu entry and its text.
    entries: Vec<(PathBuf, String)>,
    /// Icon and where it comes from.
    icons: Vec<(PathBuf, PathBuf)>,
}

impl Integration {
    fn plan(root: &Path) -> Result<Self> {
        let app = app(root);
        let bin = app.join("bin");
        let home = dirs::home_dir().context("no home folder")?;
        let data = dirs::data_dir().context("no data folder")?;
        let mut plan = Self {
            links: PROGRAMS
                .iter()
                .map(|name| (home.join(".local/bin").join(name), bin.join(name)))
                .collect(),
            entries: Vec::new(),
            icons: Vec::new(),
        };
        let entries = app.join("share/applications");
        for entry in fs::read_dir(&entries).into_iter().flatten().flatten() {
            let text = fs::read_to_string(entry.path())?;
            let text = text
                .lines()
                .map(|line| match line.strip_prefix("Exec=@BIN@/") {
                    Some(name) => format!("Exec={}\n", exec_word(&bin.join(name))),
                    None => format!("{line}\n"),
                })
                .collect();
            plan.entries
                .push((data.join("applications").join(entry.file_name()), text));
        }
        let icons = app.join("share/icons/hicolor");
        for size in fs::read_dir(&icons).into_iter().flatten().flatten() {
            let icon = Path::new("apps/peetconnect.png");
            plan.icons.push((
                data.join("icons/hicolor").join(size.file_name()).join(icon),
                size.path().join(icon),
            ));
        }
        Ok(plan)
    }
}

/// Points links and menu entries at the version in use. Run by that version after an update.
pub fn integrate() -> Result<()> {
    let root = root()?;
    let plan = Integration::plan(&root)?;
    for (link, target) in &plan.links {
        make_parent(link)?;
        // Somebody put something else there since `peet setup`: theirs to decide.
        if fs::symlink_metadata(link).is_err() {
            std::os::unix::fs::symlink(target, link)
                .with_context(|| format!("creating {}", link.display()))?;
        }
    }
    for (path, text) in &plan.entries {
        replace(path, text.as_bytes())?;
    }
    for (path, from) in &plan.icons {
        replace(path, &fs::read(from)?)?;
    }
    refresh_menu();
    Ok(())
}

/// Writes a file beside `path` and renames it, so that a link there is replaced, not followed.
fn replace(path: &Path, content: &[u8]) -> Result<()> {
    make_parent(path)?;
    let temporary = path.with_extension(format!("{}.tmp", std::process::id()));
    fs::write(&temporary, content)
        .and_then(|()| fs::rename(&temporary, path))
        .with_context(|| format!("writing {}", path.display()))
}

/// `peet setup --remove`. Settings and pairings stay.
pub fn remove() -> Result<()> {
    let root = root()?;
    anyhow::ensure!(root.exists(), "{} does not exist", root.display());
    let _lock = lock(&root)?;
    let config = dirs::config_dir().context("no configuration folder")?;
    let unit = config.join("systemd/user").join(UNIT);
    let bin = app(&root).join("bin");
    let mentions = |path: &Path, program: &str| {
        let link = dirs::home_dir().map(|home| home.join(".local/bin").join(program));
        fs::read_to_string(path).is_ok_and(|text| {
            text.contains(&*bin.join(program).to_string_lossy())
                || link.is_some_and(|link| text.contains(&*link.to_string_lossy()))
        })
    };
    anyhow::ensure!(
        !mentions(&unit, "peet-host"),
        "the host's service still uses these files; first run\n  peet-host --uninstall"
    );
    let plan = Integration::plan(&root)?;
    for (link, target) in &plan.links {
        if is_link_to(link, target) {
            fs::remove_file(link)?;
        }
    }
    let autostart = config.join("autostart/peetconnect-tray.desktop");
    // Only what is still as we wrote it. Another installation has files of the same names.
    let ours = |path: &Path, content: &[u8]| fs::read(path).is_ok_and(|now| now == content);
    let mut files: Vec<PathBuf> = Vec::new();
    let mut all_ours = true;
    for (path, text) in plan.entries {
        if ours(&path, text.as_bytes()) {
            files.push(path);
        } else {
            all_ours &= !path.exists();
        }
    }
    if all_ours {
        files.extend(plan.icons.into_iter().map(|(path, _)| path));
    }
    if mentions(&autostart, "peet-tray") {
        files.push(autostart);
    }
    for file in files {
        match fs::remove_file(&file) {
            Err(err) if err.kind() != ErrorKind::NotFound => {
                return Err(err).with_context(|| format!("removing {}", file.display()));
            }
            _ => {}
        }
    }
    remove_dir(&root)?;
    let _ = fs::remove_dir_all(data_dir(Scope::User).join("updates"));
    refresh_menu();
    Ok(())
}

fn make_parent(path: &Path) -> Result<()> {
    let dir = path.parent().context("no folder")?;
    fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))
}

/// Tells Plasma about new and gone entries now. It would notice by itself, only later.
fn refresh_menu() {
    let _ = Command::new("kbuildsycoca6").output();
}

/// A path as one word of a desktop entry's `Exec`. The value goes through two rounds of
/// unescaping, the entry's own and then the command line's.
pub fn exec_word(path: &Path) -> String {
    let text = path.to_string_lossy();
    if text
        .chars()
        .all(|c| c.is_alphanumeric() || "/._-+".contains(c))
    {
        return text.into_owned();
    }
    let mut word = String::from("\"");
    for c in text.chars() {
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
    use crate::store::tests::Temporary;

    #[test]
    fn exec_words_are_quoted_when_they_must_be() {
        assert_eq!(exec_word(Path::new("/opt/peet-tray")), "/opt/peet-tray");
        assert_eq!(
            exec_word(Path::new("/opt/My Apps/100%/peet-tray")),
            r#""/opt/My Apps/100%%/peet-tray""#
        );
        assert_eq!(exec_word(Path::new("/a$b")), r#""/a\\$b""#);
    }

    fn version(root: &Path, folder: &str, version: &str) -> PathBuf {
        let dir = root.join(folder);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("VERSION"), format!("{version}\n")).unwrap();
        dir
    }

    #[test]
    fn versions_change_places_and_back() {
        let temporary = Temporary::new("places");
        let root = temporary.0.dir();
        let in_use = || version_in(&app(root));
        put_in_use(root, &version(root, "next", "1.0.0")).unwrap();
        assert_eq!(in_use().as_deref(), Some("1.0.0"));
        put_in_use(root, &version(root, "next", "1.0.1")).unwrap();
        put_in_use(root, &version(root, "next", "1.0.2")).unwrap();
        assert_eq!(in_use().as_deref(), Some("1.0.2"));
        assert_eq!(version_in(&root.join("previous")).as_deref(), Some("1.0.1"));
        go_back(root).unwrap();
        assert_eq!(in_use().as_deref(), Some("1.0.1"));
        assert!(!root.join("previous").exists() && !root.join("next").exists());
    }

    #[test]
    fn a_swap_that_stopped_halfway_is_finished() {
        let temporary = Temporary::new("halfway");
        let root = temporary.0.dir();
        version(root, "app", "1.0.1");
        version(root, "previous", "0.9.0");
        assert!(keep_previous(root, "1.0.0").is_err());
        version(root, "next", "1.0.0");
        keep_previous(root, "1.0.0").unwrap();
        // And once more, with nothing left to do.
        keep_previous(root, "1.0.0").unwrap();
        assert_eq!(version_in(&root.join("previous")).as_deref(), Some("1.0.0"));
        assert!(!root.join("next").exists());
    }

    #[test]
    fn unpacks_without_the_outer_folder() {
        let temporary = Temporary::new("unpack");
        let dir = temporary.0.dir();
        let from = version(dir, "PeetConnect-1.0.0-linux-x64", "1.0.0");
        fs::create_dir(from.join("bin")).unwrap();
        fs::write(from.join("bin/peet"), "#!/bin/sh\n").unwrap();
        let pack = || {
            let package = dir.join("package.tar.gz");
            let made = Command::new("tar")
                .args(["-czf".as_ref(), package.as_os_str(), "-C".as_ref()])
                .arg(dir)
                .arg("PeetConnect-1.0.0-linux-x64")
                .status()
                .unwrap();
            assert!(made.success());
            let bytes = fs::read(&package).unwrap();
            let hash = ring::digest::digest(&ring::digest::SHA256, &bytes);
            Verified::open(
                &package,
                "1.0.0",
                &crate::Package {
                    url: String::new(),
                    sha256: crate::hex(hash.as_ref()),
                    size: bytes.len() as u64,
                },
            )
            .unwrap()
        };
        let next = dir.join("next");
        unpack(&pack(), &next).unwrap();
        assert_eq!(version_in(&next).as_deref(), Some("1.0.0"));
        assert!(next.join("bin/peet").is_file());
        assert!(try_out(&next, "1.0.0").is_err());

        // A link could have the file after it written anywhere.
        std::os::unix::fs::symlink("/tmp", from.join("bin/link")).unwrap();
        assert!(unpack(&pack(), &next).is_err());
    }
}
