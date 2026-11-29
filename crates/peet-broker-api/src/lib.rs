//! The PeetConnect broker's HTTP API, shared by the broker and its clients.
//!
//! The broker is the relay plus a small directory under `/v1`, both at one URL. JSON over HTTPS.
//! Every request but [`HEALTH`] is signed with the caller's device key, so the broker knows
//! which device asked and nobody can act for a device without its private key:
//!
//! ```text
//! peet-key:       <device public key, 64 hex digits>
//! peet-time:      <unix seconds>
//! peet-signature: <ed25519 signature, 128 hex digits>
//! ```
//!
//! The signature covers [`signing_payload`]: a context string, the method, the path with its
//! query, the time and the SHA-256 of the body. The broker refuses a time more than
//! [`MAX_CLOCK_SKEW`] away from its own. TLS (at the reverse proxy) keeps requests from being
//! read or replayed by anyone in between.
//!
//! Routes:
//! - `GET /v1/health`: unsigned liveness check, [`Health`].
//! - `POST /v1/register` ([`RegisterRequest`] → [`RegisterResponse`]): enrols a device. A new
//!   key needs an enrolment token; a known key may re-register without one, to change its name.
//!   Hosts get a [`HostId`]. Registration also admits the key to the relay.
//! - `POST /v1/heartbeat` ([`HeartbeatRequest`] → [`HeartbeatResponse`]): a host says it is
//!   up, every [`HEARTBEAT_INTERVAL`].
//! - `GET /v1/hosts/{id}` (→ [`HostInfo`]): looks up a host by ID. Registered devices only.
//!
//! Errors come back as a non-2xx status with an [`ErrorBody`].

use std::fmt;
use std::str::FromStr;
use std::time::Duration;

use ring::signature::{self, Ed25519KeyPair, KeyPair};
use serde::{Deserialize, Serialize};

pub const HEALTH: &str = "/v1/health";
pub const REGISTER: &str = "/v1/register";
pub const HEARTBEAT: &str = "/v1/heartbeat";
/// Prefix of `GET /v1/hosts/{id}`; see [`host_path`].
pub const HOSTS: &str = "/v1/hosts/";

pub const HEADER_KEY: &str = "peet-key";
pub const HEADER_TIME: &str = "peet-time";
pub const HEADER_SIGNATURE: &str = "peet-signature";

/// How far a request's time may be from the broker's clock.
pub const MAX_CLOCK_SKEW: Duration = Duration::from_mins(5);
/// How often a host heartbeats.
pub const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(30);
/// A host is online if it heartbeated this recently (or is connected to the relay).
pub const ONLINE_WINDOW: Duration = Duration::from_secs(90);
/// Longest device name the broker stores, in characters.
pub const MAX_NAME_CHARS: usize = 64;

const SIGNING_CONTEXT: &str = "peet-broker/1";

/// The path for looking up a host.
pub fn host_path(id: HostId) -> String {
    format!("{HOSTS}{}", id.0)
}

/// Prefix of [`host_by_key_path`].
pub const HOST_KEYS: &str = "/v1/host-keys/";

/// The path for looking a host up by its device key (64 hex digits). A viewer that pinned a
/// host's key finds its current ID and state here, even after the host enrolled again under a
/// new ID.
pub fn host_by_key_path(key_hex: &str) -> String {
    format!("{HOST_KEYS}{}", key_hex.to_ascii_lowercase())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DeviceKind {
    Host,
    Viewer,
}

impl fmt::Display for DeviceKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Host => "host",
            Self::Viewer => "viewer",
        })
    }
}

impl FromStr for DeviceKind {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "host" => Ok(Self::Host),
            "viewer" => Ok(Self::Viewer),
            other => Err(format!("unknown device kind {other:?}")),
        }
    }
}

/// A host's broker ID: nine digits, shown as `123 456 789`. Assigned at registration and bound
/// to the host's key for good.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
pub struct HostId(pub u32);

impl HostId {
    pub const MIN: u32 = 100_000_000;
    pub const MAX: u32 = 999_999_999;

    /// A host ID from a random number, spread over the nine-digit range.
    pub fn from_random(random: u32) -> Self {
        Self(Self::MIN + random % (Self::MAX - Self::MIN + 1))
    }
}

impl fmt::Display for HostId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let n = self.0;
        write!(
            f,
            "{:03} {:03} {:03}",
            n / 1_000_000,
            n / 1_000 % 1_000,
            n % 1_000
        )
    }
}

