//! The iroh endpoint for connections that do not go over Tailscale.
//!
//! iroh dials by ed25519 key: it tries the addresses it is given and the ones it learns,
//! punches through NAT when it can and otherwise forwards packets through a relay. Our endpoint
//! ID is the device key ([`crate::identity`]), so the key a peer dials is the key it
//! authenticates. Setup follows the M9 spike (docs/PLAN.md):
//!
//! - Our relay only. n0's relays and discovery are off (`presets::Minimal`).
//! - One IPv4 socket bound to the default-route address, so iroh never offers the Tailscale,
//!   WireGuard or Hyper-V adapters as direct candidates. Between two tailnet machines it would
//!   otherwise go "direct" over Tailscale.
//! - Host names resolve through the operating system. iroh's own resolver asks every
//!   adapter's DNS server, and a VPN's server can answer with an address that is unreachable
//!   from here.
//! - No captive-portal check. It fetches `http://<relay>/generate_204`, and a reverse proxy
//!   that redirects all plain HTTP to HTTPS (Dokploy's Traefik does, ahead of any router we
//!   can add) makes it report a portal. With one relay of our own it adds nothing: behind a
//!   real portal the relay connection fails anyway.
//! - No iroh port mapper. It searches for the router from 0.0.0.0, and on a Windows machine
//!   with several adapters the search leaves by the wrong one. A host maps its port itself
//!   ([`BrokerEndpoint::keep_port_mapped`]), searching from the address the endpoint is bound
//!   to.

use std::future::Future;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, SocketAddrV4, UdpSocket};
use std::pin::Pin;
use std::time::Duration;

use iroh::dns::{BoxIter, DnsError, DnsResolver, Resolver, TxtRecordData};
use iroh::endpoint::{presets, IdleTimeout, NetReportConfig, QuicTransportConfig, VarInt};
use iroh::{EndpointAddr, RelayMap, RelayMode, SecretKey, TransportAddr, Watcher as _};
use tokio::sync::watch;

pub use iroh::RelayUrl;

use crate::{Connection, DeviceKey, PublicKey, Result, TransportError, IDLE_TIMEOUT, KEEP_ALIVE};

/// ALPN for PeetConnect over iroh. The protocol version travels in the hello, as it does on
/// the Tailscale path, so a version mismatch gets a readable rejection instead of a TLS error.
pub const ALPN: &[u8] = b"peetconnect";

/// The host's default UDP port for its iroh endpoint, next to the QUIC port (7735).
pub const DEFAULT_PORT: u16 = 7736;

/// How long a dial may take before we give up on it.
pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);

/// How to set up an iroh endpoint.
#[derive(Debug, Clone, Default)]
pub struct BrokerOptions {
    /// The relay to use. `None` means direct connections only.
    pub relay: Option<RelayUrl>,
    /// UDP port to bind; 0 picks one.
    pub port: u16,
    /// No IP sockets: every packet goes through the relay. For testing.
    pub relay_only: bool,
}

/// The endpoint's link to its relay.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RelayState {
    /// No relay configured.
    Disabled,
    /// Not connected yet, and no attempt has failed.
    Connecting,
    Connected,
    /// The relay turned us away: our key is not registered with the broker.
    Refused(String),
    /// The last attempt failed for another reason. iroh keeps retrying.
    Failed(String),
}

impl std::fmt::Display for RelayState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Disabled => f.write_str("no relay"),
            Self::Connecting => f.write_str("connecting"),
            Self::Connected => f.write_str("connected"),
            Self::Refused(reason) => write!(f, "refused: {reason}"),
            Self::Failed(err) => write!(f, "failed: {err}"),
        }
    }
}

/// An iroh endpoint presenting a device key.
#[derive(Debug)]
pub struct BrokerEndpoint {
    inner: iroh::Endpoint,
    relay: Option<RelayUrl>,
    relay_state: watch::Receiver<RelayState>,
}

