//! One viewer connection: handshake, then the control loop.
//!
//! The handshake decides who the viewer is ([`crate::auth`]). A device the host does not know,
//! arriving off the tailnet, may pair: the host answers `AuthRequired` with the methods on
//! offer, and the viewer proves the password (SPAKE2, [`peet_transport::password`]) or asks
//! someone at the host to accept ([`crate::control::ControlHub::ask`]). Over Tailscale, a viewer
//! the allow-list admits is paired as it connects, so it can reach the host off the tailnet
//! later without asking.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use peet_capture::platform::{describe_window, enumerate_monitors, enumerate_windows};
use peet_capture::{MonitorDesc, WindowDesc};
use peet_control::{AccessAnswer, PairedBy};
use peet_proto::{
    AuthMethod, Capabilities, ClientAuth, ClientHello, Codec, ControlMessage, Feature, InputEvent,
    RejectReason, ScreenshotResult, ServerHello, SessionId, SourceId, StreamKind, WindowChange,
    PROTOCOL_VERSION,
};
use peet_transport::{Connection, FramedRecv, FramedSend, PublicKey, TransportError};
use tokio::sync::mpsc;

use crate::auth::{Authoriser, Denied, Identity};
use crate::config::HostConfig;
use crate::control::{Ask, ControlHub, ACCESS_TIMEOUT_SECS};
use crate::stream::{Source, StreamParams, VideoStream};
use crate::turns::{Pointer, Turn, INPUT};

/// Shared across sessions.
#[derive(Debug)]
pub struct HostState {
    pub config: HostConfig,
    /// This host's device key, presented to every viewer in its certificate.
    pub host_key: peet_transport::PublicKey,
    pub auth: Authoriser,
    pub next_session: AtomicU64,
    pub hub: ControlHub,
}

const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);

/// How long input waits for a window to come to the front.
const FOCUS_PATIENCE: Duration = Duration::from_secs(2);

pub async fn run(state: Arc<HostState>, connection: Connection) {
    let remote = connection.path();
    match handshake(&state, &connection).await {
        Ok(Some((session_id, send, recv, identity, monitors))) => {
            let device_key = connection.peer_key();
            tracing::info!(
                %remote, session = session_id.0, who = %identity,
                device = %device_key.map_or_else(|| "none".to_string(), |k| k.fingerprint()),
                "session started"
            );
            let started = Instant::now();
            let kick = state.hub.register(peet_control::SessionInfo {
                id: session_id.0,
                node: identity.node(),
                user: identity.user(),
                remote: remote.to_string(),
                started_unix_ms: crate::control::now_unix_ms(),
                device_key: device_key.map(|k| k.to_string()),
            });
            let reason =
                match control_loop(&state, &connection, session_id, send, recv, monitors, &kick)
                    .await
                {
                    Ok(reason) => reason.to_string(),
                    Err(err) => format!("{err:#}"),
                };
            tracing::info!(%remote, session = session_id.0, %reason, elapsed = ?started.elapsed(), "session ended");
            state.hub.unregister(session_id.0, reason);
        }
        Ok(None) => {}
        Err(err) => tracing::warn!(%remote, %err, "handshake failed"),
    }
    connection.close(0, b"session ended");
}

type Handshake = (
    SessionId,
    FramedSend,
    FramedRecv,
    crate::auth::Identity,
    Vec<MonitorDesc>,
);

