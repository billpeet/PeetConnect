//! PeetConnect's updater, for every program that can keep a computer up to date.
//!
//! Every release carries `latest.json` and `latest.json.sig`, an ed25519 signature over the exact
//! bytes of `latest.json` made with the key behind `packaging/update-key.pub`. A manifest is
//! accepted only if the signature verifies and its version is newer than ours, so an older signed
//! manifest cannot be replayed. The package it names must then match the manifest's SHA-256 and
//! size.
//!
//! There are two channels: stable is the newest release somebody published, canary a build of
//! every push to master. [`offer`] says what a channel's manifest means to an installed copy.
//!
//! - [`store`]: what is kept on disk and shared between programs: settings, state, the download
//! - [`worker`]: when to check, download and install, in whichever program holds the lock
//! - [`apply`]: installs a package from outside the programs it replaces, and puts the old
//!   version back if the new host does not start
//!
//! See docs/PACKAGING.md.

use anyhow::{bail, Context, Result};
use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine as _;
use serde::{Deserialize, Serialize};

#[cfg(any(windows, target_os = "linux"))]
pub mod apply;
#[cfg(any(windows, target_os = "linux"))]
mod download;
#[cfg_attr(windows, path = "http/windows.rs")]
#[cfg_attr(not(windows), path = "http/linux.rs")]
#[cfg(any(windows, target_os = "linux"))]
mod http;
#[cfg(any(windows, target_os = "linux"))]
pub mod store;
#[cfg_attr(windows, path = "system/windows.rs")]
#[cfg_attr(not(windows), path = "system/linux.rs")]
#[cfg(any(windows, target_os = "linux"))]
mod system;
#[cfg(any(windows, target_os = "linux"))]
pub mod worker;

#[cfg(any(windows, target_os = "linux"))]
pub use download::{check, download, Offered, Verified};
#[cfg(any(windows, target_os = "linux"))]
pub use system::*;

/// Where the releases are.
const RELEASES: &str = "https://github.com/billpeet/PeetConnect/releases";

/// Overrides where the manifest is (for testing against a local server; plain `http://` is
/// allowed then). `{channel}` in it becomes the channel's name. The signature is still required,
/// so this cannot be used to push an unsigned build.
pub const MANIFEST_URL_ENV: &str = "PEETCONNECT_UPDATE_MANIFEST";

/// The release signing key, base64 of the raw 32-byte ed25519 public key. Builds for testing
/// the updater itself trust a key of their own instead; the tests fail in such a build.
const PUBLIC_KEY: &str = match option_env!("PEETCONNECT_TEST_UPDATE_KEY") {
    Some(key) => key,
    None => include_str!("../../../packaging/update-key.pub"),
};

/// The version of this build.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// Whom a copy is installed for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Scope {
    /// One user, who can update it: `%LOCALAPPDATA%\\Programs\\PeetConnect`, or
    /// `~/.local/opt/peetconnect`.
    User,
    /// Everyone on a Windows computer, updated by the service: `%ProgramFiles%\\PeetConnect`.
    Machine,
}

/// The installed copy a program belongs to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Installation {
    pub scope: Scope,
    pub dir: std::path::PathBuf,
}

/// Which builds a computer gets.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Channel {
    /// Releases published by hand.
    #[default]
    Stable,
    /// Every push to master, as soon as it is built.
    Canary,
}

impl Channel {
    pub const ALL: [Self; 2] = [Self::Stable, Self::Canary];

    /// The channel a version was built for: canaries are `1.2.3-canary.45`.
    pub fn of(version: &str) -> Self {
        if version.contains("-canary.") {
            Self::Canary
        } else {
            Self::Stable
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Stable => "stable",
            Self::Canary => "canary",
        }
    }

    /// As a title.
    pub fn title(self) -> &'static str {
        match self {
            Self::Stable => "Stable",
            Self::Canary => "Canary",
        }
    }

    /// Where the channel's manifest is. GitHub serves the newest release that is neither a draft
    /// nor a pre-release as `latest`; `canary` is a fixed pre-release that CI points at the
    /// newest build.
    pub fn manifest_url(self) -> String {
        if let Some(url) = std::env::var(MANIFEST_URL_ENV)
            .ok()
            .filter(|u| !u.trim().is_empty())
        {
            return url.replace("{channel}", self.name());
        }
        match self {
            Self::Stable => format!("{RELEASES}/latest/download/latest.json"),
            Self::Canary => format!("{RELEASES}/download/canary/latest.json"),
        }
    }
}

