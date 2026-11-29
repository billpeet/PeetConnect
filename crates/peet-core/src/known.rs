//! Hosts this device has connected to, with the key each presented: `known_hosts.toml` beside
//! `client.key`, shared by the viewer, the CLI and the MCP server.
//!
//! The key is pinned the first time, which for most hosts is a Tailscale session (Tailscale
//! vouches for the address). After that, a host reached through the broker must present the
//! same key, whatever the directory says; a host reached over Tailscale may present a new one
//! (it was reinstalled) and the pin follows it. Each entry also links the host's tailnet
//! address and broker ID, so a computer saved by either one can be reached by the other.

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use peet_transport::broker_api::HostId;
use peet_transport::PublicKey;
use serde::{Deserialize, Serialize};

const HEADER: &str = "\
# Computers this device has connected to, and the key each presented. Written by PeetConnect;
# delete an entry to forget a computer's key (the next connection pins it again).

";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct KnownHost {
    /// The host's device key, 64 hex digits.
    pub key: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub broker_id: Option<HostId>,
    /// The broker the ID belongs to.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub broker: Option<String>,
    /// The last address it answered at over Tailscale (or plain QUIC).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tailnet: Option<SocketAddr>,
    /// Unix seconds of the last connection.
    #[serde(default)]
    pub last_unix: u64,
}

impl KnownHost {
    pub fn public_key(&self) -> Option<PublicKey> {
        self.key.parse().ok()
    }
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct File {
    #[serde(default, rename = "host")]
    hosts: Vec<KnownHost>,
}

/// The known hosts, as loaded. Changes go straight to disk.
#[derive(Debug, Default, Clone)]
pub struct KnownHosts {
    path: Option<PathBuf>,
    hosts: Vec<KnownHost>,
}

impl KnownHosts {
    pub fn default_path() -> Option<PathBuf> {
        peet_transport::identity::user_dir().map(|d| d.join("known_hosts.toml"))
    }

    /// Loads this user's file. A missing file is empty; a broken one is logged and treated as
    /// empty, and is not overwritten (so nothing in it is lost).
    pub fn load() -> Self {
        match Self::default_path() {
            Some(path) => Self::load_from(&path),
            None => Self::default(),
        }
    }

    pub fn load_from(path: &Path) -> Self {
        match std::fs::read_to_string(path) {
            Ok(text) => match toml::from_str::<File>(&text) {
                Ok(file) => Self {
                    path: Some(path.to_path_buf()),
                    hosts: file.hosts,
                },
                Err(err) => {
                    tracing::warn!(path = %path.display(), %err, "known hosts file is not valid; not using or changing it");
                    Self::default()
                }
            },
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Self {
                path: Some(path.to_path_buf()),
                hosts: Vec::new(),
            },
            Err(err) => {
                tracing::warn!(path = %path.display(), %err, "cannot read the known hosts");
                Self::default()
            }
        }
    }

    /// An empty list that is never saved.
    pub fn in_memory() -> Self {
        Self::default()
    }

    pub fn hosts(&self) -> &[KnownHost] {
        &self.hosts
    }

    pub fn by_key(&self, key: PublicKey) -> Option<&KnownHost> {
        let key = key.to_string();
        self.hosts.iter().find(|h| h.key.eq_ignore_ascii_case(&key))
    }

    pub fn by_id(&self, id: HostId) -> Option<&KnownHost> {
        self.hosts.iter().find(|h| h.broker_id == Some(id))
    }

    pub fn by_tailnet(&self, addr: SocketAddr) -> Option<&KnownHost> {
        self.hosts.iter().find(|h| h.tailnet == Some(addr))
    }

