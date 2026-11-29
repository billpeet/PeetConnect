//! Client core: everything a viewer, CLI or agent needs to talk to a PeetConnect host.
//!
//! [`connect`] performs the handshake and returns a [`Session`]: a [`Control`] handle for
//! sending requests (stream selection, keyframes, screenshots, input) and an event receiver
//! for everything the host pushes back (video frames, cursor, statistics). The GUI viewer,
//! the `peet` CLI and the MCP server all sit on this crate so they behave identically.

pub mod config;
pub mod known;
mod route;

use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use peet_proto::{
    AuthMethod, Capabilities, ClientAuth, ClientHello, Codec, ControlMessage, CursorUpdate,
    EncodedImage, Feature, InputEvent, MonitorInfo, RejectReason, ScreenshotRequest,
    ScreenshotResult, ServerHello, SessionId, SourceId, StreamKind, VideoFrame, WindowChange,
    WindowId, WindowInfo, DEFAULT_PORT, PROTOCOL_VERSION,
};
use peet_transport::password::{Confirmation, Exchange};
use peet_transport::{
    Closed, Connection, EndpointGuard, FramedRecv, FramedSend, Path, TransportError,
};
use tokio::sync::{mpsc, oneshot};

pub use config::{BrokerConfig, ClientConfig};
pub use known::{KnownHost, KnownHosts};
pub use peet_proto as proto;
pub use peet_transport::broker_api::{HostId, HostInfo};
pub use peet_transport::{
    identity, is_tailscale_ip, DeviceKey, Path as ConnectionPath, PublicKey, RelayUrl,
};
pub use route::{lookup_hosts, lookup_id, register, TAILNET_FALLBACK};

/// How often the client pings the host to measure round-trip time.
pub const PING_INTERVAL: Duration = Duration::from_secs(2);

#[derive(Debug, thiserror::Error)]
pub enum ConnectError {
    #[error("could not resolve {0}")]
    Resolve(String),
    #[error(transparent)]
    Transport(#[from] TransportError),
    #[error("host rejected the connection: {0:?}")]
    Rejected(RejectReason),
    #[error("handshake failed: {0}")]
    Handshake(String),
    /// The host does not know this device, and the options gave no way in it offers: no
    /// password, or `request_access` off. Connect again with one of `methods`.
    #[error("{host_name} does not know this device yet ({})", describe_methods(.methods))]
    AuthRequired {
        host_name: String,
        methods: Vec<AuthMethod>,
    },
    /// The host took the password exchange but did not prove it knows the password: it may
    /// not be the computer it claims to be.
    #[error("the host did not prove it knows the password; it may not be the computer you meant")]
    HostUnproven,
    /// The host presented a different key from the one pinned when this device first reached
    /// it. Over the broker that is refused: the directory may be lying.
    #[error(
        "this is not the computer you connected to before: it presents key {} where {} was \
         expected. If it was reinstalled, connect once over Tailscale, or forget it and connect \
         again",
        .presented.fingerprint(), .expected.fingerprint()
    )]
    WrongHost {
        expected: PublicKey,
        presented: PublicKey,
    },
    /// Reaching this target needs a broker, and none is configured.
    #[error("connecting by ID needs a broker: set one in client.toml (`peet broker --url ...`)")]
    NoBroker,
    /// The broker's directory failed or refused.
    #[error("broker: {0}")]
    Broker(String),
    /// This device is not registered with the broker, and registering failed (usually: no
    /// enrolment token in the settings).
    #[error("this device is not registered with {url} ({message}); add an enrolment token (`peet broker --token ...`)")]
    NotRegistered { url: String, message: String },
    /// No host has that ID (or, with `None`, that key) at the broker.
    #[error("{}", match .0 { Some(id) => format!("no computer has ID {id}"), None => "the broker does not know this computer".to_string() })]
    UnknownHost(Option<HostId>),
    /// The broker says the host is not connected.
    #[error("{name} ({id}) is offline")]
    Offline { name: String, id: HostId },
    /// `via` rules out every way to the host.
    #[error("no way to reach the host: {0}")]
    NoRoute(String),
    #[error(transparent)]
    Config(#[from] config::ConfigError),
}

impl ConnectError {
    /// Whether trying again unchanged could work: a lost network might come back, but a
    /// refusal or a wrong key will not fix itself.
    pub fn is_final(&self) -> bool {
        !matches!(
            self,
            Self::Resolve(_)
                | Self::Transport(_)
                | Self::Handshake(_)
                | Self::Broker(_)
                | Self::Offline { .. }
        )
    }
}

fn describe_methods(methods: &[AuthMethod]) -> String {
    let password = methods.contains(&AuthMethod::Password);
    let accept = methods.contains(&AuthMethod::Accept);
    match (password, accept) {
        (true, true) => "enter its password, or ask someone there to accept".into(),
        (true, false) => "enter its password".into(),
        (false, true) => "ask someone there to accept".into(),
        (false, false) => "it offers no way in".into(),
    }
}