impl std::str::FromStr for Channel {
    type Err = anyhow::Error;

    fn from_str(text: &str) -> Result<Self> {
        Self::ALL
            .into_iter()
            .find(|c| c.name().eq_ignore_ascii_case(text.trim()))
            .with_context(|| format!("{text} is not a channel; there are stable and canary"))
    }
}

/// The page that lists a version's changes and downloads.
pub fn release_page(version: &str) -> String {
    let prefix = match Channel::of(version) {
        Channel::Stable => "v",
        Channel::Canary => "canary-v",
    };
    format!("{RELEASES}/tag/{prefix}{version}")
}

/// `latest.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Manifest {
    pub version: String,
    /// RFC 3339 time the release was built.
    pub published: String,
    /// Release page.
    pub notes: String,
    /// Absent in releases from before there were channels, which are all stable.
    #[serde(default)]
    pub channel: Channel,
    /// The Windows installer. Its name is what versions up to 0.5 look for.
    pub installer: Package,
    /// The Linux download, a `.tar.gz`.
    #[serde(default)]
    pub linux: Option<Package>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Package {
    pub url: String,
    /// Lowercase hex.
    pub sha256: String,
    pub size: u64,
}

impl Manifest {
    /// The package for this system, if the release has one.
    pub fn package(&self) -> Option<&Package> {
        if cfg!(windows) {
            Some(&self.installer)
        } else {
            self.linux.as_ref()
        }
    }

    /// File name the package is stored under while staged.
    pub fn file_name(&self) -> String {
        let version = &self.version;
        if cfg!(windows) {
            format!("PeetConnect-{version}-setup.exe")
        } else {
            format!("PeetConnect-{version}-linux-x64.tar.gz")
        }
    }
}

/// What a channel's newest release means to an installed version.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Offer {
    /// Nothing newer.
    Current,
    /// Install it.
    Update,
    /// A canary going back to stable, whose newest release is older than what the canary was
    /// built on. The next stable release ends the wait.
    WaitForStable,
}

/// Whether `current` should move to `candidate`, on the `selected` channel.
///
/// Versions only go up, with one exception: a canary going back to stable may go down to the
/// release it was built on (`0.5.1-canary.7` to `0.5.0`), and no further, so an old release
/// cannot be played back to it.
pub fn offer(current: &str, selected: Channel, candidate: &str) -> Offer {
    if is_newer(candidate, current) {
        return Offer::Update;
    }
    if selected == Channel::Stable && Channel::of(current) == Channel::Canary {
        if let (Some(candidate), Some(mut base)) =
            (Version::parse(candidate), Version::parse(current))
        {
            base.pre.clear();
            base.core[2] = base.core[2].saturating_sub(1);
            return if candidate.pre.is_empty() && candidate >= base {
                Offer::Update
            } else {
                Offer::WaitForStable
            };
        }
    }
    Offer::Current
}

/// The trusted public key compiled into this build.
fn public_key() -> Result<Vec<u8>> {
    let key = BASE64
        .decode(PUBLIC_KEY.trim())
        .context("update-key.pub is not base64")?;
    anyhow::ensure!(key.len() == 32, "update-key.pub is not an ed25519 key");
    Ok(key)
}

/// Verifies `signature` (base64, as in `latest.json.sig`) over `text` with `key` and parses the
/// manifest. Nothing in `text` is looked at before the signature checks out.
pub fn verify_manifest(text: &[u8], signature: &str, key: &[u8]) -> Result<Manifest> {
    let signature = BASE64
        .decode(signature.trim())
        .context("the manifest signature is not base64")?;
    ring::signature::UnparsedPublicKey::new(&ring::signature::ED25519, key)
        .verify(text, &signature)
        .map_err(|_| anyhow::anyhow!("the update manifest's signature does not verify"))?;
    let manifest: Manifest =
        serde_json::from_slice(text).context("the update manifest is not valid JSON")?;
    anyhow::ensure!(
        Version::parse(&manifest.version).is_some(),
        "the update manifest has an invalid version {:?}",
        manifest.version
    );
    for package in std::iter::once(&manifest.installer).chain(&manifest.linux) {
        anyhow::ensure!(
            package.sha256.len() == 64 && package.sha256.bytes().all(|b| b.is_ascii_hexdigit()),
            "the update manifest has an invalid SHA-256"
        );
    }
    Ok(manifest)
}