impl BrokerEndpoint {
    /// Binds an endpoint. A host passes `accept = true` to take incoming connections; a client
    /// endpoint only dials.
    pub async fn bind(key: &DeviceKey, opts: &BrokerOptions, accept: bool) -> Result<Self> {
        let relay_mode = match &opts.relay {
            Some(url) => RelayMode::Custom(RelayMap::from(url.clone())),
            None => RelayMode::Disabled,
        };
        let mut builder = iroh::Endpoint::builder(presets::Minimal)
            .secret_key(SecretKey::from_bytes(key.seed()))
            .relay_mode(relay_mode)
            .dns_resolver(DnsResolver::custom(SystemResolver))
            .transport_config(transport_config())
            .net_report_config(net_report_config())
            .clear_ip_transports();
        if accept {
            builder = builder.alpns(vec![ALPN.to_vec()]);
        }
        if !opts.relay_only {
            let ip = default_route_ipv4().unwrap_or(Ipv4Addr::UNSPECIFIED);
            builder = builder
                .bind_addr(SocketAddrV4::new(ip, opts.port))
                .map_err(|e| TransportError::Bind(e.to_string()))?;
        }
        let inner = builder
            .bind()
            .await
            .map_err(|e| TransportError::Bind(e.to_string()))?;
        let relay_state = watch_relay(&inner, opts.relay.is_some());
        Ok(Self {
            inner,
            relay: opts.relay.clone(),
            relay_state,
        })
    }

    /// Our endpoint ID, which is the device key's public half.
    pub fn id(&self) -> PublicKey {
        PublicKey::from_bytes(*self.inner.id().as_bytes())
    }

    /// The local UDP sockets.
    pub fn local_addrs(&self) -> Vec<SocketAddr> {
        self.inner.bound_sockets()
    }

    pub fn relay(&self) -> Option<&RelayUrl> {
        self.relay.as_ref()
    }

    /// Resolves once the endpoint is connected to its relay. Never resolves without one.
    pub async fn online(&self) {
        self.inner.online().await;
    }

    /// The relay link, updated as it changes.
    pub fn relay_state(&self) -> watch::Receiver<RelayState> {
        self.relay_state.clone()
    }

    /// Tells iroh the network may have changed, so it re-probes and redials the relay now
    /// rather than at the end of its backoff (up to 16 s). Useful right after registering,
    /// when the relay has just started admitting our key.
    pub async fn network_changed(&self) {
        self.inner.network_change().await;
    }

    /// Maps the endpoint's UDP port on the router with UPnP and offers the mapped address
    /// to peers, renewing the mapping until `stop` resolves; then removes it. `report` hears
    /// the external address whenever it changes (`None` while there is no mapping).
    ///
    /// Direct connections need one side reachable from outside, and a router mapping is how
    /// a host on a home network gets there. Failures are not errors: without a mapping peers
    /// still punch through when the NATs allow, or use the relay.
    pub async fn keep_port_mapped(
        &self,
        stop: impl Future<Output = ()>,
        mut report: impl FnMut(Option<SocketAddr>),
    ) {
        let local = self.local_addrs().into_iter().find_map(|a| match a {
            SocketAddr::V4(v4) if !v4.ip().is_unspecified() => Some(v4),
            _ => None,
        });
        let Some(local) = local else {
            tracing::info!("not mapping a router port: the endpoint is not bound to a LAN address");
            return;
        };
        let mut current: Option<crate::upnp::PortMapping> = None;
        tokio::select! {
            () = self.map_port_loop(local, &mut current, &mut report) => {}
            () = stop => {}
        }
        if let Some(mapping) = current.take() {
            self.inner.remove_external_addr(&mapping.external()).await;
            mapping.remove().await;
        }
    }

