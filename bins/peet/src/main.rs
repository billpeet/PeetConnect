//! `peet`: the PeetConnect command line.
//!
//! Tailscale discovery and identity, plus headless session commands built on `peet-core`:
//! list a host's monitors and windows, take screenshots, send input, and serve all of it to an
//! agent over MCP. Hosts are named by tailnet address, nine-digit broker ID or device key.

use std::net::IpAddr;
use std::path::PathBuf;
use std::sync::OnceLock;
use std::time::Duration;

use anyhow::{Context, Result};
use clap::{Parser, Subcommand, ValueEnum};
use peet_core::{ConnectOptions, Session};
use peet_proto::{Codec, InputEvent, MouseButton, SourceId, WindowInfo};
use peet_tailscale::{LocalApi, PeerStatus, Status};

mod mcp;
mod update;

#[derive(Debug, Parser)]
#[command(name = "peet", version, about = "PeetConnect remote desktop CLI")]
struct Cli {
    /// Emit machine-readable JSON instead of a table.
    #[arg(long, global = true)]
    json: bool,

    /// Use this broker (`https://...`) instead of the one in client.toml.
    #[arg(long, global = true)]
    broker: Option<String>,

    /// Through the broker, send everything through its relay, never directly. Testing aid.
    #[arg(long, global = true)]
    relay_only: bool,

    /// How to reach hosts: `auto` (Tailscale when the host is on the tailnet and answers
    /// within 3 s, otherwise the broker), `tailscale` or `broker`.
    #[arg(long, global = true, default_value = "auto")]
    via: peet_core::Via,

    /// The host's password, to pair this device with a host off the tailnet that does not
    /// know it yet.
    #[arg(long, global = true, env = "PEET_PASSWORD", hide_env_values = true)]
    password: Option<String>,

    /// If the host does not know this device, ask someone there to accept, and wait.
    #[arg(long, global = true)]
    request_access: bool,

