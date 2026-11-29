//! The host's unattended-access password, proven without sending it.
//!
//! The host stores a [`Verifier`]: Argon2id of the password with a random salt. A viewer that
//! the host does not know gets the salt and settings in `ServerHello::AuthRequired`, derives the
//! same 32-byte secret from what its user typed, and the two run SPAKE2 over it. Each side then
//! sends an HMAC, under the SPAKE2 key, of a label and the TLS session's exported keying
//! material ([`Connection::channel_binding`]). That ties the exchange to this one connection
//! (and so to both device keys): someone in the middle with their own TLS session gets a
//! different binding, and a host impostor learns nothing it can test offline. Each attempt
//! is one online guess, which the host rate-limits.
//!
//! The verifier is password-equivalent for this protocol (anyone holding it can pose as a
//! viewer that knows the password), so it lives only in the host's protected configuration.

use std::fmt;
use std::str::FromStr;

use peet_proto::PasswordParams;
use ring::hmac;
use spake2::{Ed25519Group, Identity, Password, Spake2};

use crate::{Connection, PublicKey, TransportError};

/// Shortest password `Verifier::create` accepts.
pub const MIN_LENGTH: usize = 8;
const SECRET_LEN: usize = 32;
const SALT_LEN: usize = 16;
/// OWASP's minimum for Argon2id: 19 MiB, two passes, one lane.
const MEMORY_KIB: u32 = 19 * 1024;
const ITERATIONS: u32 = 2;
const PARALLELISM: u32 = 1;
/// What a viewer will spend on a host's settings, so a hostile host cannot exhaust it.
const MAX_MEMORY_KIB: u32 = 256 * 1024;
const MAX_ITERATIONS: u32 = 16;
const MAX_PARALLELISM: u32 = 8;
const EXPORTER_LABEL: &[u8] = b"EXPORTER-peetconnect-password";
const VIEWER_CONFIRM: &[u8] = b"peetconnect password: viewer confirms";
const HOST_CONFIRM: &[u8] = b"peetconnect password: host confirms";

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum PasswordError {
    #[error("a password needs at least {MIN_LENGTH} characters")]
    TooShort,
    #[error("unusable password settings: {0}")]
    Params(String),
    #[error("not a password verifier ({0})")]
    Malformed(&'static str),
    #[error("bad SPAKE2 message: {0}")]
    Spake(String),
    #[error("no channel binding: {0}")]
    Binding(String),
}

/// What the host keeps: the Argon2id settings and the secret they give.
#[derive(Clone, PartialEq, Eq)]
pub struct Verifier {
    params: PasswordParams,
    secret: [u8; SECRET_LEN],
}

impl fmt::Debug for Verifier {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Verifier")
            .field("params", &self.params)
            .finish_non_exhaustive()
    }
}

impl Verifier {
    /// A verifier for `password` with a fresh random salt.
    pub fn create(password: &str) -> Result<Self, PasswordError> {
        if password.chars().count() < MIN_LENGTH {
            return Err(PasswordError::TooShort);
        }
        let mut salt = vec![0u8; SALT_LEN];
        ring::rand::SecureRandom::fill(&ring::rand::SystemRandom::new(), &mut salt)
            .map_err(|_| PasswordError::Params("no system random source".into()))?;
        let params = PasswordParams {
            salt,
            memory_kib: MEMORY_KIB,
            iterations: ITERATIONS,
            parallelism: PARALLELISM,
        };
        let secret = derive(password, &params)?;
        Ok(Self { params, secret })
    }

    /// The settings a viewer needs to derive the secret.
    pub fn params(&self) -> &PasswordParams {
        &self.params
    }

    /// The host's side of an exchange with the device `viewer`.
    pub fn start(&self, viewer: &PublicKey, host: &PublicKey) -> (Exchange, Vec<u8>) {
        Exchange::start(Role::Host, &self.secret, viewer, host)
    }
}

/// `argon2id$m=19456,t=2,p=1$<salt hex>$<secret hex>`, as host.toml stores it.
impl fmt::Display for Verifier {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let p = &self.params;
        write!(
            f,
            "argon2id$m={},t={},p={}${}${}",
            p.memory_kib,
            p.iterations,
            p.parallelism,
            hex(&p.salt),
            hex(&self.secret)
        )
    }
}

