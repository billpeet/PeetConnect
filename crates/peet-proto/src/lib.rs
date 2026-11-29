//! PeetConnect wire protocol.
//!
//! Every message that crosses the network is defined here and nowhere else, so host and
//! viewer can be built and shipped independently. Messages are serialised with
//! [`postcard`] and sent as length-prefixed frames (see [`frame`]).
//!
//! Stream layout over QUIC (one connection per session):
//!
//! | Stream        | Direction        | Payload                                  |
//! |---------------|------------------|------------------------------------------|
//! | control       | bidirectional    | [`ClientHello`] / [`ServerHello`] (and [`ClientAuth`]), then [`ControlMessage`] |
//! | video[n]      | host to viewer   | [`VideoFrame`] per source (monitor or window) |
//! | input         | viewer to host   | [`InputEvent`]                            |
//! | clipboard     | bidirectional    | [`ClipboardMessage`]                      |
//! | file          | bidirectional    | reserved                                  |
//! | audio         | host to viewer   | reserved                                  |
//!
//! This crate has no platform or async dependencies on purpose.

#![forbid(unsafe_code)]

use serde::{Deserialize, Serialize};

pub mod frame;

/// Protocol version spoken by this build. Bump on any incompatible change.
///
/// v2: video streams, keyframe requests, stats and screenshots name a [`SourceId`] (monitor
/// or window) instead of a monitor; window listing and window change messages.
///
/// v3: pairing off the tailnet. [`ServerHello::AuthRequired`] and [`ClientAuth`] (a SPAKE2
/// password exchange or the host's accept prompt), the host's broker ID in
/// [`ServerHello::Accepted`], and the reject reasons that go with them. The shapes of
/// [`ClientHello`] and [`ServerHello::Rejected`] are unchanged, so a v2 peer still reads the
/// version mismatch.
pub const PROTOCOL_VERSION: u16 = 3;

/// Default UDP port the host listens on.
pub const DEFAULT_PORT: u16 = 7735;

/// ALPN identifier used during the QUIC/TLS handshake.
pub const ALPN: &[u8] = b"peetconnect/1";

/// Role of a QUIC stream. The opening side writes one tag byte before any frames so the
/// receiver knows how to interpret the stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[repr(u8)]
pub enum StreamKind {
    Control = 0,
    Video = 1,
    Input = 2,
    Clipboard = 3,
    File = 4,
    Audio = 5,
}

impl StreamKind {
    pub fn tag(self) -> u8 {
        self as u8
    }

    pub fn from_tag(tag: u8) -> Option<Self> {
        Some(match tag {
            0 => Self::Control,
            1 => Self::Video,
            2 => Self::Input,
            3 => Self::Clipboard,
            4 => Self::File,
            5 => Self::Audio,
            _ => return None,
        })
    }
}

/// Identifies a monitor on the host. Stable for the lifetime of a session unless the host
/// sends [`ControlMessage::MonitorsChanged`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct MonitorId(pub u32);

/// Identifies a top-level window on the host (the `HWND` value on Windows). Valid until the
/// window closes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct WindowId(pub u64);

/// What a video stream or screenshot shows: a whole monitor, or one window.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub enum SourceId {
    Monitor(MonitorId),
    Window(WindowId),
}

impl From<MonitorId> for SourceId {
    fn from(id: MonitorId) -> Self {
        Self::Monitor(id)
    }
}

impl From<WindowId> for SourceId {
    fn from(id: WindowId) -> Self {
        Self::Window(id)
    }
}

impl std::fmt::Display for SourceId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Monitor(m) => write!(f, "monitor {}", m.0),
            Self::Window(w) => write!(f, "window {:#x}", w.0),
        }
    }
}

/// Identifies a session on the host; useful for logs and for the local control API.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct SessionId(pub u64);

