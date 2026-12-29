//! Local control API of a running `peet-host`.
//!
//! The host serves it on the named pipe [`pipe_name`]; local tools (the tray today, the CLI
//! later) connect to watch status and issue commands. Framing is one JSON object per line in
//! each direction, so a session can be inspected by hand.
//!
//! On connect the host sends a [`HostMessage::Status`] snapshot, then another whenever
//! anything changes, interleaved with [`HostMessage::Notice`]s for events worth telling a
//! person about (someone connected, left, or was turned away). The client sends [`Request`]s
//! at any time; the host answers with the updated status, not with a reply per request.
//!
//! A client that can put a question to the person at the screen (the tray) sends
//! [`Request::AnswerAccessRequests`]. Only such clients get [`Notice::AccessRequest`]: an
//! unpaired device asking to connect. They answer with [`Request::AnswerAccess`].
//!
//! The pipe accepts no remote clients, and its security descriptor admits SYSTEM,
//! administrators, the host process's owner and interactive users. The last one matters when
//! the host runs as the service worker under SYSTEM and the tray runs as the signed-in user.
//!
//! On Linux the same conversation runs over a Unix socket in the user's runtime directory,
//! which only that user can open.

pub use peet_broker_api::HostId;
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncWrite, AsyncWriteExt};

/// Name of the host's control pipe. One host serves a machine, so the name is fixed.
#[cfg(windows)]
pub const PIPE_NAME: &str = r"\\.\pipe\peetconnect-host";

/// Names another pipe (the part after `\\.\pipe\`) or socket (without `.sock`) for host and tray
/// alike, so a development host and tray can run beside an installed pair.
pub const PIPE_NAME_ENV: &str = "PEETCONNECT_CONTROL_PIPE";

fn chosen_name() -> Option<String> {
    let name = std::env::var(PIPE_NAME_ENV).ok()?;
    let name = name.trim();
    (!name.is_empty()).then(|| name.to_string())
}

/// The pipe this process serves or connects to: [`PIPE_NAME`], unless [`PIPE_NAME_ENV`] is set.
#[cfg(windows)]
pub fn pipe_name() -> String {
    match chosen_name() {
        Some(name) => format!(r"\\.\pipe\{name}"),
        None => PIPE_NAME.to_string(),
    }
}

/// The socket this process serves or connects to: `$XDG_RUNTIME_DIR/peetconnect/host.sock`,
/// unless [`PIPE_NAME_ENV`] names another.
#[cfg(unix)]
pub fn pipe_name() -> String {
    let name = chosen_name().unwrap_or_else(|| "host".to_string());
    socket::directory()
        .join(format!("{name}.sock"))
        .display()
        .to_string()
}

/// Client to host.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Request {
    /// End this viewer session. The viewer is told and does not reconnect.
    Disconnect { session: u64 },
    /// While paused the host turns away new viewers; sessions already running continue.
    SetPaused { paused: bool },
    /// Stop the host. Honoured in console mode only: the service would restart its worker.
    Shutdown,
    /// This client can ask the person at the screen whether to let a device in: send it
    /// [`Notice::AccessRequest`]s. Without one such client the host does not offer the prompt.
    AnswerAccessRequests,
    /// The answer to [`Notice::AccessRequest`] `id`.
    AnswerAccess { id: u64, answer: AccessAnswer },
    /// Forget a paired device (64 hex digits). Its sessions end.
    Unpair { key: String },
}

/// What the person at the host decided about a device asking to connect.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AccessAnswer {
    /// Admit this session only.
    Accept,
    /// Admit it and pair the device, so it gets in without asking next time.
    AlwaysAllow,
    Deny,
}

/// Host to client.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
#[allow(clippy::large_enum_variant)] // short-lived messages; boxing the status buys nothing
pub enum HostMessage {
    Status(HostStatus),
    Notice(Notice),
}

