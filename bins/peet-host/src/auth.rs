//! Who may connect.
//!
//! Over Tailscale, Tailscale has already proven which node sent a packet; tailscaled's `whois`
//! tells us the node and the user behind it, and we compare that identity with the
//! allow-list. On either path the peer has also proven its device key in the TLS handshake,
//! and a key in `[allow] devices` or in `paired.toml` admits it. Off the tailnet an unknown
//! key can still pair, with the password or at the accept prompt (see `session.rs`); this
//! module keeps count of the failures that lock it out. The PIN is a separate secret on top of
//! all of this, for the case where several people share one tailnet login.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use peet_tailscale::{LocalApi, TailscaleError};
use peet_transport::{Connection, PublicKey};

use crate::config::AllowConfig;
use crate::paired::PairedStore;

/// Who is on the other end, for logs and the connection list.
#[derive(Debug, Clone)]
pub enum Identity {
    /// Loopback, with `[allow] local`.
    Localhost,
    /// A tailnet node, named by tailscaled.
    Tailscale {
        node: String,
        user: Option<String>,
        tags: Vec<String>,
    },
    /// A device known by its key: from `[allow] devices`, paired, or accepted for this session.
    Device { key: PublicKey, label: String },
}

impl Identity {
    /// The control pipe's `node` field: the tailnet node, or the device's label.
    pub fn node(&self) -> String {
        match self {
            Self::Localhost => "localhost".into(),
            Self::Tailscale { node, .. } => node.clone(),
            Self::Device { key, label } if label.is_empty() => {
                format!("device {}", key.fingerprint())
            }
            Self::Device { label, .. } => label.clone(),
        }
    }

    /// The control pipe's `user` field: the tailnet login, when there is one.
    pub fn user(&self) -> Option<String> {
        match self {
            Self::Tailscale { user, .. } => user.clone(),
            _ => None,
        }
    }
}

impl std::fmt::Display for Identity {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Localhost => f.write_str("localhost"),
            Self::Tailscale { node, user, tags } => match (user, tags.is_empty()) {
                (Some(user), _) => write!(f, "{node} ({user})"),
                (None, false) => write!(f, "{node} [{}]", tags.join(",")),
                (None, true) => f.write_str(node),
            },
            Self::Device { key, label } if label.is_empty() => {
                write!(f, "device {}", key.fingerprint())
            }
            Self::Device { key, label } => write!(f, "{label} (device {})", key.fingerprint()),
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum Denied {
    #[error("{0} is not a Tailscale address")]
    NotTailnet(SocketAddr),
    #[error("tailscaled could not identify {addr}: {reason}")]
    Unknown { addr: SocketAddr, reason: String },
    #[error("{0} is not on the allow-list")]
    NotAllowed(Identity),
    #[error("device {} is not paired", .0.fingerprint())]
    UnknownDevice(PublicKey),
}

#[derive(Debug)]
pub struct Authoriser {
    api: LocalApi,
    allow: AllowConfig,
    devices: Vec<PublicKey>,
    pub paired: PairedStore,
    pub failures: Failures,
}

impl Authoriser {
    pub fn new(allow: AllowConfig, devices: Vec<PublicKey>, paired: PairedStore) -> Self {
        Self {
            api: LocalApi::new(),
            allow,
            devices,
            paired,
            failures: Failures::default(),
        }
    }

    /// Over Tailscale the tailnet identity comes first, because it names the user and node; a
    /// device rule or pairing is the fallback. Off the tailnet only those apply.
    pub async fn authorise(&self, connection: &Connection) -> Result<Identity, Denied> {
        let key = connection.peer_key();
        let denied = match connection {
            Connection::Quinn(c) => match self.authorise_tailnet(c.remote_address()).await {
                Ok(identity) => return Ok(identity),
                Err(denied) => denied,
            },
            Connection::Iroh(_) => Denied::UnknownDevice(key.expect("iroh always names the peer")),
        };
        match key.and_then(|k| self.known_device(k)) {
            Some(identity) => Ok(identity),
            None => Err(denied),
        }
    }

