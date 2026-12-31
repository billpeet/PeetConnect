//! `peet-host`: serves this machine's screens to authorised tailnet viewers.
//!
//! Runs in the foreground (`--console`, also what the tray starts) or as a Windows service that
//! launches a per-session worker. Either way the serving process exposes the local control
//! pipe (`peet-control`) that `peet-tray` watches.
//!
//! On Linux it runs inside the desktop session, by hand or as a systemd user service
//! (`--install`), and needs KWin (Plasma) or Hyprland as the compositor.

// Some settings only matter to the Windows service, and on platforms other than Windows and
// Linux the binary is a stub.
#![cfg_attr(not(windows), allow(dead_code))]

use std::net::IpAddr;
use std::path::{Path, PathBuf};

use anyhow::Context;
use clap::Parser;

mod config;
mod paired;

#[derive(Debug, Parser)]
#[command(name = "peet-host", version, about = "PeetConnect host")]
#[allow(clippy::struct_excessive_bools)] // a CLI naturally has many on/off flags
pub struct Cli {
    /// Configuration file (default: %APPDATA%\PeetConnect\host.toml; for the Windows service,
    /// %ProgramData%\PeetConnect\host.toml; on Linux, ~/.config/PeetConnect/host.toml).
    #[arg(long)]
    config: Option<PathBuf>,
    /// Address to listen on. Default: all interfaces; non-tailnet peers are rejected anyway.
    #[arg(long)]
    bind: Option<IpAddr>,
    #[arg(long)]
    port: Option<u16>,
    /// Name shown to viewers. Default: this machine's hostname.
    #[arg(long)]
    name: Option<String>,
    /// Require this PIN in addition to tailnet identity.
    #[arg(long)]
    pin: Option<String>,
    /// Allow a tailnet user, e.g. alice@example.com. Repeatable.
    #[arg(long = "allow-user")]
    allow_user: Vec<String>,
    /// Allow nodes carrying this ACL tag, e.g. tag:admin. Repeatable.
    #[arg(long = "allow-tag")]
    allow_tag: Vec<String>,
    /// Allow a node by MagicDNS name or stable ID. Repeatable.
    #[arg(long = "allow-node")]
    allow_node: Vec<String>,
    /// Allow every node on the tailnet.
    #[arg(long)]
    allow_any_tailnet: bool,
    /// Allow loopback connections from this machine (development only).
    #[arg(long)]
    allow_local: bool,
    /// Allow a device by its key (64 hex digits, from `peet id`), over any path. Repeatable.
    #[arg(long = "allow-device")]
    allow_device: Vec<String>,
    /// Also take connections off the tailnet, through this broker: the host registers in
    /// its directory, gets an ID, and uses its relay.
    #[arg(long)]
    broker_url: Option<String>,
    /// Enrolment token for the broker's first registration of this host.
    #[arg(long)]
    broker_token: Option<String>,
    /// UDP port for connections off the tailnet (default 7736). Turns that listener on, for
    /// direct connections only unless a broker URL is set too.
    #[arg(long)]
    broker_port: Option<u16>,
    /// Capture rate cap.
    #[arg(long)]
    fps: Option<u32>,
    /// Bitrate cap in kbit/s; viewers may ask for less.
    #[arg(long)]
    bitrate_kbps: Option<u32>,
    /// Capture backend (Windows only): auto, dxgi, wgc or gdi.
    #[arg(long)]
    capture: Option<String>,
    /// Run in the foreground attached to this console.
    #[arg(long)]
    console: bool,
    /// Install the Windows service (requires an elevated prompt), or on Linux a systemd user
    /// service that starts with the desktop session. Settings given as flags are written to the
    /// configuration file (on Windows %ProgramData%\PeetConnect\host.toml) when it does not
    /// exist yet.
    #[arg(long)]
    install: bool,
    /// Remove that service (on Windows, requires an elevated prompt).
    #[arg(long)]
    uninstall: bool,
    /// Run as the Windows service. Only valid when launched by the Service Control Manager.
    #[arg(long)]
    service: bool,
    /// Internal: the per-session worker the service launches into the interactive desktop.
    #[arg(long, hide = true)]
    session_worker: bool,
    /// Set the password that lets a device pair off the tailnet, and exit. It is asked for
    /// (twice) at the console, or read from one line of standard input. Restart the host
    /// afterwards.
    #[arg(long, conflicts_with = "clear_password")]
    set_password: bool,
    /// Remove the password, and exit. Devices already paired stay paired.
    #[arg(long)]
    clear_password: bool,
    /// Set the broker this host registers with (and --broker-token, if given) in the
    /// configuration file, keeping the rest of it, and exit. Restart the host afterwards.
    #[arg(long, value_name = "URL", conflicts_with_all = ["set_password", "clear_password"])]
    set_broker: Option<String>,
    /// With --set-password, --clear-password or --set-broker: change the service's
    /// configuration in %ProgramData% (needs an elevated prompt) instead of this user's.
    #[arg(long)]
    for_service: bool,
}

