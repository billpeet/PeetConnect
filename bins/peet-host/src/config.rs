//! Host configuration: a TOML file with command-line overrides.
//!
//! The file lives at `%APPDATA%\PeetConnect\host.toml` (or `~/.config/PeetConnect/host.toml`)
//! for a console host and at `%ProgramData%\PeetConnect\host.toml` for the service and its
//! worker, unless `--config` says otherwise. Every key is optional. Example:
//!
//! ```toml
//! port = 7735
//! name = "studio-pc"
//! pin = "4821"
//!
//! [allow]
//! users = ["alice@example.com"]
//! tags = ["tag:admin"]
//! nodes = ["laptop"]
//! devices = ["b44866f9..."]  # device keys (`peet id`), on any path
//!
//! [broker]           # also take connections off the tailnet
//! url = "https://broker.example.net"  # directory and relay; leave out for direct only
//! token = "pbt_..."  # enrolment token, needed until the broker knows this host
//! port = 7736
//! upnp = true        # map the port on the router
//! accept_prompt = true  # an unpaired device may ask; someone at the tray accepts
//! password = "argon2id$..."  # written by `peet-host --set-password`, not by hand
//!
//! [video]
//! fps = 60
//! max_bitrate_kbps = 12000
//! capture = "auto"   # auto | dxgi | wgc | gdi (Windows)
//!
//! [update]
//! automatic = true    # the service installs updates by itself (per-machine installs)
//! ```

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct FileConfig {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bind: Option<IpAddr>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub port: Option<u16>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pin: Option<String>,
    #[serde(skip_serializing_if = "is_default")]
    pub allow: AllowConfig,
    /// Present (even empty) to listen on the iroh endpoint as well.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub broker: Option<BrokerConfig>,
    #[serde(skip_serializing_if = "is_default")]
    pub video: VideoConfig,
    #[serde(skip_serializing_if = "is_default")]
    pub update: UpdateConfig,
}

fn is_default<T: Default + PartialEq>(value: &T) -> bool {
    *value == T::default()
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct AllowConfig {
    /// Tailscale login names, e.g. `alice@example.com`.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub users: Vec<String>,
    /// ACL tags, e.g. `tag:admin`.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub tags: Vec<String>,
    /// Node stable IDs or MagicDNS host names.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub nodes: Vec<String>,
    /// Accept every node on the tailnet.
    #[serde(skip_serializing_if = "is_default")]
    pub any_tailnet: bool,
    /// Accept connections from this machine (loopback). For development only.
    #[serde(skip_serializing_if = "is_default")]
    pub local: bool,
    /// Device keys (64 hex digits, as `peet id` prints them), admitted whichever path they
    /// arrive by. The only way in over the broker until pairing lands.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub devices: Vec<String>,
}

/// The iroh endpoint for connections off the tailnet, and the broker it registers with.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct BrokerConfig {
    /// The broker's URL: its directory (`/v1`) and its relay. Without it only direct
    /// connections work, and the host has no ID.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    /// Enrolment token from the broker's operator. Needed for the first registration; a host
    /// the broker already knows re-registers without it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub token: Option<String>,
    /// UDP port for the iroh endpoint. Default 7736.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub port: Option<u16>,
    /// Map the port on the router with UPnP, so viewers behind other NATs can connect
    /// directly. Default true.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub upnp: Option<bool>,
    /// Let an unpaired device ask to connect, and someone at the tray accept. Default true.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub accept_prompt: Option<bool>,
    /// The unattended-access password's verifier (`peet-host --set-password` writes it). An
    /// unpaired device that knows the password pairs itself.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub password: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct VideoConfig {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fps: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_bitrate_kbps: Option<u32>,
    /// `auto`, `dxgi`, `wgc` or `gdi`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub capture: Option<String>,
    /// Wake the displays when a viewer connects and keep them (and the machine) awake until
    /// it leaves. Sleeping displays are composed only a few times a second, so capture
    /// crawls. Default true.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub wake_display: Option<bool>,
    /// Window streams and screenshots also show the window's popups (menus, tooltips,
    /// dropdowns). WGC does this by compositing in every top-level window of the same process
    /// that overlaps it, so another window of the same app can show through too. Windows 11
    /// 24H2 and later. Default true.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub window_popups: Option<bool>,
    /// `auto` (default): window streams use Windows.Graphics.Capture, which sees a window even
    /// when others cover it, falling back to cutting the window out of its monitor's capture
    /// where WGC is unavailable (the SYSTEM service). `crop` always cuts it out.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub window_capture: Option<String>,
}