/// Authorises the peer and exchanges hellos. `Ok(None)` means we rejected them politely.
async fn handshake(state: &HostState, connection: &Connection) -> Result<Option<Handshake>> {
    let remote = connection.path();
    let (kind, mut send, mut recv) =
        tokio::time::timeout(HANDSHAKE_TIMEOUT, peet_transport::accept_bi(connection))
            .await
            .context("no control stream within the handshake timeout")??;
    anyhow::ensure!(
        kind == StreamKind::Control,
        "first stream was {kind:?}, not control"
    );
    let hello: ClientHello = tokio::time::timeout(HANDSHAKE_TIMEOUT, recv.recv())
        .await
        .context("no hello within the handshake timeout")??
        .context("peer closed the control stream before hello")?;

    let authorised = state.auth.authorise(connection).await;
    if hello.protocol_version != PROTOCOL_VERSION {
        tracing::warn!(%remote, client = %hello.client_name, version = hello.protocol_version, "protocol mismatch");
        return reject(
            &mut send,
            connection,
            RejectReason::UnsupportedProtocolVersion,
        )
        .await;
    }
    if state.hub.paused() {
        let who = authorised
            .as_ref()
            .map_or_else(|_| peer_label(connection), ToString::to_string);
        tracing::info!(%remote, %who, "rejected: connections are paused");
        state.hub.rejected(who, "new connections are paused");
        return reject(&mut send, connection, RejectReason::Paused).await;
    }
    let identity = match authorised {
        Ok(identity) => identity,
        // Off the tailnet, an unknown device may pair.
        Err(Denied::UnknownDevice(key)) if matches!(connection, Connection::Iroh(_)) => {
            match pair(state, connection, &mut send, &mut recv, &hello, key).await? {
                Paired::Admitted(identity) => identity,
                Paired::Rejected(reason) => return reject(&mut send, connection, reason).await,
                Paired::Gone => return Ok(None),
            }
        }
        Err(denied) => {
            tracing::warn!(%remote, client = %hello.client_name, %denied, "rejected");
            state
                .hub
                .rejected(peer_label(connection), &format!("not allowed: {denied}"));
            return reject(&mut send, connection, RejectReason::NotAuthorised).await;
        }
    };
    if let Some(pin) = &state.config.pin {
        match &hello.pin {
            None => return reject(&mut send, connection, RejectReason::PinRequired).await,
            Some(offered) if !constant_time_eq(offered.as_bytes(), pin.as_bytes()) => {
                tracing::warn!(%remote, who = %identity, "wrong PIN");
                state.hub.rejected(identity.to_string(), "wrong PIN");
                return reject(&mut send, connection, RejectReason::PinIncorrect).await;
            }
            Some(_) => {}
        }
    }
    if !hello.capabilities.codecs.contains(&Codec::H264) {
        return reject(&mut send, connection, RejectReason::NoCommonCodec).await;
    }
    pair_over_tailscale(state, connection, &identity);

    let monitors = enumerate_monitors().context("enumerating monitors")?;
    let session_id = SessionId(state.next_session.fetch_add(1, Ordering::Relaxed) + 1);
    send.send(&ServerHello::Accepted {
        session_id,
        host_name: state.config.name.clone(),
        codec: Codec::H264,
        capabilities: Capabilities {
            codecs: vec![Codec::H264],
            features: {
                // Without WGC (as SYSTEM) windows are cut out of the monitor capture, so
                // window capture is always available.
                vec![
                    Feature::Screenshot,
                    Feature::Clipboard,
                    Feature::WindowCapture,
                ]
            },
        },
        monitors: monitors.iter().map(MonitorDesc::to_proto).collect(),
        broker_id: state.hub.host_id().map(|id| id.0),
    })
    .await?;
    Ok(Some((session_id, send, recv, identity, monitors)))
}

/// How pairing an unknown device ended.
enum Paired {
    Admitted(Identity),
    Rejected(RejectReason),
    /// The viewer hung up (it had no password, say).
    Gone,
}

/// Whether the desktop is unlocked. Asking can block, on Linux for as long as the screen locker
/// takes, and an unknown device must not hold up the host with it.
async fn somebody_is_here() -> bool {
    let unlocked = tokio::task::spawn_blocking(crate::desktop::unlocked);
    matches!(
        tokio::time::timeout(Duration::from_secs(2), unlocked).await,
        Ok(Ok(true))
    )
}