/// Called when the viewer starts waiting for someone at the host to accept, with the host's
/// name: "Waiting for someone at {name} to accept".
#[derive(Clone)]
pub struct OnWaiting(pub Arc<dyn Fn(&str) + Send + Sync>);

impl std::fmt::Debug for OnWaiting {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("OnWaiting")
    }
}

/// Which way to reach a host.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Via {
    /// Tailscale when the host is on the tailnet and answers within
    /// [`TAILNET_FALLBACK`], otherwise the broker.
    #[default]
    Auto,
    Tailscale,
    Broker,
}

impl std::str::FromStr for Via {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.to_ascii_lowercase().as_str() {
            "auto" => Ok(Self::Auto),
            "tailscale" | "tailnet" => Ok(Self::Tailscale),
            "broker" => Ok(Self::Broker),
            _ => Err(format!("{s:?} is not auto, tailscale or broker")),
        }
    }
}

/// Options for [`connect`].
#[derive(Debug, Clone)]
pub struct ConnectOptions {
    /// Shown in the host's connection list. Defaults to this machine's hostname.
    pub client_name: String,
    pub pin: Option<String>,
    /// Codecs in order of preference.
    pub codecs: Vec<Codec>,
    pub features: Vec<Feature>,
    /// The device key to present. `None` uses this user's client key ([`client_key`]).
    pub key: Option<Arc<DeviceKey>>,
    /// The broker: its directory finds hosts by ID, and its relay carries traffic when no
    /// direct path works. The default comes from [`ClientConfig`]. Without one, only tailnet
    /// targets and device keys with addresses work.
    pub broker: Option<BrokerConfig>,
    /// Through the broker, send everything through the relay, never directly. For testing.
    pub relay_only: bool,
    /// Which way to go.
    pub via: Via,
    /// Check and record host keys in [`KnownHosts`] (the user's file). Off, nothing is pinned.
    pub remember: bool,
    /// The host's password, for pairing with a host off the tailnet that does not know this
    /// device yet. Unused when the host already knows it.
    pub password: Option<String>,
    /// When the host does not know this device and offers its accept prompt, ask and wait
    /// (up to a minute or so) for someone there to answer.
    pub request_access: bool,
    /// Told when the wait for someone to accept begins.
    pub on_waiting: Option<OnWaiting>,
}

impl Default for ConnectOptions {
    fn default() -> Self {
        Self {
            client_name: gethostname::gethostname().to_string_lossy().into_owned(),
            pin: None,
            codecs: vec![Codec::H264],
            features: vec![Feature::Screenshot, Feature::Clipboard],
            key: None,
            broker: ClientConfig::load_or_warn().broker,
            relay_only: false,
            via: Via::Auto,
            remember: true,
            password: None,
            request_access: false,
            on_waiting: None,
        }
    }
}

/// This user's client key, shared by the viewer, the CLI and the MCP server: loaded from
/// [`peet_transport::identity::client_key_path`], or created there on first use. Loaded once
/// per process. If the file cannot be read or written, the process gets a temporary key and a
/// warning: connecting still works, but the device has no lasting identity.
pub fn client_key() -> Arc<DeviceKey> {
    static KEY: OnceLock<Arc<DeviceKey>> = OnceLock::new();
    KEY.get_or_init(|| match load_client_key() {
        Ok((key, path, created)) => {
            if created {
                tracing::info!(path = %path.display(), key = %key.public(), "created this device's client key");
            }
            key
        }
        Err(err) => {
            tracing::warn!(%err, "no client key; using a temporary one for this run");
            Arc::new(DeviceKey::generate().expect("system random source"))
        }
    })
    .clone()
}

/// Loads or creates the client key file. Returns the key, its path and whether it was just
/// created.
pub fn load_client_key() -> Result<(Arc<DeviceKey>, std::path::PathBuf, bool), ClientKeyError> {
    let path = peet_transport::identity::client_key_path().ok_or(ClientKeyError::NoFolder)?;
    let (key, created) = DeviceKey::load_or_create(&path)?;
    Ok((Arc::new(key), path, created))
}