    /// Present the device key in this file (created if missing) instead of this user's
    /// client key. Testing aid.
    #[arg(long, global = true)]
    key: Option<PathBuf>,

    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// List devices on the tailnet.
    Peers {
        /// Include devices that are currently offline.
        #[arg(long)]
        all: bool,
    },
    /// Show this device's Tailscale identity.
    Whoami,
    /// Show PeetConnect device keys: this user's client key and the key (and broker ID) of any
    /// host on this machine, or, given a host, the key and ID that host presents.
    Id {
        /// Host: a tailnet name or IP (optional :port), a broker ID, or a device key.
        host: Option<String>,
        #[arg(long)]
        pin: Option<String>,
    },
    /// Resolve a tailnet address to its node and user.
    Whois {
        /// Tailscale IP of the peer, e.g. 100.101.102.103.
        addr: IpAddr,
    },
    /// List the monitors of a PeetConnect host.
    Monitors {
        /// Host: a tailnet name or IP (optional :port), a broker ID, or a device key.
        host: String,
        #[arg(long)]
        pin: Option<String>,
    },
    /// List the windows of a PeetConnect host that can be captured on their own.
    Windows {
        /// Host: a tailnet name or IP (optional :port), a broker ID, or a device key.
        host: String,
        #[arg(long)]
        pin: Option<String>,
    },
    /// Restore a host window if minimised and bring it to the front, so input reaches it.
    Focus {
        /// Host: a tailnet name or IP (optional :port), a broker ID, or a device key.
        host: String,
        /// Window ID (see `windows`, decimal or 0x hex) or a unique title substring.
        window: String,
        #[arg(long)]
        pin: Option<String>,
    },
    /// Resize a host window's visible area, keeping its top-left corner.
    Resize {
        /// Host: a tailnet name or IP (optional :port), a broker ID, or a device key.
        host: String,
        /// Window ID (see `windows`, decimal or 0x hex) or a unique title substring.
        window: String,
        /// New visible size, e.g. `1280x800`.
        size: String,
        #[arg(long)]
        pin: Option<String>,
    },
    /// Capture a monitor or a single window of a PeetConnect host to a PNG file.
    Screenshot {
        /// Host: a tailnet name or IP (optional :port), a broker ID, or a device key.
        host: String,
        /// Monitor ID (see `monitors`); default is the primary.
        #[arg(long, conflicts_with = "window")]
        monitor: Option<u32>,
        /// Capture one window instead: an ID (see `windows`) or a unique title substring.
        /// Covered windows are captured as they look; minimised ones fail.
        #[arg(long)]
        window: Option<String>,
        /// Downscale so the image is at most this wide.
        #[arg(long)]
        max_width: Option<u32>,
        /// Output file; `-` writes PNG bytes to stdout.
        #[arg(short, long, default_value = "screenshot.png")]
        output: PathBuf,
        #[arg(long)]
        pin: Option<String>,
    },
    /// Move the pointer. X and Y are monitor-relative pixels unless --absolute is given.
    Move {
        /// Host: a tailnet name or IP (optional :port), a broker ID, or a device key.
        host: String,
        x: i32,
        y: i32,
        /// Monitor ID the coordinates are relative to; default is the primary.
        #[arg(long)]
        monitor: Option<u32>,
        /// Treat X and Y as host virtual-desktop coordinates instead.
        #[arg(long)]
        absolute: bool,
        #[arg(long)]
        pin: Option<String>,
    },
    /// Click a mouse button, optionally moving to X Y first.
    Click {
        /// Host: a tailnet name or IP (optional :port), a broker ID, or a device key.
        host: String,
        /// Monitor-relative X (requires Y). Omit to click at the current position.
        x: Option<i32>,
        /// Monitor-relative Y.
        y: Option<i32>,
        #[arg(long, value_enum, default_value_t = CliButton::Left)]
        button: CliButton,
        /// Send two clicks in quick succession.
        #[arg(long)]
        double: bool,
        #[arg(long)]
        monitor: Option<u32>,
        #[arg(long)]
        absolute: bool,
        #[arg(long)]
        pin: Option<String>,
    },
    /// Scroll the wheel. Positive dy scrolls up, positive dx scrolls right (notches).
    Scroll {
        /// Host: a tailnet name or IP (optional :port), a broker ID, or a device key.
        host: String,
        #[arg(long, default_value_t = 0, allow_hyphen_values = true)]
        dy: i32,
        #[arg(long, default_value_t = 0, allow_hyphen_values = true)]
        dx: i32,
        #[arg(long)]
        pin: Option<String>,
    },
    /// Type Unicode text on the host.
    Type {
        /// Host: a tailnet name or IP (optional :port), a broker ID, or a device key.
        host: String,
        /// Text to type.
        text: String,
        #[arg(long)]
        pin: Option<String>,
    },
    /// Read or write the host clipboard. With --set, writes it; otherwise reads it.
    Clipboard {
        /// Host: a tailnet name or IP (optional :port), a broker ID, or a device key.
        host: String,
        /// Text to write to the host clipboard. Omit to read it instead.
        #[arg(long)]
        set: Option<String>,
        #[arg(long)]
        pin: Option<String>,
    },
    /// Press a key chord such as `enter`, `ctrl+c` or `ctrl+alt+delete`.
    Key {
        /// Host: a tailnet name or IP (optional :port), a broker ID, or a device key.
        host: String,
        /// Key chord: names joined with `+` (see docs for the key list).
        chord: String,
        #[arg(long)]
        pin: Option<String>,
    },
    /// Run a Model Context Protocol server on stdio so an agent can drive hosts as tools.
    Mcp,
    /// Show or change the broker this device reaches computers off the tailnet through, and
    /// register this device with it.
    Broker {
        /// Set the broker's URL (written to this user's client.toml).
        #[arg(long)]
        url: Option<String>,
        /// Set the enrolment token this device registers with (needed once).
        #[arg(long)]
        token: Option<String>,
        /// Remove the broker from this user's client.toml.
        #[arg(long, conflicts_with_all = ["url", "token"])]
        clear: bool,
        /// Change the machine-wide client.toml in %ProgramData%, the default for every user
        /// (needs an elevated prompt). Does not register.
        #[arg(long)]
        machine: bool,
        /// Only write the settings; register on first use instead.
        #[arg(long)]
        no_register: bool,
    },
    /// List the computers this device has connected to, with their keys and broker IDs, and
    /// whether the broker says each is online.
    Hosts,
    /// Check for a newer version of PeetConnect and install it now, or choose which versions
    /// this computer gets.
    Update(update::Update),
    /// Install the unpacked download for yourself, in ~/.local.
    #[cfg(target_os = "linux")]
    Setup(update::Setup),
    /// Print protocol constants for this build.
    Version,
}

/// Mouse button names accepted on the command line.
#[derive(Debug, Clone, Copy, ValueEnum)]
enum CliButton {
    Left,
    Right,
    Middle,
    Back,
    Forward,
}

impl From<CliButton> for MouseButton {
    fn from(b: CliButton) -> Self {
        match b {
            CliButton::Left => MouseButton::Left,
            CliButton::Right => MouseButton::Right,
            CliButton::Middle => MouseButton::Middle,
            CliButton::Back => MouseButton::Back,
            CliButton::Forward => MouseButton::Forward,
        }
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "warn".into()),
        )
        .with_writer(std::io::stderr)
        .init();

    let cli = Cli::parse();
    let key = match &cli.key {
        Some(path) => Some(std::sync::Arc::new(
            peet_core::DeviceKey::load_or_create(path)
                .with_context(|| format!("loading the key in {}", path.display()))?
                .0,
        )),
        None => None,
    };
    let _ = CONNECT.set(ConnectFlags {
        broker: cli.broker.clone(),
        relay_only: cli.relay_only,
        via: cli.via,
        password: cli.password.clone(),
        request_access: cli.request_access,
        key,
    });
    let result = run(cli).await;
    // Let sessions dropped on the way out close their endpoints cleanly.
    peet_core::finish_closing().await;
    result
}