/// Verifies a manifest against the key compiled into this build.
pub fn verify_release_manifest(text: &[u8], signature: &str) -> Result<Manifest> {
    verify_manifest(text, signature, &public_key()?)
}

/// True when `candidate` is a strictly newer version than `current`. Unparseable versions are
/// never newer.
pub fn is_newer(candidate: &str, current: &str) -> bool {
    match (Version::parse(candidate), Version::parse(current)) {
        (Some(candidate), Some(current)) => candidate > current,
        _ => false,
    }
}

/// A semantic version (`1.2.3`, `1.2.3-rc.1`; build metadata after `+` is ignored), ordered by
/// semver precedence.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Version {
    core: [u64; 3],
    pre: Vec<Identifier>,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
enum Identifier {
    // Declared first: numeric identifiers sort before alphanumeric ones.
    Numeric(u64),
    Text(String),
}

impl Version {
    fn parse(text: &str) -> Option<Self> {
        let text = text.trim().trim_start_matches('v');
        let text = text.split_once('+').map_or(text, |(v, _)| v);
        let (core, pre) = match text.split_once('-') {
            Some((core, pre)) => (core, Some(pre)),
            None => (text, None),
        };
        let mut parts = core.split('.').map(|p| p.parse::<u64>().ok());
        let core = [parts.next()??, parts.next()??, parts.next()??];
        if parts.next().is_some() {
            return None;
        }
        let pre = match pre {
            None => Vec::new(),
            Some(pre) => pre
                .split('.')
                .map(|id| {
                    if id.is_empty() {
                        None
                    } else if let Ok(n) = id.parse() {
                        Some(Identifier::Numeric(n))
                    } else {
                        Some(Identifier::Text(id.to_string()))
                    }
                })
                .collect::<Option<_>>()?,
        };
        Some(Self { core, pre })
    }
}

impl PartialOrd for Version {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for Version {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        use std::cmp::Ordering;
        self.core.cmp(&other.core).then_with(|| {
            match (self.pre.is_empty(), other.pre.is_empty()) {
                (true, true) => Ordering::Equal,
                // A pre-release sorts before the release itself.
                (true, false) => Ordering::Greater,
                (false, true) => Ordering::Less,
                (false, false) => self.pre.cmp(&other.pre),
            }
        })
    }
}

/// What the updater is doing, for display.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum Status {
    /// No check has finished yet.
    #[default]
    Unknown,
    Checking,
    UpToDate {
        /// Unix seconds of the last successful check.
        checked: u64,
    },
    /// Back to stable, once there is a release this version can go to.
    WaitingForStable,
    /// Found, and not downloaded because the connection is metered.
    Available {
        version: String,
    },
    Downloading {
        version: String,
        #[serde(default)]
        done: u64,
        #[serde(default)]
        total: u64,
    },
    /// Downloaded and verified; waiting until nothing is in use, or for someone to install it.
    Ready {
        version: String,
        /// Installs by itself once idle. False with automatic installs switched off.
        automatic: bool,
        /// Unix seconds since when it has been waiting.
        since: u64,
        /// What is keeping it from installing right now, for display.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        waiting_for: Vec<String>,
    },
    Installing {
        version: String,
    },
    /// The files are in place; programs still running are the old version until they restart.
    Installed {
        version: String,
    },
    Failed {
        message: String,
        /// Unix seconds of the first failure in a row.
        since: u64,
        /// It was installed, did not work, and the version before is back.
        #[serde(default)]
        went_back: bool,
    },
}