/// Everything a status display needs, sent whole on every change.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[allow(clippy::struct_excessive_bools)] // independent facts about the host
pub struct HostStatus {
    /// Name shown to viewers.
    pub name: String,
    /// `peet-host` version.
    pub version: String,
    pub pid: u32,
    pub mode: HostMode,
    /// Listening address, e.g. `0.0.0.0:7735`.
    pub listen: String,
    pub paused: bool,
    /// False when no allow rule is configured, so every viewer will be rejected.
    pub admits_anyone: bool,
    pub pin_required: bool,
    /// The configuration file the host reads (it may not exist yet).
    pub config_path: Option<String>,
    /// The host's own log file, when it writes one (the service worker). A console host's
    /// output goes wherever its parent sent it.
    #[serde(default)]
    pub log_path: Option<String>,
    /// The host's device key (64 hex digits), its identity off the tailnet.
    #[serde(default)]
    pub host_key: Option<String>,
    /// Connections off the tailnet, when host.toml has a `[broker]` table.
    #[serde(default)]
    pub broker: Option<BrokerStatus>,
    /// Devices that get in off the tailnet without asking (`paired.toml`).
    #[serde(default)]
    pub paired: Vec<PairedDevice>,
    /// An unpaired device can pair with the host's password.
    #[serde(default)]
    pub password_set: bool,
    /// An unpaired device can ask, and someone at the host can accept.
    #[serde(default)]
    pub accept_prompt: bool,
    pub sessions: Vec<SessionInfo>,
}

/// A device the host lets in without asking.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PairedDevice {
    /// The device key, 64 hex digits.
    pub key: String,
    /// Who it is, as well as the host could tell when it paired.
    pub label: String,
    pub paired_by: PairedBy,
    /// When it paired, seconds since the Unix epoch.
    pub paired_unix: u64,
}

impl PairedDevice {
    /// `alice@example.com on laptop (b448 66f9 e59f)`.
    pub fn describe(&self) -> String {
        let fingerprint: String = self.key.chars().take(12).collect();
        let grouped = fingerprint
            .as_bytes()
            .chunks(4)
            .map(|c| String::from_utf8_lossy(c).into_owned())
            .collect::<Vec<_>>()
            .join(" ");
        format!("{} ({grouped})", self.label)
    }
}

/// How a device came to be paired.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PairedBy {
    /// It connected over Tailscale and passed the allow-list.
    Tailscale,
    /// It knew the host's password.
    Password,
    /// Someone at the host chose Always allow.
    Accept,
}

impl std::fmt::Display for PairedBy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Tailscale => "over Tailscale",
            Self::Password => "with the password",
            Self::Accept => "accepted at this computer",
        })
    }
}

/// The host's iroh endpoint and its standing with the broker.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BrokerStatus {
    /// The broker's URL. `None`: direct connections only, no directory and no relay.
    pub url: Option<String>,
    /// The endpoint's UDP address, absent when it could not bind.
    pub listen: Option<String>,
    /// Why the endpoint could not bind.
    pub listen_error: Option<String>,
    pub registration: Registration,
    /// The ID viewers reach this host by, once registered.
    pub host_id: Option<HostId>,
    pub relay: RelayLink,
    /// The address the router forwards to the endpoint (UPnP), when mapped.
    pub mapped: Option<String>,
}

/// Registration with the broker's directory.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum Registration {
    /// No broker URL.
    Disabled,
    Registering,
    Registered,
    /// The broker does not know this host and host.toml has no enrolment token.
    NeedsToken,
    /// The broker said no (a bad or revoked token, a key registered as a viewer).
    Refused {
        message: String,
    },
    /// No answer from the broker; the host keeps trying.
    Unreachable {
        error: String,
    },
}

/// The iroh endpoint's connection to the broker's relay.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum RelayLink {
    Disabled,
    Connecting,
    Connected,
    Refused { reason: String },
    Failed { error: String },
}