/// Video and still-image codecs. Negotiated per session; the host picks the first codec
/// in the viewer's preference list that it can also produce.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Codec {
    H264,
    Hevc,
    Av1,
    /// Lossless still image; used for screenshots, never for streaming.
    Png,
    /// Uncompressed BGRA8, top-down rows. Loopback and testing only.
    RawBgra8,
}

/// Optional features either side may support.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Feature {
    Clipboard,
    FileTransfer,
    Audio,
    /// Still screenshot requests independent of the video stream.
    Screenshot,
    /// Host accepts more than one simultaneous viewer.
    MultiViewer,
    /// Host can list, stream, screenshot and focus single windows.
    WindowCapture,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Capabilities {
    /// Codecs in order of preference.
    pub codecs: Vec<Codec>,
    pub features: Vec<Feature>,
}

/// Axis-aligned rectangle in pixels, origin top-left.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Rect {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
}

/// Geometry of one host monitor in the host's virtual desktop coordinate space.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MonitorInfo {
    pub id: MonitorId,
    pub name: String,
    pub bounds: Rect,
    /// DPI scale as a percentage (100, 125, 150, ...).
    pub scale_percent: u16,
    pub primary: bool,
}

/// A top-level window the host can stream on its own.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WindowInfo {
    pub id: WindowId,
    pub title: String,
    /// Executable name of the owning process, e.g. `Code.exe`; empty if unknown.
    pub process: String,
    /// Visible bounds in host virtual desktop coordinates (no invisible resize borders).
    pub bounds: Rect,
    /// Minimised windows produce no video until restored.
    pub minimized: bool,
}

/// How a streamed window changed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum WindowChange {
    /// Moved or resized; new visible bounds in host desktop coordinates.
    Bounds(Rect),
    Minimized,
    Restored,
    /// The window is gone and its stream has ended.
    Closed,
}

/// First message on the control stream, viewer to host.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClientHello {
    pub protocol_version: u16,
    /// Human-readable name shown in the host's connection list.
    pub client_name: String,
    pub capabilities: Capabilities,
    /// Optional secondary secret on top of Tailscale identity.
    pub pin: Option<String>,
}

/// Why the host turned a viewer away. New reasons go at the end: postcard encodes the index.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum RejectReason {
    UnsupportedProtocolVersion,
    NotAuthorised,
    PinRequired,
    PinIncorrect,
    NoCommonCodec,
    /// The host is busy: another viewer is already waiting at its accept prompt.
    Busy,
    /// Someone at the host has paused new connections.
    Paused,
    /// Someone at the host declined the connection.
    Denied,
    /// The host would ask, but nobody is there to answer: no tray, or the computer is locked.
    NoOneToAccept,
    /// Nobody answered the accept prompt in time.
    NoAnswer,
    /// The password was wrong.
    PasswordIncorrect,
    /// Too many wrong passwords; the host refuses password attempts for a while.
    PasswordLockedOut,
}

/// How an unpaired device can get in. Offered in [`ServerHello::AuthRequired`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum AuthMethod {
    /// The host's unattended-access password, proven with SPAKE2 ([`ClientAuth::Password`]).
    Password,
    /// Someone at the host clicks Accept ([`ClientAuth::RequestAccept`]).
    Accept,
}

/// How the viewer turns the password into the SPAKE2 secret: Argon2id with these settings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PasswordParams {
    pub salt: Vec<u8>,
    /// Memory in KiB.
    pub memory_kib: u32,
    pub iterations: u32,
    pub parallelism: u32,
}

