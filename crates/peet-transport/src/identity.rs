//! Device keys: the persistent ed25519 identity of a host or a client.
//!
//! Over Tailscale the network says who is talking; off the tailnet (the broker path, M9) the
//! device key does. Both ends present a self-signed certificate made from their key, and TLS
//! 1.3 proves that each holds the private half, so [`crate::peer_key`] names the other side
//! once the handshake is done. The same 32-byte seed is the secret key of the device's iroh
//! endpoint, so its endpoint ID is its [`PublicKey`].
//!
//! A machine has two keys, in separate files, because a host and a viewer on one machine are
//! separate endpoints:
//! - the host key, `host.key` (with a public copy in `host.pub`): `%LOCALAPPDATA%\PeetConnect`
//!   for a console host, `%ProgramData%\PeetConnect` for the service;
//! - the client key, `client.key`, shared by the viewer, the CLI and the MCP server:
//!   `%LOCALAPPDATA%\PeetConnect`.
//!
//! Keys live in machine-local folders, never the roaming profile, so two computers cannot end
//! up with the same identity.

use std::fmt;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::str::FromStr;

use ring::rand::SecureRandom;
use ring::signature::KeyPair;

const SEED_LEN: usize = 32;

/// PKCS#8 v1 (RFC 8410) wrapping of an Ed25519 seed: this prefix, then the 32 seed bytes.
const PKCS8_ED25519_PREFIX: [u8; 16] = [
    0x30, 0x2e, 0x02, 0x01, 0x00, 0x30, 0x05, 0x06, 0x03, 0x2b, 0x65, 0x70, 0x04, 0x22, 0x04, 0x20,
];

/// SubjectPublicKeyInfo of an Ed25519 key, without its outer SEQUENCE header: the algorithm
/// identifier and the BIT STRING header, then the 32 key bytes.
const SPKI_ED25519_PREFIX: [u8; 10] = [0x30, 0x05, 0x06, 0x03, 0x2b, 0x65, 0x70, 0x03, 0x21, 0x00];

const FILE_HEADER: &str =
    "# PeetConnect device key. Secret: anyone holding it can pose as this device.\n";

#[derive(Debug, thiserror::Error)]
pub enum IdentityError {
    #[error("{path}: {source}")]
    Io {
        path: PathBuf,
        source: std::io::Error,
    },
    #[error("{0} is not a PeetConnect key file")]
    Malformed(PathBuf),
    #[error("could not generate a key")]
    Random,
}

/// An ed25519 public key: a device's identity. Displayed as 64 lowercase hex digits, the same
/// form iroh uses for endpoint IDs.
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct PublicKey([u8; 32]);

impl PublicKey {
    pub fn from_bytes(bytes: [u8; 32]) -> Self {
        Self(bytes)
    }

    pub fn as_bytes(&self) -> &[u8; 32] {
        &self.0
    }

    /// The first 12 hex digits in groups of four, e.g. `83f6 5ce6 6585`: enough for a person
    /// to compare two keys at a glance.
    pub fn fingerprint(&self) -> String {
        let hex = self.to_string();
        format!("{} {} {}", &hex[0..4], &hex[4..8], &hex[8..12])
    }

    /// Extracts the key from a DER certificate, if it carries an Ed25519 key.
    pub fn from_certificate(cert: &rustls::pki_types::CertificateDer<'_>) -> Option<Self> {
        let cert = webpki::EndEntityCert::try_from(cert).ok()?;
        let spki = cert.subject_public_key_info();
        let mut der: &[u8] = spki.as_ref();
        // Accept the SPKI with or without its outer SEQUENCE header (0x30, length 42).
        if der.starts_with(&[0x30, 0x2a]) {
            der = &der[2..];
        }
        let key = der.strip_prefix(&SPKI_ED25519_PREFIX[..])?;
        Some(Self(key.try_into().ok()?))
    }
}

impl fmt::Display for PublicKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for b in self.0 {
            write!(f, "{b:02x}")?;
        }
        Ok(())
    }
}

impl fmt::Debug for PublicKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "PublicKey({})", &self.to_string()[..12])
    }
}

#[derive(Debug, thiserror::Error)]
#[error("not a 64-digit hex key")]
pub struct ParseKeyError;

impl FromStr for PublicKey {
    type Err = ParseKeyError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        parse_hex32(s.trim()).map(Self).ok_or(ParseKeyError)
    }
}