impl BrokerStatus {
    /// One line for a menu or a status display.
    pub fn summary(&self) -> String {
        if let Some(err) = &self.listen_error {
            return format!("Off the tailnet: not listening ({err})");
        }
        let mapped = if self.mapped.is_some() {
            ", router port mapped"
        } else {
            ""
        };
        match &self.registration {
            Registration::Disabled => {
                let port = self
                    .listen
                    .as_deref()
                    .and_then(|l| l.rsplit(':').next())
                    .unwrap_or("?");
                format!("Off the tailnet: direct connections on port {port}{mapped}")
            }
            Registration::Registering => "Broker: registering…".to_string(),
            Registration::NeedsToken => {
                "Broker: needs an enrolment token in the configuration".to_string()
            }
            Registration::Refused { message } => format!("Broker refused this host: {message}"),
            Registration::Unreachable { error } => format!("Broker unreachable: {error}"),
            Registration::Registered => match &self.relay {
                RelayLink::Connected | RelayLink::Disabled => format!("Broker: online{mapped}"),
                RelayLink::Connecting => "Broker: registered, joining the relay…".to_string(),
                RelayLink::Refused { .. } => {
                    "Broker: registered, waiting for the relay to admit this host".to_string()
                }
                RelayLink::Failed { error } => format!("Broker: relay unreachable ({error})"),
            },
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HostMode {
    /// A foreground `peet-host` process (started by hand or by the tray).
    Console,
    /// The per-session worker launched by the Windows service.
    ServiceWorker,
}

/// One connected viewer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionInfo {
    pub id: u64,
    /// Tailscale node (device) name of the viewer.
    pub node: String,
    /// Tailscale login of the viewer's owner, absent for tagged nodes.
    pub user: Option<String>,
    /// Remote socket address.
    pub remote: String,
    /// Wall-clock start, milliseconds since the Unix epoch.
    pub started_unix_ms: u64,
    /// The viewer's device key (64 hex digits), absent for a viewer built before device keys.
    #[serde(default)]
    pub device_key: Option<String>,
}

impl SessionInfo {
    /// Short description for menus and notifications: `alice@example.com on laptop`.
    pub fn describe(&self) -> String {
        match &self.user {
            Some(user) => format!("{user} on {}", self.node),
            None => self.node.clone(),
        }
    }
}

/// Events worth surfacing to a person.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Notice {
    Connected {
        session: SessionInfo,
    },
    Disconnected {
        session: SessionInfo,
        reason: String,
    },
    /// A connection attempt was refused (not allowed, wrong PIN, paused).
    Rejected {
        /// Who tried, as well as the host could tell.
        who: String,
        reason: String,
    },
    /// An unpaired device asks to connect. Sent only to clients that sent
    /// [`Request::AnswerAccessRequests`]; answer with [`Request::AnswerAccess`] within
    /// `timeout_secs`, after which the host turns the device away.
    AccessRequest {
        id: u64,
        /// The name the viewer gave (its computer name).
        name: String,
        /// The device key, 64 hex digits.
        key: String,
        /// The key's short fingerprint, `b448 66f9 e59f`.
        fingerprint: String,
        /// How it is connected: `direct 203.0.113.5:51000` or `relayed`.
        path: String,
        timeout_secs: u32,
    },
    /// Access request `id` is over (answered elsewhere, timed out, or the viewer gave up).
    AccessRequestEnded {
        id: u64,
    },
}

/// Writes one message as a JSON line and flushes it.
pub async fn write_message<W, T>(writer: &mut W, message: &T) -> std::io::Result<()>
where
    W: AsyncWrite + Unpin,
    T: Serialize,
{
    let mut line = serde_json::to_vec(message).map_err(std::io::Error::other)?;
    line.push(b'\n');
    writer.write_all(&line).await?;
    writer.flush().await
}

/// Reads the next JSON line. `Ok(None)` at end of stream; blank lines are skipped.
pub async fn read_message<R, T>(reader: &mut R) -> std::io::Result<Option<T>>
where
    R: AsyncBufRead + Unpin,
    T: for<'de> Deserialize<'de>,
{
    let mut line = String::new();
    loop {
        line.clear();
        if reader.read_line(&mut line).await? == 0 {
            return Ok(None);
        }
        if !line.trim().is_empty() {
            return serde_json::from_str(&line)
                .map(Some)
                .map_err(|err| std::io::Error::new(std::io::ErrorKind::InvalidData, err));
        }
    }
}

/// The running host's status, for code that is not async. `None` when no host is running, and an
/// error when there is one that does not answer within a few seconds.
pub fn blocking_status() -> std::io::Result<Option<HostStatus>> {
    use std::io::{Error, ErrorKind};

    let first = async {
        let stream = match connect().await {
            Ok(stream) => stream,
            Err(err)
                if matches!(
                    err.kind(),
                    ErrorKind::NotFound | ErrorKind::ConnectionRefused
                ) =>
            {
                return Ok(None);
            }
            Err(err) => return Err(err),
        };
        let mut reader = tokio::io::BufReader::new(stream);
        match read_message(&mut reader).await? {
            Some(HostMessage::Status(status)) => Ok(Some(status)),
            _ => Err(Error::from(ErrorKind::InvalidData)),
        }
    };
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(async {
            tokio::time::timeout(std::time::Duration::from_secs(5), first)
                .await
                .map_err(|_| Error::from(ErrorKind::TimedOut))?
        })
}

#[cfg(windows)]
pub use pipe::{connect, ClientStream, ControlListener, ServerStream};
#[cfg(unix)]
pub use socket::{connect, ClientStream, ControlListener, ServerStream};

#[cfg(unix)]
mod socket {
    use std::fs::{DirBuilder, File, Permissions, TryLockError};
    use std::io;
    use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
    use std::path::{Path, PathBuf};