impl Cli {
    /// Any `--broker-*` flag given.
    fn broker_flags(&self) -> bool {
        self.broker_url.is_some() || self.broker_token.is_some() || self.broker_port.is_some()
    }
}

fn main() -> anyhow::Result<()> {
    let cli = Cli::parse();
    if cli.set_password || cli.clear_password || cli.set_broker.is_some() {
        // Before the configuration is read: a broken password line is one reason to be here.
        let path = cli
            .config
            .clone()
            .or_else(|| config::default_path(cli.for_service))
            .context("no folder for the configuration file")?;
        if let Some(url) = &cli.set_broker {
            return broker_command(url, cli.broker_token.as_deref(), &path, cli.for_service);
        }
        return password_command(cli.set_password, &path, cli.for_service);
    }
    // The service and its worker have no console: they log to %ProgramData%\PeetConnect\logs.
    // On Linux it runs as the user, with the user's files.
    let machine = cfg!(windows) && (cli.service || cli.session_worker || cli.install);
    init_logging(&cli);
    let (file, path) = config::load(cli.config.as_deref(), machine)?;
    if let Some(path) = &path {
        tracing::info!(path = %path.display(), "loaded configuration");
    }
    let config = config::HostConfig::resolve(file, &cli)?;
    let config_path = path.or_else(|| config::default_path(machine));
    #[cfg(windows)]
    {
        if cli.install {
            return service::install(&cli);
        }
        if cli.uninstall {
            return service::uninstall();
        }
        if cli.service {
            return service::run_service(config.auto_update);
        }
        host::run(config, config_path, machine)
    }
    #[cfg(target_os = "linux")]
    {
        if cli.install {
            return linux::service::install(&cli);
        }
        if cli.uninstall {
            return linux::service::uninstall();
        }
        anyhow::ensure!(
            !cli.service && !cli.session_worker,
            "--service and --session-worker are for Windows; see --install"
        );
        let _updates = update::spawn(config.auto_update);
        linux::end(host::run(config, config_path, machine))
    }
    #[cfg(not(any(windows, target_os = "linux")))]
    {
        let _ = (config, config_path);
        anyhow::bail!("peet-host supports Windows and Linux only")
    }
}

/// `--set-password` and `--clear-password`.
fn password_command(set: bool, path: &Path, machine: bool) -> anyhow::Result<()> {
    let verifier = if set {
        let password = read_new_password()?;
        Some(peet_transport::password::Verifier::create(&password)?)
    } else {
        None
    };
    let had_broker = config::write_password(path, verifier.as_ref())?;
    #[cfg(windows)]
    if machine {
        machine::secure_config(path)?;
    }
    #[cfg(not(windows))]
    let _ = machine;
    if set {
        println!("Password set in {}.", path.display());
        if !had_broker {
            println!(
                "The file had no [broker] table, so one was added: the host now takes direct \
                 connections off the tailnet. Add a broker url to be reachable by ID."
            );
        }
    } else {
        println!("Password removed from {}.", path.display());
    }
    println!("Restart the host (or the PeetConnect service) for it to take effect.");
    Ok(())
}