async fn run(cli: Cli) -> Result<()> {
    let api = LocalApi::new();

    match cli.command {
        Command::Peers { all } => {
            let status = fetch_status(&api).await?;
            let peers: Vec<&PeerStatus> = status
                .peers_sorted()
                .into_iter()
                .filter(|p| all || p.online)
                .collect();
            if cli.json {
                print_json(&peers_json(&status, &peers))?;
            } else {
                print_peer_table(&status, &peers);
            }
        }
        Command::Whoami => {
            let status = fetch_status(&api).await?;
            let me = &status.self_node;
            if cli.json {
                print_json(&serde_json::json!({
                    "id": me.id,
                    "host_name": me.host_name,
                    "dns_name": me.dns_name_trimmed(),
                    "os": me.os,
                    "ips": me.tailscale_ips,
                    "user": status.user.get(&me.user_id.to_string()).map(|u| &u.login_name),
                    "tailnet": status.current_tailnet.as_ref().map(|t| &t.name),
                }))?;
            } else {
                println!("{} ({})", me.host_name, me.dns_name_trimmed());
                println!("  id    {}", me.id);
                println!("  os    {}", me.os);
                println!("  ips   {}", me.tailscale_ips.join(", "));
                if let Some(user) = status.user.get(&me.user_id.to_string()) {
                    println!("  user  {} ({})", user.login_name, user.display_name);
                }
                if let Some(tailnet) = &status.current_tailnet {
                    println!("  tailnet {}", tailnet.name);
                }
            }
        }
        Command::Whois { addr } => {
            let who = api
                .whois(addr)
                .await
                .with_context(|| format!("whois lookup for {addr} failed"))?;
            if cli.json {
                print_json(&serde_json::json!({
                    "node_id": who.node.stable_id,
                    "name": who.node.name.trim_end_matches('.'),
                    "tags": who.node.tags,
                    "user": who.user_profile.login_name,
                    "display_name": who.user_profile.display_name,
                }))?;
            } else {
                println!("{}", who.node.name.trim_end_matches('.'));
                println!("  node   {}", who.node.stable_id);
                if who.is_tagged() {
                    println!("  tags   {}", who.node.tags.unwrap_or_default().join(", "));
                } else {
                    println!(
                        "  user   {} ({})",
                        who.user_profile.login_name, who.user_profile.display_name
                    );
                }
            }
        }
        Command::Monitors { host, pin } => {
            let session = open_session(&host, pin).await?;
            let info = session.info();
            if cli.json {
                print_json(&serde_json::json!({
                    "host_name": info.host_name,
                    "session_id": info.session_id.0,
                    "codec": format!("{:?}", info.codec),
                    "monitors": info.monitors.iter().map(|m| serde_json::json!({
                        "id": m.id.0, "name": m.name, "x": m.bounds.x, "y": m.bounds.y,
                        "width": m.bounds.width, "height": m.bounds.height,
                        "scale_percent": m.scale_percent, "primary": m.primary,
                    })).collect::<Vec<_>>(),
                }))?;
            } else {
                println!("{} ({} monitors)", info.host_name, info.monitors.len());
                for m in &info.monitors {
                    println!(
                        "  {:>4}  {:<14} {}x{} at {},{}  {}%{}",
                        m.id.0,
                        m.name,
                        m.bounds.width,
                        m.bounds.height,
                        m.bounds.x,
                        m.bounds.y,
                        m.scale_percent,
                        if m.primary { "  primary" } else { "" }
                    );
                }
            }
            session.close("done");
        }
        Command::Windows { host, pin } => {
            let session = open_session(&host, pin).await?;
            require_windows(&session)?;
            let windows = session
                .control()
                .list_windows(Duration::from_secs(10))
                .await?;
            session.close("done");
            if cli.json {
                print_json(&serde_json::json!(windows
                    .iter()
                    .map(window_json)
                    .collect::<Vec<_>>()))?;
            } else {
                for w in &windows {
                    println!(
                        "  {:#010x}  {:>5}x{:<5} at {},{}{}  {:<24} {}",
                        w.id.0,
                        w.bounds.width,
                        w.bounds.height,
                        w.bounds.x,
                        w.bounds.y,
                        if w.minimized { "  minimised" } else { "" },
                        w.process,
                        w.title
                    );
                }
            }
        }
        Command::Resize {
            host,
            window,
            size,
            pin,
        } => {
            let (width, height) = size
                .split_once('x')
                .and_then(|(w, h)| {
                    Some((w.trim().parse::<u32>().ok()?, h.trim().parse::<u32>().ok()?))
                })
                .context("size must look like 1280x800")?;
            let session = open_session(&host, pin).await?;
            require_windows(&session)?;
            let target = find_window(&session.control(), &window).await?;
            session
                .control()
                .resize_window(target.id, width, height)
                .await?;
            // Fire-and-forget: give the request a moment to leave before closing.
            tokio::time::sleep(Duration::from_millis(300)).await;
            session.close("done");
            if !cli.json {
                eprintln!(
                    "resized {:#x} {} to {width}x{height}",
                    target.id.0, target.title
                );
            }
        }
        Command::Focus { host, window, pin } => {
            let session = open_session(&host, pin).await?;
            require_windows(&session)?;
            let target = find_window(&session.control(), &window).await?;
            session.control().focus_window(target.id).await?;
            // Fire-and-forget: give the request a moment to leave before closing.
            tokio::time::sleep(Duration::from_millis(300)).await;
            session.close("done");
            if cli.json {
                print_json(&window_json(&target))?;
            } else {
                eprintln!("focused {:#x} {}", target.id.0, target.title);
            }
        }
        Command::Screenshot {
            host,
            monitor,
            window,
            max_width,
            output,
            pin,
        } => {
            let session = open_session(&host, pin).await?;
            let info = session.info();
            let source = if let Some(spec) = &window {
                require_windows(&session)?;
                SourceId::Window(find_window(&session.control(), spec).await?.id)
            } else {
                let target = match monitor {
                    Some(id) => info
                        .monitors
                        .iter()
                        .find(|m| m.id.0 == id)
                        .with_context(|| format!("host has no monitor {id}"))?,
                    None => info
                        .monitors
                        .iter()
                        .find(|m| m.primary)
                        .or(info.monitors.first())
                        .context("host reports no monitors")?,
                };
                SourceId::Monitor(target.id)
            };
            let image = session
                .control()
                .screenshot(source, Codec::Png, max_width, Duration::from_secs(15))
                .await?;
            session.close("done");
            if output.as_os_str() == "-" {
                use std::io::Write as _;
                std::io::stdout().write_all(&image.data)?;
            } else {
                std::fs::write(&output, &image.data)
                    .with_context(|| format!("writing {}", output.display()))?;
                if cli.json {
                    print_json(&serde_json::json!({
                        "path": output, "width": image.width, "height": image.height,
                        "bytes": image.data.len(), "source": source.to_string(),
                    }))?;
                } else {
                    eprintln!(
                        "{}x{} PNG, {} bytes -> {}",
                        image.width,
                        image.height,
                        image.data.len(),
                        output.display()
                    );
                }
            }
        }
        Command::Move {
            host,
            x,
            y,
            monitor,
            absolute,
            pin,
        } => {
            let session = open_session(&host, pin).await?;
            let (vx, vy) = virtual_point(session.info(), monitor, x, y, absolute)?;
            session
                .control()
                .send_input(InputEvent::MouseMove { x: vx, y: vy });
            finish_input(&session).await;
            session.close("done");
            if cli.json {
                print_json(&serde_json::json!({ "x": vx, "y": vy }))?;
            } else {
                eprintln!("moved to {vx},{vy}");
            }
        }
        Command::Click {
            host,
            x,
            y,
            button,
            double,
            monitor,
            absolute,
            pin,
        } => {
            let session = open_session(&host, pin).await?;
            let control = session.control();
            match (x, y) {
                (Some(x), Some(y)) => {
                    let (vx, vy) = virtual_point(session.info(), monitor, x, y, absolute)?;
                    control.send_input(InputEvent::MouseMove { x: vx, y: vy });
                }
                (None, None) => {}
                _ => anyhow::bail!("click needs both X and Y, or neither"),
            }
            let button = MouseButton::from(button);
            let clicks = if double { 2 } else { 1 };
            for _ in 0..clicks {
                control.send_input(InputEvent::MouseButton {
                    button,
                    pressed: true,
                });
                control.send_input(InputEvent::MouseButton {
                    button,
                    pressed: false,
                });
            }
            finish_input(&session).await;
            session.close("done");
            if !cli.json {
                eprintln!("clicked {button:?}");
            }
        }
        Command::Scroll { host, dy, dx, pin } => {
            let session = open_session(&host, pin).await?;
            // Protocol deltas are 1/120 units; one notch is 120.
            session.control().send_input(InputEvent::MouseWheel {
                delta_x: dx * 120,
                delta_y: dy * 120,
            });
            finish_input(&session).await;
            session.close("done");
            if !cli.json {
                eprintln!("scrolled dx={dx} dy={dy}");
            }
        }
        Command::Type { host, text, pin } => {
            let session = open_session(&host, pin).await?;
            session
                .control()
                .send_input(InputEvent::Text { text: text.clone() });
            finish_input(&session).await;
            session.close("done");
            if cli.json {
                print_json(&serde_json::json!({ "typed": text }))?;
            } else {
                eprintln!("typed {} characters", text.chars().count());
            }
        }
        Command::Clipboard { host, set, pin } => {
            let session = open_session(&host, pin).await?;
            let control = session.control();
            if let Some(text) = set {
                control.set_clipboard(text.clone()).await?;
                // Give the host a moment to apply it before we close the connection.
                tokio::time::sleep(Duration::from_millis(150)).await;
                session.close("done");
                if cli.json {
                    print_json(&serde_json::json!({ "set": text }))?;
                } else {
                    eprintln!("set host clipboard ({} characters)", text.chars().count());
                }
            } else {
                let text = control.get_clipboard(Duration::from_secs(10)).await?;
                session.close("done");
                if cli.json {
                    print_json(&serde_json::json!({ "text": text }))?;
                } else if let Some(text) = text {
                    print!("{text}");
                } else {
                    eprintln!("(host clipboard is empty or holds no text)");
                }
            }
        }
        Command::Key { host, chord, pin } => {
            let names = peet_input::keys::parse_chord(&chord);
            if names.is_empty() {
                anyhow::bail!("empty key chord");
            }
            let mut keys = Vec::with_capacity(names.len());
            for name in &names {
                let key = peet_input::keys::lookup(name)
                    .with_context(|| format!("unknown key `{name}`"))?;
                keys.push(key);
            }
            let session = open_session(&host, pin).await?;
            let control = session.control();
            // Press in order, release in reverse, so modifiers wrap the final key.
            for key in &keys {
                control.send_input(InputEvent::Key {
                    scancode: key.scancode,
                    extended: key.extended,
                    pressed: true,
                });
            }
            for key in keys.iter().rev() {
                control.send_input(InputEvent::Key {
                    scancode: key.scancode,
                    extended: key.extended,
                    pressed: false,
                });
            }
            finish_input(&session).await;
            session.close("done");
            if !cli.json {
                eprintln!("sent {chord}");
            }
        }
        Command::Mcp => {
            mcp::serve().await?;
        }
        Command::Update(args) => {
            let json = cli.json;
            tokio::task::spawn_blocking(move || update::run(&args, json)).await??;
        }
        #[cfg(target_os = "linux")]
        Command::Setup(args) => {
            tokio::task::spawn_blocking(move || update::setup(&args)).await??;
        }
        Command::Id {
            host: Some(host),
            pin,
        } => {
            let session = open_session(&host, pin).await?;
            let info = session.info().clone();
            session.close("done");
            let key = info.host_key;
            if cli.json {
                print_json(&serde_json::json!({
                    "host": info.host_name,
                    "key": key.map(|k| k.to_string()),
                    "fingerprint": key.map(|k| k.fingerprint()),
                    "broker_id": info.broker_id.map(|id| id.to_string()),
                    "path": info.path.to_string(),
                    "first_contact": info.first_contact,
                }))?;
            } else {
                match key {
                    Some(k) => println!(
                        "{}  {k}  ({})  via {}",
                        info.host_name,
                        k.fingerprint(),
                        info.path
                    ),
                    None => println!(
                        "{} presents no device key (built before 0.5)",
                        info.host_name
                    ),
                }
                if let Some(id) = info.broker_id {
                    println!("broker ID {id}");
                }
                if info.first_contact {
                    println!("first contact through the broker: check that key on the host");
                }
            }
        }
        Command::Id { host: None, .. } => {
            let (client, client_path, created) = peet_core::load_client_key()?;
            let hosts: Vec<(&str, std::path::PathBuf, peet_core::PublicKey)> = [
                ("service", peet_core::identity::host_key_path(true)),
                ("console", peet_core::identity::host_key_path(false)),
            ]
            .into_iter()
            .filter_map(|(mode, path)| {
                let public = peet_core::identity::public_path(&path?);
                let key = peet_core::identity::read_public(&public).ok()?;
                Some((mode, public, key))
            })
            .collect();
            let client = client.public();
            if cli.json {
                print_json(&serde_json::json!({
                    "client": {
                        "key": client.to_string(),
                        "fingerprint": client.fingerprint(),
                        "path": client_path,
                        "created": created,
                    },
                    "host_id": running_host_id().await.map(|id| id.to_string()),
                    "hosts": hosts.iter().map(|(mode, path, key)| serde_json::json!({
                        "mode": mode,
                        "key": key.to_string(),
                        "fingerprint": key.fingerprint(),
                        "path": path,
                    })).collect::<Vec<_>>(),
                }))?;
            } else {
                println!("client key   {client}  ({})", client.fingerprint());
                println!(
                    "             {}{}",
                    client_path.display(),
                    if created { "  (just created)" } else { "" }
                );
                for (mode, path, key) in &hosts {
                    println!("host key     {key}  ({})", key.fingerprint());
                    println!("             {} ({mode} host)", path.display());
                }
                if hosts.is_empty() {
                    println!("host key     none: no host has run on this machine yet");
                }
                if let Some(id) = running_host_id().await {
                    println!("host ID      {id}  (the running host, from the broker)");
                }
            }
        }
        Command::Broker {
            url,
            token,
            clear,
            machine,
            no_register,
        } => {
            let register = !(machine || no_register);
            broker_command(url, token, clear, machine, register, cli.json).await?;
        }
        Command::Hosts => hosts_command(cli.json).await?,
        Command::Version => {
            if cli.json {
                print_json(&serde_json::json!({
                    "peet": env!("CARGO_PKG_VERSION"),
                    "protocol_version": peet_proto::PROTOCOL_VERSION,
                    "default_port": peet_proto::DEFAULT_PORT,
                    "alpn": String::from_utf8_lossy(peet_proto::ALPN),
                }))?;
            } else {
                println!("peet {}", env!("CARGO_PKG_VERSION"));
                println!("protocol v{}", peet_proto::PROTOCOL_VERSION);
                println!("default port {}", peet_proto::DEFAULT_PORT);
            }
        }
    }
    Ok(())
}

