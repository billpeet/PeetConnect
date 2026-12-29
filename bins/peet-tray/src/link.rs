//! The tray's connection to the host's control pipe, on its own thread.
//!
//! Keeps trying to connect while no host is running; while connected, mirrors the host's
//! status into [`Shared`], queues notices, forwards requests, and pokes the UI window after
//! every change.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use peet_control::{HostMessage, HostStatus, Notice, Request};
use tokio::io::BufReader;
use tokio::sync::mpsc;

/// State the link thread writes and the UI thread reads.
#[derive(Debug, Default)]
pub struct Shared {
    /// `None` while no host is reachable.
    pub status: Option<HostStatus>,
    /// Notices not yet shown.
    pub notices: Vec<Notice>,
    /// Access requests and their ends, not yet handled by the UI thread.
    pub access: Vec<Notice>,
    /// The updater's state (written by the updater thread).
    #[cfg(windows)]
    pub update: peet_update::Status,
    /// Updater notifications not yet shown: title and text.
    #[cfg(windows)]
    pub update_notices: Vec<(String, String)>,
    /// Set by the updater when the tray should quit for an install.
    #[cfg(windows)]
    pub quit: bool,
}

/// Starts the link thread. `wake` is called (from that thread) after every change.
pub fn spawn(
    shared: Arc<Mutex<Shared>>,
    wake: impl Fn() + Send + 'static,
) -> std::io::Result<mpsc::UnboundedSender<Request>> {
    let (tx, rx) = mpsc::unbounded_channel();
    std::thread::Builder::new()
        .name("control-link".into())
        .spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("tokio runtime");
            runtime.block_on(run(&shared, &wake, rx));
        })?;
    Ok(tx)
}

async fn run(
    shared: &Mutex<Shared>,
    wake: &impl Fn(),
    mut requests: mpsc::UnboundedReceiver<Request>,
) {
    loop {
        if let Ok(pipe) = peet_control::connect().await {
            session(pipe, shared, wake, &mut requests).await;
        }
        if shared
            .lock()
            .expect("shared poisoned")
            .status
            .take()
            .is_some()
        {
            wake();
        }
        // Requests made while no host was listening are meaningless to the next one.
        while requests.try_recv().is_ok() {}
        tokio::time::sleep(Duration::from_millis(700)).await;
    }
}

async fn session(
    pipe: peet_control::ClientStream,
    shared: &Mutex<Shared>,
    wake: &impl Fn(),
    requests: &mut mpsc::UnboundedReceiver<Request>,
) {
    let (reader, mut writer) = tokio::io::split(pipe);
    let mut reader = BufReader::new(reader);
    // Whether we told the host we take access requests.
    let mut answering = false;
    loop {
        tokio::select! {
            message = peet_control::read_message::<_, HostMessage>(&mut reader) => {
                let Ok(Some(message)) = message else { return };
                // The tray can ask the person at the screen, so it takes access requests, but
                // only from a host that offers the prompt: a host from before 0.5 never does,
                // and drops a client that sends a request it does not know.
                if let HostMessage::Status(status) = &message {
                    if status.accept_prompt && !answering {
                        answering = true;
                        if peet_control::write_message(&mut writer, &Request::AnswerAccessRequests).await.is_err() {
                            return;
                        }
                    }
                }
                {
                    let mut shared = shared.lock().expect("shared poisoned");
                    match message {
                        HostMessage::Status(status) => shared.status = Some(status),
                        HostMessage::Notice(
                            notice @ (Notice::AccessRequest { .. } | Notice::AccessRequestEnded { .. }),
                        ) => shared.access.push(notice),
                        HostMessage::Notice(notice) => shared.notices.push(notice),
                    }
                }
                wake();
            }
            request = requests.recv() => {
                let Some(request) = request else { return };
                if peet_control::write_message(&mut writer, &request).await.is_err() {
                    return;
                }
            }
        }
    }
}