/// `--set-broker`.
fn broker_command(
    url: &str,
    token: Option<&str>,
    path: &Path,
    machine: bool,
) -> anyhow::Result<()> {
    config::write_broker(path, url, token)?;
    #[cfg(windows)]
    if machine {
        machine::secure_config(path)?;
    }
    #[cfg(not(windows))]
    let _ = machine;
    println!("Broker set in {}.", path.display());
    println!("Restart the host (or the PeetConnect service) for it to take effect.");
    Ok(())
}

/// The new password: typed twice without echo at a console, or one line of piped input.
fn read_new_password() -> anyhow::Result<String> {
    use std::io::BufRead as _;
    let read_line = || -> anyhow::Result<String> {
        let mut line = String::new();
        std::io::stdin()
            .lock()
            .read_line(&mut line)
            .context("reading the password")?;
        Ok(line.trim_end_matches(['\r', '\n']).to_string())
    };
    let Some(_echo_off) = console::EchoOff::new() else {
        return read_line();
    };
    eprint!("New password: ");
    let first = read_line()?;
    eprint!("\nAgain: ");
    let second = read_line()?;
    eprintln!();
    anyhow::ensure!(first == second, "the two passwords differ");
    Ok(first)
}

#[cfg(windows)]
mod console {
    use windows::Win32::System::Console::{
        GetConsoleMode, GetStdHandle, SetConsoleMode, CONSOLE_MODE, ENABLE_ECHO_INPUT,
        STD_INPUT_HANDLE,
    };

    /// Turns off console echo until dropped. `None` when standard input is not a console.
    pub struct EchoOff(CONSOLE_MODE);

    impl EchoOff {
        pub fn new() -> Option<Self> {
            // SAFETY: querying and setting the mode of our own standard input handle.
            unsafe {
                let input = GetStdHandle(STD_INPUT_HANDLE).ok()?;
                let mut mode = CONSOLE_MODE::default();
                GetConsoleMode(input, &raw mut mode).ok()?;
                SetConsoleMode(input, mode & !ENABLE_ECHO_INPUT).ok()?;
                Some(Self(mode))
            }
        }
    }

    impl Drop for EchoOff {
        fn drop(&mut self) {
            // SAFETY: restoring the mode saved in `new`.
            unsafe {
                if let Ok(input) = GetStdHandle(STD_INPUT_HANDLE) {
                    let _ = SetConsoleMode(input, self.0);
                }
            }
        }
    }
}

#[cfg(target_os = "linux")]
mod console {
    use rustix::termios::{tcgetattr, tcsetattr, LocalModes, OptionalActions, Termios};

    /// Turns off terminal echo until dropped. `None` when standard input is not a terminal.
    pub struct EchoOff(Termios);

    impl EchoOff {
        pub fn new() -> Option<Self> {
            let input = std::io::stdin();
            let before = tcgetattr(&input).ok()?;
            let mut quiet = before.clone();
            quiet.local_modes.remove(LocalModes::ECHO);
            tcsetattr(&input, OptionalActions::Now, &quiet).ok()?;
            Some(Self(before))
        }
    }

    impl Drop for EchoOff {
        fn drop(&mut self) {
            let _ = tcsetattr(std::io::stdin(), OptionalActions::Now, &self.0);
        }
    }
}

#[cfg(not(any(windows, target_os = "linux")))]
mod console {
    /// No echo control here: input is read as a line.
    pub struct EchoOff;

    impl EchoOff {
        pub fn new() -> Option<Self> {
            None
        }
    }
}