/// Offers an unknown device off the tailnet the ways in that are open, and runs the one it
/// picks.
async fn pair(
    state: &HostState,
    connection: &Connection,
    send: &mut FramedSend,
    recv: &mut FramedRecv,
    hello: &ClientHello,
    key: PublicKey,
) -> Result<Paired> {
    let who = format!("{} (device {})", hello.client_name, key.fingerprint());
    let Some(broker) = state.config.broker.as_ref() else {
        return Ok(Paired::Rejected(RejectReason::NotAuthorised));
    };
    if state.auth.failures.recently_denied(&key) {
        tracing::info!(%who, "rejected: turned away at the prompt a short while ago");
        return Ok(Paired::Rejected(RejectReason::Denied));
    }
    let can_accept = broker.accept_prompt
        && state.hub.can_ask()
        && state.auth.failures.prompt_allowed()
        && somebody_is_here().await;
    let mut methods = Vec::new();
    if broker.password.is_some() {
        methods.push(AuthMethod::Password);
    }
    if can_accept {
        methods.push(AuthMethod::Accept);
    }
    if methods.is_empty() {
        let (reason, why) = if broker.accept_prompt {
            (
                RejectReason::NoOneToAccept,
                "not paired, and nobody is at this computer to accept",
            )
        } else {
            (RejectReason::NotAuthorised, "not paired")
        };
        tracing::info!(%who, "rejected: {why}");
        state.hub.rejected(who, why);
        return Ok(Paired::Rejected(reason));
    }
    send.send(&ServerHello::AuthRequired {
        host_name: state.config.name.clone(),
        methods: methods.clone(),
        password: broker.password.as_ref().map(|v| v.params().clone()),
    })
    .await?;
    let Some(answer) = recv_auth(recv).await? else {
        tracing::info!(%who, "unpaired device left without trying to pair");
        return Ok(Paired::Gone);
    };
    match answer {
        ClientAuth::Password { message } => {
            let Some(verifier) = broker.password.as_ref() else {
                return Ok(Paired::Rejected(RejectReason::NotAuthorised));
            };
            if state.auth.failures.password_locked(&key) {
                tracing::warn!(%who, "rejected: password attempts locked out");
                state
                    .hub
                    .rejected(who, "password attempts locked out for now");
                return Ok(Paired::Rejected(RejectReason::PasswordLockedOut));
            }
            let (exchange, reply) = verifier.start(&key, &state.host_key);
            send.send(&ServerHello::Spake { message: reply }).await?;
            let binding = connection.channel_binding()?;
            let confirmation = exchange.finish(&message, &binding);
            let Some(ClientAuth::Confirm { mac }) = recv_auth(recv).await? else {
                return Ok(Paired::Gone);
            };
            let confirmation = match confirmation {
                Ok(c) if c.check(&mac) => c,
                _ => {
                    let count = state.auth.failures.wrong_password(&key);
                    tracing::warn!(%who, count, "wrong password");
                    state.hub.rejected(
                        who,
                        &format!(
                            "wrong password ({count} of {} before a lockout)",
                            crate::auth::PER_DEVICE
                        ),
                    );
                    return Ok(Paired::Rejected(RejectReason::PasswordIncorrect));
                }
            };
            send.send(&ServerHello::SpakeConfirm {
                mac: confirmation.mac(),
            })
            .await?;
            if state
                .auth
                .paired
                .add(&key, &hello.client_name, PairedBy::Password)
            {
                state.hub.status_changed();
            }
            Ok(Paired::Admitted(Identity::Device {
                key,
                label: hello.client_name.clone(),
            }))
        }
        ClientAuth::RequestAccept if methods.contains(&AuthMethod::Accept) => {
            accept_prompt(state, connection, hello, key, who).await
        }
        ClientAuth::RequestAccept => Ok(Paired::Rejected(RejectReason::NoOneToAccept)),
        ClientAuth::Confirm { .. } => {
            anyhow::bail!("key confirmation before a password exchange")
        }
    }
}