    async fn map_port_loop(
        &self,
        local: SocketAddrV4,
        current: &mut Option<crate::upnp::PortMapping>,
        report: &mut impl FnMut(Option<SocketAddr>),
    ) {
        let mut failures = 0u32;
        loop {
            if let Some(mapping) = current.as_mut() {
                tokio::time::sleep(crate::upnp::RENEW_EVERY).await;
                match mapping.renew().await {
                    Ok(()) => continue,
                    Err(err) => {
                        let old = mapping.external();
                        tracing::info!(%err, external = %old, "UPnP renewal failed; mapping again");
                        self.inner.remove_external_addr(&old).await;
                        *current = None;
                        report(None);
                    }
                }
            }
            match crate::upnp::PortMapping::create(local).await {
                Ok(mapping) => {
                    failures = 0;
                    tracing::info!(external = %mapping.external(), %local, "router port mapped with UPnP");
                    self.inner.add_external_addr(mapping.external()).await;
                    report(Some(mapping.external()));
                    *current = Some(mapping);
                }
                Err(err) => {
                    // Most networks without UPnP stay that way; say so once, then quietly
                    // retry in case the router comes back or the network changes.
                    if failures == 0 {
                        tracing::info!(%err, "no UPnP port mapping; direct connections may need the relay");
                    } else {
                        tracing::debug!(%err, "UPnP port mapping still failing");
                    }
                    failures += 1;
                    tokio::time::sleep(crate::upnp::RETRY_AFTER).await;
                }
            }
        }
    }

    /// Waits for the next incoming connection. `None` once the endpoint is closed.
    pub async fn accept(&self) -> Option<Incoming> {
        self.inner.accept().await.map(Incoming)
    }

    /// Dials a peer by key, trying `addrs` directly and our relay.
    pub async fn connect(&self, key: PublicKey, addrs: &[SocketAddr]) -> Result<Connection> {
        let id = iroh::PublicKey::from_bytes(key.as_bytes())
            .map_err(|e| TransportError::Connect(format!("bad key {key}: {e}")))?;
        let mut target = EndpointAddr::from_parts(id, addrs.iter().copied().map(TransportAddr::Ip));
        if let Some(relay) = &self.relay {
            target = target.with_relay_url(relay.clone());
        }
        if target.is_empty() {
            return Err(TransportError::Connect(
                "no relay configured and no address given for the host".into(),
            ));
        }
        let connection = tokio::time::timeout(CONNECT_TIMEOUT, self.inner.connect(target, ALPN))
            .await
            .map_err(|_| TransportError::Connect("timed out".into()))?
            .map_err(|e| TransportError::Connect(e.to_string()))?;
        Ok(Connection::Iroh(connection))
    }

    /// Closes every connection and the sockets.
    pub async fn close(&self) {
        self.inner.close().await;
    }

    /// A handle that keeps this endpoint alive and closes it gracefully when dropped.
    pub fn into_guard(self) -> crate::EndpointGuard {
        crate::EndpointGuard::Iroh(std::sync::Arc::new(self))
    }
}

impl Drop for BrokerEndpoint {
    fn drop(&mut self) {
        // iroh wants an orderly close: dropping an open endpoint aborts it and logs an error.
        // A failed dial drops the endpoint on its way out, so this has to cover every path.
        if !self.inner.is_closed() {
            let endpoint = self.inner.clone();
            close_in_background(async move { endpoint.close().await });
        }
    }
}

/// Runs `close` on the current runtime, if there is one, where [`finish_closing`] finds it.
pub(crate) fn close_in_background(close: impl std::future::Future<Output = ()> + Send + 'static) {
    if let Ok(runtime) = tokio::runtime::Handle::try_current() {
        let task = runtime.spawn(close);
        let mut closing = CLOSING.lock().expect("closing list poisoned");
        closing.retain(|task| !task.is_finished());
        closing.push(task);
    }
}

/// Closes started when an endpoint was dropped, for [`finish_closing`].
static CLOSING: std::sync::Mutex<Vec<tokio::task::JoinHandle<()>>> =
    std::sync::Mutex::new(Vec::new());

/// Waits, at most `limit`, for dropped endpoints to finish closing. A short-lived process (the
/// CLI) calls this before it exits; otherwise the runtime shuts down under the close and iroh
/// logs an error.
pub async fn finish_closing(limit: Duration) {
    let tasks = std::mem::take(&mut *CLOSING.lock().expect("closing list poisoned"));
    let _ = tokio::time::timeout(limit, async {
        for task in tasks {
            let _ = task.await;
        }
    })
    .await;
}

