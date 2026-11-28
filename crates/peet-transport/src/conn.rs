//! One connection to a peer, over either QUIC stack.
//!
//! quinn carries Tailscale connections; iroh (n0's quinn fork, noq) carries broker connections.
//! Their APIs mirror each other, so [`Connection`] is a thin enum and everything above it,
//! the host's session code and `peet-core`, never names either stack.

use std::fmt;
use std::net::SocketAddr;

use crate::stream::{RecvStream, SendStream};
use crate::{PublicKey, Result, TransportError};

/// An open connection.
#[derive(Debug, Clone)]
pub enum Connection {
    /// Plain QUIC, over Tailscale (or loopback in development).
    Quinn(quinn::Connection),
    /// iroh: hole-punched direct, or through the broker's relay.
    Iroh(iroh::endpoint::Connection),
}

/// How packets reach the peer at the moment.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Path {
    /// Plain QUIC to this address.
    Quic(SocketAddr),
    /// iroh, straight to this address.
    Direct(SocketAddr),
    /// iroh, through the relay.
    Relay,
    /// iroh, before it has picked a path.
    Unknown,
}

impl fmt::Display for Path {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Quic(addr) => write!(f, "{addr}"),
            Self::Direct(addr) => write!(f, "direct {addr}"),
            Self::Relay => f.write_str("relayed"),
            Self::Unknown => f.write_str("no path yet"),
        }
    }
}

/// Why a connection ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Closed {
    /// The peer closed it, with this reason (may be empty).
    ByPeer(String),
    /// This end closed it.
    Locally,
    TimedOut,
    Other(String),
}

impl fmt::Display for Closed {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ByPeer(reason) if reason.is_empty() => f.write_str("closed by the peer"),
            Self::ByPeer(reason) => write!(f, "closed by the peer: {reason}"),
            Self::Locally => f.write_str("closed locally"),
            Self::TimedOut => f.write_str("timed out"),
            Self::Other(text) => f.write_str(text),
        }
    }
}

pub(crate) fn closed_quinn(err: &quinn::ConnectionError) -> Closed {
    match err {
        quinn::ConnectionError::ApplicationClosed(close) => {
            Closed::ByPeer(String::from_utf8_lossy(&close.reason).into_owned())
        }
        quinn::ConnectionError::LocallyClosed => Closed::Locally,
        quinn::ConnectionError::TimedOut => Closed::TimedOut,
        other => Closed::Other(other.to_string()),
    }
}

pub(crate) fn closed_iroh(err: &iroh::endpoint::ConnectionError) -> Closed {
    use iroh::endpoint::ConnectionError as E;
    match err {
        E::ApplicationClosed(close) => {
            Closed::ByPeer(String::from_utf8_lossy(&close.reason).into_owned())
        }
        E::LocallyClosed => Closed::Locally,
        E::TimedOut => Closed::TimedOut,
        other => Closed::Other(other.to_string()),
    }
}

impl Connection {
    /// Closes the connection with an application error code and reason.
    pub fn close(&self, code: u32, reason: &[u8]) {
        match self {
            Self::Quinn(c) => c.close(quinn::VarInt::from_u32(code), reason),
            Self::Iroh(c) => c.close(iroh::endpoint::VarInt::from_u32(code), reason),
        }
    }

    /// Waits for the connection to end.
    pub async fn closed(&self) -> Closed {
        match self {
            Self::Quinn(c) => closed_quinn(&c.closed().await),
            Self::Iroh(c) => closed_iroh(&c.closed().await),
        }
    }

    /// Why the connection ended, or `None` while it is open.
    pub fn close_reason(&self) -> Option<Closed> {
        match self {
            Self::Quinn(c) => c.close_reason().map(|e| closed_quinn(&e)),
            Self::Iroh(c) => c.close_reason().map(|e| closed_iroh(&e)),
        }
    }

    /// The device key the other end proved it holds. On quinn it comes from the peer's
    /// certificate, so it is `None` for a peer built before device keys. On iroh it is the
    /// peer's endpoint ID, which is always present.
    pub fn peer_key(&self) -> Option<PublicKey> {
        match self {
            Self::Quinn(c) => crate::tls::quinn_peer_key(c),
            Self::Iroh(c) => Some(PublicKey::from_bytes(*c.remote_id().as_bytes())),
        }
    }

    /// The path packets take right now. An iroh connection can move from the relay to a
    /// direct path (and back) while it is open.
    pub fn path(&self) -> Path {
        match self {
            Self::Quinn(c) => Path::Quic(c.remote_address()),
            Self::Iroh(c) => {
                let paths = c.paths();
                let Some(path) = paths.iter().find(iroh::endpoint::Path::is_selected) else {
                    return Path::Unknown;
                };
                match path.remote_addr() {
                    iroh::TransportAddr::Ip(addr) => Path::Direct(*addr),
                    _ => Path::Relay,
                }
            }
        }
    }

    pub(crate) async fn open_bi(&self) -> Result<(SendStream, RecvStream)> {
        match self {
            Self::Quinn(c) => {
                let (s, r) = c
                    .open_bi()
                    .await
                    .map_err(|e| TransportError::Connection(closed_quinn(&e)))?;
                Ok((SendStream::Quinn(s), RecvStream::Quinn(r)))
            }
            Self::Iroh(c) => {
                let (s, r) = c
                    .open_bi()
                    .await
                    .map_err(|e| TransportError::Connection(closed_iroh(&e)))?;
                Ok((SendStream::Iroh(s), RecvStream::Iroh(r)))
            }
        }
    }

    pub(crate) async fn open_uni(&self) -> Result<SendStream> {
        match self {
            Self::Quinn(c) => c
                .open_uni()
                .await
                .map(SendStream::Quinn)
                .map_err(|e| TransportError::Connection(closed_quinn(&e))),
            Self::Iroh(c) => c
                .open_uni()
                .await
                .map(SendStream::Iroh)
                .map_err(|e| TransportError::Connection(closed_iroh(&e))),
        }
    }

    pub(crate) async fn accept_bi(&self) -> Result<(SendStream, RecvStream)> {
        match self {
            Self::Quinn(c) => {
                let (s, r) = c
                    .accept_bi()
                    .await
                    .map_err(|e| TransportError::Connection(closed_quinn(&e)))?;
                Ok((SendStream::Quinn(s), RecvStream::Quinn(r)))
            }
            Self::Iroh(c) => {
                let (s, r) = c
                    .accept_bi()
                    .await
                    .map_err(|e| TransportError::Connection(closed_iroh(&e)))?;
                Ok((SendStream::Iroh(s), RecvStream::Iroh(r)))
            }
        }
    }

    pub(crate) async fn accept_uni(&self) -> Result<RecvStream> {
        match self {
            Self::Quinn(c) => c
                .accept_uni()
                .await
                .map(RecvStream::Quinn)
                .map_err(|e| TransportError::Connection(closed_quinn(&e))),
            Self::Iroh(c) => c
                .accept_uni()
                .await
                .map(RecvStream::Iroh)
                .map_err(|e| TransportError::Connection(closed_iroh(&e))),
        }
    }
}