    fn known_device(&self, key: PublicKey) -> Option<Identity> {
        if self.devices.contains(&key) {
            return Some(Identity::Device {
                key,
                label: String::new(),
            });
        }
        self.paired.get(&key).map(|d| Identity::Device {
            key,
            label: d.label,
        })
    }

    async fn authorise_tailnet(&self, remote: SocketAddr) -> Result<Identity, Denied> {
        if remote.ip().is_loopback() {
            if self.allow.local {
                return Ok(Identity::Localhost);
            }
            return Err(Denied::NotTailnet(remote));
        }
        if !peet_transport::is_tailscale_ip(remote.ip()) {
            return Err(Denied::NotTailnet(remote));
        }
        let who = self.api.whois(remote.ip()).await.map_err(|err| {
            let reason = match &err {
                TailscaleError::Http { status, .. } if status.as_u16() == 404 => {
                    "not a tailnet peer".to_string()
                }
                other => other.to_string(),
            };
            Denied::Unknown {
                addr: remote,
                reason,
            }
        })?;
        let node = who.node.name.trim_end_matches('.').to_string();
        let user = (!who.is_tagged() && !who.user_profile.login_name.is_empty())
            .then(|| who.user_profile.login_name.clone());
        let tags = who.node.tags.clone().unwrap_or_default();
        let a = &self.allow;
        let node_matches = a.nodes.iter().any(|n| {
            n.eq_ignore_ascii_case(&who.node.stable_id)
                || n.eq_ignore_ascii_case(&node)
                || node
                    .split('.')
                    .next()
                    .is_some_and(|short| n.eq_ignore_ascii_case(short))
        });
        let user_matches = user
            .as_ref()
            .is_some_and(|u| a.users.iter().any(|x| x.eq_ignore_ascii_case(u)));
        let tag_matches = tags.iter().any(|t| a.tags.contains(t));
        let identity = Identity::Tailscale { node, user, tags };
        if a.any_tailnet || node_matches || user_matches || tag_matches {
            Ok(identity)
        } else {
            Err(Denied::NotAllowed(identity))
        }
    }
}

/// Wrong passwords per device key, and in total, over a sliding window.
const WINDOW: Duration = Duration::from_mins(10);
/// Wrong passwords that lock one device key out for the window.
pub const PER_DEVICE: usize = 5;
/// Wrong passwords from all devices together that suspend password pairing for the window.
/// Device keys cost nothing to make, so the per-device limit alone would not stop guessing.
pub const ALL_DEVICES: usize = 20;
/// How long a device someone at the host turned away is refused without asking again.
const DENIED_FOR: Duration = Duration::from_mins(10);
/// Accept prompts that ended without a yes (declined, unanswered, or the viewer left) in the
/// window, after which the host stops offering the prompt until the oldest ages out. Anyone
/// who can reach the host's port can ask, with a new key each time, so without this a stranger
/// could keep a dialog on the screen.
pub const UNANSWERED_PROMPTS: usize = 5;

/// Failed password attempts and recent refusals at the accept prompt.
#[derive(Debug, Default)]
pub struct Failures {
    inner: Mutex<FailureLog>,
}

#[derive(Debug, Default)]
struct FailureLog {
    passwords: Vec<(Instant, PublicKey)>,
    denied: HashMap<PublicKey, Instant>,
    /// Prompts that ended without a yes.
    prompts: Vec<Instant>,
}

impl FailureLog {
    fn prune(&mut self, now: Instant) {
        self.passwords
            .retain(|(at, _)| now.saturating_duration_since(*at) < WINDOW);
        self.denied
            .retain(|_, at| now.saturating_duration_since(*at) < DENIED_FOR);
        self.prompts
            .retain(|at| now.saturating_duration_since(*at) < WINDOW);
    }
}

impl Failures {
    /// Whether password attempts from `key` are refused right now.
    pub fn password_locked(&self, key: &PublicKey) -> bool {
        self.password_locked_at(key, Instant::now())
    }