/// A connection attempt that has not finished its handshake.
#[derive(Debug)]
pub struct Incoming(iroh::endpoint::Incoming);

impl Incoming {
    /// The address the attempt came from, for logs.
    pub fn remote(&self) -> String {
        format!("{:?}", self.0.remote_addr())
    }

    /// Completes the handshake.
    pub async fn accept(self) -> Result<Connection> {
        let accepting = self
            .0
            .accept()
            .map_err(|e| TransportError::Connect(e.to_string()))?;
        let connection = accepting
            .await
            .map_err(|e| TransportError::Connect(e.to_string()))?;
        Ok(Connection::Iroh(connection))
    }
}

/// Follows iroh's home-relay status in a watch channel. The task ends when the endpoint closes.
fn watch_relay(endpoint: &iroh::Endpoint, configured: bool) -> watch::Receiver<RelayState> {
    let (tx, rx) = watch::channel(if configured {
        RelayState::Connecting
    } else {
        RelayState::Disabled
    });
    if !configured {
        return rx;
    }
    let mut status = endpoint.home_relay_status();
    let endpoint = endpoint.clone();
    tokio::spawn(async move {
        loop {
            let _ = tx.send(summarise(&status.get()));
            tokio::select! {
                () = endpoint.closed() => break,
                changed = status.updated() => if changed.is_err() { break },
            }
        }
    });
    rx
}

fn summarise(relays: &[iroh::endpoint::RelayStatus]) -> RelayState {
    let Some(relay) = relays.first() else {
        return RelayState::Connecting;
    };
    if relay.is_connected() {
        RelayState::Connected
    } else if let Some(reason) = relay.auth_denied_reason() {
        RelayState::Refused(reason.to_string())
    } else if let Some(err) = relay.last_error() {
        RelayState::Failed(err.to_string())
    } else {
        RelayState::Connecting
    }
}

fn net_report_config() -> NetReportConfig {
    let mut config = NetReportConfig::default();
    config.captive_portal_check = false;
    config
}

fn transport_config() -> QuicTransportConfig {
    QuicTransportConfig::builder()
        .max_idle_timeout(Some(
            IdleTimeout::try_from(IDLE_TIMEOUT).expect("idle timeout fits"),
        ))
        .keep_alive_interval(KEEP_ALIVE)
        .stream_receive_window(VarInt::from_u32(16 * 1024 * 1024))
        .receive_window(VarInt::from_u32(64 * 1024 * 1024))
        .send_window(64 * 1024 * 1024)
        .max_concurrent_uni_streams(VarInt::from_u32(64))
        .max_concurrent_bidi_streams(VarInt::from_u32(16))
        .build()
}

/// The IPv4 address this machine uses to reach the internet: the source address the OS picks
/// for a public destination. Connecting a UDP socket sends nothing. `None` when there is no
/// route, or when the route goes through Tailscale (an exit node), since binding there would
/// defeat the point.
pub fn default_route_ipv4() -> Option<Ipv4Addr> {
    let socket = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).ok()?;
    socket.connect((Ipv4Addr::new(1, 1, 1, 1), 53)).ok()?;
    match socket.local_addr().ok()?.ip() {
        IpAddr::V4(ip) if !ip.is_unspecified() && !crate::is_tailscale_ip(IpAddr::V4(ip)) => {
            Some(ip)
        }
        _ => None,
    }
}

type BoxFuture<T> = Pin<Box<dyn std::future::Future<Output = T> + Send + 'static>>;

/// Resolves host names with the operating system's resolver.
#[derive(Debug, Clone, Copy)]
struct SystemResolver;

impl SystemResolver {
    async fn lookup(host: String) -> std::result::Result<Vec<IpAddr>, DnsError> {
        tokio::net::lookup_host((host.as_str(), 0))
            .await
            .map(|addrs| addrs.map(|a| a.ip()).collect())
            .map_err(|e| DnsError::from(n0_error::AnyError::from(e)))
    }
}

