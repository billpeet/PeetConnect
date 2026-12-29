//! The tray on Linux: a `StatusNotifierItem` with a menu, and desktop notifications, one of
//! which asks whether to let a new device in.
//!
//! One loop owns everything and handles one [`Event`] at a time. The control link, the menu
//! and the notifications only send it events, so nothing here is shared with them but
//! [`Shared`].

mod icon;
mod notify;

use std::collections::HashMap;
use std::fs::File;
use std::os::unix::process::CommandExt as _;
use std::process::{Child, Command};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result};
use ksni::TrayMethods as _;
use peet_control::{AccessAnswer, HostStatus, Notice, Request};
use peet_update::Channel;
use tokio::sync::mpsc::{self, UnboundedSender};

use crate::link::{self, Shared};
use crate::update::{self, Updates};
use crate::{host, text};
use icon::{Icon, Question};
use notify::Notifier;

/// How long to wait for an existing host (its service may be starting) before starting one.
const AUTOSTART_GRACE: Duration = Duration::from_millis(1500);

/// Something for the loop to do.
#[derive(Debug)]
enum Event {
    /// The control link changed [`Shared`].
    Update,
    Menu(Action),
    /// An access notification was answered.
    Answered(u64, AccessAnswer),
}

/// A menu choice.
#[derive(Debug, Clone)]
enum Action {
    /// Open the viewer, with the activation token of the click that asked for it.
    OpenViewer(Option<String>),
    Request(Request),
    StartHost,
    StopHost,
    RestartHost,
    OpenConfig,
    OpenLog,
    CopyId,
    ToggleAutostart,
    CheckForUpdates,
    InstallUpdate,
    ToggleAutomaticUpdates,
    SetChannel(Channel),
    Quit,
}

pub fn run(start_host: bool) -> Result<()> {
    let Some(_lock) = single_instance()? else {
        return Ok(());
    };
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()?
        .block_on(main_loop(start_host))
}

/// The lock that keeps this to one tray per user, or per control socket when
/// `PEETCONNECT_CONTROL_PIPE` points a development tray at its own host. `None` when another
/// tray holds it.
fn single_instance() -> Result<Option<File>> {
    let path = std::path::PathBuf::from(peet_control::pipe_name()).with_extension("tray.lock");
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    }
    let file = File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&path)
        .with_context(|| format!("opening {}", path.display()))?;
    match file.try_lock() {
        Ok(()) => Ok(Some(file)),
        Err(std::fs::TryLockError::WouldBlock) => Ok(None),
        Err(std::fs::TryLockError::Error(err)) => Err(err).context("locking the tray's lock file"),
    }
}

struct App {
    shared: Arc<Mutex<Shared>>,
    requests: UnboundedSender<Request>,
    icon: ksni::Handle<Icon>,
    notifier: Notifier,
    /// A host this tray started; stopped when the tray quits.
    child: Option<Child>,
    /// This tray is to have a host, whether or not that still runs.
    hosting: bool,
    /// systemd runs the host.
    service: bool,
    /// Devices waiting for an answer, by request.
    questions: HashMap<u64, Question>,
    /// For a copy that updates itself.
    updates: Option<Updates>,
}

