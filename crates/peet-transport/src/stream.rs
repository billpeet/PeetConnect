//! Framed message streams over either QUIC stack.

use bytes::{Buf, Bytes, BytesMut};
use peet_proto::frame::{self, Decoded};
use serde::{de::DeserializeOwned, Serialize};

use crate::conn::{closed_iroh, closed_quinn};
use crate::{Result, TransportError};

/// The send half of a QUIC stream, from quinn (Tailscale) or iroh (the broker).
#[derive(Debug)]
pub(crate) enum SendStream {
    Quinn(quinn::SendStream),
    Iroh(iroh::endpoint::SendStream),
}

impl SendStream {
    pub(crate) async fn write_all(&mut self, bytes: &[u8]) -> Result<()> {
        match self {
            Self::Quinn(s) => s.write_all(bytes).await.map_err(|e| match e {
                quinn::WriteError::ConnectionLost(c) => {
                    TransportError::Connection(closed_quinn(&c))
                }
                other => TransportError::Write(other.to_string()),
            }),
            Self::Iroh(s) => s.write_all(bytes).await.map_err(|e| match e {
                iroh::endpoint::WriteError::ConnectionLost(c) => {
                    TransportError::Connection(closed_iroh(&c))
                }
                other => TransportError::Write(other.to_string()),
            }),
        }
    }

    fn finish(&mut self) -> Result<()> {
        let finished = match self {
            Self::Quinn(s) => s.finish().is_ok(),
            Self::Iroh(s) => s.finish().is_ok(),
        };
        if finished {
            Ok(())
        } else {
            Err(TransportError::Write("stream already closed".into()))
        }
    }

    fn reset(&mut self, code: u32) {
        match self {
            Self::Quinn(s) => {
                let _ = s.reset(quinn::VarInt::from_u32(code));
            }
            Self::Iroh(s) => {
                let _ = s.reset(iroh::endpoint::VarInt::from_u32(code));
            }
        }
    }
}

/// The receive half of a QUIC stream.
#[derive(Debug)]
pub(crate) enum RecvStream {
    Quinn(quinn::RecvStream),
    Iroh(iroh::endpoint::RecvStream),
}

impl RecvStream {
    /// The next chunk of at most `max` bytes, in order. `None` once the peer finished.
    async fn read_chunk(&mut self, max: usize) -> Result<Option<Bytes>> {
        match self {
            Self::Quinn(s) => match s.read_chunk(max, true).await {
                Ok(chunk) => Ok(chunk.map(|c| c.bytes)),
                Err(quinn::ReadError::ConnectionLost(c)) => {
                    Err(TransportError::Connection(closed_quinn(&c)))
                }
                Err(other) => Err(TransportError::Read(other.to_string())),
            },
            Self::Iroh(s) => match s.read_chunk(max).await {
                Ok(chunk) => Ok(chunk),
                Err(iroh::endpoint::ReadError::ConnectionLost(c)) => {
                    Err(TransportError::Connection(closed_iroh(&c)))
                }
                Err(other) => Err(TransportError::Read(other.to_string())),
            },
        }
    }

    /// Reads one byte: the stream's tag.
    pub(crate) async fn read_tag(&mut self) -> Result<u8> {
        match self.read_chunk(1).await? {
            Some(chunk) if !chunk.is_empty() => Ok(chunk[0]),
            _ => Err(TransportError::MissingTag),
        }
    }
}

/// Writes length-prefixed messages to a QUIC send stream.
#[derive(Debug)]
pub struct FramedSend {
    inner: SendStream,
}

impl FramedSend {
    pub(crate) fn new(inner: SendStream) -> Self {
        Self { inner }
    }

    pub async fn send<T: Serialize>(&mut self, msg: &T) -> Result<()> {
        let bytes = frame::encode(msg)?;
        self.inner.write_all(&bytes).await
    }

    /// Sends a frame that has already been encoded with [`peet_proto::frame::encode`].
    pub async fn send_encoded(&mut self, bytes: &[u8]) -> Result<()> {
        self.inner.write_all(bytes).await
    }

    /// Signals the end of the stream. Buffered data is still delivered.
    pub fn finish(&mut self) -> Result<()> {
        self.inner.finish()
    }

    /// Abandons the stream; unsent data is dropped.
    pub fn reset(&mut self, code: u32) {
        self.inner.reset(code);
    }
}

/// Reads length-prefixed messages from a QUIC receive stream.
#[derive(Debug)]
pub struct FramedRecv {
    inner: RecvStream,
    buf: BytesMut,
}

impl FramedRecv {
    pub(crate) fn new(inner: RecvStream) -> Self {
        Self {
            inner,
            buf: BytesMut::with_capacity(64 * 1024),
        }
    }

    /// Reads the next message. Returns `Ok(None)` when the peer finished the stream cleanly
    /// between frames.
    pub async fn recv<T: DeserializeOwned>(&mut self) -> Result<Option<T>> {
        loop {
            match frame::decode::<T>(&self.buf)? {
                Decoded::Message { msg, consumed } => {
                    self.buf.advance(consumed);
                    return Ok(Some(msg));
                }
                Decoded::Incomplete { needed } => {
                    let want = needed.map_or(64 * 1024, |n| n.saturating_sub(self.buf.len()));
                    let Some(chunk) = self.inner.read_chunk(want.max(4096)).await? else {
                        if self.buf.is_empty() {
                            return Ok(None);
                        }
                        return Err(TransportError::TruncatedFrame);
                    };
                    self.buf.extend_from_slice(&chunk);
                }
            }
        }
    }
}