    fn password_locked_at(&self, key: &PublicKey, now: Instant) -> bool {
        let mut log = self.inner.lock().expect("failures poisoned");
        log.prune(now);
        log.passwords.len() >= ALL_DEVICES
            || log.passwords.iter().filter(|(_, k)| k == key).count() >= PER_DEVICE
    }

    /// Records a wrong password from `key`. Returns how many it has had in the window.
    pub fn wrong_password(&self, key: &PublicKey) -> usize {
        self.wrong_password_at(key, Instant::now())
    }

    fn wrong_password_at(&self, key: &PublicKey, now: Instant) -> usize {
        let mut log = self.inner.lock().expect("failures poisoned");
        log.prune(now);
        log.passwords.push((now, *key));
        log.passwords.iter().filter(|(_, k)| k == key).count()
    }

    /// Someone at the host turned `key` away.
    pub fn denied(&self, key: &PublicKey) {
        let mut log = self.inner.lock().expect("failures poisoned");
        log.denied.insert(*key, Instant::now());
    }

    /// Whether the accept prompt may be offered: fewer than [`UNANSWERED_PROMPTS`] ended
    /// without a yes in the window.
    pub fn prompt_allowed(&self) -> bool {
        self.prompt_allowed_at(Instant::now())
    }

    fn prompt_allowed_at(&self, now: Instant) -> bool {
        let mut log = self.inner.lock().expect("failures poisoned");
        log.prune(now);
        log.prompts.len() < UNANSWERED_PROMPTS
    }

    /// An accept prompt ended without a yes.
    pub fn prompt_unanswered(&self) {
        self.prompt_unanswered_at(Instant::now());
    }

    fn prompt_unanswered_at(&self, now: Instant) {
        self.inner
            .lock()
            .expect("failures poisoned")
            .prompts
            .push(now);
    }

    /// Whether `key` was turned away at the prompt recently, so it is refused without asking.
    pub fn recently_denied(&self, key: &PublicKey) -> bool {
        let mut log = self.inner.lock().expect("failures poisoned");
        log.prune(Instant::now());
        log.denied.contains_key(key)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(n: u8) -> PublicKey {
        peet_transport::DeviceKey::from_seed([n; 32]).public()
    }

    #[test]
    fn locks_out_one_device_then_everyone() {
        let failures = Failures::default();
        let start = Instant::now();
        for i in 1..=PER_DEVICE {
            assert!(!failures.password_locked_at(&key(1), start));
            assert_eq!(failures.wrong_password_at(&key(1), start), i);
        }
        assert!(failures.password_locked_at(&key(1), start));
        assert!(
            !failures.password_locked_at(&key(2), start),
            "others still may"
        );
        // The window slides.
        assert!(!failures.password_locked_at(&key(1), start + WINDOW));

        let failures = Failures::default();
        for n in 0..ALL_DEVICES {
            failures.wrong_password_at(&key(u8::try_from(n % 250).unwrap() + 3), start);
        }
        assert!(
            failures.password_locked_at(&key(2), start),
            "a fresh key is locked out too"
        );
    }

    #[test]
    fn prompts_stop_after_too_many_without_a_yes() {
        let failures = Failures::default();
        let start = Instant::now();
        for _ in 0..UNANSWERED_PROMPTS {
            assert!(failures.prompt_allowed_at(start));
            failures.prompt_unanswered_at(start);
        }
        assert!(!failures.prompt_allowed_at(start));
        assert!(failures.prompt_allowed_at(start + WINDOW));
    }

    #[test]
    fn identities_read_naturally() {
        let device = Identity::Device {
            key: key(1),
            label: "office-pc".into(),
        };
        assert!(device.to_string().starts_with("office-pc (device "));
        assert_eq!(device.node(), "office-pc");
        let tailnet = Identity::Tailscale {
            node: "laptop".into(),
            user: Some("a@b.c".into()),
            tags: vec![],
        };
        assert_eq!(tailnet.to_string(), "laptop (a@b.c)");
        assert_eq!(tailnet.user().as_deref(), Some("a@b.c"));
    }
}