impl Resolver for SystemResolver {
    fn lookup_ipv4(
        &self,
        host: String,
    ) -> BoxFuture<std::result::Result<BoxIter<Ipv4Addr>, DnsError>> {
        Box::pin(async move {
            let ips = Self::lookup(host).await?;
            let v4 = ips.into_iter().filter_map(|ip| match ip {
                IpAddr::V4(v4) => Some(v4),
                IpAddr::V6(_) => None,
            });
            Ok(Box::new(v4) as BoxIter<Ipv4Addr>)
        })
    }

    fn lookup_ipv6(
        &self,
        host: String,
    ) -> BoxFuture<std::result::Result<BoxIter<Ipv6Addr>, DnsError>> {
        Box::pin(async move {
            let ips = Self::lookup(host).await?;
            let v6 = ips.into_iter().filter_map(|ip| match ip {
                IpAddr::V6(v6) => Some(v6),
                IpAddr::V4(_) => None,
            });
            Ok(Box::new(v6) as BoxIter<Ipv6Addr>)
        })
    }

    fn lookup_txt(
        &self,
        _host: String,
    ) -> BoxFuture<std::result::Result<BoxIter<TxtRecordData>, DnsError>> {
        // Only DNS discovery reads TXT records, and discovery is off.
        Box::pin(async {
            Err(DnsError::from(n0_error::AnyError::from(
                "TXT lookups are not supported",
            )))
        })
    }

    fn clear_cache(&self) {}

    fn reset(&self) -> Box<dyn Resolver> {
        Box::new(*self)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{accept_bi, open_bi};
    use peet_proto::{ControlMessage, StreamKind};

    #[tokio::test]
    async fn direct_round_trip_over_iroh() {
        let host_key = DeviceKey::generate().unwrap();
        let client_key = DeviceKey::generate().unwrap();
        let (host_public, client_public) = (host_key.public(), client_key.public());
        let opts = BrokerOptions::default();
        let host = BrokerEndpoint::bind(&host_key, &opts, true).await.unwrap();
        assert_eq!(host.id(), host_public);
        let host_addrs = host.local_addrs();
        let server = tokio::spawn(async move {
            let connection = host.accept().await.unwrap().accept().await.unwrap();
            assert_eq!(connection.peer_key(), Some(client_public));
            assert!(matches!(connection.path(), crate::Path::Direct(_)));
            let binding = connection.channel_binding().unwrap();
            let (kind, mut send, mut recv) = accept_bi(&connection).await.unwrap();
            assert_eq!(kind, StreamKind::Control);
            let msg: ControlMessage = recv.recv().await.unwrap().unwrap();
            assert_eq!(msg, ControlMessage::Ping { nonce: 3 });
            send.send(&ControlMessage::Pong { nonce: 3 }).await.unwrap();
            send.finish().unwrap();
            let _ = connection.closed().await;
            host.close().await;
            binding
        });
        let client = BrokerEndpoint::bind(&client_key, &opts, false)
            .await
            .unwrap();
        let connection = client.connect(host_public, &host_addrs).await.unwrap();
        assert_eq!(connection.peer_key(), Some(host_public));
        let binding = connection.channel_binding().unwrap();
        let (mut send, mut recv) = open_bi(&connection, StreamKind::Control).await.unwrap();
        send.send(&ControlMessage::Ping { nonce: 3 }).await.unwrap();
        let reply: ControlMessage = recv.recv().await.unwrap().unwrap();
        assert_eq!(reply, ControlMessage::Pong { nonce: 3 });
        assert!(recv.recv::<ControlMessage>().await.unwrap().is_none());
        connection.close(0, b"done");
        assert_eq!(
            server.await.unwrap(),
            binding,
            "both ends export the same binding"
        );
        client.close().await;
    }

    #[tokio::test]
    async fn dial_without_relay_or_address_fails_fast() {
        let key = DeviceKey::generate().unwrap();
        let client = BrokerEndpoint::bind(&key, &BrokerOptions::default(), false)
            .await
            .unwrap();
        let err = client.connect(key.public(), &[]).await.unwrap_err();
        assert!(matches!(err, TransportError::Connect(_)), "{err}");
        client.close().await;
    }
}