/// Flushes queued input and gives the host a moment to receive and inject it before the caller
/// closes the connection.
async fn finish_input(session: &Session) {
    session.control().flush_input().await;
    tokio::time::sleep(Duration::from_millis(250)).await;
}

/// Maps a monitor-relative (or absolute) point to host virtual-desktop coordinates.
pub(crate) fn virtual_point(
    info: &peet_core::SessionInfo,
    monitor: Option<u32>,
    x: i32,
    y: i32,
    absolute: bool,
) -> Result<(i32, i32)> {
    if absolute {
        return Ok((x, y));
    }
    let target = match monitor {
        Some(id) => info
            .monitors
            .iter()
            .find(|m| m.id.0 == id)
            .with_context(|| format!("host has no monitor {id}"))?,
        None => info
            .monitors
            .iter()
            .find(|m| m.primary)
            .or(info.monitors.first())
            .context("host reports no monitors")?,
    };
    Ok((target.bounds.x + x, target.bounds.y + y))
}

/// Global flags that shape every connection this process makes.
#[derive(Debug)]
struct ConnectFlags {
    broker: Option<String>,
    relay_only: bool,
    via: peet_core::Via,
    password: Option<String>,
    request_access: bool,
    key: Option<std::sync::Arc<peet_core::DeviceKey>>,
}

