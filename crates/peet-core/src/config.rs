//! `client.toml`: settings the viewer, the CLI and the MCP server share.
//!
//! ```toml
//! [broker]
//! url = "https://broker.example.net"
//! token = "pbt_..."   # enrolment token; needed only until this device has registered
//! ```
//!
//! The user's file (`%LOCALAPPDATA%\PeetConnect\client.toml`, beside `client.key`) wins over the
//! machine-wide one (`%ProgramData%\PeetConnect\client.toml`), which a per-machine install
//! writes for every user.

use std::path::{Path, PathBuf};

use peet_transport::RelayUrl;
use serde::{Deserialize, Serialize};

const HEADER: &str = "\
# PeetConnect client settings, shared by the viewer, the `peet` CLI and its MCP server.
#
# [broker] reaches computers that are not on your tailnet, by their nine-digit ID.
#   url    the broker, e.g. \"https://broker.example.net\"
#   token  an enrolment token from the broker's operator. This device registers with it the
#          first time it uses the broker; after that the token is not needed.

";

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClientConfig {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub broker: Option<BrokerConfig>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BrokerConfig {
    pub url: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token: Option<String>,
}

impl BrokerConfig {
    /// The relay, which is the broker's own URL.
    pub fn relay(&self) -> Result<RelayUrl, ConfigError> {
        self.url
            .parse()
            .map_err(|_| ConfigError::BadUrl(self.url.clone()))
    }
}

#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    #[error("cannot read {}: {err}", .path.display())]
    Read { path: PathBuf, err: std::io::Error },
    #[error("{} is not valid: {err}", .path.display())]
    Parse { path: PathBuf, err: toml::de::Error },
    #[error("cannot write {}: {err}", .path.display())]
    Write { path: PathBuf, err: std::io::Error },
    #[error("{0:?} is not a broker URL (expected https://...)")]
    BadUrl(String),
    #[error("no local application data folder")]
    NoFolder,
}

impl ClientConfig {
    /// `%LOCALAPPDATA%\PeetConnect\client.toml`.
    pub fn user_path() -> Option<PathBuf> {
        peet_transport::identity::user_dir().map(|d| d.join("client.toml"))
    }

    /// `%ProgramData%\PeetConnect\client.toml`.
    pub fn machine_path() -> PathBuf {
        peet_transport::identity::machine_dir().join("client.toml")
    }

    /// The user's settings, falling back to the machine's: whichever file exists first. A file
    /// that exists but cannot be read is an error, never silently skipped.
    pub fn load() -> Result<Self, ConfigError> {
        for path in Self::user_path()
            .into_iter()
            .chain(std::iter::once(Self::machine_path()))
        {
            if let Some(config) = Self::read(&path)? {
                return Ok(config);
            }
        }
        Ok(Self::default())
    }

    /// Like [`ClientConfig::load`], but a broken file is logged and treated as empty.
    pub fn load_or_warn() -> Self {
        Self::load().unwrap_or_else(|err| {
            tracing::warn!(%err, "ignoring the client settings");
            Self::default()
        })
    }

    /// Reads one file; `None` when it does not exist.
    pub fn read(path: &Path) -> Result<Option<Self>, ConfigError> {
        let text = match std::fs::read_to_string(path) {
            Ok(text) => text,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(err) => {
                return Err(ConfigError::Read {
                    path: path.to_path_buf(),
                    err,
                })
            }
        };
        let config: Self = toml::from_str(&text).map_err(|err| ConfigError::Parse {
            path: path.to_path_buf(),
            err,
        })?;
        if let Some(broker) = &config.broker {
            broker.relay()?;
        }
        Ok(Some(config))
    }

    /// Writes the user's file whole (through a temporary file), with a comment header.
    pub fn save_user(&self) -> Result<PathBuf, ConfigError> {
        let path = Self::user_path().ok_or(ConfigError::NoFolder)?;
        self.write(&path)?;
        Ok(path)
    }

    pub fn write(&self, path: &Path) -> Result<(), ConfigError> {
        let write_err = |err| ConfigError::Write {
            path: path.to_path_buf(),
            err,
        };
        let body = toml::to_string_pretty(self).expect("client settings serialise");
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir).map_err(write_err)?;
        }
        let tmp = path.with_extension("toml.tmp");
        std::fs::write(&tmp, format!("{HEADER}{body}")).map_err(write_err)?;
        std::fs::rename(&tmp, path).map_err(write_err)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip_and_bad_url() {
        let dir = std::env::temp_dir().join(format!("peet-client-config-{}", std::process::id()));
        let path = dir.join("client.toml");
        let config = ClientConfig {
            broker: Some(BrokerConfig {
                url: "https://broker.example.net".into(),
                token: Some("pbt_x".into()),
            }),
        };
        config.write(&path).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.starts_with("# PeetConnect client settings"), "{text}");
        assert_eq!(ClientConfig::read(&path).unwrap(), Some(config));

        std::fs::write(&path, "[broker]\nurl = \"not a url\"\n").unwrap();
        assert!(matches!(
            ClientConfig::read(&path),
            Err(ConfigError::BadUrl(_))
        ));
        assert_eq!(ClientConfig::read(&dir.join("missing.toml")).unwrap(), None);
        let _ = std::fs::remove_dir_all(dir);
    }
}