/// Updates of a per-machine install, which the service applies.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct UpdateConfig {
    /// Install a downloaded update by itself once nothing is in use (the default). When false
    /// it waits for `peet update` or the tray's "Install now".
    #[serde(skip_serializing_if = "Option::is_none")]
    pub automatic: Option<bool>,
}

impl FileConfig {
    /// The settings given as command-line flags, for writing into a new file.
    pub fn from_cli(cli: &crate::Cli) -> Self {
        Self {
            bind: cli.bind,
            port: cli.port,
            name: cli.name.clone(),
            pin: cli.pin.clone(),
            allow: AllowConfig {
                users: cli.allow_user.clone(),
                tags: cli.allow_tag.clone(),
                nodes: cli.allow_node.clone(),
                any_tailnet: cli.allow_any_tailnet,
                local: cli.allow_local,
                devices: cli.allow_device.clone(),
            },
            broker: cli.broker_flags().then(|| BrokerConfig {
                url: cli.broker_url.clone(),
                token: cli.broker_token.clone(),
                port: cli.broker_port,
                upnp: None,
                accept_prompt: None,
                password: None,
            }),
            video: VideoConfig {
                fps: cli.fps,
                max_bitrate_kbps: cli.bitrate_kbps,
                capture: cli.capture.clone(),
                wake_display: None,
                window_popups: None,
                window_capture: None,
            },
            update: UpdateConfig::default(),
        }
    }

    /// A new configuration file: a header explaining the keys, then these settings.
    pub fn to_file_text(&self) -> Result<String> {
        let body = toml::to_string(self).context("formatting the configuration")?;
        Ok(format!("{TEMPLATE_HEADER}\n{body}"))
    }
}

const TEMPLATE_HEADER: &str = "\
# PeetConnect host configuration. Restart the host after editing.
#
# port = 7735
# name = \"studio-pc\"
# pin = \"4821\"            # required in addition to tailnet identity
#
# [allow]                 # who may connect; nobody is admitted without a rule
# users = [\"alice@example.com\"]
# tags = [\"tag:admin\"]
# nodes = [\"laptop\"]
# devices = [\"b44866f9...\"] # device keys, as `peet id` prints them
# any_tailnet = false
#
# [broker]                # also take connections off the tailnet, through a broker
# url = \"https://broker.example.net\"
# token = \"pbt_...\"       # enrolment token from the broker's operator
# port = 7736             # UDP
# upnp = true             # map the port on the router
# accept_prompt = true    # unpaired devices may ask; someone at the tray accepts
# password = \"...\"        # set with `peet-host --set-password`, not by hand
#
# [video]
# fps = 60
# max_bitrate_kbps = 12000
# capture = \"auto\"        # auto | dxgi | wgc | gdi
# wake_display = true     # wake the displays and keep them on while a viewer is connected
# window_popups = true    # window streams include the app's menus and other popups
# window_capture = \"auto\" # auto | crop (cut windows out of the monitor capture)
#
# [update]                # per-machine installs, updated by the service
# automatic = true        # false: download, but wait for `peet update` to install
";

/// The default file: per-user for a console host, machine-wide for the service and its worker.
pub fn default_path(machine: bool) -> Option<PathBuf> {
    #[cfg(windows)]
    if machine {
        return Some(crate::machine::config_path());
    }
    let _ = machine;
    dirs::config_dir().map(|d| d.join("PeetConnect").join("host.toml"))
}

