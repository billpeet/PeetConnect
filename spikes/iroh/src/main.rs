//! M9 spike: can iroh carry a PeetConnect video stream between two machines that are not
//! talking over Tailscale, and how does it do direct versus relayed?
//!
//! `host` waits for a viewer. `view <id>` connects, asks for a synthetic video stream (frame
//! sizes shaped like H.264 at the given bitrate, a keyframe every N frames) and the host sends
//! it the way peet-host does: one ordered stream, a frame skipped whenever three are still
//! unacknowledged. The viewer acks every frame; the host measures send-to-ack time. Both sides
//! print every change of selected path, so the log shows how long the connection spent on the
//! relay before it went direct.
//!
//! Throwaway code: it answers the spike's questions and is not meant to grow.

use std::collections::{HashMap, VecDeque};
use std::net::{Ipv4Addr, SocketAddrV4};
use std::path::PathBuf;
use std::str::FromStr;
use std::time::{Duration, Instant};

use anyhow::{anyhow, Context, Result};
use clap::{Parser, Subcommand};
use iroh::endpoint::{presets, Connection, PathEvent, RecvStream, SendStream};
use iroh::{Endpoint, EndpointAddr, EndpointId, RelayMap, RelayMode, RelayUrl, SecretKey, TransportAddr};
use n0_future::StreamExt;
use serde::{Deserialize, Serialize};

const ALPN: &[u8] = b"peetconnect/spike/0";
/// Frames in flight before the host skips one, as peet-host does when its queue is full.
const MAX_IN_FLIGHT: usize = 3;

#[derive(Parser, Debug)]
struct Cli {
    /// Secret key file (hex). Created when missing, so the endpoint ID stays the same.
    #[arg(long, global = true)]
    key: Option<PathBuf>,
    /// Our own relay. Without it, n0's public relays and DNS discovery are used.
    #[arg(long, global = true)]
    relay: Option<RelayUrl>,
    /// Bind one IPv4 socket to this local address instead of 0.0.0.0, so the Tailscale
    /// interface's 100.x address is never offered as a direct candidate.
    #[arg(long, global = true)]
    bind: Option<Ipv4Addr>,
    /// No IP sockets at all: everything goes through the relay.
    #[arg(long, global = true)]
    relay_only: bool,
    /// Map our UDP port on the router with UPnP (searching from the --bind address) and
    /// announce the mapping to iroh as an external address. Needs --bind.
    #[arg(long, global = true)]
    upnp: bool,
    /// Use only this DNS server (iroh's resolver otherwise mixes every adapter's servers).
    #[arg(long, global = true)]
    dns: Option<std::net::SocketAddr>,
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand, Debug)]
enum Cmd {
    /// Print this endpoint's ID and addresses, then exit.
    Id,
    /// Ask the router for a UPnP UDP mapping step by step and print each result.
    Upnp {
        /// Local LAN address to map to.
        local: Ipv4Addr,
    },
    /// Wait for viewers and stream to each.
    Host,
    /// Connect to a host and receive a synthetic stream.
    View {
        id: EndpointId,
        #[arg(long, default_value_t = 20)]
        secs: u32,
        #[arg(long, default_value_t = 60)]
        fps: u32,
        #[arg(long, default_value_t = 12_000)]
        kbps: u32,
        #[arg(long, default_value_t = 120)]
        keyframe_every: u32,
    },
}

#[derive(Debug, Serialize, Deserialize)]
struct Params {
    secs: u32,
    fps: u32,
    kbps: u32,
    keyframe_every: u32,
}

#[derive(Debug, Serialize, Deserialize)]
enum Down {
    Frame { seq: u32, size: u32, key: bool },
    Summary(Summary),
}

#[derive(Debug, Serialize, Deserialize)]
struct Summary {
    sent: u32,
    skipped: u32,
    bytes: u64,
    /// Send start to ack, milliseconds, sorted.
    latencies_ms: Vec<f32>,
}