#[derive(Debug, thiserror::Error)]
pub enum ClientKeyError {
    #[error("no local application data folder")]
    NoFolder,
    #[error(transparent)]
    Identity(#[from] peet_transport::identity::IdentityError),
}

/// What the host told us at handshake time.
#[derive(Debug, Clone)]
pub struct SessionInfo {
    pub session_id: SessionId,
    pub host_name: String,
    pub codec: Codec,
    pub capabilities: Capabilities,
    pub monitors: Vec<MonitorInfo>,
    /// How the connection reached the host at handshake time. An iroh connection can move from
    /// the relay to a direct path later; [`SessionGuard::path`] has the current one.
    pub path: Path,
    /// The host's device key, from its certificate. `None` for a host built before device keys.
    pub host_key: Option<PublicKey>,
    /// The host's ID at its broker, when it has one.
    pub broker_id: Option<HostId>,
    /// Reached through the broker with no key pinned from an earlier connection: show the
    /// user the host key's fingerprint, so they can check it.
    pub first_contact: bool,
}

/// Something the host pushed to us.
#[derive(Debug)]
pub enum Event {
    Video(VideoFrame),
    Cursor(CursorUpdate),
    MonitorsChanged(Vec<MonitorInfo>),
    StreamStats {
        source: SourceId,
        fps: u16,
        bitrate_kbps: u32,
        skipped: u32,
    },
    /// A streamed window moved, was minimised or restored, or closed (its stream has ended).
    WindowChanged {
        window: WindowId,
        change: WindowChange,
    },
    /// The host's clipboard changed to this text.
    Clipboard(String),
    /// The connection ended. No more events follow.
    Closed(String),
    /// The host ended the session on purpose (someone at the host disconnected us), with its
    /// reason. Unlike [`Event::Closed`], reconnecting would be wrong. No more events follow.
    EndedByHost(String),
}

/// Where to connect. Whichever form is given, [`connect`] uses what [`KnownHosts`] links to
/// it: a computer saved by its tailnet address falls back to the broker, and one saved by ID
/// goes over Tailscale when it can.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Target {
    /// A host on the tailnet (or loopback), over plain QUIC.
    Tailnet(SocketAddr),
    /// A host's device key, over iroh: directly at `addrs` and through the broker's relay.
    Device {
        key: PublicKey,
        addrs: Vec<SocketAddr>,
    },
    /// A host's broker ID, looked up in the broker's directory.
    Id(HostId),
}

impl std::fmt::Display for Target {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Tailnet(addr) => write!(f, "{addr}"),
            Self::Device { key, addrs } => {
                write!(f, "device {}", key.fingerprint())?;
                for (i, addr) in addrs.iter().enumerate() {
                    write!(f, "{}{addr}", if i == 0 { " at " } else { ", " })?;
                }
                Ok(())
            }
            Self::Id(id) => write!(f, "ID {id}"),
        }
    }
}

/// Parses what a user typed into a [`Target`].
///
/// - A broker ID: nine digits, with or without spaces or dashes (`535 615 184`).
/// - A device key (64 hex digits, as `peet id` prints it), optionally followed by `@` and
///   comma-separated addresses to try directly: `KEY`, `KEY@192.168.1.5`,
///   `KEY@192.168.1.5:7736,10.0.0.2`. Addresses default to port 7736.
/// - Anything else is a tailnet host: `host`, `host:port`, `ip`, or `[v6]:port`, defaulting
///   the port to [`DEFAULT_PORT`]. MagicDNS names resolve through the system resolver.
pub async fn resolve(target: &str) -> Result<Target, ConnectError> {
    let target = target.trim();
    if let Ok(id) = target.parse::<HostId>() {
        return Ok(Target::Id(id));
    }
    let (head, addrs) = target.split_once('@').unwrap_or((target, ""));
    if let Ok(key) = head.parse::<PublicKey>() {
        let addrs = addrs
            .split(',')
            .map(str::trim)
            .filter(|a| !a.is_empty())
            .map(|a| {
                a.parse::<SocketAddr>()
                    .or_else(|_| {
                        a.parse::<IpAddr>()
                            .map(|ip| SocketAddr::new(ip, peet_transport::broker::DEFAULT_PORT))
                    })
                    .map_err(|_| ConnectError::Resolve(a.to_string()))
            })
            .collect::<Result<Vec<_>, _>>()?;
        return Ok(Target::Device { key, addrs });
    }
    resolve_tailnet(target).await.map(Target::Tailnet)
}

/// Resolves `host`, `host:port`, `ip`, or `[v6]:port` to a socket address, defaulting the
/// port to [`DEFAULT_PORT`]. MagicDNS names resolve through the system resolver.
async fn resolve_tailnet(target: &str) -> Result<SocketAddr, ConnectError> {
    if let Ok(addr) = target.parse::<SocketAddr>() {
        return Ok(addr);
    }
    if let Ok(ip) = target.parse::<IpAddr>() {
        return Ok(SocketAddr::new(ip, DEFAULT_PORT));
    }
    let with_port = if target.matches(':').count() >= 2 && !target.starts_with('[') {
        // Bare IPv6 without brackets: wrap it.
        format!("[{target}]:{DEFAULT_PORT}")
    } else if target
        .rsplit_once(':')
        .is_some_and(|(_, p)| p.parse::<u16>().is_ok())
    {
        target.to_string()
    } else {
        format!("{target}:{DEFAULT_PORT}")
    };
    let mut addrs = tokio::net::lookup_host(&with_port)
        .await
        .map_err(|_| ConnectError::Resolve(target.to_string()))?;
    // Prefer a Tailscale address when the name resolves to several.
    let all: Vec<SocketAddr> = addrs.by_ref().collect();
    all.iter()
        .copied()
        .find(|a| peet_transport::is_tailscale_ip(a.ip()))
        .or_else(|| all.first().copied())
        .ok_or_else(|| ConnectError::Resolve(target.to_string()))
}