    /// Records a successful connection: the host's key with its name, and whichever of its
    /// tailnet address and broker ID this connection learnt. An entry for the same address or
    /// ID under another key (a host reinstalled, or a stale ID) loses that link.
    pub fn remember(
        &mut self,
        key: PublicKey,
        name: &str,
        tailnet: Option<SocketAddr>,
        broker_id: Option<(HostId, &str)>,
    ) {
        // Start from the file as it is now, so another process's update is not lost.
        if let Some(path) = &self.path {
            let fresh = Self::load_from(path);
            if fresh.path.is_some() {
                self.hosts = fresh.hosts;
            }
        }
        let hex = key.to_string();
        for other in self
            .hosts
            .iter_mut()
            .filter(|h| !h.key.eq_ignore_ascii_case(&hex))
        {
            if tailnet.is_some() && other.tailnet == tailnet {
                other.tailnet = None;
            }
            if let Some((id, _)) = broker_id {
                if other.broker_id == Some(id) {
                    other.broker_id = None;
                    other.broker = None;
                }
            }
        }
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        let existing = self
            .hosts
            .iter()
            .position(|h| h.key.eq_ignore_ascii_case(&hex));
        let index = existing.unwrap_or_else(|| {
            self.hosts.push(KnownHost {
                key: hex,
                name: String::new(),
                broker_id: None,
                broker: None,
                tailnet: None,
                last_unix: 0,
            });
            self.hosts.len() - 1
        });
        let entry = &mut self.hosts[index];
        name.clone_into(&mut entry.name);
        if tailnet.is_some() {
            entry.tailnet = tailnet;
        }
        if let Some((id, broker)) = broker_id {
            entry.broker_id = Some(id);
            entry.broker = Some(broker.to_string());
        }
        entry.last_unix = now;
        self.save();
    }

    /// Forgets a host's key and everything linked to it.
    pub fn forget(&mut self, key: PublicKey) -> bool {
        let hex = key.to_string();
        let before = self.hosts.len();
        self.hosts.retain(|h| !h.key.eq_ignore_ascii_case(&hex));
        let removed = self.hosts.len() != before;
        if removed {
            self.save();
        }
        removed
    }

    fn save(&self) {
        let Some(path) = &self.path else { return };
        let file = File {
            hosts: self.hosts.clone(),
        };
        let body = match toml::to_string_pretty(&file) {
            Ok(body) => body,
            Err(err) => {
                tracing::warn!(%err, "cannot serialise the known hosts");
                return;
            }
        };
        let result = (|| {
            if let Some(dir) = path.parent() {
                std::fs::create_dir_all(dir)?;
            }
            let tmp = path.with_extension(format!("toml.{}.tmp", std::process::id()));
            std::fs::write(&tmp, format!("{HEADER}{body}"))?;
            std::fs::rename(&tmp, path)
        })();
        if let Err(err) = result {
            tracing::warn!(path = %path.display(), %err, "cannot save the known hosts");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(byte: u8) -> PublicKey {
        PublicKey::from_bytes([byte; 32])
    }

    #[test]
    fn remember_links_and_moves() {
        let dir = std::env::temp_dir().join(format!("peet-known-{}", std::process::id()));
        let path = dir.join("known_hosts.toml");
        let _ = std::fs::remove_file(&path);
        let addr: SocketAddr = "100.64.0.1:7735".parse().unwrap();
        let id = HostId(123_456_789);

        let mut known = KnownHosts::load_from(&path);
        known.remember(key(1), "studio", Some(addr), None);
        known.remember(key(1), "studio", None, Some((id, "https://b.example")));
        let reloaded = KnownHosts::load_from(&path);
        let entry = reloaded.by_key(key(1)).unwrap();
        assert_eq!(
            (entry.tailnet, entry.broker_id, entry.name.as_str()),
            (Some(addr), Some(id), "studio")
        );
        assert_eq!(reloaded.by_id(id).unwrap().key, key(1).to_string());
        assert_eq!(reloaded.by_tailnet(addr).unwrap().key, key(1).to_string());

        // Reinstalled at the same address: the address moves to the new key.
        let mut known = reloaded;
        known.remember(key(2), "studio", Some(addr), None);
        assert_eq!(known.by_tailnet(addr).unwrap().key, key(2).to_string());
        assert_eq!(known.by_key(key(1)).unwrap().tailnet, None);
        assert_eq!(known.by_id(id).unwrap().key, key(1).to_string());

        assert!(known.forget(key(1)));
        assert!(KnownHosts::load_from(&path).by_id(id).is_none());

        // A broken file is left alone.
        std::fs::write(&path, "not toml [").unwrap();
        let mut broken = KnownHosts::load_from(&path);
        broken.remember(key(3), "x", None, None);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "not toml [");
        let _ = std::fs::remove_dir_all(dir);
    }
}