impl FromStr for HostId {
    type Err = String;
    /// Nine digits, with or without spaces (or dashes) between them.
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let digits: String = s
            .chars()
            .filter(|c| !c.is_whitespace() && *c != '-')
            .collect();
        if digits.len() != 9 || !digits.bytes().all(|b| b.is_ascii_digit()) {
            return Err(format!("{s:?} is not a nine-digit host ID"));
        }
        let n: u32 = digits
            .parse()
            .map_err(|_| format!("{s:?} is not a number"))?;
        if n < Self::MIN {
            return Err(format!("{s:?} is not a host ID (they do not start with 0)"));
        }
        Ok(Self(n))
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Health {
    pub ok: bool,
    pub version: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RegisterRequest {
    pub kind: DeviceKind,
    /// Shown to viewers looking the host up. Trimmed and cut to [`MAX_NAME_CHARS`].
    pub name: String,
    /// An enrolment token from the broker's operator. Needed the first time a key registers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RegisterResponse {
    /// The host's ID; `None` for a viewer.
    pub id: Option<HostId>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct HeartbeatRequest {
    /// A new name, if it changed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HeartbeatResponse {
    pub id: Option<HostId>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostInfo {
    pub id: HostId,
    /// The host's device key, 64 hex digits: what a viewer dials and pins.
    pub key: String,
    pub name: String,
    /// Connected to the relay, or heartbeated within [`ONLINE_WINDOW`].
    pub online: bool,
    /// Last heartbeat or registration, unix seconds.
    pub last_seen_unix: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ErrorBody {
    pub error: String,
}

/// What a request's signature covers.
pub fn signing_payload(method: &str, path_and_query: &str, unix_time: u64, body: &[u8]) -> Vec<u8> {
    let body_hash = ring::digest::digest(&ring::digest::SHA256, body);
    format!(
        "{SIGNING_CONTEXT}\n{}\n{path_and_query}\n{unix_time}\n{}",
        method.to_ascii_uppercase(),
        hex(body_hash.as_ref())
    )
    .into_bytes()
}

/// The three signature headers for a request, as `(name, value)` pairs.
pub fn sign_request(
    seed: &[u8; 32],
    method: &str,
    path_and_query: &str,
    unix_time: u64,
    body: &[u8],
) -> [(&'static str, String); 3] {
    let pair = Ed25519KeyPair::from_seed_unchecked(seed).expect("any 32 bytes are an ed25519 seed");
    let payload = signing_payload(method, path_and_query, unix_time, body);
    [
        (HEADER_KEY, hex(pair.public_key().as_ref())),
        (HEADER_TIME, unix_time.to_string()),
        (HEADER_SIGNATURE, hex(pair.sign(&payload).as_ref())),
    ]
}

/// Why a request's signature was refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SignatureError {
    Missing(&'static str),
    Malformed(&'static str),
    ClockSkew { theirs: u64, ours: u64 },
    BadSignature,
}

impl fmt::Display for SignatureError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Missing(h) => write!(f, "missing {h} header"),
            Self::Malformed(h) => write!(f, "malformed {h} header"),
            Self::ClockSkew { theirs, ours } => write!(
                f,
                "request time {theirs} is too far from the broker's clock ({ours}); check this \
                 device's clock"
            ),
            Self::BadSignature => f.write_str("signature does not match"),
        }
    }
}

impl std::error::Error for SignatureError {}

/// Checks a request's signature headers (looked up with `header`). Returns the device key that
/// signed it.
pub fn verify_request(
    header: impl Fn(&str) -> Option<String>,
    method: &str,
    path_and_query: &str,
    body: &[u8],
    now_unix: u64,
) -> Result<[u8; 32], SignatureError> {
    let key = header(HEADER_KEY).ok_or(SignatureError::Missing(HEADER_KEY))?;
    let time = header(HEADER_TIME).ok_or(SignatureError::Missing(HEADER_TIME))?;
    let sig = header(HEADER_SIGNATURE).ok_or(SignatureError::Missing(HEADER_SIGNATURE))?;
    let key: [u8; 32] = unhex(&key).ok_or(SignatureError::Malformed(HEADER_KEY))?;
    let time: u64 = time
        .trim()
        .parse()
        .map_err(|_| SignatureError::Malformed(HEADER_TIME))?;
    let sig: [u8; 64] = unhex(&sig).ok_or(SignatureError::Malformed(HEADER_SIGNATURE))?;
    if time.abs_diff(now_unix) > MAX_CLOCK_SKEW.as_secs() {
        return Err(SignatureError::ClockSkew {
            theirs: time,
            ours: now_unix,
        });
    }
    let payload = signing_payload(method, path_and_query, time, body);
    signature::UnparsedPublicKey::new(&signature::ED25519, key)
        .verify(&payload, &sig)
        .map_err(|_| SignatureError::BadSignature)?;
    Ok(key)
}

/// Lower-case hex.
pub fn hex(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        out.push(DIGITS[usize::from(b >> 4)] as char);
        out.push(DIGITS[usize::from(b & 0xf)] as char);
    }
    out
}

/// Parses exactly `N` bytes of hex (either case).
pub fn unhex<const N: usize>(text: &str) -> Option<[u8; N]> {
    let text = text.trim().as_bytes();
    if text.len() != N * 2 {
        return None;
    }
    let digit = |c: u8| (c as char).to_digit(16).map(|d| d as u8);
    let mut out = [0u8; N];
    for (i, byte) in out.iter_mut().enumerate() {
        *byte = digit(text[i * 2])? << 4 | digit(text[i * 2 + 1])?;
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    const SEED: [u8; 32] = [7; 32];

    fn headers<'p>(pairs: &'p [(&'static str, String); 3]) -> impl Fn(&str) -> Option<String> + 'p {
        move |name| {
            pairs
                .iter()
                .find(|(n, _)| *n == name)
                .map(|(_, v)| v.clone())
        }
    }

    #[test]
    fn signed_request_verifies() {
        let body = br#"{"kind":"host","name":"pc"}"#;
        let pairs = sign_request(&SEED, "post", REGISTER, 1_000, body);
        let key = verify_request(headers(&pairs), "POST", REGISTER, body, 1_010).unwrap();
        assert_eq!(hex(&key), pairs[0].1);
    }

    #[test]
    fn tampering_is_caught() {
        let body = b"{}";
        let pairs = sign_request(&SEED, "POST", HEARTBEAT, 1_000, body);
        let h = headers(&pairs);
        assert_eq!(
            verify_request(&h, "POST", HEARTBEAT, b"{ }", 1_000),
            Err(SignatureError::BadSignature)
        );
        assert_eq!(
            verify_request(&h, "POST", REGISTER, body, 1_000),
            Err(SignatureError::BadSignature)
        );
        assert_eq!(
            verify_request(&h, "GET", HEARTBEAT, body, 1_000),
            Err(SignatureError::BadSignature)
        );
        assert!(matches!(
            verify_request(&h, "POST", HEARTBEAT, body, 1_000 + 301),
            Err(SignatureError::ClockSkew { .. })
        ));
        assert_eq!(
            verify_request(|_| None, "POST", HEARTBEAT, body, 1_000),
            Err(SignatureError::Missing(HEADER_KEY))
        );
    }

    #[test]
    fn host_id_text() {
        assert_eq!(HostId(123_456_789).to_string(), "123 456 789");
        assert_eq!(HostId(100_000_001).to_string(), "100 000 001");
        assert_eq!("123 456 789".parse(), Ok(HostId(123_456_789)));
        assert_eq!("123456789".parse(), Ok(HostId(123_456_789)));
        assert_eq!("123-456-789".parse(), Ok(HostId(123_456_789)));
        assert!("12345678".parse::<HostId>().is_err());
        assert!("012345678".parse::<HostId>().is_err());
        assert!("12345678x".parse::<HostId>().is_err());
        for r in [0, 1, u32::MAX, 899_999_999, 900_000_000] {
            let id = HostId::from_random(r);
            assert!((HostId::MIN..=HostId::MAX).contains(&id.0), "{r} -> {id}");
        }
    }

    #[test]
    fn json_shapes() {
        let req = RegisterRequest {
            kind: DeviceKind::Viewer,
            name: "laptop".into(),
            token: None,
        };
        assert_eq!(
            serde_json::to_string(&req).unwrap(),
            r#"{"kind":"viewer","name":"laptop"}"#
        );
        let resp: RegisterResponse = serde_json::from_str(r#"{"id":123456789}"#).unwrap();
        assert_eq!(resp.id, Some(HostId(123_456_789)));
    }

    #[test]
    fn hex_round_trip() {
        let bytes = [0u8, 1, 0xab, 0xff];
        assert_eq!(hex(&bytes), "0001abff");
        assert_eq!(unhex::<4>("0001ABff"), Some(bytes));
        assert_eq!(unhex::<4>("0001abf"), None);
        assert_eq!(unhex::<4>("0001abfg"), None);
    }
}