/// Waits briefly for the endpoints of dropped sessions to close cleanly. A short-lived process
/// (the CLI) calls this before it exits; a long-running one does not need to.
pub async fn finish_closing() {
    // iroh documents up to 3 s; with a relay attached it takes about 1 s.
    peet_transport::broker::finish_closing(Duration::from_secs(3)).await;
}

/// Connects and completes the handshake.
pub async fn connect(target: &Target, opts: ConnectOptions) -> Result<Session, ConnectError> {
    let key = opts.key.clone().unwrap_or_else(client_key);
    let mut known = if opts.remember {
        KnownHosts::load()
    } else {
        KnownHosts::in_memory()
    };
    let route::Dialled {
        endpoint,
        connection,
        tailnet,
        directory,
        expect_key,
        first_contact,
    } = Box::pin(route::dial(target, &opts, &key, &known)).await?;
    let host_key = connection.peer_key();
    if let (Some(expected), Some(presented)) = (expect_key, host_key) {
        if expected != presented {
            connection.close(0, b"wrong host");
            return Err(ConnectError::WrongHost {
                expected,
                presented,
            });
        }
    }
    let (mut send, mut recv) = peet_transport::open_bi(&connection, StreamKind::Control).await?;
    send.send(&ClientHello {
        protocol_version: PROTOCOL_VERSION,
        client_name: opts.client_name.clone(),
        capabilities: Capabilities {
            codecs: opts.codecs.clone(),
            features: opts.features.clone(),
        },
        pin: opts.pin.clone(),
    })
    .await?;
    let mut info = match Box::pin(handshake(
        &connection,
        &mut send,
        &mut recv,
        &opts,
        &key,
        host_key,
    ))
    .await
    {
        Ok(info) => info,
        Err(err) => {
            connection.close(0, b"handshake ended");
            return Err(err);
        }
    };
    info.first_contact = first_contact;
    if info.broker_id.is_none() {
        info.broker_id = directory.as_ref().map(|d| d.id);
    }
    if let Some(host_key) = info.host_key {
        let broker_url = opts.broker.as_ref().map(|b| b.url.as_str());
        let id = info.broker_id.zip(broker_url);
        known.remember(host_key, &info.host_name, tailnet, id);
    }
    tracing::info!(
        host = %info.host_name, %target, path = %info.path, ?info.codec, monitors = info.monitors.len(),
        host_key = %info.host_key.map_or_else(|| "none".to_string(), |k| k.fingerprint()),
        "connected"
    );
    Ok(Session::start(endpoint, connection, send, recv, info))
}

/// Where the password exchange has got to.
enum Auth {
    None,
    /// Sent our SPAKE2 message.
    Started(Exchange),
    /// Sent our confirmation; the host's is due.
    Confirming(Confirmation),
    /// The host proved it knows the password.
    Proven,
}

/// Reads the host's replies until it accepts or rejects, answering `AuthRequired` along the way.
async fn handshake(
    connection: &Connection,
    send: &mut FramedSend,
    recv: &mut FramedRecv,
    opts: &ConnectOptions,
    key: &DeviceKey,
    host_key: Option<PublicKey>,
) -> Result<SessionInfo, ConnectError> {
    let mut auth = Auth::None;
    let mut asked = false;
    loop {
        let hello: ServerHello = recv
            .recv()
            .await?
            .ok_or_else(|| ConnectError::Handshake("host closed the control stream".into()))?;
        match hello {
            ServerHello::Accepted {
                session_id,
                host_name,
                codec,
                capabilities,
                monitors,
                broker_id,
            } => {
                if matches!(auth, Auth::Started(_) | Auth::Confirming(_)) {
                    return Err(ConnectError::HostUnproven);
                }
                return Ok(SessionInfo {
                    session_id,
                    host_name,
                    codec,
                    capabilities,
                    monitors,
                    path: connection.path(),
                    host_key,
                    broker_id: broker_id.map(HostId),
                    first_contact: false,
                });
            }
            ServerHello::Rejected { reason } => return Err(ConnectError::Rejected(reason)),
            ServerHello::AuthRequired {
                host_name,
                methods,
                password,
            } => {
                if asked {
                    return Err(ConnectError::Handshake("host asked twice".into()));
                }
                asked = true;
                match (&opts.password, password) {
                    (Some(typed), Some(params)) if methods.contains(&AuthMethod::Password) => {
                        let host = host_key.ok_or_else(|| {
                            ConnectError::Handshake("host presents no device key".into())
                        })?;
                        let (typed, viewer) = (typed.clone(), key.public());
                        // Argon2id takes a moment by design; keep it off the async threads.
                        let (exchange, message) = tokio::task::spawn_blocking(move || {
                            peet_transport::password::start_viewer(&typed, &params, &viewer, &host)
                        })
                        .await
                        .map_err(|e| ConnectError::Handshake(e.to_string()))?
                        .map_err(|e| ConnectError::Handshake(e.to_string()))?;
                        send.send(&ClientAuth::Password { message }).await?;
                        auth = Auth::Started(exchange);
                    }
                    _ if opts.request_access && methods.contains(&AuthMethod::Accept) => {
                        if let Some(on_waiting) = &opts.on_waiting {
                            (on_waiting.0)(&host_name);
                        }
                        tracing::info!(host = %host_name, "waiting for someone at the host to accept");
                        send.send(&ClientAuth::RequestAccept).await?;
                    }
                    _ => return Err(ConnectError::AuthRequired { host_name, methods }),
                }
            }
            ServerHello::Spake { message } => {
                let Auth::Started(exchange) = std::mem::replace(&mut auth, Auth::None) else {
                    return Err(ConnectError::Handshake("unexpected SPAKE2 message".into()));
                };
                let binding = connection.channel_binding()?;
                let confirmation = exchange
                    .finish(&message, &binding)
                    .map_err(|_| ConnectError::HostUnproven)?;
                send.send(&ClientAuth::Confirm {
                    mac: confirmation.mac(),
                })
                .await?;
                auth = Auth::Confirming(confirmation);
            }
            ServerHello::SpakeConfirm { mac } => {
                let Auth::Confirming(confirmation) = std::mem::replace(&mut auth, Auth::None)
                else {
                    return Err(ConnectError::Handshake(
                        "unexpected key confirmation".into(),
                    ));
                };
                if !confirmation.check(&mac) {
                    return Err(ConnectError::HostUnproven);
                }
                auth = Auth::Proven;
            }
        }
    }
}