/// Puts the question to the person at the host and waits for the answer.
async fn accept_prompt(
    state: &HostState,
    connection: &Connection,
    hello: &ClientHello,
    key: PublicKey,
    who: String,
) -> Result<Paired> {
    let (id, answer) = match state
        .hub
        .ask(&hello.client_name, &key, &connection.path().to_string())
    {
        Ask::Asked(id, answer) => (id, answer),
        Ask::Busy => return Ok(Paired::Rejected(RejectReason::Busy)),
        Ask::NoOne => return Ok(Paired::Rejected(RejectReason::NoOneToAccept)),
    };
    tracing::info!(%who, request = id, "asking the person at the host");
    let timeout = Duration::from_secs(u64::from(ACCESS_TIMEOUT_SECS));
    let answer = tokio::select! {
        answer = tokio::time::timeout(timeout, answer) => answer,
        _ = connection.closed() => {
            tracing::info!(%who, request = id, "viewer gave up waiting");
            state.hub.end_request(id);
            state.auth.failures.prompt_unanswered();
            return Ok(Paired::Gone);
        }
    };
    // Otherwise it timed out, or the request was withdrawn.
    let Ok(Ok(answer)) = answer else {
        state.hub.end_request(id);
        state.auth.failures.prompt_unanswered();
        tracing::info!(%who, request = id, "nobody answered");
        state.hub.rejected(who, "nobody answered the prompt");
        return Ok(Paired::Rejected(RejectReason::NoAnswer));
    };
    let identity = Identity::Device {
        key,
        label: hello.client_name.clone(),
    };
    match answer {
        AccessAnswer::Deny => {
            state.auth.failures.denied(&key);
            state.auth.failures.prompt_unanswered();
            tracing::info!(%who, "turned away at the host");
            Ok(Paired::Rejected(RejectReason::Denied))
        }
        AccessAnswer::Accept => Ok(Paired::Admitted(identity)),
        AccessAnswer::AlwaysAllow => {
            if state
                .auth
                .paired
                .add(&key, &hello.client_name, PairedBy::Accept)
            {
                state.hub.status_changed();
            }
            Ok(Paired::Admitted(identity))
        }
    }
}

/// The viewer's next authentication message, or `None` if it hung up.
async fn recv_auth(recv: &mut FramedRecv) -> Result<Option<ClientAuth>> {
    match tokio::time::timeout(HANDSHAKE_TIMEOUT, recv.recv::<ClientAuth>()).await {
        Ok(Ok(message)) => Ok(message),
        Ok(Err(TransportError::Connection(_))) => Ok(None),
        Ok(Err(err)) => Err(err.into()),
        Err(_) => anyhow::bail!("no answer to AuthRequired within the handshake timeout"),
    }
}

/// A viewer the tailnet admitted pairs as it connects, while the host takes connections off
/// the tailnet, so it can come back that way without asking.
fn pair_over_tailscale(state: &HostState, connection: &Connection, identity: &Identity) {
    if state.config.broker.is_none() || !matches!(identity, Identity::Tailscale { .. }) {
        return;
    }
    let Some(key) = connection.peer_key() else {
        return;
    };
    if state
        .auth
        .paired
        .add(&key, &identity.to_string(), PairedBy::Tailscale)
    {
        state.hub.status_changed();
    }
}