async fn main_loop(start_host: bool) -> Result<()> {
    let (events, mut incoming) = mpsc::unbounded_channel();
    let shared = Arc::new(Mutex::new(Shared::default()));
    let wake = {
        let events = events.clone();
        move || {
            let _ = events.send(Event::Update);
        }
    };
    let updates = update::spawn(&shared, wake.clone());
    let requests = link::spawn(shared.clone(), wake).context("starting the control link")?;
    let icon = Icon::new(events.clone())?
        // At sign-in the panel may start after us; the icon appears when it does.
        .assume_sni_available(true)
        .spawn()
        .await
        .context("adding the tray icon")?;
    let notifier = Notifier::connect(events.clone()).await?;
    let mut app = App {
        shared,
        requests,
        icon,
        notifier,
        child: None,
        hosting: false,
        service: tokio::task::block_in_place(host::service_installed),
        questions: HashMap::new(),
        updates,
    };
    app.update().await;

    let mut terminate = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    let grace = tokio::time::sleep(AUTOSTART_GRACE);
    tokio::pin!(grace);
    let mut starting = start_host;
    let mut replaced = false;
    // The menu says how long each viewer has been connected.
    let mut minute = tokio::time::interval(Duration::from_mins(1));
    loop {
        tokio::select! {
            event = incoming.recv() => match event {
                None | Some(Event::Menu(Action::Quit)) => break,
                Some(Event::Update) => {
                    app.update().await;
                    replaced = app.shared.lock().expect("shared poisoned").replaced;
                    if replaced {
                        break;
                    }
                }
                Some(Event::Menu(action)) => app.act(action).await,
                Some(Event::Answered(id, answer)) => {
                    app.request(Request::AnswerAccess { id, answer });
                }
            },
            () = &mut grace, if starting => {
                starting = false;
                // An installed service that is not running was stopped by someone.
                if app.status().is_none() && !app.service {
                    app.start_host().await;
                }
            }
            _ = minute.tick() => app.refresh().await,
            _ = terminate.recv() => break,
            _ = tokio::signal::ctrl_c() => break,
        }
    }
    // One that does not start is a reason to go back, and the version before then needs its host.
    let had_host = app.hosting;
    if app.child_running() {
        app.stop_host();
    }
    app.icon.shutdown().await;
    if replaced {
        return Err(start_over(had_host || starting));
    }
    Ok(())
}

/// Becomes the tray of the version that is installed now. Returns only if that fails.
fn start_over(start_host: bool) -> anyhow::Error {
    let Some(installation) = peet_update::installation() else {
        return anyhow::anyhow!("not installed any more");
    };
    let mut command = Command::new(peet_update::program(&installation, "peet-tray"));
    if !start_host {
        command.arg("--no-host");
    }
    anyhow::Error::from(command.exec()).context("starting the new tray")
}

impl App {
    fn status(&self) -> Option<HostStatus> {
        self.shared.lock().expect("shared poisoned").status.clone()
    }

    fn request(&self, request: Request) {
        let _ = self.requests.send(request);
    }

    fn child_running(&mut self) -> bool {
        match &mut self.child {
            Some(child) => matches!(child.try_wait(), Ok(None)),
            None => false,
        }
    }

    /// Takes in what the control link brought.
    async fn update(&mut self) {
        let (access, notices, update_notices, running) = {
            let mut shared = self.shared.lock().expect("shared poisoned");
            (
                std::mem::take(&mut shared.access),
                std::mem::take(&mut shared.notices),
                std::mem::take(&mut shared.update_notices),
                shared.status.is_some(),
            )
        };
        for notice in access {
            self.access(notice).await;
        }
        if !running {
            // The host that asked is gone.
            for (id, _) in std::mem::take(&mut self.questions) {
                self.notifier.withdraw(id).await;
            }
        }
        if let Some((title, body)) = text::notice_text(&notices) {
            self.notifier.say(&title, &body).await;
        }
        for (title, body) in update_notices {
            self.notifier.say(&title, &body).await;
        }
        self.refresh().await;
    }

    /// Asks about a device that wants in, or stops asking.
    async fn access(&mut self, notice: Notice) {
        match notice {
            // The host repeats a pending request to a new client.
            Notice::AccessRequest { id, .. } if self.questions.contains_key(&id) => {}
            Notice::AccessRequest {
                id,
                name,
                fingerprint,
                path,
                timeout_secs,
                ..
            } => {
                let (title, body) = text::access_question(&name, &fingerprint, &path);
                let body = format!("{body}\n\nTurned away automatically after {timeout_secs} s.");
                self.questions.insert(id, Question { name, fingerprint });
                self.notifier.ask(id, &title, &body).await;
            }
            Notice::AccessRequestEnded { id } => {
                self.questions.remove(&id);
                self.notifier.withdraw(id).await;
            }
            _ => {}
        }
    }

    /// Shows the current state in the icon, its tooltip and its menu.
    async fn refresh(&mut self) {
        let status = self.status();
        let owns_host = self.child_running();
        let (service, autostart) = (self.service, host::autostart_enabled());
        let mut questions: Vec<_> = self
            .questions
            .iter()
            .map(|(id, question)| (*id, question.clone()))
            .collect();
        questions.sort_by_key(|(id, _)| *id);
        let updates = self.updates.as_ref().map(|u| (u.status(), u.settings()));
        self.icon
            .update(|icon| {
                icon.status = status;
                icon.owns_host = owns_host;
                icon.service = service;
                icon.autostart = autostart;
                icon.questions = questions;
                icon.updates = updates;
            })
            .await;
    }