fn init_logging(cli: &Cli) {
    let filter =
        tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into());
    #[cfg(windows)]
    {
        let log_name = if cli.service {
            Some("service.log")
        } else if cli.session_worker {
            Some("host.log")
        } else {
            None
        };
        if let Some(name) = log_name {
            // The service starts first, as SYSTEM: it repairs the folder before anything is
            // written there. A failure is logged once logging works rather than being fatal.
            let secured = if cli.service {
                machine::secure()
            } else {
                Ok(())
            };
            if let Ok(file) = machine::open_log(name) {
                tracing_subscriber::fmt()
                    .with_env_filter(filter)
                    .with_ansi(false)
                    .with_writer(std::sync::Mutex::new(file))
                    .init();
                if let Err(err) = secured {
                    tracing::warn!("{err:#}");
                }
                return;
            }
        }
    }
    #[cfg(not(windows))]
    let _ = cli;
    tracing_subscriber::fmt()
        .with_env_filter(filter)
        // Colour codes only where a person is looking, not in the journal or a file.
        .with_ansi(std::io::IsTerminal::is_terminal(&std::io::stderr()))
        .with_writer(std::io::stderr)
        .init();
}

#[cfg(any(windows, target_os = "linux"))]
mod auth;
#[cfg(any(windows, target_os = "linux"))]
mod broker;
#[cfg(any(windows, target_os = "linux"))]
mod control;
#[cfg(any(windows, target_os = "linux"))]
mod layout;
#[cfg(any(windows, target_os = "linux"))]
mod screenshot;
#[cfg(any(windows, target_os = "linux"))]
mod session;
#[cfg(any(windows, target_os = "linux"))]
mod stream;
#[cfg(any(windows, target_os = "linux"))]
mod turns;
#[cfg(any(windows, target_os = "linux"))]
mod update;

#[cfg(windows)]
mod clipboard;
#[cfg(windows)]
mod crop;
#[cfg(windows)]
mod desktop;
#[cfg(windows)]
mod display;
#[cfg(windows)]
mod machine;
#[cfg(windows)]
mod service;
#[cfg(windows)]
mod window;

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
use linux::{clipboard, desktop, display, window};

#[cfg(any(windows, target_os = "linux"))]
mod host {
    use std::path::PathBuf;
    use std::sync::atomic::AtomicU64;
    use std::sync::Arc;
    use std::time::Duration;

    use anyhow::{Context, Result};
    use peet_tailscale::LocalApi;
    use peet_transport::{BrokerEndpoint, Connection, DeviceKey};

    use crate::auth::Authoriser;
    use crate::broker;
    use crate::config::{BrokerSettings, HostConfig};
    use crate::control::ControlHub;
    use crate::paired::PairedStore;
    use crate::session::{self, HostState};