/// An open session. Drop it (or call [`Session::close`]) to disconnect.
#[derive(Debug)]
pub struct Session {
    info: SessionInfo,
    control: Control,
    events: mpsc::Receiver<Event>,
    connection: Connection,
    endpoint: EndpointGuard,
}

impl Session {
    fn start(
        endpoint: EndpointGuard,
        connection: Connection,
        send: FramedSend,
        recv: FramedRecv,
        info: SessionInfo,
    ) -> Self {
        let (event_tx, events) = mpsc::channel(128);
        let (ctl_tx, ctl_rx) = mpsc::channel(64);
        let (input_tx, input_rx) = mpsc::channel(512);
        let shared = Arc::new(Shared::default());
        let control = Control {
            tx: ctl_tx,
            input_tx,
            shared: shared.clone(),
        };

        tokio::spawn(control_writer(send, ctl_rx));
        tokio::spawn(control_reader(
            recv,
            shared.clone(),
            event_tx.clone(),
            connection.clone(),
        ));
        tokio::spawn(pinger(control.clone(), shared, connection.clone()));
        tokio::spawn(uni_acceptor(connection.clone(), event_tx));
        tokio::spawn(input_writer(connection.clone(), input_rx));

        Self {
            info,
            control,
            events,
            connection,
            endpoint,
        }
    }

    pub fn info(&self) -> &SessionInfo {
        &self.info
    }

    pub fn control(&self) -> Control {
        self.control.clone()
    }

    /// Next event from the host; `None` once the session is over and the final
    /// [`Event::Closed`] has been delivered.
    pub async fn next_event(&mut self) -> Option<Event> {
        self.events.recv().await
    }

    /// Splits into independent halves so the event loop can live on another task or thread.
    pub fn split(self) -> (SessionInfo, Control, mpsc::Receiver<Event>, SessionGuard) {
        (
            self.info,
            self.control,
            self.events,
            SessionGuard {
                connection: self.connection,
                endpoint: self.endpoint,
            },
        )
    }

    pub fn close(&self, reason: &str) {
        self.connection.close(0, reason.as_bytes());
    }

    /// The path packets take to the host right now.
    pub fn path(&self) -> Path {
        self.connection.path()
    }
}

/// Keeps the connection alive; closes it on drop.
#[derive(Debug)]
pub struct SessionGuard {
    connection: Connection,
    /// Kept alive so the UDP socket stays open for the connection.
    #[allow(dead_code)]
    endpoint: EndpointGuard,
}

impl SessionGuard {
    pub fn close(&self, reason: &str) {
        self.connection.close(0, reason.as_bytes());
    }

    /// The path packets take to the host right now.
    pub fn path(&self) -> Path {
        self.connection.path()
    }
}

impl Drop for SessionGuard {
    fn drop(&mut self) {
        self.connection.close(0, b"viewer closed");
    }
}

#[derive(Debug, Default)]
struct Shared {
    next_request: AtomicU64,
    screenshots: Mutex<HashMap<u64, oneshot::Sender<ScreenshotResult>>>,
    clipboard: Mutex<HashMap<u64, oneshot::Sender<Option<String>>>>,
    windows: Mutex<HashMap<u64, oneshot::Sender<Vec<WindowInfo>>>>,
    pings: Mutex<HashMap<u64, Instant>>,
    rtt: Mutex<Option<Duration>>,
}

/// Cloneable handle for sending requests to the host.
#[derive(Debug, Clone)]
pub struct Control {
    tx: mpsc::Sender<ControlMessage>,
    input_tx: mpsc::Sender<InputCmd>,
    shared: Arc<Shared>,
}