#[derive(Debug, Serialize, Deserialize)]
struct Ack {
    seq: u32,
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "warn".into()),
        )
        .init();
    let cli = Cli::parse();
    if let Cmd::Upnp { local } = cli.cmd {
        return upnp_probe(local).await;
    }
    let endpoint = bind(&cli).await?;
    report_endpoint(&endpoint);
    match cli.cmd {
        Cmd::Id | Cmd::Upnp { .. } => {}
        Cmd::Host => host(endpoint).await?,
        Cmd::View {
            id,
            secs,
            fps,
            kbps,
            keyframe_every,
        } => {
            let params = Params {
                secs,
                fps,
                kbps,
                keyframe_every,
            };
            view(&endpoint, id, cli.relay.clone(), params).await?;
            endpoint.close().await;
        }
    }
    Ok(())
}

fn load_key(path: Option<&PathBuf>) -> Result<SecretKey> {
    let Some(path) = path else {
        return Ok(SecretKey::generate());
    };
    if let Ok(text) = std::fs::read_to_string(path) {
        return SecretKey::from_str(text.trim()).map_err(|e| anyhow!("bad key file: {e}"));
    }
    let key = SecretKey::generate();
    let hex: String = key.to_bytes().iter().map(|b| format!("{b:02x}")).collect();
    std::fs::write(path, hex).context("writing key file")?;
    Ok(key)
}

async fn bind(cli: &Cli) -> Result<Endpoint> {
    let key = load_key(cli.key.as_ref())?;
    let mut builder = match &cli.relay {
        Some(url) => Endpoint::builder(presets::Minimal)
            .relay_mode(RelayMode::Custom(RelayMap::from(url.clone()))),
        None => Endpoint::builder(presets::N0),
    };
    builder = builder.secret_key(key).alpns(vec![ALPN.to_vec()]);
    if let Some(dns) = cli.dns {
        builder = builder.dns_resolver(iroh::dns::DnsResolver::with_nameserver(dns));
    }
    if cli.relay_only {
        builder = builder.clear_ip_transports();
    } else if let Some(ip) = cli.bind {
        builder = builder
            .clear_ip_transports()
            .bind_addr(SocketAddrV4::new(ip, 0))?;
    }
    let endpoint = builder.bind().await?;
    if cli.upnp {
        let ip = cli.bind.context("--upnp needs --bind")?;
        let port = endpoint
            .bound_sockets()
            .iter()
            .find(|a| a.is_ipv4())
            .context("no IPv4 socket")?
            .port();
        let ext = upnp_map(ip, port).await?;
        println!("UPnP: {ext} -> {ip}:{port}");
        endpoint.add_external_addr(ext).await;
    }
    let started = Instant::now();
    if tokio::time::timeout(Duration::from_secs(10), endpoint.online())
        .await
        .is_err()
    {
        println!("not online after 10 s (no home relay yet)");
    } else {
        println!("online after {:?}", started.elapsed());
    }
    Ok(endpoint)
}

fn report_endpoint(endpoint: &Endpoint) {
    let addr = endpoint.addr();
    println!("endpoint id: {}", endpoint.id());
    for a in addr.addrs.iter() {
        println!("  address: {a:?}");
    }
    use n0_watcher::Watcher;
    match endpoint.net_report().get() {
        Some(report) => println!("  net report: {report:?}"),
        None => println!("  net report: none yet"),
    }
}