    use tokio::net::{UnixListener, UnixStream};

    use super::pipe_name;

    /// The host's end of one client's connection.
    pub type ServerStream = UnixStream;
    /// A client's end.
    pub type ClientStream = UnixStream;

    /// Where the sockets are: a directory of the user's own.
    pub(crate) fn directory() -> PathBuf {
        match std::env::var_os("XDG_RUNTIME_DIR") {
            Some(dir) if !dir.is_empty() => PathBuf::from(dir),
            // Without a login session: a directory beside the user's other private files.
            _ => std::env::home_dir()
                .unwrap_or_else(|| PathBuf::from("."))
                .join(".cache"),
        }
        .join("peetconnect")
    }

    /// Server side: hands out one connection per client.
    #[derive(Debug)]
    pub struct ControlListener {
        listener: UnixListener,
        path: PathBuf,
        /// Held for as long as this host owns the name.
        _lock: File,
    }

    impl ControlListener {
        /// Takes the socket's name. Fails if another process already serves it.
        pub fn bind() -> io::Result<Self> {
            Self::bind_at(&PathBuf::from(pipe_name()))
        }

        pub(crate) fn bind_at(path: &Path) -> io::Result<Self> {
            let dir = path.parent().unwrap_or(Path::new("."));
            DirBuilder::new().recursive(true).mode(0o700).create(dir)?;
            std::fs::set_permissions(dir, Permissions::from_mode(0o700))?;
            // The lock says whether a host is alive; a socket file outlives one that crashed.
            let lock = File::options()
                .create(true)
                .truncate(false)
                .write(true)
                .open(path.with_extension("lock"))?;
            match lock.try_lock() {
                Ok(()) => {}
                Err(TryLockError::WouldBlock) => {
                    return Err(io::Error::new(
                        io::ErrorKind::AddrInUse,
                        "another host is running",
                    ));
                }
                Err(TryLockError::Error(err)) => return Err(err),
            }
            match std::fs::remove_file(path) {
                Err(err) if err.kind() != io::ErrorKind::NotFound => return Err(err),
                _ => {}
            }
            let listener = UnixListener::bind(path)?;
            std::fs::set_permissions(path, Permissions::from_mode(0o600))?;
            Ok(Self {
                listener,
                path: path.to_path_buf(),
                _lock: lock,
            })
        }

        /// Waits for the next client of the same user.
        pub async fn accept(&mut self) -> io::Result<ServerStream> {
            loop {
                let (stream, _) = self.listener.accept().await?;
                let owner = std::fs::metadata(&self.path)?.uid();
                let client = stream.peer_cred()?.uid();
                if client == owner || client == 0 {
                    return Ok(stream);
                }
            }
        }
    }

    impl Drop for ControlListener {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.path);
        }
    }

    /// Connects to a running host. `NotFound` or `ConnectionRefused` means none is running.
    pub async fn connect() -> io::Result<ClientStream> {
        UnixStream::connect(pipe_name()).await
    }
}

#[cfg(windows)]
mod pipe {
    use std::io;

    use tokio::net::windows::named_pipe::{
        ClientOptions, NamedPipeClient, NamedPipeServer, ServerOptions,
    };
    use windows::core::w;
    use windows::Win32::Foundation::{LocalFree, ERROR_PIPE_BUSY, HLOCAL};
    use windows::Win32::Security::Authorization::{
        ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
    };
    use windows::Win32::Security::{PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES};

    use super::pipe_name;

    /// The host's end of one client's connection.
    pub type ServerStream = NamedPipeServer;
    /// A client's end.
    pub type ClientStream = NamedPipeClient;

    /// Protected DACL: full control for SYSTEM, administrators and the creating owner; read and
    /// write (but not creating pipe instances) for interactive users.
    const SDDL: windows::core::PCWSTR = w!("D:P(A;;GA;;;SY)(A;;GA;;;BA)(A;;GA;;;OW)(A;;GRGW;;;IU)");

    /// Server side: hands out one connected pipe per client.
    #[derive(Debug)]
    pub struct ControlListener {
        next: NamedPipeServer,
        descriptor: Descriptor,
    }

    impl ControlListener {
        /// Creates the first pipe instance. Fails if another process already owns the name,
        /// which also stops a second host (or an impostor) sharing it.
        pub fn bind() -> io::Result<Self> {
            let descriptor = Descriptor::new()?;
            let next = create(&descriptor, true)?;
            Ok(Self { next, descriptor })
        }