    async fn act(&mut self, action: Action) {
        let (what, result) = match action {
            Action::OpenViewer(token) => ("Could not open the viewer", open_viewer(token)),
            Action::Request(request) => {
                self.request(request);
                return;
            }
            Action::StartHost => {
                self.start_host().await;
                return;
            }
            Action::StopHost => {
                self.stop_host();
                return;
            }
            Action::RestartHost => {
                if !self.service {
                    self.stop_host();
                }
                self.start_host().await;
                return;
            }
            Action::OpenConfig => ("Could not open the configuration", self.open_config()),
            Action::OpenLog => ("Could not open the log", self.open_log()),
            Action::CopyId => ("Could not copy the host ID", self.copy_id().await),
            Action::ToggleAutostart => (
                "Could not change starting at sign-in",
                host::set_autostart(!host::autostart_enabled()),
            ),
            Action::CheckForUpdates => self.change_updates(Updates::check),
            Action::InstallUpdate => self.change_updates(Updates::install),
            Action::ToggleAutomaticUpdates => {
                self.change_updates(|u| u.set_automatic(!u.settings().automatic()))
            }
            Action::SetChannel(channel) => self.change_updates(|u| u.set_channel(channel)),
            Action::Quit => return,
        };
        if let Err(err) = result {
            self.notifier.say(what, &format!("{err:#}")).await;
        }
        self.refresh().await;
    }

    fn change_updates(
        &self,
        act: impl FnOnce(&Updates) -> Result<()>,
    ) -> (&'static str, Result<()>) {
        (
            "Could not change updates",
            self.updates.as_ref().map_or(Ok(()), act),
        )
    }

    /// Starts the host, or restarts it when systemd runs it.
    async fn start_host(&mut self) {
        self.service = tokio::task::block_in_place(host::service_installed);
        let result = if self.service {
            tokio::task::block_in_place(|| host::service("restart"))
        } else if self.child_running() {
            Ok(())
        } else {
            host::start().map(|child| {
                self.child = Some(child);
                self.hosting = true;
            })
        };
        if let Err(err) = result {
            self.notifier
                .say("Could not start the host", &format!("{err:#}"))
                .await;
        }
        self.refresh().await;
    }

    /// Asks the host to stop and, if it is ours, waits for it (killing it after a grace period
    /// so a wedged host cannot keep sharing the screen).
    fn stop_host(&mut self) {
        self.hosting = false;
        self.request(Request::Shutdown);
        if let Some(mut child) = self.child.take() {
            tokio::task::block_in_place(|| host::wait_or_kill(&mut child, Duration::from_secs(3)));
        }
    }

    fn open_config(&self) -> Result<()> {
        let path = self
            .status()
            .and_then(|s| s.config_path.map(Into::into))
            .or_else(host::default_config_path)
            .context("no configuration folder")?;
        host::ensure_config(&path)?;
        host::open(&path)
    }

    fn open_log(&self) -> Result<()> {
        let path = if self.service {
            tokio::task::block_in_place(host::service_log)?
        } else {
            host::log_path().context("no data folder")?
        };
        anyhow::ensure!(path.exists(), "{} does not exist yet", path.display());
        host::open(&path)
    }

    async fn copy_id(&self) -> Result<()> {
        let id = self
            .status()
            .and_then(|s| s.broker)
            .and_then(|b| b.host_id)
            .context("this host has no ID")?;
        self.notifier.copy(&id.to_string()).await
    }
}

/// Opens the viewer that is installed beside this program.
fn open_viewer(token: Option<String>) -> Result<()> {
    let viewer = std::env::current_exe()
        .context("locating this program")?
        .with_file_name("peet-viewer");
    let mut command = Command::new(viewer);
    if let Some(token) = token {
        command.env("XDG_ACTIVATION_TOKEN", token);
    }
    host::launch(&mut command)
}