/// Prints each change of selected path with the time since `t0`.
fn watch_paths(conn: Connection, t0: Instant, who: &'static str) {
    tokio::spawn(async move {
        let print = |conn: &Connection| match conn.paths().iter().find(|p| p.is_selected()) {
            Some(p) => println!(
                "[{who} +{:>6.0} ms] selected path: {} {:?} rtt {:?}",
                t0.elapsed().as_secs_f64() * 1000.0,
                if p.is_relay() { "RELAY " } else { "DIRECT" },
                p.remote_addr(),
                p.rtt()
            ),
            None => println!("[{who}] no selected path"),
        };
        print(&conn);
        let mut events = conn.path_events();
        while let Some(event) = events.next().await {
            match event {
                PathEvent::Selected { .. } => print(&conn),
                PathEvent::Closed {
                    remote_addr,
                    last_stats,
                    ..
                } => println!(
                    "[{who} +{:>6.0} ms] path closed: {remote_addr:?} rtt {:?} tx {} rx {}",
                    t0.elapsed().as_secs_f64() * 1000.0,
                    last_stats.rtt,
                    last_stats.udp_tx.bytes,
                    last_stats.udp_rx.bytes
                ),
                _ => {}
            }
        }
    });
}

async fn write_msg<T: Serialize>(send: &mut SendStream, msg: &T) -> Result<()> {
    let bytes = postcard::to_stdvec(msg)?;
    send.write_all(&(bytes.len() as u32).to_le_bytes()).await?;
    send.write_all(&bytes).await?;
    Ok(())
}

async fn read_msg<T: for<'de> Deserialize<'de>>(recv: &mut RecvStream) -> Result<Option<T>> {
    let mut len = [0u8; 4];
    match recv.read_exact(&mut len).await {
        Ok(()) => {}
        Err(iroh::endpoint::ReadExactError::FinishedEarly(0)) => return Ok(None),
        Err(e) => return Err(e.into()),
    }
    let mut buf = vec![0u8; u32::from_le_bytes(len) as usize];
    recv.read_exact(&mut buf).await?;
    Ok(Some(postcard::from_bytes(&buf)?))
}

async fn host(endpoint: Endpoint) -> Result<()> {
    println!("waiting for viewers");
    while let Some(incoming) = endpoint.accept().await {
        tokio::spawn(async move {
            let t0 = Instant::now();
            let conn = match async { anyhow::Ok(incoming.accept()?.await?) }.await {
                Ok(conn) => conn,
                Err(e) => return println!("accept failed: {e:#}"),
            };
            println!("viewer {} connected", conn.remote_id());
            watch_paths(conn.clone(), t0, "host");
            if let Err(e) = serve(&conn).await {
                println!("session failed: {e:#}");
            }
            conn.closed().await;
            println!("viewer gone");
        });
    }
    Ok(())
}

async fn serve(conn: &Connection) -> Result<()> {
    let (mut send, mut recv) = conn.accept_bi().await?;
    let params: Params = read_msg(&mut recv).await?.context("no params")?;
    println!("streaming {params:?}");
    let avg = u64::from(params.kbps) * 1000 / 8 / u64::from(params.fps);
    let n = u64::from(params.keyframe_every);
    let p_size = (avg * n / (n + 7)) as u32;
    let k_size = p_size * 8;

    let (ack_tx, mut ack_rx) = tokio::sync::mpsc::unbounded_channel::<(u32, Instant)>();
    tokio::spawn(async move {
        while let Ok(Some(Ack { seq })) = read_msg::<Ack>(&mut recv).await {
            if ack_tx.send((seq, Instant::now())).is_err() {
                break;
            }
        }
    });

    let payload = vec![0x5au8; k_size as usize];
    let interval = Duration::from_secs_f64(1.0 / f64::from(params.fps));
    let mut ticker = tokio::time::interval(interval);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let end = Instant::now() + Duration::from_secs(u64::from(params.secs));
    let mut in_flight: HashMap<u32, Instant> = HashMap::new();
    let mut latencies = Vec::new();
    let (mut seq, mut sent, mut skipped, mut bytes) = (0u32, 0u32, 0u32, 0u64);
    // A keyframe that was skipped is owed on the next frame that goes out.
    let mut key_owed = false;
    while Instant::now() < end {
        ticker.tick().await;
        while let Ok((s, at)) = ack_rx.try_recv() {
            if let Some(t) = in_flight.remove(&s) {
                latencies.push((at - t).as_secs_f32() * 1000.0);
            }
        }
        let key = seq % params.keyframe_every == 0 || key_owed;
        seq += 1;
        if in_flight.len() >= MAX_IN_FLIGHT {
            skipped += 1;
            key_owed |= key;
            continue;
        }
        key_owed = false;
        let size = if key { k_size } else { p_size };
        in_flight.insert(seq, Instant::now());
        write_msg(&mut send, &Down::Frame { seq, size, key }).await?;
        send.write_all(&payload[..size as usize]).await?;
        sent += 1;
        bytes += u64::from(size);
    }
    // Collect the last acks.
    let deadline = Instant::now() + Duration::from_secs(2);
    while !in_flight.is_empty() && Instant::now() < deadline {
        if let Ok(Some((s, at))) = tokio::time::timeout(Duration::from_millis(200), ack_rx.recv()).await {
            if let Some(t) = in_flight.remove(&s) {
                latencies.push((at - t).as_secs_f32() * 1000.0);
            }
        }
    }
    latencies.sort_by(f32::total_cmp);
    write_msg(
        &mut send,
        &Down::Summary(Summary {
            sent,
            skipped,
            bytes,
            latencies_ms: latencies,
        }),
    )
    .await?;
    send.finish()?;
    Ok(())
}

