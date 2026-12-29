//! The host's half of the local control API (`peet-control`): a registry of live sessions,
//! the paused flag, change notifications, the accept prompt's requests, and the named-pipe
//! server the tray talks to.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use peet_control::{
    AccessAnswer, BrokerStatus, HostId, HostMessage, HostMode, HostStatus, Notice, Request,
    SessionInfo,
};
use tokio::io::BufReader;
use tokio::sync::{broadcast, oneshot, Notify};

use crate::session::HostState;

/// Something a control client should hear about.
#[derive(Debug, Clone)]
enum Change {
    /// Status changed; send a fresh snapshot.
    Status,
    /// Tell the person, then send a fresh snapshot.
    Notice(Notice),
    /// For clients that answer access requests only.
    Access(Notice),
}

/// How long the accept prompt waits for an answer.
pub const ACCESS_TIMEOUT_SECS: u32 = 60;

/// The result of [`ControlHub::ask`].
#[derive(Debug)]
pub enum Ask {
    /// The question is out; the answer arrives here (or the sender is dropped).
    Asked(u64, oneshot::Receiver<AccessAnswer>),
    /// Another device is already waiting at the prompt.
    Busy,
    /// No client can show the prompt.
    NoOne,
}

#[derive(Debug)]
struct Pending {
    id: u64,
    notice: Notice,
    answer: oneshot::Sender<AccessAnswer>,
}

/// Live state shared by sessions and control clients.
#[derive(Debug)]
pub struct ControlHub {
    config_path: Option<PathBuf>,
    paused: AtomicBool,
    sessions: Mutex<BTreeMap<u64, Live>>,
    /// `None` without a `[broker]` table.
    broker: Mutex<Option<BrokerStatus>>,
    changes: broadcast::Sender<Change>,
    /// Signalled when a control client asks the (console) host to stop.
    pub shutdown: Notify,
    /// Connected clients that can answer access requests.
    answering: AtomicUsize,
    /// The one access request out at a time.
    pending: Mutex<Option<Pending>>,
    next_request: AtomicU64,
}

#[derive(Debug)]
struct Live {
    info: SessionInfo,
    kick: Arc<Kick>,
}

impl ControlHub {
    pub fn new(config_path: Option<PathBuf>, broker: Option<BrokerStatus>) -> Self {
        Self {
            config_path,
            paused: AtomicBool::new(false),
            sessions: Mutex::default(),
            broker: Mutex::new(broker),
            changes: broadcast::channel(64).0,
            shutdown: Notify::new(),
            answering: AtomicUsize::new(0),
            pending: Mutex::default(),
            next_request: AtomicU64::new(0),
        }
    }

    /// Tells control clients the status changed (paired devices, say).
    pub fn status_changed(&self) {
        let _ = self.changes.send(Change::Status);
    }

    /// The host's broker ID, once registered.
    pub fn host_id(&self) -> Option<HostId> {
        self.broker
            .lock()
            .expect("broker poisoned")
            .as_ref()
            .and_then(|b| b.host_id)
    }

    /// Whether a connected client can show the accept prompt.
    pub fn can_ask(&self) -> bool {
        self.answering.load(Ordering::Relaxed) > 0
    }

    /// Asks the person at the host whether `name` (device `key`) may connect.
    pub fn ask(&self, name: &str, key: &peet_transport::PublicKey, path: &str) -> Ask {
        if !self.can_ask() {
            return Ask::NoOne;
        }
        let mut pending = self.pending.lock().expect("pending poisoned");
        if pending.as_ref().is_some_and(|p| !p.answer.is_closed()) {
            return Ask::Busy;
        }
        let id = self.next_request.fetch_add(1, Ordering::Relaxed) + 1;
        let notice = Notice::AccessRequest {
            id,
            name: name.to_string(),
            key: key.to_string(),
            fingerprint: key.fingerprint(),
            path: path.to_string(),
            timeout_secs: ACCESS_TIMEOUT_SECS,
        };
        let (tx, rx) = oneshot::channel();
        *pending = Some(Pending {
            id,
            notice: notice.clone(),
            answer: tx,
        });
        drop(pending);
        let _ = self.changes.send(Change::Access(notice));
        Ask::Asked(id, rx)
    }

    /// Withdraws request `id` (timed out, or the viewer left) and closes its prompts.
    pub fn end_request(&self, id: u64) {
        let mut pending = self.pending.lock().expect("pending poisoned");
        if pending.as_ref().is_some_and(|p| p.id == id) {
            *pending = None;
        }
        drop(pending);
        let _ = self
            .changes
            .send(Change::Access(Notice::AccessRequestEnded { id }));
    }