/// Host to viewer, on the control stream: the reply to [`ClientHello`], and the host's side of
/// the authentication exchange. The viewer reads these until `Accepted` or `Rejected`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ServerHello {
    Accepted {
        session_id: SessionId,
        host_name: String,
        /// Codec the host will use for video streams.
        codec: Codec,
        capabilities: Capabilities,
        monitors: Vec<MonitorInfo>,
        /// The host's ID at its broker, so a viewer that met it over Tailscale can find it off
        /// the tailnet later.
        broker_id: Option<u32>,
    },
    Rejected {
        reason: RejectReason,
    },
    /// The host does not know this device. The viewer answers with a [`ClientAuth`] for one of
    /// `methods`, or hangs up.
    AuthRequired {
        host_name: String,
        methods: Vec<AuthMethod>,
        /// Present when `methods` has [`AuthMethod::Password`].
        password: Option<PasswordParams>,
    },
    /// The host's SPAKE2 message, after [`ClientAuth::Password`].
    Spake {
        message: Vec<u8>,
    },
    /// The host's key confirmation, after a correct [`ClientAuth::Confirm`]. It proves the host
    /// knows the password too; `Accepted` or a rejection (a PIN, say) follows.
    SpakeConfirm {
        mac: Vec<u8>,
    },
}

/// Viewer to host, on the control stream after [`ServerHello::AuthRequired`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ClientAuth {
    /// Start the password exchange with the viewer's SPAKE2 message.
    Password { message: Vec<u8> },
    /// The viewer's key confirmation, after [`ServerHello::Spake`].
    Confirm { mac: Vec<u8> },
    /// Ask someone at the host to accept. The host answers within a minute or so.
    RequestAccept,
}

/// Messages on the control stream after the handshake, either direction.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ControlMessage {
    Ping {
        nonce: u64,
    },
    Pong {
        nonce: u64,
    },
    /// Viewer asks the host to (re)start a source's video stream with the given limits.
    SetStream {
        source: SourceId,
        enabled: bool,
        max_fps: Option<u16>,
        max_bitrate_kbps: Option<u32>,
    },
    /// Viewer asks for an IDR frame, typically after loss.
    RequestKeyframe {
        source: SourceId,
    },
    /// Host reports a new monitor layout (resolution, DPI or topology change).
    MonitorsChanged {
        monitors: Vec<MonitorInfo>,
    },
    Cursor(CursorUpdate),
    Screenshot(ScreenshotRequest),
    ScreenshotResult(ScreenshotResult),
    /// Viewer sets the host's clipboard to this text.
    SetClipboard {
        text: String,
    },
    /// Viewer asks for the host's current clipboard text.
    GetClipboard {
        request_id: u64,
    },
    /// Host's reply to [`ControlMessage::GetClipboard`]; `None` when the clipboard is empty
    /// or holds no text. With `request_id` 0 it is an unsolicited push: the host's clipboard
    /// changed and this is its new text.
    ClipboardText {
        request_id: u64,
        text: Option<String>,
    },
    Disconnect {
        reason: String,
    },
    /// Viewer asks for the host's capturable windows.
    ListWindows {
        request_id: u64,
    },
    /// Host's reply to [`ControlMessage::ListWindows`], front to back.
    Windows {
        request_id: u64,
        windows: Vec<WindowInfo>,
    },
    /// Host reports a change to a window the viewer is streaming.
    WindowChanged {
        window: WindowId,
        change: WindowChange,
    },
    /// Viewer asks the host to restore (if minimised) and bring a window to the front, so
    /// injected input reaches it. Input goes to whatever is on top at the pointer.
    FocusWindow {
        window: WindowId,
    },
    /// Viewer asks the host to resize a window so its visible bounds (as in
    /// [`WindowInfo::bounds`]) are `width` x `height`, keeping its top-left corner. A maximised
    /// window is restored first. The result arrives as `WindowChanged::Bounds`.
    ResizeWindow {
        window: WindowId,
        width: u32,
        height: u32,
    },
    /// Host-side stream statistics, sent about once a second per active stream.
    StreamStats {
        source: SourceId,
        fps: u16,
        bitrate_kbps: u32,
        /// Captured frames the host skipped because the network was not keeping up.
        skipped: u32,
    },
}