        /// Waits for the next client and returns its pipe.
        pub async fn accept(&mut self) -> io::Result<NamedPipeServer> {
            self.next.connect().await?;
            let fresh = create(&self.descriptor, false)?;
            Ok(std::mem::replace(&mut self.next, fresh))
        }
    }

    fn create(descriptor: &Descriptor, first: bool) -> io::Result<NamedPipeServer> {
        let mut attributes = SECURITY_ATTRIBUTES {
            nLength: u32::try_from(std::mem::size_of::<SECURITY_ATTRIBUTES>()).unwrap_or(0),
            lpSecurityDescriptor: descriptor.0 .0,
            bInheritHandle: false.into(),
        };
        // SAFETY: `attributes` points at a valid security descriptor owned by `descriptor`,
        // which outlives this call; CreateNamedPipeW copies what it needs.
        unsafe {
            ServerOptions::new()
                .first_pipe_instance(first)
                .reject_remote_clients(true)
                .create_with_security_attributes_raw(pipe_name(), (&raw mut attributes).cast())
        }
    }

    /// A self-relative security descriptor allocated by
    /// `ConvertStringSecurityDescriptorToSecurityDescriptorW`, freed on drop.
    #[derive(Debug)]
    struct Descriptor(PSECURITY_DESCRIPTOR);

    // The descriptor is immutable once built and only read by CreateNamedPipeW.
    unsafe impl Send for Descriptor {}
    unsafe impl Sync for Descriptor {}

    impl Descriptor {
        fn new() -> io::Result<Self> {
            let mut descriptor = PSECURITY_DESCRIPTOR::default();
            // SAFETY: SDDL is a valid NUL-terminated wide string; the out-pointer is ours.
            unsafe {
                ConvertStringSecurityDescriptorToSecurityDescriptorW(
                    SDDL,
                    SDDL_REVISION_1,
                    &mut descriptor,
                    None,
                )
            }
            .map_err(io::Error::other)?;
            Ok(Self(descriptor))
        }
    }

    impl Drop for Descriptor {
        fn drop(&mut self) {
            // SAFETY: allocated with LocalAlloc by the conversion above, freed exactly once.
            unsafe {
                let _ = LocalFree(Some(HLOCAL(self.0 .0)));
            }
        }
    }