static CONNECT: OnceLock<ConnectFlags> = OnceLock::new();

/// Applies the global connection flags (`--broker`, `--via`, `--relay-only`, `--password`,
/// `--request-access`, `--key`) to connection options.
pub(crate) fn with_flags(mut opts: ConnectOptions) -> ConnectOptions {
    if let Some(flags) = CONNECT.get() {
        if let Some(url) = &flags.broker {
            opts.broker = Some(peet_core::BrokerConfig {
                url: url.clone(),
                token: opts.broker.take().and_then(|b| b.token),
            });
        }
        opts.relay_only = flags.relay_only;
        opts.via = flags.via;
        opts.password.clone_from(&flags.password);
        opts.request_access = flags.request_access;
        if flags.key.is_some() {
            opts.key.clone_from(&flags.key);
        }
        opts.on_waiting = Some(peet_core::OnWaiting(std::sync::Arc::new(|host: &str| {
            eprintln!("Waiting for someone at {host} to accept...");
        })));
    }
    opts
}

async fn open_session(host: &str, pin: Option<String>) -> Result<Session> {
    let target = peet_core::resolve(host).await?;
    let opts = with_flags(ConnectOptions {
        client_name: format!(
            "peet CLI on {}",
            gethostname::gethostname().to_string_lossy()
        ),
        pin,
        ..ConnectOptions::default()
    });
    match peet_core::connect(&target, opts).await {
        Ok(session) => Ok(session),
        Err(err @ peet_core::ConnectError::AuthRequired { .. }) => Err(anyhow::anyhow!(
            "{err}: pass --password (or set PEET_PASSWORD), or --request-access"
        ))
        .with_context(|| format!("connecting to {host} ({target})")),
        Err(err) => Err(err).with_context(|| format!("connecting to {host} ({target})")),
    }
}