impl FromStr for Verifier {
    type Err = PasswordError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let mut parts = s.trim().split('$');
        if parts.next() != Some("argon2id") {
            return Err(PasswordError::Malformed("it should start with argon2id$"));
        }
        let settings = parts
            .next()
            .ok_or(PasswordError::Malformed("no settings"))?;
        let salt = parts.next().ok_or(PasswordError::Malformed("no salt"))?;
        let secret = parts.next().ok_or(PasswordError::Malformed("no secret"))?;
        if parts.next().is_some() {
            return Err(PasswordError::Malformed("too many fields"));
        }
        let (mut m, mut t, mut p) = (None, None, None);
        for setting in settings.split(',') {
            let (name, value) = setting
                .split_once('=')
                .ok_or(PasswordError::Malformed("settings are name=value"))?;
            let value: u32 = value
                .parse()
                .map_err(|_| PasswordError::Malformed("a setting is not a number"))?;
            match name {
                "m" => m = Some(value),
                "t" => t = Some(value),
                "p" => p = Some(value),
                _ => return Err(PasswordError::Malformed("unknown setting")),
            }
        }
        let params = PasswordParams {
            salt: unhex(salt).ok_or(PasswordError::Malformed("the salt is not hex"))?,
            memory_kib: m.ok_or(PasswordError::Malformed("no m="))?,
            iterations: t.ok_or(PasswordError::Malformed("no t="))?,
            parallelism: p.ok_or(PasswordError::Malformed("no p="))?,
        };
        check_params(&params)?;
        let secret = unhex(secret)
            .and_then(|b| <[u8; SECRET_LEN]>::try_from(b).ok())
            .ok_or(PasswordError::Malformed("the secret is not 64 hex digits"))?;
        Ok(Self { params, secret })
    }
}

/// The SPAKE2 secret for `password` under the host's settings. Takes tens of milliseconds by
/// design.
pub fn derive(password: &str, params: &PasswordParams) -> Result<[u8; SECRET_LEN], PasswordError> {
    check_params(params)?;
    let argon_params = argon2::Params::new(
        params.memory_kib,
        params.iterations,
        params.parallelism,
        Some(SECRET_LEN),
    )
    .map_err(|e| PasswordError::Params(e.to_string()))?;
    let argon = argon2::Argon2::new(
        argon2::Algorithm::Argon2id,
        argon2::Version::V0x13,
        argon_params,
    );
    let mut secret = [0u8; SECRET_LEN];
    argon
        .hash_password_into(password.as_bytes(), &params.salt, &mut secret)
        .map_err(|e| PasswordError::Params(e.to_string()))?;
    Ok(secret)
}

fn check_params(p: &PasswordParams) -> Result<(), PasswordError> {
    if !(8..=64).contains(&p.salt.len()) {
        return Err(PasswordError::Params("salt length".into()));
    }
    if p.memory_kib > MAX_MEMORY_KIB
        || p.iterations > MAX_ITERATIONS
        || p.parallelism > MAX_PARALLELISM
    {
        return Err(PasswordError::Params(format!(
            "m={} t={} p={} is more than a viewer will spend",
            p.memory_kib, p.iterations, p.parallelism
        )));
    }
    Ok(())
}

/// The viewer's side of an exchange: derive the secret from what the user typed, then start.
pub fn start_viewer(
    password: &str,
    params: &PasswordParams,
    viewer: &PublicKey,
    host: &PublicKey,
) -> Result<(Exchange, Vec<u8>), PasswordError> {
    let secret = derive(password, params)?;
    Ok(Exchange::start(Role::Viewer, &secret, viewer, host))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Role {
    Viewer,
    Host,
}

/// One side of a SPAKE2 exchange, between sending its message and receiving the other's.
pub struct Exchange {
    role: Role,
    spake: Spake2<Ed25519Group>,
}

impl fmt::Debug for Exchange {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Exchange")
            .field("role", &self.role)
            .finish_non_exhaustive()
    }
}

impl Exchange {
    fn start(
        role: Role,
        secret: &[u8; SECRET_LEN],
        viewer: &PublicKey,
        host: &PublicKey,
    ) -> (Self, Vec<u8>) {
        let id_viewer = [
            b"peetconnect viewer ".as_slice(),
            viewer.as_bytes().as_slice(),
        ]
        .concat();
        let id_host = [b"peetconnect host ".as_slice(), host.as_bytes().as_slice()].concat();
        let (password, a, b) = (
            Password::new(secret),
            Identity::new(&id_viewer),
            Identity::new(&id_host),
        );
        let (spake, message) = match role {
            Role::Viewer => Spake2::<Ed25519Group>::start_a(&password, &a, &b),
            Role::Host => Spake2::<Ed25519Group>::start_b(&password, &a, &b),
        };
        (Self { role, spake }, message)
    }

    /// Finishes with the other side's message. `binding` is this connection's
    /// [`Connection::channel_binding`]; both sides must use the same connection.
    pub fn finish(self, message: &[u8], binding: &[u8]) -> Result<Confirmation, PasswordError> {
        let key = self
            .spake
            .finish(message)
            .map_err(|e| PasswordError::Spake(format!("{e:?}")))?;
        let (mine, theirs) = match self.role {
            Role::Viewer => (VIEWER_CONFIRM, HOST_CONFIRM),
            Role::Host => (HOST_CONFIRM, VIEWER_CONFIRM),
        };
        Ok(Confirmation {
            key: hmac::Key::new(hmac::HMAC_SHA256, &key),
            mine: [mine, binding].concat(),
            theirs: [theirs, binding].concat(),
        })
    }
}