async fn view(endpoint: &Endpoint, id: EndpointId, relay: Option<RelayUrl>, params: Params) -> Result<()> {
    let addr = match relay {
        Some(url) => EndpointAddr::from_parts(id, [TransportAddr::Relay(url)]),
        None => EndpointAddr::from(id),
    };
    let t0 = Instant::now();
    let conn = endpoint.connect(addr, ALPN).await?;
    println!("connected in {:?}", t0.elapsed());
    watch_paths(conn.clone(), t0, "view");
    let (mut send, mut recv) = conn.open_bi().await?;
    write_msg(&mut send, &params).await?;

    let mut buf = vec![0u8; 4 * 1024 * 1024];
    let (mut frames, mut keys, mut bytes) = (0u32, 0u32, 0u64);
    let mut first: Option<Instant> = None;
    let mut last = Instant::now();
    let mut gaps: VecDeque<f32> = VecDeque::new();
    let mut max_gap = 0f32;
    let summary = loop {
        match read_msg::<Down>(&mut recv).await? {
            Some(Down::Frame { seq, size, key }) => {
                recv.read_exact(&mut buf[..size as usize]).await?;
                write_msg(&mut send, &Ack { seq }).await?;
                let now = Instant::now();
                if first.is_some() {
                    let gap = (now - last).as_secs_f32() * 1000.0;
                    max_gap = max_gap.max(gap);
                    gaps.push_back(gap);
                }
                first.get_or_insert(now);
                last = now;
                frames += 1;
                keys += u32::from(key);
                bytes += u64::from(size);
            }
            Some(Down::Summary(s)) => break s,
            None => return Err(anyhow!("stream ended without a summary")),
        }
    };
    let span = (last - first.unwrap_or(last)).as_secs_f64().max(0.001);
    let pct = |p: f64| -> f32 {
        let l = &summary.latencies_ms;
        if l.is_empty() {
            return f32::NAN;
        }
        l[((l.len() - 1) as f64 * p).round() as usize]
    };
    let mut sorted_gaps: Vec<f32> = gaps.into_iter().collect();
    sorted_gaps.sort_by(f32::total_cmp);
    let gap_p99 = sorted_gaps
        .get(((sorted_gaps.len().max(1) - 1) as f64 * 0.99) as usize)
        .copied()
        .unwrap_or(0.0);
    println!("--- result ---");
    println!(
        "received {frames} frames ({keys} key) in {span:.1} s = {:.1} fps, {:.2} Mbit/s",
        f64::from(frames) / span,
        bytes as f64 * 8.0 / span / 1e6
    );
    println!(
        "host: sent {} skipped {} ({:.1}%)",
        summary.sent,
        summary.skipped,
        f64::from(summary.skipped) * 100.0 / f64::from((summary.sent + summary.skipped).max(1))
    );
    println!(
        "frame send->ack ms: p50 {:.1} p95 {:.1} p99 {:.1} max {:.1}",
        pct(0.5),
        pct(0.95),
        pct(0.99),
        pct(1.0)
    );
    println!("inter-arrival ms: p99 {gap_p99:.1} max {max_gap:.1}");
    if let Some(p) = conn.paths().iter().find(|p| p.is_selected()) {
        println!(
            "final path: {} {:?} rtt {:?}",
            if p.is_relay() { "RELAY" } else { "DIRECT" },
            p.remote_addr(),
            p.rtt()
        );
    }
    conn.close(0u32.into(), b"done");
    Ok(())
}