    /// Connects to a running host. `NotFound` means no host is running.
    pub async fn connect() -> io::Result<NamedPipeClient> {
        loop {
            match ClientOptions::new().open(pipe_name()) {
                Err(err) if err.raw_os_error() == Some(ERROR_PIPE_BUSY.0 as i32) => {
                    // Every instance is mid-handshake; the host creates another right away.
                    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                }
                other => return other,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn messages_round_trip_as_json_lines() {
        let status = HostMessage::Status(HostStatus {
            name: "studio".into(),
            version: "0.1.0".into(),
            pid: 42,
            mode: HostMode::Console,
            listen: "0.0.0.0:7735".into(),
            paused: false,
            admits_anyone: true,
            pin_required: false,
            config_path: None,
            log_path: None,
            host_key: Some("ab".repeat(32)),
            paired: vec![PairedDevice {
                key: "cd".repeat(32),
                label: "a@b.c on laptop".into(),
                paired_by: PairedBy::Tailscale,
                paired_unix: 1_764_300_000,
            }],
            password_set: true,
            accept_prompt: true,
            broker: Some(BrokerStatus {
                url: Some("https://broker.example.net".into()),
                listen: Some("192.168.1.2:7736".into()),
                listen_error: None,
                registration: Registration::Refused {
                    message: "no".into(),
                },
                host_id: Some(HostId(535_615_184)),
                relay: RelayLink::Connecting,
                mapped: None,
            }),
            sessions: vec![SessionInfo {
                id: 1,
                node: "laptop".into(),
                user: Some("a@b.c".into()),
                remote: "100.64.0.2:5000".into(),
                started_unix_ms: 0,
                device_key: None,
            }],
        });
        let mut buf = Vec::new();
        write_message(&mut buf, &status).await.unwrap();
        write_message(&mut buf, &Request::SetPaused { paused: true })
            .await
            .unwrap();
        let text = String::from_utf8(buf.clone()).unwrap();
        assert!(text.starts_with(r#"{"type":"status","name":"studio""#));
        assert!(text.contains(r#"{"type":"set_paused","paused":true}"#));

        let mut reader = tokio::io::BufReader::new(buf.as_slice());
        let first: HostMessage = read_message(&mut reader).await.unwrap().unwrap();
        assert_eq!(first, status);
        let second: Request = read_message(&mut reader).await.unwrap().unwrap();
        assert_eq!(second, Request::SetPaused { paused: true });
        assert!(read_message::<_, Request>(&mut reader)
            .await
            .unwrap()
            .is_none());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn one_host_owns_the_socket() {
        use std::os::unix::fs::PermissionsExt;

        let dir = std::env::temp_dir().join(format!("peet-control-{}", std::process::id()));
        let path = dir.join("host.sock");
        let mut host = socket::ControlListener::bind_at(&path).unwrap();
        for (file, mode) in [(&dir, 0o700), (&path, 0o600)] {
            let found = std::fs::metadata(file).unwrap().permissions().mode();
            assert_eq!(found & 0o777, mode, "{}", file.display());
        }
        let second = socket::ControlListener::bind_at(&path).unwrap_err();
        assert_eq!(second.kind(), std::io::ErrorKind::AddrInUse);

        let (client, server) = tokio::join!(tokio::net::UnixStream::connect(&path), host.accept());
        let (mut client, server) = (client.unwrap(), server.unwrap());
        write_message(&mut client, &Request::Shutdown)
            .await
            .unwrap();
        let mut reader = tokio::io::BufReader::new(server);
        assert_eq!(
            read_message::<_, Request>(&mut reader).await.unwrap(),
            Some(Request::Shutdown)
        );

        // A host that crashed leaves its socket behind.
        drop(host);
        drop(std::os::unix::net::UnixListener::bind(&path).unwrap());
        socket::ControlListener::bind_at(&path).unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn older_hosts_have_no_broker() {
        let text = r#"{"type":"status","name":"pc","version":"0.4.3","pid":1,"mode":"console",
            "listen":"0.0.0.0:7735","paused":false,"admits_anyone":true,"pin_required":false,
            "config_path":null,"sessions":[]}"#;
        let HostMessage::Status(status) = serde_json::from_str(text).unwrap() else {
            panic!("not a status");
        };
        assert_eq!(status.broker, None);
        assert!(status.paired.is_empty() && !status.password_set && !status.accept_prompt);
    }

    #[test]
    fn access_messages() {
        let answer = Request::AnswerAccess {
            id: 3,
            answer: AccessAnswer::AlwaysAllow,
        };
        let text = serde_json::to_string(&answer).unwrap();
        assert_eq!(
            text,
            r#"{"type":"answer_access","id":3,"answer":"always_allow"}"#
        );
        assert_eq!(serde_json::from_str::<Request>(&text).unwrap(), answer);
        let device = PairedDevice {
            key: "b44866f9e59ff21c6544ec10499325e6a368f2e87bb74d4ae3d273ce12197875".into(),
            label: "office-pc".into(),
            paired_by: PairedBy::Password,
            paired_unix: 0,
        };
        assert_eq!(device.describe(), "office-pc (b448 66f9 e59f)");
    }

    #[test]
    fn broker_summaries() {
        let mut b = BrokerStatus {
            url: Some("https://broker.example.net".into()),
            listen: Some("192.168.1.2:7736".into()),
            listen_error: None,
            registration: Registration::Registered,
            host_id: Some(HostId(535_615_184)),
            relay: RelayLink::Connected,
            mapped: Some("121.200.13.130:7736".into()),
        };
        assert_eq!(b.summary(), "Broker: online, router port mapped");
        b.relay = RelayLink::Connecting;
        assert_eq!(b.summary(), "Broker: registered, joining the relay…");
        b.registration = Registration::NeedsToken;
        assert_eq!(
            b.summary(),
            "Broker: needs an enrolment token in the configuration"
        );
        b.url = None;
        b.registration = Registration::Disabled;
        b.mapped = None;
        assert_eq!(
            b.summary(),
            "Off the tailnet: direct connections on port 7736"
        );
        b.listen_error = Some("port in use".into());
        assert_eq!(b.summary(), "Off the tailnet: not listening (port in use)");
    }

    #[test]
    fn describes_sessions() {
        let mut s = SessionInfo {
            id: 1,
            node: "laptop".into(),
            user: Some("a@b.c".into()),
            remote: String::new(),
            started_unix_ms: 0,
            device_key: None,
        };
        assert_eq!(s.describe(), "a@b.c on laptop");
        s.user = None;
        assert_eq!(s.describe(), "laptop");
    }
}