/// The broker this process uses: `--broker`, else client.toml.
fn effective_broker() -> Result<Option<peet_core::BrokerConfig>> {
    let configured = peet_core::ClientConfig::load()?.broker;
    Ok(match CONNECT.get().and_then(|f| f.broker.clone()) {
        Some(url) => Some(peet_core::BrokerConfig {
            url,
            token: configured.and_then(|b| b.token),
        }),
        None => configured,
    })
}

/// The key this process presents: `--key`, else the client key.
fn device_key() -> std::sync::Arc<peet_core::DeviceKey> {
    CONNECT
        .get()
        .and_then(|f| f.key.clone())
        .unwrap_or_else(peet_core::client_key)
}

#[allow(clippy::fn_params_excessive_bools)] // straight from independent command-line switches
async fn broker_command(
    url: Option<String>,
    token: Option<String>,
    clear: bool,
    machine: bool,
    register: bool,
    json: bool,
) -> Result<()> {
    let path = if machine {
        peet_core::ClientConfig::machine_path()
    } else {
        peet_core::ClientConfig::user_path().context("no local application data folder")?
    };
    if clear || url.is_some() || token.is_some() {
        let mut config = peet_core::ClientConfig::read(&path)?.unwrap_or_default();
        if clear {
            config.broker = None;
        }
        if let Some(url) = url {
            let token = config.broker.take().and_then(|b| b.token);
            let broker = peet_core::BrokerConfig { url, token };
            broker.relay()?;
            config.broker = Some(broker);
        }
        if let Some(token) = token {
            match &mut config.broker {
                Some(broker) => broker.token = Some(token),
                None => anyhow::bail!("set the broker's URL first (--url)"),
            }
        }
        config.write(&path)?;
        // Viewers trust the machine-wide file only when Administrators own it and its folder.
        let trusted = |p: &std::path::Path| peet_core::config::owned_by_administrators(p);
        if machine && !(trusted(&path) && path.parent().is_some_and(trusted)) {
            let _ = std::fs::remove_file(&path);
            // A folder this user just made would block the elevated run too; remove it if empty.
            if let Some(dir) = path.parent() {
                let _ = std::fs::remove_dir(dir);
            }
            anyhow::bail!(
                "{} must belong to Administrators, or viewers ignore it: run this from an \
                 elevated prompt (and if this user created the folder, delete it first)",
                path.display()
            );
        }
        if !json {
            println!("wrote {}", path.display());
        }
    }
    let broker = effective_broker()?;
    let registered = match &broker {
        Some(broker) if register => Some(peet_core::register(broker, &device_key()).await),
        _ => None,
    };
    if json {
        print_json(&serde_json::json!({
            "url": broker.as_ref().map(|b| &b.url),
            "token_set": broker.as_ref().is_some_and(|b| b.token.is_some()),
            "registered": registered.as_ref().map(Result::is_ok),
            "error": registered.as_ref().and_then(|r| r.as_ref().err()).map(ToString::to_string),
        }))?;
        return Ok(());
    }
    match (&broker, registered) {
        (None, _) => println!(
            "no broker: computers off the tailnet cannot be reached by ID (set one with --url)"
        ),
        (Some(broker), Some(Ok(()))) => {
            println!("broker       {}", broker.url);
            println!("this device  registered");
        }
        (Some(broker), Some(Err(err))) => {
            println!("broker       {}", broker.url);
            println!("this device  not registered: {err}");
        }
        (Some(broker), None) => {
            println!("broker       {}", broker.url);
            println!("this device  registers on first use");
        }
    }
    Ok(())
}