impl Control {
    async fn send(&self, msg: ControlMessage) -> Result<(), ConnectError> {
        self.tx
            .send(msg)
            .await
            .map_err(|_| ConnectError::Handshake("session closed".into()))
    }

    /// Non-blocking variant for callers on non-async threads. Drops the message if the
    /// outgoing queue is full.
    pub fn try_send(&self, msg: ControlMessage) -> bool {
        self.tx.try_send(msg).is_ok()
    }

    /// Starts, restarts or stops the video stream of a monitor or window.
    pub async fn set_stream(
        &self,
        source: impl Into<SourceId>,
        enabled: bool,
        max_fps: Option<u16>,
        max_bitrate_kbps: Option<u32>,
    ) -> Result<(), ConnectError> {
        self.send(ControlMessage::SetStream {
            source: source.into(),
            enabled,
            max_fps,
            max_bitrate_kbps,
        })
        .await
    }

    pub async fn request_keyframe(&self, source: impl Into<SourceId>) -> Result<(), ConnectError> {
        self.send(ControlMessage::RequestKeyframe {
            source: source.into(),
        })
        .await
    }

    /// Lists the host's capturable windows, front to back.
    pub async fn list_windows(&self, timeout: Duration) -> Result<Vec<WindowInfo>, ConnectError> {
        let request_id = self.shared.next_request.fetch_add(1, Ordering::Relaxed) + 1;
        let (tx, rx) = oneshot::channel();
        self.shared
            .windows
            .lock()
            .expect("windows map poisoned")
            .insert(request_id, tx);
        self.send(ControlMessage::ListWindows { request_id })
            .await?;
        let result = tokio::time::timeout(timeout, rx).await;
        self.shared
            .windows
            .lock()
            .expect("windows map poisoned")
            .remove(&request_id);
        match result {
            Ok(Ok(windows)) => Ok(windows),
            Ok(Err(_)) => Err(ConnectError::Handshake("session closed".into())),
            Err(_) => Err(ConnectError::Handshake("window list timed out".into())),
        }
    }

    /// Asks the host to restore a window if minimised and bring it to the front, so input
    /// reaches it. Fire-and-forget.
    pub async fn focus_window(&self, window: WindowId) -> Result<(), ConnectError> {
        self.send(ControlMessage::FocusWindow { window }).await
    }

    /// Asks the host to resize a window's visible bounds to `width` x `height`, keeping its
    /// top-left corner. Fire-and-forget; the new bounds arrive as `Event::WindowChanged`.
    pub async fn resize_window(
        &self,
        window: WindowId,
        width: u32,
        height: u32,
    ) -> Result<(), ConnectError> {
        self.send(ControlMessage::ResizeWindow {
            window,
            width,
            height,
        })
        .await
    }

    /// Queues an input event. Input has its own stream so it is never stuck behind control
    /// traffic. Returns false if the queue is full.
    pub fn send_input(&self, event: InputEvent) -> bool {
        self.input_tx.try_send(InputCmd::Event(event)).is_ok()
    }

    /// Waits until every input event queued so far has been flushed onto the wire. Callers that
    /// send input and then close immediately (such as one-shot CLI commands) use this so the
    /// host receives the events before the connection goes away.
    pub async fn flush_input(&self) {
        let (tx, rx) = oneshot::channel();
        if self.input_tx.send(InputCmd::Flush(tx)).await.is_ok() {
            let _ = rx.await;
        }
    }

    /// Requests a still image and waits for it.
    pub async fn screenshot(
        &self,
        source: impl Into<SourceId>,
        codec: Codec,
        max_width: Option<u32>,
        timeout: Duration,
    ) -> Result<EncodedImage, ConnectError> {
        let request_id = self.shared.next_request.fetch_add(1, Ordering::Relaxed) + 1;
        let (tx, rx) = oneshot::channel();
        self.shared
            .screenshots
            .lock()
            .expect("screenshot map poisoned")
            .insert(request_id, tx);
        self.send(ControlMessage::Screenshot(ScreenshotRequest {
            request_id,
            source: source.into(),
            codec,
            max_width,
        }))
        .await?;
        let result = tokio::time::timeout(timeout, rx).await;
        self.shared
            .screenshots
            .lock()
            .expect("screenshot map poisoned")
            .remove(&request_id);
        match result {
            Ok(Ok(ScreenshotResult { result, .. })) => result.map_err(ConnectError::Handshake),
            Ok(Err(_)) => Err(ConnectError::Handshake("session closed".into())),
            Err(_) => Err(ConnectError::Handshake("screenshot timed out".into())),
        }
    }

    /// Sets the host's clipboard to `text`. Fire-and-forget: the host has no reply to send.
    pub async fn set_clipboard(&self, text: String) -> Result<(), ConnectError> {
        self.send(ControlMessage::SetClipboard { text }).await
    }