async fn reject(
    send: &mut FramedSend,
    connection: &Connection,
    reason: RejectReason,
) -> Result<Option<Handshake>> {
    let _ = send.send(&ServerHello::Rejected { reason }).await;
    let _ = send.finish();
    // Give the frame a moment to leave before closing the connection.
    tokio::time::sleep(Duration::from_millis(200)).await;
    connection.close(1, format!("{reason:?}").as_bytes());
    Ok(None)
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

async fn control_loop(
    state: &HostState,
    connection: &Connection,
    session_id: SessionId,
    mut send: FramedSend,
    mut recv: FramedRecv,
    mut monitors: Vec<MonitorDesc>,
    kick: &crate::control::Kick,
) -> Result<&'static str> {
    let (ctl_tx, mut ctl_rx) = mpsc::channel::<ControlMessage>(256);
    let mut streams: HashMap<SourceId, VideoStream> = HashMap::new();
    let session_start = Instant::now();
    // Sleeping displays are composed only a few times a second; wake them and keep them on.
    let _awake = if state.config.wake_display {
        let follow_desktop = state.config.follow_desktop;
        tokio::task::spawn_blocking(move || crate::display::wake(follow_desktop));
        crate::display::KeepAwake::new()
    } else {
        None
    };
    tokio::spawn(accept_input_streams(
        connection.clone(),
        session_id,
        state.config.follow_desktop,
        kick.revoked.clone(),
    ));
    // Clipboard sync: a watcher pushes local changes to the viewer; `last_set` remembers what
    // the viewer last wrote so its own text is not echoed straight back.
    let last_set: Arc<std::sync::Mutex<Option<String>>> = Arc::default();
    let watcher_stop = Arc::new(AtomicBool::new(false));
    {
        let tx = ctl_tx.clone();
        let last_set = last_set.clone();
        let stop = watcher_stop.clone();
        std::thread::Builder::new()
            .name(format!("clipboard-{}", session_id.0))
            .spawn(move || clipboard_watcher(&tx, &last_set, &stop))
            .context("spawning clipboard watcher")?;
    }
    let (layout_tx, mut layout_rx) = mpsc::channel::<Vec<MonitorDesc>>(1);
    {
        let known = monitors.clone();
        let stop = watcher_stop.clone();
        std::thread::Builder::new()
            .name(format!("layout-{}", session_id.0))
            .spawn(move || crate::layout::watch(known, &layout_tx, &stop))
            .context("spawning layout watcher")?;
    }
    let _stop_on_exit = StopOnDrop(watcher_stop);

    loop {
        tokio::select! {
            incoming = recv.recv::<ControlMessage>() => {
                let Some(msg) = incoming? else {
                    anyhow::bail!("viewer closed the control stream");
                };
                match msg {
                    ControlMessage::Ping { nonce } => {
                        send.send(&ControlMessage::Pong { nonce }).await?;
                    }
                    ControlMessage::Pong { .. } => {}
                    ControlMessage::SetStream { source, enabled, max_fps, max_bitrate_kbps } => {
                        // Window streams end on their own when the window closes.
                        // Monitor streams stay on record, to be started again when the
                        // monitors return.
                        streams.retain(|id, s| matches!(id, SourceId::Monitor(_)) || !s.finished());
                        if !enabled {
                            if streams.remove(&source).is_some() {
                                tracing::info!(session = session_id.0, %source, "stream disabled");
                            }
                            continue;
                        }
                        let stream_source = match source {
                            SourceId::Monitor(monitor) => {
                                let Some(desc) = monitors.iter().find(|m| m.id == monitor) else {
                                    tracing::warn!(session = session_id.0, %source, "unknown monitor requested");
                                    continue;
                                };
                                Source::Monitor(desc.clone())
                            }
                            SourceId::Window(window) => {
                                // May have to wait for the compositor.
                                let known = tokio::task::spawn_blocking(move || describe_window(window.0).is_some());
                                if !known.await.unwrap_or(false) {
                                    tracing::warn!(session = session_id.0, %source, "unknown window requested");
                                    send.send(&ControlMessage::WindowChanged { window, change: WindowChange::Closed }).await?;
                                    continue;
                                }
                                Source::Window(window)
                            }
                        };
                        let params = StreamParams {
                            fps: max_fps.map_or(state.config.fps, |f| u32::from(f).min(state.config.fps)).max(1),
                            bitrate_kbps: max_bitrate_kbps.map_or(state.config.max_bitrate_kbps, |b| b.min(state.config.max_bitrate_kbps)).max(200),
                            #[cfg(windows)]
                            backend: parse_backend(&state.config.capture),
                            follow_desktop: state.config.follow_desktop,
                            window_popups: state.config.window_popups,
                            window_crop: state.config.window_crop,
                        };
                        if streams.get(&source).is_some_and(|s| !s.finished() && s.params.fps == params.fps && s.params.bitrate_kbps == params.bitrate_kbps) {
                            streams[&source].request_keyframe();
                            continue;
                        }
                        // Replace any existing stream (drop stops it first).
                        streams.remove(&source);
                        streams.insert(source, VideoStream::start(
                            connection.clone(), stream_source, params, ctl_tx.clone(), session_start,
                        ));
                    }
                    ControlMessage::RequestKeyframe { source } => {
                        if let Some(stream) = streams.get(&source) {
                            stream.request_keyframe();
                        }
                    }
                    ControlMessage::ListWindows { request_id } => {
                        let tx = ctl_tx.clone();
                        tokio::task::spawn_blocking(move || {
                            let windows = enumerate_windows()
                                .unwrap_or_else(|err| {
                                    tracing::warn!(%err, "listing windows failed");
                                    Vec::new()
                                })
                                .iter()
                                .map(WindowDesc::to_proto)
                                .collect();
                            let _ = tx.blocking_send(ControlMessage::Windows { request_id, windows });
                        });
                    }
                    ControlMessage::FocusWindow { window } => {
                        let follow_desktop = state.config.follow_desktop;
                        // Focus decides where typing goes, so it takes a turn like a key does.
                        let turn = INPUT.take();
                        tokio::spawn(focus_window(window.0, turn, follow_desktop, kick.revoked.clone()));
                    }
                    ControlMessage::ResizeWindow { window, width, height } => {
                        tokio::task::spawn_blocking(move || {
                            if let Err(err) = crate::window::resize(window.0, width, height) {
                                tracing::info!(window = window.0, %err, "resize failed");
                            }
                        });
                    }
                    ControlMessage::Screenshot(request) => {
                        let monitor = match request.source {
                            SourceId::Monitor(id) => monitors.iter().find(|m| m.id == id).cloned(),
                            SourceId::Window(_) => None,
                        };
                        let adapter = monitors.first().map_or(0, |m| m.adapter_index);
                        let tx = ctl_tx.clone();
                        let popups = state.config.window_popups;
                        let crop = state.config.window_crop;
                        tokio::task::spawn_blocking(move || {
                            let result = match (request.source, monitor) {
                                (SourceId::Window(w), _) => crate::screenshot::capture_window(w.0, adapter, request.codec, request.max_width, popups, crop),
                                (_, Some(desc)) => crate::screenshot::capture(&desc, request.codec, request.max_width),
                                (source, None) => Err(format!("{source} not found")),
                            };
                            let _ = tx.blocking_send(ControlMessage::ScreenshotResult(ScreenshotResult {
                                request_id: request.request_id,
                                result,
                            }));
                        });
                    }
                    ControlMessage::SetClipboard { text } => {
                        let last_set = last_set.clone();
                        tokio::task::spawn_blocking(move || {
                            *last_set.lock().expect("last_set poisoned") = Some(text.clone());
                            if let Err(err) = crate::clipboard::set_text(&text) {
                                tracing::debug!(%err, "set clipboard failed");
                            }
                        });
                    }
                    ControlMessage::GetClipboard { request_id } => {
                        let tx = ctl_tx.clone();
                        tokio::task::spawn_blocking(move || {
                            let text = crate::clipboard::get_text().unwrap_or_else(|err| {
                                tracing::debug!(%err, "get clipboard failed");
                                None
                            });
                            let _ = tx.blocking_send(ControlMessage::ClipboardText { request_id, text });
                        });
                    }
                    ControlMessage::Disconnect { reason } => {
                        tracing::info!(session = session_id.0, %reason, "viewer disconnected");
                        return Ok("viewer disconnected");
                    }
                    ControlMessage::Cursor(_)
                    | ControlMessage::MonitorsChanged { .. }
                    | ControlMessage::ScreenshotResult(_)
                    | ControlMessage::ClipboardText { .. }
                    | ControlMessage::Windows { .. }
                    | ControlMessage::WindowChanged { .. }
                    | ControlMessage::StreamStats { .. } => {
                        tracing::debug!(session = session_id.0, ?msg, "ignoring host-only message from viewer");
                    }
                }
            }
            outgoing = ctl_rx.recv() => {
                let Some(msg) = outgoing else { return Ok("control channel closed") };
                send.send(&msg).await?;
            }
            Some(layout) = layout_rx.recv() => {
                tracing::info!(
                    session = session_id.0,
                    monitors = %layout.iter().map(|m| format!(
                        "{} {}x{}+{}+{}", m.name, m.bounds.width, m.bounds.height, m.bounds.x, m.bounds.y
                    )).collect::<Vec<_>>().join(", "),
                    "monitor layout changed"
                );
                // The viewer needs the new shape before the first picture that has it.
                send.send(&ControlMessage::MonitorsChanged {
                    monitors: layout.iter().map(MonitorDesc::to_proto).collect(),
                })
                .await?;
                for old in std::mem::replace(&mut monitors, layout) {
                    let source = SourceId::Monitor(old.id);
                    let Some(stream) = streams.get(&source) else { continue };
                    let params = stream.params.clone();
                    match monitors.iter().find(|m| m.id == old.id) {
                        Some(new) if !stream.finished() && !crate::stream::moved(&old, new) => {}
                        Some(new) => {
                            // Stop the old one first: a monitor can be captured once.
                            streams.remove(&source);
                            streams.insert(source, VideoStream::start(
                                connection.clone(), Source::Monitor(new.clone()), params, ctl_tx.clone(), session_start,
                            ));
                        }
                        None => {
                            streams.remove(&source);
                            tracing::info!(session = session_id.0, %source, "monitor gone; stream stopped");
                        }
                    }
                }
            }
            () = kick.requested() => {
                drop(streams);
                send.send(&ControlMessage::Disconnect {
                    reason: "disconnected by the person at the host".into(),
                })
                .await?;
                let _ = send.finish();
                // Let the message reach the viewer before the connection is closed.
                tokio::time::sleep(Duration::from_millis(200)).await;
                return Ok("disconnected at the host");
            }
            _ = connection.closed() => {
                anyhow::bail!("connection closed");
            }
        }
    }
}