async fn hosts_command(json: bool) -> Result<()> {
    let known = peet_core::KnownHosts::load();
    let hosts = known.hosts();
    let broker = effective_broker()?;
    let keys: Vec<peet_core::PublicKey> = hosts
        .iter()
        .filter_map(peet_core::KnownHost::public_key)
        .collect();
    let mut states: std::collections::HashMap<String, Result<peet_core::HostInfo, String>> =
        std::collections::HashMap::new();
    let mut broker_error = None;
    if let Some(broker) = &broker {
        match peet_core::lookup_hosts(broker, &device_key(), &keys).await {
            Ok(answers) => {
                for (key, answer) in keys.iter().zip(answers) {
                    states.insert(key.to_string(), answer.map_err(|e| e.to_string()));
                }
            }
            Err(err) => broker_error = Some(err.to_string()),
        }
    }
    if json {
        print_json(&serde_json::json!({
            "broker": broker.as_ref().map(|b| &b.url),
            "broker_error": broker_error,
            "hosts": hosts.iter().map(|h| {
                let state = states.get(&h.key);
                serde_json::json!({
                    "name": h.name,
                    "key": h.key,
                    "broker_id": state.and_then(|s| s.as_ref().ok()).map(|i| i.id).or(h.broker_id).map(|id| id.to_string()),
                    "tailnet": h.tailnet.map(|a| a.to_string()),
                    "online": state.and_then(|s| s.as_ref().ok()).map(|i| i.online),
                    "last_unix": h.last_unix,
                })
            }).collect::<Vec<_>>(),
        }))?;
        return Ok(());
    }
    if hosts.is_empty() {
        println!("no computers yet: connect to one and it is remembered here");
        return Ok(());
    }
    if let Some(err) = &broker_error {
        println!("broker: {err}");
    }
    for host in hosts {
        let state = states.get(&host.key);
        let id = state
            .and_then(|s| s.as_ref().ok())
            .map(|i| i.id)
            .or(host.broker_id);
        let online = match state {
            Some(Ok(info)) if info.online => "online".to_string(),
            Some(Ok(_)) => "offline".to_string(),
            Some(Err(err)) => err.clone(),
            None => String::new(),
        };
        let fingerprint = host
            .public_key()
            .map_or_else(String::new, |k| k.fingerprint());
        println!(
            "  {:<20} {:<12} {:<22} {:<16} {}",
            host.name,
            id.map_or_else(|| "-".to_string(), |id| id.to_string()),
            host.tailnet
                .map_or_else(|| "-".to_string(), |a| a.to_string()),
            fingerprint,
            online
        );
    }
    Ok(())
}