/// Loads the file at `path`, or the default location. A missing default file is not an error.
pub fn load(path: Option<&Path>, machine: bool) -> Result<(FileConfig, Option<PathBuf>)> {
    let (path, required) = match path {
        Some(p) => (Some(p.to_path_buf()), true),
        None => (default_path(machine), false),
    };
    let Some(path) = path else {
        return Ok((FileConfig::default(), None));
    };
    match std::fs::read_to_string(&path) {
        Ok(text) => {
            let config: FileConfig =
                toml::from_str(&text).with_context(|| format!("parsing {}", path.display()))?;
            Ok((config, Some(path)))
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound && !required => {
            Ok((FileConfig::default(), None))
        }
        Err(err) => Err(err).with_context(|| format!("reading {}", path.display())),
    }
}

/// Fully resolved settings the host runs with.
#[derive(Debug, Clone)]
#[allow(clippy::struct_excessive_bools)] // independent on/off settings
pub struct HostConfig {
    pub bind: SocketAddr,
    pub name: String,
    pub pin: Option<String>,
    pub allow: AllowConfig,
    pub fps: u32,
    pub max_bitrate_kbps: u32,
    pub capture: String,
    /// See [`VideoConfig::wake_display`].
    pub wake_display: bool,
    /// See [`VideoConfig::window_popups`].
    pub window_popups: bool,
    /// `window_capture = "crop"`: see [`VideoConfig::window_capture`].
    pub window_crop: bool,
    /// True when running as the service worker: capture and input threads follow the active
    /// input desktop so they keep working across the secure desktop.
    pub follow_desktop: bool,
    /// The service installs downloaded updates by itself.
    pub auto_update: bool,
    /// `[allow] devices`, parsed.
    pub allow_devices: Vec<peet_transport::PublicKey>,
    /// Listen on the iroh endpoint too.
    pub broker: Option<BrokerSettings>,
}

/// `[broker]`, resolved.
#[derive(Debug, Clone)]
pub struct BrokerSettings {
    /// The broker URL as written, for the directory client. Its relay is in `endpoint`.
    pub url: Option<String>,
    pub token: Option<String>,
    pub endpoint: peet_transport::BrokerOptions,
    pub upnp: bool,
    pub accept_prompt: bool,
    pub password: Option<peet_transport::password::Verifier>,
}

impl HostConfig {
    pub fn resolve(file: FileConfig, cli: &crate::Cli) -> Result<Self> {
        let bind_ip = cli
            .bind
            .or(file.bind)
            .unwrap_or(IpAddr::V4(Ipv4Addr::UNSPECIFIED));
        let port = cli.port.or(file.port).unwrap_or(peet_proto::DEFAULT_PORT);
        let mut allow = file.allow;
        allow.users.extend(cli.allow_user.iter().cloned());
        allow.tags.extend(cli.allow_tag.iter().cloned());
        allow.nodes.extend(cli.allow_node.iter().cloned());
        allow.any_tailnet |= cli.allow_any_tailnet;
        allow.local |= cli.allow_local;
        allow.devices.extend(cli.allow_device.iter().cloned());
        let allow_devices = allow
            .devices
            .iter()
            .map(|k| {
                k.parse::<peet_transport::PublicKey>()
                    .map_err(|e| anyhow::anyhow!("[allow] devices: {k:?} is not a device key: {e}"))
            })
            .collect::<Result<Vec<_>>>()?;
        let mut broker = file.broker;
        if cli.broker_flags() {
            let b = broker.get_or_insert_with(BrokerConfig::default);
            b.url = cli.broker_url.clone().or(b.url.take());
            b.token = cli.broker_token.clone().or(b.token.take());
            b.port = cli.broker_port.or(b.port);
        }
        let broker = broker
            .map(|b| -> Result<_> {
                let url = b.url.filter(|u| !u.trim().is_empty());
                Ok(BrokerSettings {
                    endpoint: peet_transport::BrokerOptions {
                        relay: url
                            .as_ref()
                            .map(|u| u.parse().with_context(|| format!("[broker] url {u:?}")))
                            .transpose()?,
                        port: b.port.unwrap_or(peet_transport::broker::DEFAULT_PORT),
                        relay_only: false,
                    },
                    url,
                    token: b.token.filter(|t| !t.trim().is_empty()),
                    upnp: b.upnp.unwrap_or(true),
                    accept_prompt: b.accept_prompt.unwrap_or(true),
                    password: b
                        .password
                        .filter(|p| !p.trim().is_empty())
                        .map(|p| {
                            p.parse().map_err(|e| {
                                anyhow::anyhow!(
                                    "[broker] password: {e}; set it again with peet-host --set-password"
                                )
                            })
                        })
                        .transpose()?,
                })
            })
            .transpose()?;
        Ok(Self {
            bind: SocketAddr::new(bind_ip, port),
            name: cli
                .name
                .clone()
                .or(file.name)
                .unwrap_or_else(|| gethostname::gethostname().to_string_lossy().into_owned()),
            pin: cli.pin.clone().or(file.pin).filter(|p| !p.is_empty()),
            allow,
            fps: cli.fps.or(file.video.fps).unwrap_or(60).clamp(1, 240),
            max_bitrate_kbps: cli
                .bitrate_kbps
                .or(file.video.max_bitrate_kbps)
                .unwrap_or(12_000)
                .max(200),
            capture: cli
                .capture
                .clone()
                .or(file.video.capture)
                .unwrap_or_else(|| "auto".into()),
            wake_display: file.video.wake_display.unwrap_or(true),
            window_popups: file.video.window_popups.unwrap_or(true),
            window_crop: file.video.window_capture.as_deref() == Some("crop"),
            follow_desktop: cli.session_worker,
            auto_update: file.update.automatic.unwrap_or(true),
            allow_devices,
            broker,
        })
    }

    /// True when at least one rule can admit somebody.
    pub fn admits_anyone(&self) -> bool {
        let a = &self.allow;
        a.any_tailnet
            || a.local
            || !a.users.is_empty()
            || !a.tags.is_empty()
            || !a.nodes.is_empty()
            || !self.allow_devices.is_empty()
    }
}

/// Writes `[broker] password` into the file at `path` (creating the file, or the table, if
/// needed), or removes it when `verifier` is `None`. Everything else in the file, comments
/// included, stays as it was. Returns whether the file had a `[broker]` table before.
pub fn write_password(
    path: &Path,
    verifier: Option<&peet_transport::password::Verifier>,
) -> Result<bool> {
    edit_broker(path, &[("password", verifier.map(ToString::to_string))])
}

/// Sets `[broker] url` and, when given, `token` (what the installer asks for), like
/// [`write_password`]. Returns whether the file had a `[broker]` table before.
pub fn write_broker(path: &Path, url: &str, token: Option<&str>) -> Result<bool> {
    url.parse::<peet_transport::RelayUrl>()
        .map_err(|_| anyhow::anyhow!("{url:?} is not a broker URL (expected https://...)"))?;
    let mut edits = vec![("url", Some(url.to_string()))];
    if let Some(token) = token {
        edits.push(("token", Some(token.to_string())));
    }
    edit_broker(path, &edits)
}

/// Writes a file only this user can read: these hold the PIN, password verifier and pairings.
pub fn write_private(path: &Path, text: &str) -> std::io::Result<()> {
    use std::io::Write as _;
    peet_transport::identity::create_private(path)?.write_all(text.as_bytes())
}

/// Sets (`Some`) or removes (`None`) keys of the `[broker]` table in place, creating the file
/// or the table as needed. Returns whether the file had a `[broker]` table before.
fn edit_broker(path: &Path, edits: &[(&str, Option<String>)]) -> Result<bool> {
    let (text, existed) = match std::fs::read_to_string(path) {
        Ok(text) => (text, true),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            // A new file: the template header, then an empty table (toml_edit would put a
            // table added to a comment-only document above the comments).
            let text = FileConfig {
                broker: Some(BrokerConfig::default()),
                ..FileConfig::default()
            }
            .to_file_text()?;
            (text, false)
        }
        Err(err) => return Err(err).with_context(|| format!("reading {}", path.display())),
    };
    let mut doc: toml_edit::DocumentMut = text
        .parse()
        .with_context(|| format!("parsing {}", path.display()))?;
    let had_broker = existed && doc.contains_key("broker");
    for (key, value) in edits {
        match value {
            Some(value) => {
                let broker = doc
                    .entry("broker")
                    .or_insert_with(toml_edit::table)
                    .as_table_like_mut()
                    .context("[broker] in the configuration is not a table")?;
                broker.insert(key, toml_edit::value(value.clone()));
            }
            None => {
                if let Some(broker) = doc.get_mut("broker").and_then(|b| b.as_table_like_mut()) {
                    broker.remove(key);
                }
            }
        }
    }
    let updated = doc.to_string();
    // Refuse to write something the host would then fail to read.
    toml::from_str::<FileConfig>(&updated).context("the updated configuration does not parse")?;
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    }
    let temp = path.with_extension("toml.tmp");
    write_private(&temp, &updated).with_context(|| format!("writing {}", temp.display()))?;
    std::fs::rename(&temp, path).with_context(|| format!("replacing {}", path.display()))?;
    Ok(had_broker)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn password_edit_keeps_the_rest() {
        let dir = std::env::temp_dir().join(format!("peet-config-{}", std::process::id()));
        let path = dir.join("host.toml");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            &path,
            "# my notes\nport = 7745 # keep\n\n[broker]\nurl = \"https://b.example\"\n",
        )
        .unwrap();
        let verifier = peet_transport::password::Verifier::create("correct horse").unwrap();
        assert!(write_password(&path, Some(&verifier)).unwrap());
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(
            text.starts_with("# my notes\nport = 7745 # keep\n"),
            "{text}"
        );
        let file: FileConfig = toml::from_str(&text).unwrap();
        let broker = file.broker.unwrap();
        assert_eq!(broker.url.as_deref(), Some("https://b.example"));
        assert_eq!(broker.password, Some(verifier.to_string()));

        write_password(&path, None).unwrap();
        let file: FileConfig = toml::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(file.broker.unwrap().password, None);

        // The broker settings go in beside the password.
        assert!(write_broker(&path, "https://other.example", Some("pbt_x")).unwrap());
        let file: FileConfig = toml::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        let broker = file.broker.unwrap();
        assert_eq!(broker.url.as_deref(), Some("https://other.example"));
        assert_eq!(broker.token.as_deref(), Some("pbt_x"));
        assert!(write_broker(&path, "not a url", None).is_err());

        // A new file gets the template header and a [broker] table.
        let fresh = dir.join("fresh.toml");
        assert!(!write_password(&fresh, Some(&verifier)).unwrap());
        let text = std::fs::read_to_string(&fresh).unwrap();
        assert!(
            text.starts_with("# PeetConnect host configuration"),
            "{text}"
        );
        assert!(toml::from_str::<FileConfig>(&text)
            .unwrap()
            .broker
            .is_some());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn parses_example() {
        let text = r#"
            port = 8000
            [allow]
            users = ["a@b.c"]
            [video]
            fps = 30
        "#;
        let config: FileConfig = toml::from_str(text).unwrap();
        assert_eq!(config.port, Some(8000));
        assert_eq!(config.allow.users, vec!["a@b.c".to_string()]);
        assert_eq!(config.video.fps, Some(30));
    }

    #[test]
    fn written_file_reads_back() {
        let config = FileConfig {
            pin: Some("4821".into()),
            allow: AllowConfig {
                users: vec!["a@b.c".into()],
                ..AllowConfig::default()
            },
            ..FileConfig::default()
        };
        let text = config.to_file_text().unwrap();
        assert!(
            !text.contains("\n[video]"),
            "empty tables are left out:\n{text}"
        );
        assert_eq!(toml::from_str::<FileConfig>(&text).unwrap(), config);
        assert_eq!(
            toml::from_str::<FileConfig>(&FileConfig::default().to_file_text().unwrap()).unwrap(),
            FileConfig::default()
        );
    }

    #[test]
    fn broker_table_and_devices() {
        let text = r#"
            [allow]
            devices = ["b44866f9e59ff21c6544ec10499325e6a368f2e87bb74d4ae3d273ce12197875"]
            [broker]
        "#;
        let config: FileConfig = toml::from_str(text).unwrap();
        assert_eq!(config.broker, Some(BrokerConfig::default()));
        assert_eq!(config.allow.devices.len(), 1);
        let full: FileConfig = toml::from_str(
            r#"
            [broker]
            url = "https://broker.example.net"
            token = "pbt_00"
            port = 7800
            upnp = false
            accept_prompt = false
            password = "argon2id$m=19456,t=2,p=1$00$00"
        "#,
        )
        .unwrap();
        let b = full.broker.unwrap();
        assert_eq!(b.token.as_deref(), Some("pbt_00"));
        assert_eq!((b.port, b.upnp), (Some(7800), Some(false)));
        assert_eq!(b.accept_prompt, Some(false));
        assert!(b.password.is_some());
        let no_broker: FileConfig = toml::from_str("port = 1").unwrap();
        assert_eq!(no_broker.broker, None);
    }

    #[test]
    fn rejects_unknown_keys() {
        assert!(toml::from_str::<FileConfig>("prot = 1").is_err());
    }
}