/// A device's secret key. The seed never leaves the process except into its own key file.
pub struct DeviceKey {
    seed: [u8; SEED_LEN],
    public: PublicKey,
}

impl fmt::Debug for DeviceKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DeviceKey")
            .field("public", &self.public)
            .finish_non_exhaustive()
    }
}

impl DeviceKey {
    /// A fresh random key.
    pub fn generate() -> Result<Self, IdentityError> {
        let mut seed = [0u8; SEED_LEN];
        ring::rand::SystemRandom::new()
            .fill(&mut seed)
            .map_err(|_| IdentityError::Random)?;
        Ok(Self::from_seed(seed))
    }

    pub fn from_seed(seed: [u8; SEED_LEN]) -> Self {
        let pair = ring::signature::Ed25519KeyPair::from_seed_unchecked(&seed)
            .expect("any 32 bytes are a valid ed25519 seed");
        let public = PublicKey(
            pair.public_key()
                .as_ref()
                .try_into()
                .expect("ed25519 public keys are 32 bytes"),
        );
        Self { seed, public }
    }

    pub fn public(&self) -> PublicKey {
        self.public
    }

    /// The seed, for building the device's iroh endpoint key.
    pub fn seed(&self) -> &[u8; SEED_LEN] {
        &self.seed
    }

    /// The key as PKCS#8 DER, the form rcgen and rustls take.
    pub(crate) fn pkcs8_der(&self) -> Vec<u8> {
        let mut der = PKCS8_ED25519_PREFIX.to_vec();
        der.extend_from_slice(&self.seed);
        der
    }

    /// Reads the key file at `path`.
    pub fn load(path: &Path) -> Result<Self, IdentityError> {
        let text = std::fs::read_to_string(path).map_err(|source| IdentityError::Io {
            path: path.to_path_buf(),
            source,
        })?;
        let line = text
            .lines()
            .map(str::trim)
            .find(|l| !l.is_empty() && !l.starts_with('#'))
            .ok_or_else(|| IdentityError::Malformed(path.to_path_buf()))?;
        let seed = parse_hex32(line).ok_or_else(|| IdentityError::Malformed(path.to_path_buf()))?;
        Ok(Self::from_seed(seed))
    }

    /// Reads the key file at `path`, creating it with a new key when there is none. Returns
    /// the key and whether it was just created. A file that exists but cannot be read is an
    /// error, never a reason to replace it: that would silently change the device's identity.
    ///
    /// Safe against two processes creating the same file at once: the new file is written
    /// under a temporary name and hard-linked into place, which fails if the name is taken,
    /// in which case the winner's key is read instead.
    pub fn load_or_create(path: &Path) -> Result<(Self, bool), IdentityError> {
        match Self::load(path) {
            Ok(key) => return Ok((key, false)),
            Err(IdentityError::Io { source, .. })
                if source.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => return Err(err),
        }
        let io = |source| IdentityError::Io {
            path: path.to_path_buf(),
            source,
        };
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir).map_err(io)?;
        }
        let key = Self::generate()?;
        let tmp = path.with_extension(format!("tmp{}", std::process::id()));
        {
            let mut file = create_private(&tmp).map_err(io)?;
            writeln!(file, "{FILE_HEADER}{}", hex(&key.seed)).map_err(io)?;
            file.sync_all().map_err(io)?;
        }
        let linked = std::fs::hard_link(&tmp, path);
        let _ = std::fs::remove_file(&tmp);
        match linked {
            Ok(()) => Ok((key, true)),
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {
                Ok((Self::load(path)?, false))
            }
            Err(err) => Err(io(err)),
        }
    }
}