    /// Reads the host's clipboard. `Ok(None)` means the clipboard is empty or holds no text.
    pub async fn get_clipboard(&self, timeout: Duration) -> Result<Option<String>, ConnectError> {
        let request_id = self.shared.next_request.fetch_add(1, Ordering::Relaxed) + 1;
        let (tx, rx) = oneshot::channel();
        self.shared
            .clipboard
            .lock()
            .expect("clipboard map poisoned")
            .insert(request_id, tx);
        self.send(ControlMessage::GetClipboard { request_id })
            .await?;
        let result = tokio::time::timeout(timeout, rx).await;
        self.shared
            .clipboard
            .lock()
            .expect("clipboard map poisoned")
            .remove(&request_id);
        match result {
            Ok(Ok(text)) => Ok(text),
            Ok(Err(_)) => Err(ConnectError::Handshake("session closed".into())),
            Err(_) => Err(ConnectError::Handshake("clipboard read timed out".into())),
        }
    }

    /// Latest measured round-trip time, if a pong has arrived.
    pub fn rtt(&self) -> Option<Duration> {
        *self.shared.rtt.lock().expect("rtt poisoned")
    }
}

async fn control_writer(mut send: FramedSend, mut rx: mpsc::Receiver<ControlMessage>) {
    while let Some(msg) = rx.recv().await {
        if let Err(err) = send.send(&msg).await {
            tracing::debug!(%err, "control stream write failed");
            break;
        }
    }
}

async fn control_reader(
    mut recv: FramedRecv,
    shared: Arc<Shared>,
    events: mpsc::Sender<Event>,
    connection: Connection,
) {
    let reason = loop {
        match recv.recv::<ControlMessage>().await {
            Ok(Some(msg)) => match msg {
                ControlMessage::Ping { nonce } => {
                    // Hosts may ping too; answer on the writer via events is overkill, so we
                    // simply ignore: our own pings measure the RTT.
                    tracing::trace!(nonce, "host ping");
                }
                ControlMessage::Pong { nonce } => {
                    let sent = shared.pings.lock().expect("pings poisoned").remove(&nonce);
                    if let Some(sent) = sent {
                        *shared.rtt.lock().expect("rtt poisoned") = Some(sent.elapsed());
                    }
                }
                ControlMessage::ScreenshotResult(result) => {
                    let waiter = shared
                        .screenshots
                        .lock()
                        .expect("screenshot map poisoned")
                        .remove(&result.request_id);
                    if let Some(waiter) = waiter {
                        let _ = waiter.send(result);
                    }
                }
                ControlMessage::Cursor(update) => {
                    if events.send(Event::Cursor(update)).await.is_err() {
                        break "consumer gone".to_string();
                    }
                }
                ControlMessage::MonitorsChanged { monitors } => {
                    if events.send(Event::MonitorsChanged(monitors)).await.is_err() {
                        break "consumer gone".to_string();
                    }
                }
                ControlMessage::StreamStats {
                    source,
                    fps,
                    bitrate_kbps,
                    skipped,
                } => {
                    let event = Event::StreamStats {
                        source,
                        fps,
                        bitrate_kbps,
                        skipped,
                    };
                    if events.send(event).await.is_err() {
                        break "consumer gone".to_string();
                    }
                }
                ControlMessage::ClipboardText { request_id, text } => {
                    if request_id == 0 {
                        if let Some(text) = text {
                            if events.send(Event::Clipboard(text)).await.is_err() {
                                break "consumer gone".to_string();
                            }
                        }
                        continue;
                    }
                    let waiter = shared
                        .clipboard
                        .lock()
                        .expect("clipboard map poisoned")
                        .remove(&request_id);
                    if let Some(waiter) = waiter {
                        let _ = waiter.send(text);
                    }
                }
                ControlMessage::Windows {
                    request_id,
                    windows,
                } => {
                    let waiter = shared
                        .windows
                        .lock()
                        .expect("windows map poisoned")
                        .remove(&request_id);
                    if let Some(waiter) = waiter {
                        let _ = waiter.send(windows);
                    }
                }
                ControlMessage::WindowChanged { window, change } => {
                    if events
                        .send(Event::WindowChanged { window, change })
                        .await
                        .is_err()
                    {
                        break "consumer gone".to_string();
                    }
                }
                ControlMessage::Disconnect { reason } => {
                    let _ = events.send(Event::EndedByHost(reason)).await;
                    return;
                }
                ControlMessage::SetStream { .. }
                | ControlMessage::ListWindows { .. }
                | ControlMessage::FocusWindow { .. }
                | ControlMessage::ResizeWindow { .. }
                | ControlMessage::RequestKeyframe { .. }
                | ControlMessage::Screenshot(_)
                | ControlMessage::SetClipboard { .. }
                | ControlMessage::GetClipboard { .. } => {
                    tracing::debug!(?msg, "ignoring client-only message from host");
                }
            },
            Ok(None) => break "host closed the control stream".to_string(),
            Err(err) => break describe_close(&connection, &err),
        }
    };
    let _ = events.send(Event::Closed(reason)).await;
}