    fn answer(&self, id: u64, answer: AccessAnswer) {
        let taken = {
            let mut pending = self.pending.lock().expect("pending poisoned");
            if pending.as_ref().is_some_and(|p| p.id == id) {
                pending.take()
            } else {
                None
            }
        };
        if let Some(p) = taken {
            tracing::info!(request = id, ?answer, "access request answered");
            let _ = p.answer.send(answer);
        }
        // Close the prompt on every other client too.
        let _ = self
            .changes
            .send(Change::Access(Notice::AccessRequestEnded { id }));
    }

    /// The request a newly answering client should see.
    fn pending_notice(&self) -> Option<Notice> {
        self.pending
            .lock()
            .expect("pending poisoned")
            .as_ref()
            .filter(|p| !p.answer.is_closed())
            .map(|p| p.notice.clone())
    }

    /// Ends the sessions of device `key` (64 hex digits).
    fn kick_device(&self, key: &str) {
        let sessions = self.sessions.lock().expect("sessions poisoned");
        for live in sessions.values() {
            if live
                .info
                .device_key
                .as_deref()
                .is_some_and(|k| k.eq_ignore_ascii_case(key))
            {
                tracing::info!(
                    session = live.info.id,
                    "ending the session of an unpaired device"
                );
                live.kick.now();
            }
        }
    }

    pub fn paused(&self) -> bool {
        self.paused.load(Ordering::Relaxed)
    }

    /// Records a new session and announces it. The returned [`Kick`] fires when someone
    /// at the host asks for the session to end.
    pub fn register(&self, info: SessionInfo) -> Arc<Kick> {
        let kick = Arc::new(Kick::default());
        self.sessions.lock().expect("sessions poisoned").insert(
            info.id,
            Live {
                info: info.clone(),
                kick: kick.clone(),
            },
        );
        let _ = self
            .changes
            .send(Change::Notice(Notice::Connected { session: info }));
        kick
    }

    pub fn unregister(&self, id: u64, reason: String) {
        let removed = self.sessions.lock().expect("sessions poisoned").remove(&id);
        if let Some(live) = removed {
            let _ = self.changes.send(Change::Notice(Notice::Disconnected {
                session: live.info,
                reason,
            }));
        }
    }

    pub fn rejected(&self, who: String, reason: &str) {
        let _ = self.changes.send(Change::Notice(Notice::Rejected {
            who,
            reason: reason.to_string(),
        }));
    }

    fn set_paused(&self, paused: bool) {
        if self.paused.swap(paused, Ordering::Relaxed) != paused {
            tracing::info!(
                paused,
                "new connections {}",
                if paused { "paused" } else { "resumed" }
            );
            let _ = self.changes.send(Change::Status);
        }
    }

    /// Changes the broker status and, if that changed anything, tells control clients.
    /// Returns whether it did. Does nothing without a broker.
    pub fn update_broker(&self, f: impl FnOnce(&mut BrokerStatus)) -> bool {
        let changed = {
            let mut broker = self.broker.lock().expect("broker poisoned");
            let Some(status) = broker.as_mut() else {
                return false;
            };
            let before = status.clone();
            f(status);
            *status != before
        };
        if changed {
            let _ = self.changes.send(Change::Status);
        }
        changed
    }

    fn kick(&self, id: u64) {
        let sessions = self.sessions.lock().expect("sessions poisoned");
        if let Some(live) = sessions.get(&id) {
            tracing::info!(session = id, who = %live.info.describe(), "disconnect requested at the host");
            live.kick.now();
        }
    }
}

/// Ends a session from the host's side.
#[derive(Debug, Default)]
pub struct Kick {
    notify: Notify,
    /// Set before the session hears of it, so that input still queued stops at once.
    pub revoked: Arc<AtomicBool>,
}

impl Kick {
    pub fn now(&self) {
        self.revoked.store(true, Ordering::Relaxed);
        self.notify.notify_one();
    }

    pub async fn requested(&self) {
        self.notify.notified().await;
    }
}

pub fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