/// The broker ID of the host running on this machine, from its control pipe.
async fn running_host_id() -> Option<peet_core::HostId> {
    let read = async {
        let pipe = peet_control::connect().await.ok()?;
        let mut reader = tokio::io::BufReader::new(pipe);
        loop {
            match peet_control::read_message(&mut reader).await.ok()?? {
                peet_control::HostMessage::Status(status) => {
                    return status.broker.and_then(|b| b.host_id);
                }
                peet_control::HostMessage::Notice(_) => {}
            }
        }
    };
    tokio::time::timeout(Duration::from_secs(1), read)
        .await
        .ok()
        .flatten()
}

pub(crate) async fn fetch_status(api: &LocalApi) -> Result<Status> {
    let status = api
        .status()
        .await
        .context("is Tailscale installed and running?")?;
    if !status.is_running() {
        anyhow::bail!(
            "Tailscale is not connected (state: {}). Run `tailscale up` first.",
            status.backend_state
        );
    }
    Ok(status)
}

fn print_peer_table(status: &Status, peers: &[&PeerStatus]) {
    if peers.is_empty() {
        println!("no peers (use --all to include offline devices)");
        return;
    }
    let name_width = peers
        .iter()
        .map(|p| p.host_name.len())
        .max()
        .unwrap_or(4)
        .max(4);
    let ip_width = peers
        .iter()
        .filter_map(|p| p.primary_ip().map(str::len))
        .max()
        .unwrap_or(2)
        .max(2);
    println!(
        "{:<name_width$}  {:<ip_width$}  OS        STATE    OWNER",
        "NAME", "IP"
    );
    for peer in peers {
        let owner = peer.tags.as_ref().filter(|t| !t.is_empty()).map_or_else(
            || {
                status
                    .user
                    .get(&peer.user_id.to_string())
                    .map_or_else(String::new, |u| u.login_name.clone())
            },
            |tags| tags.join(","),
        );
        println!(
            "{:<name_width$}  {:<ip_width$}  {:<8}  {:<7}  {}",
            peer.host_name,
            peer.primary_ip().unwrap_or(""),
            peer.os,
            if peer.online { "online" } else { "offline" },
            owner
        );
    }
}

pub(crate) fn peers_json(status: &Status, peers: &[&PeerStatus]) -> serde_json::Value {
    serde_json::Value::Array(
        peers
            .iter()
            .map(|p| {
                serde_json::json!({
                    "id": p.id,
                    "host_name": p.host_name,
                    "dns_name": p.dns_name_trimmed(),
                    "os": p.os,
                    "ips": p.tailscale_ips,
                    "online": p.online,
                    "tags": p.tags,
                    "user": status.user.get(&p.user_id.to_string()).map(|u| &u.login_name),
                    "last_seen": p.last_seen,
                })
            })
            .collect(),
    )
}

/// Fails with a clear message when the host predates single-window capture.
fn require_windows(session: &Session) -> Result<()> {
    anyhow::ensure!(
        session
            .info()
            .capabilities
            .features
            .contains(&peet_proto::Feature::WindowCapture),
        "this host cannot capture single windows (needs Windows 10 1903 or later)"
    );
    Ok(())
}

/// Resolves a window ID (decimal or 0x hex) or a unique, case-insensitive title substring.
async fn find_window(control: &peet_core::Control, spec: &str) -> Result<WindowInfo> {
    pick_window(control.list_windows(Duration::from_secs(10)).await?, spec)
}

/// Picks a window from a host's list by ID or unique title substring (see [`find_window`]).
pub(crate) fn pick_window(windows: Vec<WindowInfo>, spec: &str) -> Result<WindowInfo> {
    let parsed = spec
        .strip_prefix("0x")
        .map_or_else(|| spec.parse::<u64>(), |hex| u64::from_str_radix(hex, 16));
    if let Ok(id) = parsed {
        return windows
            .into_iter()
            .find(|w| w.id.0 == id)
            .with_context(|| format!("host has no window {spec} (see `peet windows`)"));
    }
    let needle = spec.to_lowercase();
    let mut matches: Vec<WindowInfo> = windows
        .into_iter()
        .filter(|w| w.title.to_lowercase().contains(&needle))
        .collect();
    match matches.len() {
        1 => Ok(matches.remove(0)),
        0 => anyhow::bail!("no window title contains {spec:?} (see `peet windows`)"),
        n => anyhow::bail!(
            "{n} windows match {spec:?}; use an ID:\n{}",
            matches
                .iter()
                .map(|w| format!("  {:#010x}  {}", w.id.0, w.title))
                .collect::<Vec<_>>()
                .join("\n")
        ),
    }
}

pub(crate) fn window_json(w: &WindowInfo) -> serde_json::Value {
    serde_json::json!({
        "id": w.id.0, "title": w.title, "process": w.process,
        "x": w.bounds.x, "y": w.bounds.y, "width": w.bounds.width, "height": w.bounds.height,
        "minimized": w.minimized,
    })
}

fn print_json(value: &serde_json::Value) -> Result<()> {
    println!("{}", serde_json::to_string_pretty(value)?);
    Ok(())
}