/// Creates (or empties) a file for secrets. On Unix only its owner can read it, whatever the
/// umask says; on Windows it takes its folder's rules, which are private under the profile.
pub fn create_private(path: &Path) -> std::io::Result<std::fs::File> {
    let mut options = std::fs::OpenOptions::new();
    options.create(true).truncate(true).write(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let file = options.open(path)?;
    // The mode above only applies to a new file.
    #[cfg(unix)]
    file.set_permissions(std::os::unix::fs::PermissionsExt::from_mode(0o600))?;
    Ok(file)
}

/// Writes `key` as text to `path` (the host's `host.pub`), replacing what was there.
pub fn write_public(path: &Path, key: PublicKey) -> Result<(), IdentityError> {
    std::fs::write(path, format!("{key}\n")).map_err(|source| IdentityError::Io {
        path: path.to_path_buf(),
        source,
    })
}

/// Reads a public key file written by [`write_public`].
pub fn read_public(path: &Path) -> Result<PublicKey, IdentityError> {
    let text = std::fs::read_to_string(path).map_err(|source| IdentityError::Io {
        path: path.to_path_buf(),
        source,
    })?;
    text.parse()
        .map_err(|_| IdentityError::Malformed(path.to_path_buf()))
}

/// `%LOCALAPPDATA%\PeetConnect`, or the platform's local data folder.
pub fn user_dir() -> Option<PathBuf> {
    dirs::data_local_dir().map(|d| d.join("PeetConnect"))
}

/// Where the viewer, CLI and MCP server keep their shared key.
pub fn client_key_path() -> Option<PathBuf> {
    user_dir().map(|d| d.join("client.key"))
}

/// The machine-wide folder the service uses, `%ProgramData%\PeetConnect`.
pub fn machine_dir() -> PathBuf {
    std::env::var_os("ProgramData")
        .map_or_else(|| PathBuf::from(r"C:\ProgramData"), PathBuf::from)
        .join("PeetConnect")
}

/// Where a host keeps its key: machine-wide for the service, per user for a console host.
pub fn host_key_path(machine: bool) -> Option<PathBuf> {
    if machine {
        Some(machine_dir().join("host.key"))
    } else {
        user_dir().map(|d| d.join("host.key"))
    }
}

/// The public copy beside a host key file, readable by users even when the key is not.
pub fn public_path(key_path: &Path) -> PathBuf {
    key_path.with_extension("pub")
}

fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    bytes
        .iter()
        .fold(String::with_capacity(bytes.len() * 2), |mut s, b| {
            let _ = write!(s, "{b:02x}");
            s
        })
}

fn parse_hex32(s: &str) -> Option<[u8; 32]> {
    if s.len() != 64 || !s.is_ascii() {
        return None;
    }
    let mut out = [0u8; 32];
    for (i, byte) in out.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&s[2 * i..2 * i + 2], 16).ok()?;
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("peet-identity-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    #[test]
    fn public_key_text_round_trip() {
        let key = DeviceKey::generate().unwrap().public();
        let text = key.to_string();
        assert_eq!(text.len(), 64);
        assert_eq!(text.parse::<PublicKey>().unwrap(), key);
        assert_eq!(key.fingerprint().len(), 14);
        assert!("xyz".parse::<PublicKey>().is_err());
        assert!(text[..62].parse::<PublicKey>().is_err());
    }

    #[test]
    fn matches_rfc8032_test_vector() {
        // RFC 8032 section 7.1, test 1.
        let seed = parse_hex32("9d61b19deffd5a60ba844af492ec2cc44449c5697b326919703bac031cae7f60")
            .unwrap();
        let key = DeviceKey::from_seed(seed);
        assert_eq!(
            key.public().to_string(),
            "d75a980182b10ab7d54bfed3c964073a0ee172f3daa62325af021a68f707511a"
        );
    }

    #[test]
    fn load_or_create_keeps_the_key() {
        let dir = temp_dir("create");
        let path = dir.join("nested").join("client.key");
        let (first, created) = DeviceKey::load_or_create(&path).unwrap();
        assert!(created);
        let (second, created) = DeviceKey::load_or_create(&path).unwrap();
        assert!(!created);
        assert_eq!(first.public(), second.public());
        assert!(std::fs::read_to_string(&path).unwrap().starts_with('#'));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn malformed_file_is_an_error_not_a_new_key() {
        let dir = temp_dir("malformed");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("client.key");
        std::fs::write(&path, "not a key\n").unwrap();
        assert!(matches!(
            DeviceKey::load_or_create(&path),
            Err(IdentityError::Malformed(_))
        ));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "not a key\n");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn public_file_round_trip() {
        let dir = temp_dir("pub");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("host.pub");
        let key = DeviceKey::generate().unwrap().public();
        write_public(&path, key).unwrap();
        assert_eq!(read_public(&path).unwrap(), key);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn certificate_carries_the_key() {
        let key = DeviceKey::generate().unwrap();
        let (cert, _) = crate::tls::certificate(&key, "test.invalid").unwrap();
        assert_eq!(PublicKey::from_certificate(&cert), Some(key.public()));
    }
}