fn status(state: &HostState, listen: &str) -> HostStatus {
    let hub = &state.hub;
    HostStatus {
        name: state.config.name.clone(),
        version: env!("CARGO_PKG_VERSION").to_string(),
        pid: std::process::id(),
        mode: if state.config.follow_desktop {
            HostMode::ServiceWorker
        } else {
            HostMode::Console
        },
        listen: listen.to_string(),
        paused: hub.paused(),
        admits_anyone: state.config.admits_anyone(),
        pin_required: state.config.pin.is_some(),
        config_path: hub.config_path.as_ref().map(|p| p.display().to_string()),
        #[cfg(windows)]
        log_path: state.config.follow_desktop.then(|| {
            crate::machine::log_dir()
                .join("host.log")
                .display()
                .to_string()
        }),
        #[cfg(not(windows))]
        log_path: None,
        host_key: Some(state.host_key.to_string()),
        broker: hub.broker.lock().expect("broker poisoned").clone(),
        paired: state.auth.paired.list(),
        password_set: state
            .config
            .broker
            .as_ref()
            .is_some_and(|b| b.password.is_some()),
        accept_prompt: state
            .config
            .broker
            .as_ref()
            .is_some_and(|b| b.accept_prompt),
        sessions: hub
            .sessions
            .lock()
            .expect("sessions poisoned")
            .values()
            .map(|l| l.info.clone())
            .collect(),
    }
}

/// Serves the control pipe until the process exits. A failure to bind (another host already
/// owns the pipe) is logged and leaves the host running without a control API.
pub async fn serve(state: Arc<HostState>, listen: String) {
    let mut listener = match peet_control::ControlListener::bind() {
        Ok(listener) => listener,
        Err(err) => {
            tracing::warn!(%err, pipe = peet_control::pipe_name(), "control pipe unavailable; the tray cannot see this host");
            return;
        }
    };
    tracing::info!(pipe = peet_control::pipe_name(), "control pipe ready");
    loop {
        match listener.accept().await {
            Ok(pipe) => {
                tokio::spawn(client(state.clone(), listen.clone(), pipe));
            }
            Err(err) => {
                tracing::warn!(%err, "control pipe accept failed");
                tokio::time::sleep(std::time::Duration::from_secs(1)).await;
            }
        }
    }
}

async fn client(state: Arc<HostState>, listen: String, pipe: peet_control::ServerStream) {
    tracing::debug!("control client connected");
    let (reader, mut writer) = tokio::io::split(pipe);
    let mut reader = BufReader::new(reader);
    let mut changes = state.hub.changes.subscribe();
    let send_status = |state: &HostState| HostMessage::Status(status(state, &listen));
    // Whether this client asked for access requests.
    let mut answers = false;

    if peet_control::write_message(&mut writer, &send_status(&state))
        .await
        .is_err()
    {
        return;
    }
    loop {
        tokio::select! {
            request = peet_control::read_message::<_, Request>(&mut reader) => {
                match request {
                    Ok(Some(Request::AnswerAccessRequests)) => {
                        if !answers {
                            answers = true;
                            state.hub.answering.fetch_add(1, Ordering::Relaxed);
                            if let Some(notice) = state.hub.pending_notice() {
                                if peet_control::write_message(&mut writer, &HostMessage::Notice(notice)).await.is_err() {
                                    break;
                                }
                            }
                        }
                    }
                    Ok(Some(request)) => handle(&state, &request),
                    Ok(None) => break,
                    Err(err) => {
                        tracing::debug!(%err, "bad control request");
                        break;
                    }
                }
            }
            change = changes.recv() => {
                let message = match change {
                    Ok(Change::Notice(notice)) => {
                        if peet_control::write_message(&mut writer, &HostMessage::Notice(notice)).await.is_err() {
                            break;
                        }
                        send_status(&state)
                    }
                    Ok(Change::Access(notice)) => {
                        if answers && peet_control::write_message(&mut writer, &HostMessage::Notice(notice)).await.is_err() {
                            break;
                        }
                        continue;
                    }
                    Ok(Change::Status) | Err(broadcast::error::RecvError::Lagged(_)) => send_status(&state),
                    Err(broadcast::error::RecvError::Closed) => break,
                };
                if peet_control::write_message(&mut writer, &message).await.is_err() {
                    break;
                }
            }
        }
    }
    if answers {
        state.hub.answering.fetch_sub(1, Ordering::Relaxed);
    }
    tracing::debug!("control client left");
}

fn handle(state: &HostState, request: &Request) {
    match request {
        Request::Disconnect { session } => state.hub.kick(*session),
        Request::SetPaused { paused } => state.hub.set_paused(*paused),
        Request::Shutdown => {
            if state.config.follow_desktop {
                tracing::warn!("ignoring shutdown request: the service owns this worker");
            } else {
                tracing::info!("shutdown requested over the control pipe");
                state.hub.shutdown.notify_one();
            }
        }
        // Handled in `client`, which tracks it per connection.
        Request::AnswerAccessRequests => {}
        Request::AnswerAccess { id, answer } => state.hub.answer(*id, *answer),
        Request::Unpair { key } => {
            if state.auth.paired.remove(key) {
                state.hub.kick_device(key);
                state.hub.status_changed();
            }
        }
    }
}