/// Sets the flag when dropped, so the watcher thread exits with the control loop.
struct StopOnDrop(Arc<AtomicBool>);

impl Drop for StopOnDrop {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

/// Polls the clipboard sequence number and pushes new text to the viewer as an unsolicited
/// `ClipboardText` (request id 0). Text the viewer itself just set is skipped.
fn clipboard_watcher(
    tx: &mpsc::Sender<ControlMessage>,
    last_set: &std::sync::Mutex<Option<String>>,
    stop: &AtomicBool,
) {
    let mut seen = crate::clipboard::sequence_number();
    while !stop.load(Ordering::Relaxed) {
        std::thread::sleep(Duration::from_millis(300));
        let seq = crate::clipboard::sequence_number();
        if seq == seen {
            continue;
        }
        seen = seq;
        let Ok(Some(text)) = crate::clipboard::get_text() else {
            continue;
        };
        if last_set.lock().expect("last_set poisoned").as_deref() == Some(text.as_str()) {
            continue;
        }
        tracing::debug!(
            chars = text.chars().count(),
            "clipboard changed; pushing to viewer"
        );
        let msg = ControlMessage::ClipboardText {
            request_id: 0,
            text: Some(text),
        };
        if tx.blocking_send(msg).is_err() {
            break;
        }
    }
}

/// Brings a window to the front in its turn. A window that hangs can hold that up, so the turn
/// ends after [`FOCUS_PATIENCE`] whatever happens, and everybody else's input goes on.
async fn focus_window(
    id: u64,
    turn: Turn<'static>,
    follow_desktop: bool,
    revoked: Arc<AtomicBool>,
) {
    let waited = tokio::task::spawn_blocking(move || {
        turn.wait();
        turn
    });
    let Ok(_turn) = waited.await else { return };
    if revoked.load(Ordering::Relaxed) {
        return;
    }
    let focus = tokio::task::spawn_blocking(move || {
        let _desktop = follow_desktop
            .then(crate::desktop::attach_input_desktop)
            .flatten();
        crate::window::focus(id)
    });
    match tokio::time::timeout(FOCUS_PATIENCE, focus).await {
        Ok(Ok(Ok(()))) => {}
        Ok(Ok(Err(err))) => tracing::info!(window = id, %err, "focus failed"),
        Ok(Err(err)) => tracing::warn!(window = id, %err, "focus failed"),
        Err(_) => tracing::warn!(
            window = id,
            "the window does not come to the front; going on"
        ),
    }
}

/// Input arrives on its own stream. Each stream gets a task that injects every event into the
/// interactive desktop. Injection runs on a dedicated blocking thread so a slow
/// FFI call never stalls the async runtime, and so every event for a stream keeps the same
/// desktop attachment.
async fn accept_input_streams(
    connection: Connection,
    session_id: SessionId,
    follow_desktop: bool,
    revoked: Arc<AtomicBool>,
) {
    loop {
        match peet_transport::accept_uni(&connection).await {
            Ok((StreamKind::Input, recv)) => {
                tokio::spawn(inject_input_stream(
                    recv,
                    session_id,
                    follow_desktop,
                    revoked.clone(),
                ));
            }
            Ok((kind, _)) => tracing::debug!(session = session_id.0, ?kind, "unexpected stream"),
            Err(TransportError::Connection(_)) => break,
            Err(err) => {
                tracing::debug!(session = session_id.0, %err, "accept failed");
                break;
            }
        }
    }
}

/// Reads input events off one stream and feeds them to a blocking injector thread. A session
/// that just ends still has its input typed out; one that is `revoked` does not.
async fn inject_input_stream(
    mut recv: FramedRecv,
    session_id: SessionId,
    follow_desktop: bool,
    revoked: Arc<AtomicBool>,
) {
    // A bounded channel bridges async reads to the synchronous injector thread. Input is tiny,
    // so a shallow queue keeps latency low while absorbing short stalls. Each event joins the
    // queue for the desktop (see [`crate::turns`]) as it arrives.
    let (tx, mut rx) = mpsc::channel::<(InputEvent, Option<Turn<'static>>)>(256);
    let worker = std::thread::spawn(move || {
        // On Windows, SendInput targets this thread's desktop, so follow the input desktop when running as
        // the service worker. The guard is held for the thread's lifetime.
        let _desktop = follow_desktop
            .then(crate::desktop::attach_input_desktop)
            .flatten();
        let mut injector = peet_input::Injector::until(revoked);
        let mut pointer = Pointer::default();
        let mut count: u64 = 0;
        let mut failed: u64 = 0;
        while let Some((event, turn)) = rx.blocking_recv() {
            if let Some(turn) = &turn {
                turn.wait();
            }
            if let Err(err) = pointer.inject(event, |event| injector.inject(event)) {
                // Say so once per stream: a host that sees but cannot control is otherwise silent.
                if failed == 0 {
                    tracing::warn!(session = session_id.0, %err, "input injection failed");
                }
                failed += 1;
            }
            count += 1;
        }
        if failed > 0 {
            tracing::warn!(
                session = session_id.0,
                failed,
                count,
                "input events not injected"
            );
        }
        count
    });
    while let Ok(Some(event)) = recv.recv::<InputEvent>().await {
        let turn = (!matches!(event, InputEvent::MouseMove { .. })).then(|| INPUT.take());
        if tx.send((event, turn)).await.is_err() {
            break;
        }
    }
    drop(tx);
    let count = tokio::task::spawn_blocking(move || worker.join().unwrap_or(0))
        .await
        .unwrap_or(0);
    tracing::debug!(session = session_id.0, count, "input stream ended");
}

#[cfg(windows)]
pub fn parse_backend(name: &str) -> peet_capture::windows::Backend {
    use peet_capture::windows::Backend;
    match name {
        "dxgi" => Backend::Dxgi,
        "gdi" => Backend::Gdi,
        "wgc" => Backend::Wgc,
        _ => Backend::Auto,
    }
}

/// Who a connection came from, for the tray's notices: the tailnet address, or the device key's
/// fingerprint off the tailnet.
fn peer_label(connection: &Connection) -> String {
    match connection {
        Connection::Quinn(c) => c.remote_address().ip().to_string(),
        Connection::Iroh(_) => connection.peer_key().map_or_else(
            || "unknown device".into(),
            |k| format!("device {}", k.fingerprint()),
        ),
    }
}