fn describe_close(connection: &Connection, err: &TransportError) -> String {
    match connection.close_reason() {
        Some(Closed::ByPeer(reason)) if reason.is_empty() => "host closed the connection".into(),
        Some(Closed::ByPeer(reason)) => reason,
        Some(Closed::TimedOut) => "connection timed out".to_string(),
        Some(other) => other.to_string(),
        None => err.to_string(),
    }
}

async fn pinger(control: Control, shared: Arc<Shared>, connection: Connection) {
    let mut interval = tokio::time::interval(PING_INTERVAL);
    let mut nonce: u64 = 0;
    loop {
        interval.tick().await;
        if connection.close_reason().is_some() {
            break;
        }
        nonce += 1;
        shared
            .pings
            .lock()
            .expect("pings poisoned")
            .insert(nonce, Instant::now());
        if control.send(ControlMessage::Ping { nonce }).await.is_err() {
            break;
        }
    }
}

async fn uni_acceptor(connection: Connection, events: mpsc::Sender<Event>) {
    loop {
        match peet_transport::accept_uni(&connection).await {
            Ok((StreamKind::Video, recv)) => {
                tokio::spawn(video_reader(recv, events.clone()));
            }
            Ok((kind, _)) => tracing::debug!(?kind, "ignoring unexpected stream from host"),
            Err(TransportError::Connection(_)) => break,
            Err(err) => {
                tracing::debug!(%err, "accepting stream failed");
                break;
            }
        }
    }
}

async fn video_reader(mut recv: FramedRecv, events: mpsc::Sender<Event>) {
    loop {
        match recv.recv::<VideoFrame>().await {
            Ok(Some(frame)) => {
                if events.send(Event::Video(frame)).await.is_err() {
                    break;
                }
            }
            Ok(None) => break,
            Err(err) => {
                tracing::debug!(%err, "video stream ended");
                break;
            }
        }
    }
}

/// What the input stream task consumes: events to send, or a flush barrier that resolves once
/// everything queued before it has been written to the socket.
#[derive(Debug)]
enum InputCmd {
    Event(InputEvent),
    Flush(oneshot::Sender<()>),
}

async fn input_writer(connection: Connection, mut rx: mpsc::Receiver<InputCmd>) {
    let mut stream: Option<FramedSend> = None;
    while let Some(cmd) = rx.recv().await {
        match cmd {
            InputCmd::Event(event) => {
                if stream.is_none() {
                    match peet_transport::open_uni(&connection, StreamKind::Input).await {
                        Ok(s) => stream = Some(s),
                        Err(err) => {
                            tracing::debug!(%err, "could not open input stream");
                            break;
                        }
                    }
                }
                if let Some(s) = stream.as_mut() {
                    if let Err(err) = s.send(&event).await {
                        tracing::debug!(%err, "input stream write failed");
                        break;
                    }
                }
            }
            InputCmd::Flush(done) => {
                // The channel is processed in order, so reaching this barrier means every event
                // queued earlier is already written into the QUIC send buffer, which transmits it
                // on its own; the caller adds a short grace period before closing.
                let _ = done.send(());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tailnet(s: &str) -> Target {
        Target::Tailnet(s.parse().unwrap())
    }

    #[tokio::test]
    async fn resolve_forms() {
        assert_eq!(
            resolve("100.64.0.1").await.unwrap(),
            tailnet("100.64.0.1:7735")
        );
        assert_eq!(
            resolve("100.64.0.1:9000").await.unwrap(),
            tailnet("100.64.0.1:9000")
        );
        assert_eq!(resolve("[::1]:9000").await.unwrap(), tailnet("[::1]:9000"));
        let Target::Tailnet(local) = resolve("localhost:7735").await.unwrap() else {
            panic!("localhost is a tailnet-style target");
        };
        assert_eq!(local.port(), 7735);
    }

    #[tokio::test]
    async fn resolve_ids() {
        assert_eq!(
            resolve("535 615 184").await.unwrap(),
            Target::Id(HostId(535_615_184))
        );
        assert_eq!(
            resolve(" 535615184 ").await.unwrap(),
            Target::Id(HostId(535_615_184))
        );
    }

    #[tokio::test]
    async fn resolve_device_keys() {
        let hex = "b44866f9e59ff21c6544ec10499325e6a368f2e87bb74d4ae3d273ce12197875";
        let key: PublicKey = hex.parse().unwrap();
        assert_eq!(
            resolve(hex).await.unwrap(),
            Target::Device { key, addrs: vec![] }
        );
        assert_eq!(
            resolve(&format!("{hex}@192.168.1.5,10.0.0.2:9000"))
                .await
                .unwrap(),
            Target::Device {
                key,
                addrs: vec![
                    "192.168.1.5:7736".parse().unwrap(),
                    "10.0.0.2:9000".parse().unwrap()
                ],
            }
        );
        assert!(resolve(&format!("{hex}@nonsense")).await.is_err());
    }
}
