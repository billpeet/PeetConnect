//! `peet-broker`: lets a viewer reach a PeetConnect host that is not on its tailnet.
//!
//! One process serving two things on two ports, which a reverse proxy puts behind one HTTPS
//! name:
//! - an iroh relay (port 3340) that forwards encrypted packets between registered devices
//!   while they try to connect directly, and for good when they cannot;
//! - the directory (port 3341, routes under `/v1`): devices register with an enrolment token,
//!   hosts get a nine-digit ID, and viewers look hosts up by ID.
//!
//! The relay admits registered devices only. Neither part can read a session: viewer and host
//! run TLS end to end, authenticated by their device keys.
//!
//! The database is one SQLite file (`--db`, default `/data/broker.db`). The admin subcommands
//! work on it directly and may run beside the server, e.g. `docker exec peet-broker
//! peet-broker token create --label office`.

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use iroh_relay::server::{RelayConfig, Server, ServerConfig};

mod api;
mod db;
mod relay;

use db::Db;
use relay::{Gate, Registry};

/// How often the server reloads the allow-list from the database.
const REFRESH: Duration = Duration::from_secs(10);

#[derive(Debug, Parser)]
#[command(
    name = "peet-broker",
    version,
    about = "PeetConnect broker: relay and host directory"
)]
struct Cli {
    /// SQLite database file.
    #[arg(
        long,
        env = "PEET_BROKER_DB",
        default_value = "/data/broker.db",
        global = true
    )]
    db: PathBuf,
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Run the relay and the directory (the default).
    Serve(ServeArgs),
    /// Enrolment tokens, which a device needs to register the first time.
    #[command(subcommand)]
    Token(TokenCommand),
    /// Registered devices.
    #[command(subcommand)]
    Device(DeviceCommand),
}

#[derive(Debug, Clone, clap::Args)]
struct ServeArgs {
    /// Plain-HTTP address for the relay. TLS belongs to the reverse proxy.
    #[arg(long, env = "PEET_BROKER_RELAY_BIND", default_value = "0.0.0.0:3340")]
    relay_bind: SocketAddr,
    /// Plain-HTTP address for the directory (`/v1`).
    #[arg(long, env = "PEET_BROKER_API_BIND", default_value = "0.0.0.0:3341")]
    api_bind: SocketAddr,
}

impl Default for ServeArgs {
    fn default() -> Self {
        Self {
            relay_bind: ([0, 0, 0, 0], 3340).into(),
            api_bind: ([0, 0, 0, 0], 3341).into(),
        }
    }
}

#[derive(Debug, Subcommand)]
enum TokenCommand {
    /// Create a token and print it. It is shown only this once.
    Create {
        /// What it is for, e.g. who it was given to.
        #[arg(long, default_value = "")]
        label: String,
    },
    /// List tokens and how many devices each enrolled.
    List,
    /// Stop a token enrolling new devices. Devices it enrolled stay registered.
    Revoke { id: i64 },
}

#[derive(Debug, Subcommand)]
enum DeviceCommand {
    /// List registered devices.
    List,
    /// Remove a device by host ID or key (or a unique key prefix). It is dropped from the relay
    /// within seconds and must enrol again with a token.
    Remove { device: String },
}

pub(crate) fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    tracing_subscriber::fmt()
        .with_env_filter(
            // iroh-relay warns on every refused connection attempt, and refused devices retry.
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "info,iroh_relay::server::http_server=error".into()),
        )
        .init();
    match cli.command.unwrap_or(Command::Serve(ServeArgs::default())) {
        Command::Serve(args) => tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()?
            .block_on(serve(cli.db, args)),
        Command::Token(cmd) => token_command(&Db::open(&cli.db)?, cmd),
        Command::Device(cmd) => device_command(&Db::open(&cli.db)?, cmd),
    }
}

async fn serve(db_path: PathBuf, args: ServeArgs) -> Result<()> {
    let db = Arc::new(Db::open(&db_path)?);
    let registry = Arc::new(Registry::default());
    registry.replace(load_keys(&db)?);

    let mut relay_config = RelayConfig::new(args.relay_bind);
    relay_config.access = Arc::new(Gate(registry.clone()));
    relay_config.key_cache_capacity = Some(1024);
    let mut config = ServerConfig::default();
    config.relay = Some(relay_config);
    let mut relay = Server::spawn(config).await.context("starting the relay")?;

    let listener = tokio::net::TcpListener::bind(args.api_bind)
        .await
        .with_context(|| format!("listening on {}", args.api_bind))?;
    let app = api::router(api::AppState {
        db: db.clone(),
        registry: registry.clone(),
    });
    tracing::info!(
        relay = %args.relay_bind, api = %args.api_bind, db = %db_path.display(),
        devices = registry.len(), version = env!("CARGO_PKG_VERSION"), "peet-broker running"
    );

    let refresher = tokio::spawn(refresh(db, registry, relay.relay_service().cloned()));
    let result = tokio::select! {
        r = axum::serve(listener, app) => r.context("directory server failed"),
        r = relay.join() => match r {
            Ok(Ok(())) => Err(anyhow::anyhow!("relay stopped")),
            Ok(Err(e)) => Err(anyhow::anyhow!("relay failed: {e}")),
            Err(e) => Err(anyhow::anyhow!("relay task failed: {e}")),
        },
        () = shutdown_signal() => {
            tracing::info!("shutting down");
            Ok(())
        }
    };
    refresher.abort();
    let _ = relay.shutdown().await;
    result
}

