//! Checking a channel and downloading what it offers.

use std::fs::{self, File};
use std::io::{Read as _, Seek as _, Write as _};
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result};

use crate::{
    check_scheme, hex, http, offer, system, verify_release_manifest, Channel, Manifest, Offer,
    Package,
};

/// The canary's manifest and signature are replaced one after the other, so for a moment they
/// do not belong together.
const TRIES: u32 = 3;
const TRY_AGAIN: Duration = Duration::from_secs(4);

/// What a check found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Offered {
    Current,
    WaitForStable,
    Update(Box<Manifest>),
}

/// Asks `channel` for something for `current`, a version of PeetConnect.
pub fn check(current: &str, channel: Channel) -> Result<Offered> {
    let url = channel.manifest_url();
    check_scheme(&url)?;
    let mut tries = 1;
    let manifest = loop {
        match fetch_manifest(&url) {
            Ok(manifest) => break manifest,
            Err(_) if channel == Channel::Canary && tries < TRIES => {
                tries += 1;
                std::thread::sleep(TRY_AGAIN);
            }
            Err(err) => return Err(err),
        }
    };
    anyhow::ensure!(
        manifest.channel == channel,
        "the {} channel serves a {} release",
        channel.name(),
        manifest.channel.name()
    );
    Ok(match offer(current, channel, &manifest.version) {
        Offer::Current => Offered::Current,
        Offer::WaitForStable => Offered::WaitForStable,
        // An older release from before there was a Linux download.
        Offer::Update if manifest.package().is_none() => {
            if crate::is_newer(&manifest.version, current) {
                Offered::Current
            } else {
                Offered::WaitForStable
            }
        }
        Offer::Update => Offered::Update(Box::new(manifest)),
    })
}

fn fetch_manifest(url: &str) -> Result<Manifest> {
    let text = get(url, 64 * 1024).context("fetching the update manifest")?;
    let signature = get(&format!("{url}.sig"), 1024).context("fetching the manifest signature")?;
    let signature = String::from_utf8(signature).context("the manifest signature is not text")?;
    verify_release_manifest(&text, &signature)
}

/// Fetches a small document whole, failing if it is larger than `limit` bytes.
fn get(url: &str, limit: usize) -> Result<Vec<u8>> {
    let mut body = Vec::new();
    http::fetch(url, |chunk| {
        anyhow::ensure!(
            body.len() + chunk.len() <= limit,
            "{url} is larger than {limit} bytes"
        );
        body.extend_from_slice(chunk);
        Ok(())
    })?;
    Ok(body)
}

/// A downloaded package whose size and SHA-256 match the manifest. The file stays open until
/// this is dropped, on Windows shared for reading only, so it cannot be changed or replaced
/// between the check and its use.
#[derive(Debug)]
pub struct Verified {
    pub path: PathBuf,
    pub version: String,
    /// Read on Linux, where the package is unpacked; elsewhere it only stays open.
    #[cfg_attr(windows, allow(dead_code))]
    pub(crate) file: File,
}

impl Verified {
    /// Opens `path` so it cannot be modified, then checks its size and hash.
    pub fn open(path: &Path, version: &str, package: &Package) -> Result<Self> {
        let mut file =
            system::open_locked(path).with_context(|| format!("opening {}", path.display()))?;
        let size = file.metadata()?.len();
        anyhow::ensure!(
            size == package.size,
            "the download is {size} bytes, the manifest says {}",
            package.size
        );
        let mut context = ring::digest::Context::new(&ring::digest::SHA256);
        let mut buffer = vec![0u8; 64 * 1024];
        loop {
            let n = file.read(&mut buffer)?;
            if n == 0 {
                break;
            }
            context.update(&buffer[..n]);
        }
        anyhow::ensure!(
            hex(context.finish().as_ref()).eq_ignore_ascii_case(&package.sha256),
            "the download's SHA-256 does not match the manifest"
        );
        file.rewind()?;
        Ok(Self {
            path: path.to_path_buf(),
            version: version.to_string(),
            file,
        })
    }
}

/// Downloads the package `manifest` names into `dir` (reusing an earlier complete download),
/// verifies it, and removes other downloads. `progress` gets the bytes so far; returning false
/// stops the download.
pub fn download(
    manifest: &Manifest,
    dir: &Path,
    mut progress: impl FnMut(u64) -> bool,
) -> Result<Verified> {
    let package = manifest
        .package()
        .context("this release has no download for this system")?;
    check_scheme(&package.url)?;
    fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    let path = dir.join(manifest.file_name());
    if let Ok(verified) = Verified::open(&path, &manifest.version, package) {
        return Ok(verified);
    }
    // With our ID, because `peet update` can run beside the program that does this by itself.
    let partial = dir.join(format!(
        "{}.{}.part",
        manifest.file_name(),
        std::process::id()
    ));
    let result = (|| {
        let mut file =
            File::create(&partial).with_context(|| format!("creating {}", partial.display()))?;
        let mut written = 0u64;
        http::fetch(&package.url, |chunk| {
            written += chunk.len() as u64;
            anyhow::ensure!(
                written <= package.size,
                "the download is larger than the manifest says"
            );
            anyhow::ensure!(progress(written), "the download was cancelled");
            file.write_all(chunk).context("writing the download")
        })
        .context("downloading the update")?;
        file.sync_all().context("writing the download")?;
        drop(file);
        let _ = fs::remove_file(&path);
        fs::rename(&partial, &path).with_context(|| format!("saving {}", path.display()))?;
        Verified::open(&path, &manifest.version, package)
    })();
    if result.is_err() {
        let _ = fs::remove_file(&partial);
    } else {
        prune(dir, &path);
    }
    result
}

/// Deletes other packages and downloads that stopped a day or more ago.
fn prune(dir: &Path, keep: &Path) {
    for entry in fs::read_dir(dir).into_iter().flatten().flatten() {
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().to_ascii_lowercase();
        if !name.starts_with("peetconnect-") || path == keep {
            continue;
        }
        let old = entry
            .metadata()
            .and_then(|m| m.modified())
            .is_ok_and(|t| t.elapsed().is_ok_and(|age| age > Duration::from_hours(24)));
        if old || Path::new(&name).extension().is_none_or(|e| e != "part") {
            let _ = fs::remove_file(path);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_right_bytes_verify() {
        let dir = std::env::temp_dir().join(format!("peet-verify-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("package");
        fs::write(&path, b"hello").unwrap();
        let mut package = Package {
            url: String::new(),
            sha256: "2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824".into(),
            size: 5,
        };
        drop(Verified::open(&path, "1.0.0", &package).unwrap());
        package.size = 6;
        assert!(Verified::open(&path, "1.0.0", &package).is_err());
        package.size = 5;
        fs::write(&path, b"hullo").unwrap();
        assert!(Verified::open(&path, "1.0.0", &package).is_err());
        let _ = fs::remove_dir_all(dir);
    }
}