    pub fn run(config: HostConfig, config_path: Option<PathBuf>, machine: bool) -> Result<()> {
        #[cfg(windows)]
        {
            use windows::Win32::UI::HiDpi::{
                SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
            };
            // Monitor bounds must be physical pixels, not scaled by our own DPI virtualisation.
            // SAFETY: plain Win32 call with a constant argument.
            let _ = unsafe {
                SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2)
            };
        }
        // Say what is missing now rather than when the first viewer connects. Not fatal: the
        // compositor may still be starting, and each session connects to it afresh.
        #[cfg(target_os = "linux")]
        match peet_capture::linux::peet_wayland::Desktop::get() {
            Ok(desktop) => {
                if let Err(err) = desktop.ready().and_then(|()| desktop.keep_input_present()) {
                    tracing::error!("viewers cannot use this desktop: {err}");
                }
            }
            Err(err) => tracing::error!("viewers cannot use this desktop: {err}"),
        }
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()?;
        let key = load_host_key(machine);
        runtime.block_on(serve(config, config_path, key, machine))
    }

    /// Loads the host's device key, creating it on first start. The service's key is locked
    /// to SYSTEM and Administrators, and its public half is written beside it for users to
    /// read (`peet id`). If the key cannot be loaded the host still runs, with a temporary key
    /// and an error in the log: being reachable matters more than a stable identity.
    fn load_host_key(machine: bool) -> DeviceKey {
        let loaded = (|| -> Result<DeviceKey> {
            let path = peet_transport::identity::host_key_path(machine)
                .context("no folder for the host key")?;
            let (key, created) = DeviceKey::load_or_create(&path)?;
            #[cfg(windows)]
            if machine {
                crate::machine::secure_config(&path)?;
            }
            let public = peet_transport::identity::public_path(&path);
            if peet_transport::identity::read_public(&public).ok() != Some(key.public()) {
                peet_transport::identity::write_public(&public, key.public())?;
            }
            if created {
                tracing::info!(path = %path.display(), "created the host key");
            }
            Ok(key)
        })();
        match loaded {
            Ok(key) => {
                tracing::info!(key = %key.public(), "host key");
                key
            }
            Err(err) => {
                tracing::error!(err = %format!("{err:#}"), "no host key; using a temporary one, so viewers will see a new identity");
                DeviceKey::generate().expect("system random source")
            }
        }
    }

    async fn serve(
        config: HostConfig,
        config_path: Option<PathBuf>,
        key: DeviceKey,
        machine: bool,
    ) -> Result<()> {
        if !config.admits_anyone() {
            tracing::warn!(
                "no allow rules configured: every connection will be rejected. \
                 Use --allow-user you@example.com, --allow-tag, --allow-node or a config file."
            );
        }
        match LocalApi::new().status().await {
            Ok(status) if status.is_running() => {
                tracing::info!(
                    node = %status.self_node.dns_name_trimmed(),
                    ips = ?status.tailscale_ips,
                    "tailscale is up"
                );
            }
            Ok(status) => {
                tracing::warn!(state = %status.backend_state, "tailscale is not connected; only --allow-local connections can succeed");
            }
            Err(err) => {
                tracing::warn!(%err, "tailscaled not reachable; only --allow-local connections can succeed");
            }
        }

        let endpoint = peet_transport::server_endpoint(config.bind, &key)
            .with_context(|| format!("listening on {}", config.bind))?;
        tracing::info!(
            addr = %endpoint.local_addr()?, name = %config.name, fps = config.fps,
            max_kbps = config.max_bitrate_kbps, capture = %config.capture,
            pin = config.pin.is_some(), allow = ?config.allow, "peet-host listening"
        );

        // Off the tailnet. A failure here leaves the Tailscale path working.
        let off_tailnet = match &config.broker {
            Some(settings) => Some(OffTailnet::start(settings, &key, &config.name).await),
            None => None,
        };
        let broker = off_tailnet.as_ref().and_then(|o| o.endpoint.clone());

        let listen = endpoint.local_addr()?.to_string();
        let paired_path = config_path
            .as_ref()
            .map(|p| p.with_file_name("paired.toml"));
        #[cfg(windows)]
        let paired_path = if machine {
            Some(crate::machine::paired_path())
        } else {
            paired_path
        };
        let paired = PairedStore::load(paired_path, machine);
        let state = Arc::new(HostState {
            host_key: key.public(),
            auth: Authoriser::new(config.allow.clone(), config.allow_devices.clone(), paired),
            hub: ControlHub::new(config_path, off_tailnet.as_ref().map(|o| o.status.clone())),
            config,
            next_session: AtomicU64::new(0),
        });
        tokio::spawn(crate::control::serve(state.clone(), listen));
        let (stop_mapping, mapping) = match off_tailnet {
            Some(o) => o.spawn(&state),
            None => (None, None),
        };

        loop {
            tokio::select! {
                incoming = endpoint.accept() => {
                    let Some(incoming) = incoming else { break };
                    let remote = incoming.remote_address();
                    let state = state.clone();
                    tokio::spawn(async move {
                        match incoming.await {
                            Ok(connection) => session::run(state, Connection::Quinn(connection)).await,
                            Err(err) => tracing::debug!(%remote, %err, "connection failed before handshake"),
                        }
                    });
                }
                () = stop_signal() => {
                    tracing::info!("shutting down");
                    break;
                }
                () = state.hub.shutdown.notified() => {
                    tracing::info!("shutting down at the control client's request");
                    break;
                }
            }
        }
        endpoint.close(0u32.into(), b"host shutting down");
        // Take the router mapping down before the socket goes.
        if let (Some(stop), Some(mapping)) = (stop_mapping, mapping) {
            let _ = stop.send(true);
            let _ = tokio::time::timeout(Duration::from_secs(4), mapping).await;
        }
        if let Some(broker) = &broker {
            broker.close().await;
        }
        endpoint.wait_idle().await;
        Ok(())
    }

    /// Ctrl+C, or a request to terminate (how systemd stops a service).
    async fn stop_signal() {
        #[cfg(unix)]
        {
            use tokio::signal::unix::{signal, SignalKind};
            if let Ok(mut terminate) = signal(SignalKind::terminate()) {
                tokio::select! {
                    _ = terminate.recv() => {}
                    _ = tokio::signal::ctrl_c() => {}
                }
                return;
            }
        }
        let _ = tokio::signal::ctrl_c().await;
    }

    /// The iroh endpoint and the broker registration, from startup until the tasks that keep
    /// them going are spawned.
    struct OffTailnet {
        endpoint: Option<Arc<BrokerEndpoint>>,
        enrolment: Option<broker::Enrolment>,
        first: Option<broker::Outcome>,
        status: peet_control::BrokerStatus,
        upnp: bool,
    }

    impl OffTailnet {
        async fn start(settings: &BrokerSettings, key: &DeviceKey, name: &str) -> Self {
            let enrolment = broker::Enrolment::new(settings, key, name);
            // Register before binding: the relay admits registered keys only.
            let first = match &enrolment {
                Some(e) => Some(broker::first_registration(e).await),
                None => None,
            };
            let endpoint = match BrokerEndpoint::bind(key, &settings.endpoint, true).await {
                Ok(endpoint) => {
                    tracing::info!(
                        addrs = ?endpoint.local_addrs(),
                        relay = %endpoint.relay().map_or_else(|| "none".to_string(), ToString::to_string),
                        "listening off the tailnet"
                    );
                    Ok(Arc::new(endpoint))
                }
                Err(err) => {
                    tracing::error!(%err, port = settings.endpoint.port, "could not listen off the tailnet; Tailscale connections still work");
                    Err(err.to_string())
                }
            };
            let status = broker::initial_status(
                settings,
                endpoint.as_ref().map(AsRef::as_ref).map_err(Clone::clone),
                first.as_ref(),
            );
            Self {
                endpoint: endpoint.ok(),
                enrolment,
                first,
                status,
                upnp: settings.upnp,
            }
        }

        /// Starts accepting, registration, the relay watch and the port mapping. Returns
        /// the mapping's stop switch and task, for an orderly shutdown.
        fn spawn(
            self,
            state: &Arc<HostState>,
        ) -> (
            Option<tokio::sync::watch::Sender<bool>>,
            Option<tokio::task::JoinHandle<()>>,
        ) {
            if let (Some(enrolment), Some(first)) = (self.enrolment, self.first) {
                tokio::spawn(broker::keep_registered(
                    state.clone(),
                    enrolment,
                    self.endpoint.clone(),
                    first,
                ));
            }
            let Some(endpoint) = self.endpoint else {
                return (None, None);
            };
            tokio::spawn(accept_broker(state.clone(), endpoint.clone()));
            tokio::spawn(broker::watch_relay(state.clone(), endpoint.clone()));
            if !self.upnp {
                return (None, None);
            }
            let (stop, stopped) = tokio::sync::watch::channel(false);
            let task = tokio::spawn(broker::map_port(state.clone(), endpoint, stopped));
            (Some(stop), Some(task))
        }
    }

    /// Hands connections from the iroh endpoint to the same session code as Tailscale's.
    async fn accept_broker(state: Arc<HostState>, endpoint: Arc<BrokerEndpoint>) {
        while let Some(incoming) = endpoint.accept().await {
            let remote = incoming.remote();
            let state = state.clone();
            tokio::spawn(async move {
                match incoming.accept().await {
                    Ok(connection) => session::run(state, connection).await,
                    Err(err) => {
                        tracing::debug!(%remote, %err, "connection failed before handshake");
                    }
                }
            });
        }
    }
}