/// Reloads the allow-list so the admin subcommands' changes take effect, and drops removed
/// devices from the relay.
async fn refresh(
    db: Arc<Db>,
    registry: Arc<Registry>,
    relay: Option<iroh_relay::server::http_server::RelayService>,
) {
    let mut interval = tokio::time::interval(REFRESH);
    interval.tick().await;
    loop {
        interval.tick().await;
        let db = db.clone();
        let keys = match tokio::task::spawn_blocking(move || load_keys(&db)).await {
            Ok(Ok(keys)) => keys,
            Ok(Err(err)) => {
                tracing::error!(err = %format!("{err:#}"), "reloading devices failed");
                continue;
            }
            Err(_) => continue,
        };
        for key in registry.replace(keys) {
            let Ok(id) = iroh_base::EndpointId::from_bytes(&key) else {
                continue;
            };
            let dropped = relay
                .as_ref()
                .is_some_and(|r| r.clients().disconnect(id, None));
            tracing::info!(endpoint = %id.fmt_short(), dropped, "device removed");
        }
    }
}

fn load_keys(db: &Db) -> Result<Vec<relay::Key>> {
    Ok(db
        .keys()?
        .iter()
        .filter_map(|k| peet_broker_api::unhex::<32>(k))
        .collect())
}

async fn shutdown_signal() {
    #[cfg(unix)]
    {
        let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
            .expect("SIGTERM handler");
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            _ = term.recv() => {}
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}

fn token_command(db: &Db, cmd: TokenCommand) -> Result<()> {
    match cmd {
        TokenCommand::Create { label } => {
            let (id, token) = db.create_token(&label, now_unix())?;
            println!("{token}");
            eprintln!("token {id} created; it is shown only now");
        }
        TokenCommand::List => {
            println!(
                "{:>4}  {:<20}  {:>7}  {:<8}  label",
                "id", "created", "devices", "state"
            );
            for t in db.tokens()? {
                println!(
                    "{:>4}  {:<20}  {:>7}  {:<8}  {}",
                    t.id,
                    date(t.created),
                    t.devices,
                    if t.revoked.is_some() {
                        "revoked"
                    } else {
                        "valid"
                    },
                    t.label
                );
            }
        }
        TokenCommand::Revoke { id } => {
            if db.revoke_token(id, now_unix())? {
                println!("token {id} revoked");
            } else {
                anyhow::bail!("no valid token {id}");
            }
        }
    }
    Ok(())
}

fn device_command(db: &Db, cmd: DeviceCommand) -> Result<()> {
    match cmd {
        DeviceCommand::List => {
            println!(
                "{:<6}  {:<11}  {:<14}  {:<20}  {:<20}  name",
                "kind", "id", "key", "registered", "last seen"
            );
            for d in db.devices()? {
                println!(
                    "{:<6}  {:<11}  {:<14}  {:<20}  {:<20}  {}",
                    d.kind,
                    d.host_id.map_or_else(|| "-".into(), |i| i.to_string()),
                    format!("{}..", &d.key[..12]),
                    date(d.created),
                    date(d.last_seen),
                    d.name
                );
            }
        }
        DeviceCommand::Remove { device } => {
            let devices = db.devices()?;
            let wanted = device.trim().to_ascii_lowercase();
            let by_id = wanted.parse::<peet_broker_api::HostId>().ok();
            let matches: Vec<_> = devices
                .iter()
                .filter(|d| {
                    by_id.is_some_and(|id| d.host_id == Some(id))
                        || (wanted.len() >= 8 && d.key.starts_with(&wanted))
                })
                .collect();
            match matches.as_slice() {
                [d] => {
                    db.remove_device(&d.key)?;
                    println!("removed {} {} ({})", d.kind, d.name, &d.key[..12]);
                }
                [] => anyhow::bail!("no device matches {device:?}"),
                _ => anyhow::bail!(
                    "{device:?} matches {} devices; give more of the key",
                    matches.len()
                ),
            }
        }
    }
    Ok(())
}

/// Unix seconds as `YYYY-MM-DD HH:MM:SS` UTC.
fn date(unix: u64) -> String {
    let days = unix / 86_400;
    let secs = unix % 86_400;
    // Civil-from-days (Howard Hinnant's algorithm).
    let z = days as i64 + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!(
        "{y:04}-{m:02}-{d:02} {:02}:{:02}:{:02}",
        secs / 3_600,
        secs / 60 % 60,
        secs % 60
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dates() {
        assert_eq!(date(0), "1970-01-01 00:00:00");
        assert_eq!(date(1_798_416_000), "2026-12-28 00:00:00");
        assert_eq!(date(951_782_400 + 3_661), "2000-02-29 01:01:01");
    }
}