/// Cursor state is sent out of band so it can be drawn locally with zero latency.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CursorUpdate {
    /// Position in host virtual desktop coordinates.
    pub x: i32,
    pub y: i32,
    pub visible: bool,
    /// Present only when the shape changed since the last update.
    pub shape: Option<CursorShape>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CursorShape {
    pub width: u32,
    pub height: u32,
    pub hotspot_x: u32,
    pub hotspot_y: u32,
    /// BGRA8 premultiplied, top-down rows.
    pub bgra: Vec<u8>,
}

/// Request a still of one monitor or window. Serviced independently of the video stream so a
/// headless agent never needs a video decoder.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScreenshotRequest {
    pub request_id: u64,
    pub source: SourceId,
    pub codec: Codec,
    /// Optional downscale; `None` means native resolution.
    pub max_width: Option<u32>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScreenshotResult {
    pub request_id: u64,
    pub result: Result<EncodedImage, String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EncodedImage {
    pub codec: Codec,
    pub width: u32,
    pub height: u32,
    pub data: Vec<u8>,
}

/// One encoded video frame on a source's video stream. A window stream's frame size changes
/// when the window is resized; the frame after a size change is a keyframe.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VideoFrame {
    pub source: SourceId,
    /// Monotonic per-stream sequence number; gaps mean loss.
    pub seq: u64,
    /// Host capture timestamp in microseconds since session start.
    pub pts_us: u64,
    pub keyframe: bool,
    pub codec: Codec,
    pub width: u32,
    pub height: u32,
    /// Regions that changed since the previous frame, if the capture layer knows.
    pub dirty: Vec<Rect>,
    pub data: Vec<u8>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum MouseButton {
    Left,
    Right,
    Middle,
    Back,
    Forward,
}

/// Input from viewer to host. Coordinates are in host virtual desktop space so the viewer is
/// responsible for mapping from its window to the monitor it is showing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum InputEvent {
    MouseMove {
        x: i32,
        y: i32,
    },
    MouseButton {
        button: MouseButton,
        pressed: bool,
    },
    /// Wheel deltas in 1/120 notch units (one notch = 120), matching Windows.
    MouseWheel {
        delta_x: i32,
        delta_y: i32,
    },
    /// Hardware scancode plus extended flag. Preferred over virtual keys because it is
    /// independent of keyboard layout.
    Key {
        scancode: u16,
        extended: bool,
        pressed: bool,
    },
    /// Unicode text, for characters the viewer cannot express as a scancode.
    Text {
        text: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ClipboardMessage {
    Text { text: String },
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hello_round_trips() {
        let hello = ClientHello {
            protocol_version: PROTOCOL_VERSION,
            client_name: "test".into(),
            capabilities: Capabilities {
                codecs: vec![Codec::H264, Codec::RawBgra8],
                features: vec![Feature::Screenshot],
            },
            pin: None,
        };
        let bytes = postcard::to_stdvec(&hello).unwrap();
        let back: ClientHello = postcard::from_bytes(&bytes).unwrap();
        assert_eq!(hello, back);
    }

    #[test]
    fn v2_peers_still_read_a_version_mismatch() {
        // Variant indices, not names, go on the wire: these must never move.
        let bytes = postcard::to_stdvec(&ServerHello::Rejected {
            reason: RejectReason::UnsupportedProtocolVersion,
        })
        .unwrap();
        assert_eq!(bytes, [1, 0]);
    }

    #[test]
    fn video_frame_round_trips() {
        let frame = VideoFrame {
            source: SourceId::Window(WindowId(0x1234)),
            seq: 7,
            pts_us: 16_666,
            keyframe: true,
            codec: Codec::H264,
            width: 1920,
            height: 1080,
            dirty: vec![Rect {
                x: 0,
                y: 0,
                width: 10,
                height: 10,
            }],
            data: vec![0, 0, 0, 1, 0x65],
        };
        let bytes = postcard::to_stdvec(&frame).unwrap();
        assert_eq!(frame, postcard::from_bytes::<VideoFrame>(&bytes).unwrap());
    }
}