impl Status {
    /// One line for a menu or panel, or `None` when there is nothing to say.
    pub fn line(&self) -> Option<String> {
        Some(match self {
            Self::Unknown | Self::UpToDate { .. } => return None,
            Self::Checking => "Checking for updates…".into(),
            Self::WaitingForStable => "Moves to Stable with its next release".into(),
            Self::Available { version } => {
                format!("PeetConnect {version} is available (metered connection)")
            }
            Self::Downloading {
                version,
                done,
                total,
            } if *total > 0 => format!(
                "Downloading PeetConnect {version}… {}%",
                (done * 100 / total).min(100)
            ),
            Self::Downloading { version, .. } => format!("Downloading PeetConnect {version}…"),
            Self::Ready {
                version,
                automatic: true,
                waiting_for,
                ..
            } => {
                if waiting_for.is_empty() {
                    format!("PeetConnect {version} installs shortly")
                } else {
                    format!(
                        "PeetConnect {version} installs when {} closes",
                        waiting_for.join(" and ")
                    )
                }
            }
            Self::Ready { version, .. } => format!("PeetConnect {version} is ready to install"),
            Self::Installing { version } => format!("Installing PeetConnect {version}…"),
            Self::Installed { version } => {
                format!("PeetConnect {version} is installed; restart to use it")
            }
            Self::Failed {
                message,
                went_back: true,
                ..
            } => message.clone(),
            Self::Failed { message, .. } => format!("Update failed: {message}"),
        })
    }
}

/// Current time in Unix seconds.
pub fn now_unix() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// Lowercase hex of `bytes`.
fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    bytes.iter().fold(String::new(), |mut out, b| {
        let _ = write!(out, "{b:02x}");
        out
    })
}

/// Rejects anything but `https://` (and `http://` when the manifest URL was overridden for
/// testing).
fn check_scheme(url: &str) -> Result<()> {
    if url.starts_with("https://") {
        return Ok(());
    }
    if url.starts_with("http://") && std::env::var_os(MANIFEST_URL_ENV).is_some() {
        return Ok(());
    }
    bail!("refusing to download from {url}: not https")
}

#[cfg(test)]
mod tests {
    use super::*;
    use ring::signature::KeyPair as _;

    #[test]
    fn versions_order_by_semver_precedence() {
        assert!(is_newer("0.2.1", "0.2.0"));
        assert!(is_newer("0.10.0", "0.9.9"));
        assert!(is_newer("1.0.0", "1.0.0-rc.2"));
        assert!(is_newer("1.0.0-rc.10", "1.0.0-rc.2"));
        assert!(is_newer("1.0.0-rc.1", "1.0.0-beta"));
        assert!(is_newer("1.0.0-beta.1", "1.0.0-beta"));
        assert!(is_newer("v0.3.0", "0.2.0+build.5"));
        assert!(!is_newer("0.2.0", "0.2.0"));
        assert!(!is_newer("0.2.0+other", "0.2.0"));
        assert!(!is_newer("0.1.9", "0.2.0"));
        assert!(!is_newer("garbage", "0.2.0"));
        assert!(!is_newer("1.2", "0.2.0"));
        assert!(!is_newer("1.2.3.4", "0.2.0"));
        assert!(!is_newer("1.0.0-", "0.2.0"));
    }

    fn signed(text: &str) -> (Vec<u8>, String) {
        let rng = ring::rand::SystemRandom::new();
        let pkcs8 = ring::signature::Ed25519KeyPair::generate_pkcs8(&rng).unwrap();
        let pair = ring::signature::Ed25519KeyPair::from_pkcs8(pkcs8.as_ref()).unwrap();
        let signature = BASE64.encode(pair.sign(text.as_bytes()).as_ref());
        (pair.public_key().as_ref().to_vec(), signature)
    }