async fn upnp_probe(local: Ipv4Addr) -> Result<()> {
    use igd_next::{aio::tokio::search_gateway, PortMappingProtocol, SearchOptions};
    let sock = std::net::UdpSocket::bind((local, 0))?;
    let port = sock.local_addr()?.port();
    for (name, bind) in [("0.0.0.0", None), ("lan", Some(std::net::SocketAddr::new(local.into(), 0)))] {
        let mut opts = SearchOptions::default();
        opts.timeout = Some(Duration::from_secs(3));
        if let Some(b) = bind {
            opts.bind_addr = b;
        }
        match search_gateway(opts).await {
            Err(e) => println!("search ({name}): FAILED {e}"),
            Ok(gw) => {
                println!("search ({name}): found {} root {}", gw.addr, gw.root_url);
                println!("  external ip: {:?}", gw.get_external_ip().await);
                let local_addr = std::net::SocketAddr::new(local.into(), port);
                let any = gw
                    .add_any_port(PortMappingProtocol::UDP, local_addr, 120, "peet spike any")
                    .await;
                println!("  AddAnyPortMapping: {any:?}");
                if let Ok(p) = any {
                    let _ = gw.remove_port(PortMappingProtocol::UDP, p).await;
                }
                let fixed = gw
                    .add_port(PortMappingProtocol::UDP, port, local_addr, 120, "peet spike fixed")
                    .await;
                println!("  AddPortMapping ext={port}: {fixed:?}");
                if fixed.is_ok() {
                    let _ = gw.remove_port(PortMappingProtocol::UDP, port).await;
                }
                let fixed0 = gw
                    .add_port(PortMappingProtocol::UDP, port, local_addr, 0, "peet spike fixed")
                    .await;
                println!("  AddPortMapping ext={port} lease=0: {fixed0:?}");
                if fixed0.is_ok() {
                    let _ = gw.remove_port(PortMappingProtocol::UDP, port).await;
                }
                break;
            }
        }
    }
    Ok(())
}

/// Maps `local:port` on the router (UDP, 1 hour) and returns the external address.
async fn upnp_map(local: Ipv4Addr, port: u16) -> Result<std::net::SocketAddr> {
    use igd_next::{aio::tokio::search_gateway, PortMappingProtocol, SearchOptions};
    let mut opts = SearchOptions::default();
    opts.timeout = Some(Duration::from_secs(3));
    opts.bind_addr = std::net::SocketAddr::new(local.into(), 0);
    let gw = search_gateway(opts).await.context("UPnP gateway search")?;
    let ext_ip = gw.get_external_ip().await.context("UPnP external IP")?;
    let local_addr = std::net::SocketAddr::new(local.into(), port);
    let ext_port = match gw
        .add_port(PortMappingProtocol::UDP, port, local_addr, 3600, "peetconnect spike")
        .await
    {
        Ok(()) => port,
        Err(_) => gw
            .add_any_port(PortMappingProtocol::UDP, local_addr, 3600, "peetconnect spike")
            .await
            .context("UPnP add port")?,
    };
    Ok(std::net::SocketAddr::new(ext_ip, ext_port))
}