/// Key confirmation after SPAKE2: this side's MAC to send, and a check for the other side's.
pub struct Confirmation {
    key: hmac::Key,
    mine: Vec<u8>,
    theirs: Vec<u8>,
}

impl fmt::Debug for Confirmation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Confirmation").finish_non_exhaustive()
    }
}

impl Confirmation {
    /// The MAC to send.
    pub fn mac(&self) -> Vec<u8> {
        hmac::sign(&self.key, &self.mine).as_ref().to_vec()
    }

    /// Whether the other side's MAC proves it used the same password on this connection.
    /// Constant time.
    pub fn check(&self, mac: &[u8]) -> bool {
        hmac::verify(&self.key, &self.theirs, mac).is_ok()
    }
}

impl Connection {
    /// 32 bytes of keying material exported from this connection's TLS session (RFC 5705).
    /// Both ends get the same bytes, and no other connection does.
    pub fn channel_binding(&self) -> Result<[u8; 32], TransportError> {
        let mut out = [0u8; 32];
        match self {
            Self::Quinn(c) => c
                .export_keying_material(&mut out, EXPORTER_LABEL, b"")
                .map_err(|e| TransportError::Tls(format!("{e:?}")))?,
            Self::Iroh(c) => c
                .export_keying_material(&mut out, EXPORTER_LABEL, b"")
                .map_err(|e| TransportError::Tls(format!("{e:?}")))?,
        }
        Ok(out)
    }
}

fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    bytes.iter().fold(String::new(), |mut s, b| {
        let _ = write!(s, "{b:02x}");
        s
    })
}

fn unhex(text: &str) -> Option<Vec<u8>> {
    if !text.len().is_multiple_of(2) {
        return None;
    }
    (0..text.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(text.get(i..i + 2)?, 16).ok())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::DeviceKey;

    fn keys() -> (PublicKey, PublicKey) {
        (
            DeviceKey::from_seed([1; 32]).public(),
            DeviceKey::from_seed([2; 32]).public(),
        )
    }

    /// Runs both sides; returns whether each accepted the other's confirmation.
    fn exchange(
        stored: &Verifier,
        typed: &str,
        host_binding: &[u8],
        viewer_binding: &[u8],
    ) -> (bool, bool) {
        let (viewer, host) = keys();
        let (v, v_msg) = start_viewer(typed, stored.params(), &viewer, &host).unwrap();
        let (h, h_msg) = stored.start(&viewer, &host);
        let v = v.finish(&h_msg, viewer_binding).unwrap();
        let h = h.finish(&v_msg, host_binding).unwrap();
        (h.check(&v.mac()), v.check(&h.mac()))
    }

    #[test]
    fn right_password_confirms_both_ways() {
        let stored = Verifier::create("correct horse").unwrap();
        assert_eq!(
            exchange(&stored, "correct horse", b"tls", b"tls"),
            (true, true)
        );
    }

    #[test]
    fn wrong_password_fails() {
        let stored = Verifier::create("correct horse").unwrap();
        assert_eq!(
            exchange(&stored, "correct horsf", b"tls", b"tls"),
            (false, false)
        );
    }

    #[test]
    fn another_connection_fails() {
        // Someone relaying between two TLS sessions sees two different bindings.
        let stored = Verifier::create("correct horse").unwrap();
        assert_eq!(
            exchange(&stored, "correct horse", b"tls-a", b"tls-b"),
            (false, false)
        );
    }

    #[test]
    fn verifier_text_round_trips() {
        let stored = Verifier::create("correct horse").unwrap();
        let text = stored.to_string();
        assert!(text.starts_with("argon2id$m=19456,t=2,p=1$"), "{text}");
        assert_eq!(text.parse::<Verifier>().unwrap(), stored);
        assert!("argon2id$m=1,t=1$00$00".parse::<Verifier>().is_err());
        assert!("bcrypt$x".parse::<Verifier>().is_err());
    }

    #[test]
    fn limits() {
        assert_eq!(
            Verifier::create("short").unwrap_err(),
            PasswordError::TooShort
        );
        let greedy = PasswordParams {
            salt: vec![0; 16],
            memory_kib: 4 * 1024 * 1024,
            iterations: 1,
            parallelism: 1,
        };
        assert!(matches!(
            derive("whatever1", &greedy),
            Err(PasswordError::Params(_))
        ));
    }
}