    const MANIFEST: &str = r#"{
  "installer": {
    "sha256": "4db89e79a3f8512553de45523aa6260d5cdb679b9c18f8b6ab7d9abf11a02d03",
    "size": 9028820,
    "url": "https://github.com/billpeet/peetconnect/releases/download/v0.2.0/PeetConnect-0.2.0-setup.exe"
  },
  "notes": "https://github.com/billpeet/peetconnect/releases/tag/v0.2.0",
  "published": "2026-11-13T05:12:37Z",
  "version": "0.2.0"
}
"#;

    #[test]
    fn verifies_and_parses_a_signed_manifest() {
        let (key, signature) = signed(MANIFEST);
        let manifest = verify_manifest(MANIFEST.as_bytes(), &signature, &key).unwrap();
        assert_eq!(manifest.version, "0.2.0");
        assert_eq!(manifest.installer.size, 9_028_820);
        assert_eq!(manifest.channel, Channel::Stable);
        assert_eq!(manifest.linux, None);
    }

    #[test]
    fn rejects_tampered_manifests_and_wrong_keys() {
        let (key, signature) = signed(MANIFEST);
        let tampered = MANIFEST.replace("9028820", "9028821");
        assert!(verify_manifest(tampered.as_bytes(), &signature, &key).is_err());
        let (other_key, _) = signed(MANIFEST);
        assert!(verify_manifest(MANIFEST.as_bytes(), &signature, &other_key).is_err());
        assert!(verify_manifest(MANIFEST.as_bytes(), "not base64!", &key).is_err());
    }

    /// The v0.2.0 release on GitHub, signed in CI with the real key.
    #[test]
    fn accepts_the_published_v0_2_0_manifest() {
        let signature = "hwL+FJJfQI4G/rsQkjS2BbkAlE1TryjgczNpmq9MHDWmnTi/dms3WXe8chliCjgLgURoBFF4PLVEnvica+HhAw==";
        let manifest = verify_release_manifest(MANIFEST.as_bytes(), signature).unwrap();
        assert_eq!(manifest.version, "0.2.0");
    }

    #[test]
    fn a_canary_goes_back_no_further_than_what_it_was_built_on() {
        use Channel::{Canary, Stable};
        let canary = "0.5.1-canary.7";
        assert_eq!(offer(canary, Stable, "0.5.1"), Offer::Update);
        assert_eq!(offer(canary, Stable, "0.5.0"), Offer::Update);
        assert_eq!(offer(canary, Stable, "0.4.3"), Offer::WaitForStable);
        assert_eq!(offer(canary, Stable, "0.5.0-rc.1"), Offer::WaitForStable);
        // On canary, and between stable releases, only ever forward.
        assert_eq!(offer(canary, Canary, "0.5.1-canary.8"), Offer::Update);
        assert_eq!(offer(canary, Canary, "0.5.1-canary.6"), Offer::Current);
        assert_eq!(offer("0.5.0", Canary, canary), Offer::Update);
        assert_eq!(offer("0.5.1", Canary, canary), Offer::Current);
        assert_eq!(offer("0.5.0", Stable, "0.4.3"), Offer::Current);
    }

    #[test]
    fn channels_have_feeds_and_pages() {
        assert_eq!(Channel::of("0.5.1-canary.7"), Channel::Canary);
        assert_eq!(Channel::of("0.5.1-rc.1"), Channel::Stable);
        assert_eq!("Canary".parse::<Channel>().unwrap(), Channel::Canary);
        assert!("nightly".parse::<Channel>().is_err());
        if std::env::var_os(MANIFEST_URL_ENV).is_none() {
            assert!(Channel::Canary
                .manifest_url()
                .ends_with("/releases/download/canary/latest.json"));
        }
        assert!(release_page("0.5.1-canary.7").ends_with("/tag/canary-v0.5.1-canary.7"));
        assert!(release_page("0.5.1").ends_with("/tag/v0.5.1"));
    }

    #[test]
    fn status_serialises_with_a_state_tag() {
        let status = Status::Ready {
            version: "0.2.1".into(),
            automatic: true,
            since: 5,
            waiting_for: vec!["peet.exe".into()],
        };
        let text = serde_json::to_string(&status).unwrap();
        assert_eq!(
            text,
            r#"{"state":"ready","version":"0.2.1","automatic":true,"since":5,"waiting_for":["peet.exe"]}"#
        );
        assert_eq!(serde_json::from_str::<Status>(&text).unwrap(), status);
    }

    #[test]
    fn only_https_without_an_override() {
        assert!(check_scheme("https://github.com/x").is_ok());
        if std::env::var_os(MANIFEST_URL_ENV).is_none() {
            assert!(check_scheme("http://github.com/x").is_err());
        }
        assert!(check_scheme("file:///c:/x").is_err());
    }
}
