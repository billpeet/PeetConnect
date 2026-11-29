//! Choosing a path to a host and dialling it: Tailscale when the host is on the tailnet and
//! answers quickly, otherwise the broker (a direct iroh path, or its relay).

use std::net::SocketAddr;
use std::sync::{Arc, Weak};
use std::time::Duration;

use peet_transport::broker_api::{DeviceKind, HostId, HostInfo};
use peet_transport::{
    BrokerEndpoint, BrokerOptions, Connection, DeviceKey, Directory, DirectoryError, EndpointGuard,
    PublicKey, RelayUrl,
};

use crate::config::BrokerConfig;
use crate::known::{KnownHost, KnownHosts};
use crate::{ConnectError, ConnectOptions, Target, Via};

/// How long Tailscale gets to answer before the broker is tried instead, when there is one.
pub const TAILNET_FALLBACK: Duration = Duration::from_secs(3);

/// A transport connection, before the PeetConnect handshake.
pub(crate) struct Dialled {
    pub endpoint: EndpointGuard,
    pub connection: Connection,
    /// The host's tailnet address, when this went over Tailscale (or plain QUIC).
    pub tailnet: Option<SocketAddr>,
    /// What the directory said about the host, when it was asked.
    pub directory: Option<HostInfo>,
    /// The key the host must present, when we know it in advance.
    pub expect_key: Option<PublicKey>,
    /// Reached through the broker with no key pinned from before.
    pub first_contact: bool,
}

pub(crate) async fn dial(
    target: &Target,
    opts: &ConnectOptions,
    key: &Arc<DeviceKey>,
    known: &KnownHosts,
) -> Result<Dialled, ConnectError> {
    let pinned: Option<&KnownHost> = match target {
        Target::Tailnet(addr) => known.by_tailnet(*addr),
        Target::Device { key, .. } => known.by_key(*key),
        Target::Id(id) => known.by_id(*id),
    };
    let pinned_key = pinned.and_then(KnownHost::public_key);
    let tailnet = match target {
        Target::Tailnet(addr) => Some(*addr),
        _ => pinned.and_then(|h| h.tailnet),
    };
    let broker_possible = match target {
        Target::Id(_) => opts.broker.is_some(),
        Target::Device { addrs, .. } => opts.broker.is_some() || !addrs.is_empty(),
        Target::Tailnet(_) => opts.broker.is_some() && pinned_key.is_some(),
    };

    match opts.via {
        Via::Tailscale => {
            let addr = tailnet.ok_or_else(|| {
                ConnectError::NoRoute(format!("no Tailscale address is known for {target}"))
            })?;
            return dial_tailnet(addr, key, None).await;
        }
        Via::Broker if !broker_possible => {
            return Err(match (target, &opts.broker) {
                (_, None) => ConnectError::NoBroker,
                _ => ConnectError::NoRoute(format!(
                    "{target} has not been reached over Tailscale yet, so its key is not known"
                )),
            });
        }
        Via::Broker => {}
        Via::Auto => {
            if let Some(addr) = tailnet {
                if !broker_possible {
                    return dial_tailnet(addr, key, None).await;
                }
                if tailnet_online(addr).await {
                    match dial_tailnet(addr, key, Some(TAILNET_FALLBACK)).await {
                        Ok(dialled) => return Ok(dialled),
                        Err(err) => {
                            tracing::info!(%addr, %err, "Tailscale did not answer; trying the broker");
                        }
                    }
                } else {
                    tracing::info!(%addr, "not online on the tailnet; using the broker");
                }
            }
        }
    }
    Box::pin(dial_broker(target, opts, key, pinned_key)).await
}

async fn dial_tailnet(
    addr: SocketAddr,
    key: &DeviceKey,
    limit: Option<Duration>,
) -> Result<Dialled, ConnectError> {
    let connect = peet_transport::connect(addr, key);
    let (endpoint, connection) = match limit {
        Some(limit) => tokio::time::timeout(limit, connect).await.map_err(|_| {
            ConnectError::Transport(peet_transport::TransportError::Connect("timed out".into()))
        })??,
        None => connect.await?,
    };
    Ok(Dialled {
        endpoint,
        connection,
        tailnet: Some(addr),
        directory: None,
        expect_key: None,
        first_contact: false,
    })
}

/// Whether Tailscale says the host at `addr` is online. Addresses outside the tailnet (a LAN
/// or loopback address) are simply tried.
async fn tailnet_online(addr: SocketAddr) -> bool {
    if !peet_transport::is_tailscale_ip(addr.ip()) {
        return true;
    }
    let api = peet_tailscale::LocalApi::new();
    let Ok(Ok(status)) = tokio::time::timeout(Duration::from_secs(1), api.status()).await else {
        return false;
    };
    if !status.is_running() {
        return false;
    }
    let ip = addr.ip().to_string();
    status.self_node.tailscale_ips.contains(&ip)
        || status
            .peer
            .values()
            .any(|p| p.online && p.tailscale_ips.contains(&ip))
}

async fn dial_broker(
    target: &Target,
    opts: &ConnectOptions,
    key: &Arc<DeviceKey>,
    pinned: Option<PublicKey>,
) -> Result<Dialled, ConnectError> {
    let relay = opts.broker.as_ref().map(BrokerConfig::relay).transpose()?;
    let directory = match &opts.broker {
        Some(broker) => Some(BrokerClient::new(broker, key)?),
        None => None,
    };
    let (host, addrs, info) = match target {
        Target::Id(id) => {
            let directory = directory.as_ref().ok_or(ConnectError::NoBroker)?;
            let info = match directory.host(*id).await {
                Ok(info) => info,
                // A host that enrolled again has a new ID; find it by the key we pinned.
                Err(ConnectError::UnknownHost(_)) if pinned.is_some() => {
                    let pinned = pinned.expect("checked");
                    directory.host_by_key(pinned).await?
                }
                Err(err) => return Err(err),
            };
            let presented: PublicKey = info.key.parse().map_err(|_| {
                ConnectError::Broker(format!("the broker gave a malformed key for {id}"))
            })?;
            if let Some(expected) = pinned {
                if presented != expected {
                    return Err(ConnectError::WrongHost {
                        expected,
                        presented,
                    });
                }
            }
            (presented, Vec::new(), Some(info))
        }
        Target::Device { key: host, addrs } => {
            let info = match &directory {
                Some(directory) => match directory.host_by_key(*host).await {
                    Ok(info) => Some(info),
                    // Not registered with this broker: only the given addresses can work.
                    Err(ConnectError::UnknownHost(_)) if !addrs.is_empty() => None,
                    Err(err) => return Err(err),
                },
                None => None,
            };
            (*host, addrs.clone(), info)
        }
        Target::Tailnet(_) => {
            let host = pinned.ok_or_else(|| ConnectError::NoRoute(format!("{target}")))?;
            let directory = directory.as_ref().ok_or(ConnectError::NoBroker)?;
            let info = directory.host_by_key(host).await?;
            (host, Vec::new(), Some(info))
        }
    };
    if let Some(info) = &info {
        if !info.online {
            return Err(ConnectError::Offline {
                name: info.name.clone(),
                id: info.id,
            });
        }
    }
    let endpoint = shared_endpoint(key, relay, opts.relay_only).await?;
    let addrs = if opts.relay_only { &[][..] } else { &addrs[..] };
    let connection = endpoint.connect(host, addrs).await?;
    Ok(Dialled {
        endpoint: EndpointGuard::Iroh(endpoint),
        connection,
        tailnet: None,
        directory: info,
        expect_key: Some(host),
        first_contact: pinned.is_none(),
    })
}

/// The directory, as this device. Registers the device the first time a lookup is refused
/// for want of it, with the enrolment token from the settings.
pub(crate) struct BrokerClient {
    directory: Directory,
    token: Option<String>,
    name: String,
}

impl BrokerClient {
    /// The device registers under this machine's name, whichever program (viewer, CLI, MCP)
    /// happens to register it: they share the key.
    pub fn new(broker: &BrokerConfig, key: &DeviceKey) -> Result<Self, ConnectError> {
        let directory =
            Directory::new(&broker.url, key).map_err(|e| ConnectError::Broker(e.to_string()))?;
        Ok(Self {
            directory,
            token: broker.token.clone(),
            name: gethostname::gethostname().to_string_lossy().into_owned(),
        })
    }

    pub async fn host(&self, id: HostId) -> Result<HostInfo, ConnectError> {
        let result = self.directory.host(id).await;
        let result = match result {
            Err(err) if err.status() == Some(403) => {
                self.register().await?;
                self.directory.host(id).await
            }
            other => other,
        };
        result.map_err(|err| match err.status() {
            Some(404) => ConnectError::UnknownHost(Some(id)),
            _ => broker_error(&err),
        })
    }

    pub async fn host_by_key(&self, key: PublicKey) -> Result<HostInfo, ConnectError> {
        let result = match self.directory.host_by_key(key).await {
            Err(err) if err.status() == Some(403) => {
                self.register().await?;
                self.directory.host_by_key(key).await
            }
            other => other,
        };
        result.map_err(|err| match err.status() {
            Some(404) => ConnectError::UnknownHost(None),
            _ => broker_error(&err),
        })
    }

    /// Registers this device as a viewer.
    pub async fn register(&self) -> Result<(), ConnectError> {
        match self
            .directory
            .register(DeviceKind::Viewer, &self.name, self.token.as_deref())
            .await
        {
            Ok(_) => {
                tracing::info!(
                    broker = self.directory.url(),
                    "registered this device with the broker"
                );
                Ok(())
            }
            Err(err) if err.status() == Some(403) => Err(ConnectError::NotRegistered {
                url: self.directory.url().to_string(),
                message: match &err {
                    DirectoryError::Refused { message, .. } => message.clone(),
                    other => other.to_string(),
                },
            }),
            Err(err) => Err(broker_error(&err)),
        }
    }
}

fn broker_error(err: &DirectoryError) -> ConnectError {
    ConnectError::Broker(err.to_string())
}

/// One iroh endpoint per device key and relay in this process, shared by every session using
/// it. Two endpoints with one key would fight over the relay: the relay keeps only the newest
/// connection for a key, so the other's relayed traffic would stop. (Separate processes still
/// do that; see the plan.)
async fn shared_endpoint(
    key: &DeviceKey,
    relay: Option<RelayUrl>,
    relay_only: bool,
) -> Result<Arc<BrokerEndpoint>, ConnectError> {
    type Entry = (PublicKey, Option<RelayUrl>, bool, Weak<BrokerEndpoint>);
    static ENDPOINTS: tokio::sync::Mutex<Vec<Entry>> = tokio::sync::Mutex::const_new(Vec::new());
    let public = key.public();
    let mut endpoints = ENDPOINTS.lock().await;
    endpoints.retain(|(.., weak)| weak.strong_count() > 0);
    if let Some(endpoint) = endpoints
        .iter()
        .find(|(k, r, o, _)| *k == public && *r == relay && *o == relay_only)
        .and_then(|(.., weak)| weak.upgrade())
    {
        return Ok(endpoint);
    }
    let options = BrokerOptions {
        relay: relay.clone(),
        port: 0,
        relay_only,
    };
    let endpoint = Arc::new(BrokerEndpoint::bind(key, &options, false).await?);
    endpoints.push((public, relay, relay_only, Arc::downgrade(&endpoint)));
    Ok(endpoint)
}

/// Registers this device with the broker as a viewer (a known key needs no token).
pub async fn register(broker: &BrokerConfig, key: &DeviceKey) -> Result<(), ConnectError> {
    BrokerClient::new(broker, key)?.register().await
}

/// Asks the broker about each host key: its ID, name and whether it is online. Registers this
/// device first if the broker wants that. One answer per key, in order.
pub async fn lookup_hosts(
    broker: &BrokerConfig,
    key: &DeviceKey,
    hosts: &[PublicKey],
) -> Result<Vec<Result<HostInfo, ConnectError>>, ConnectError> {
    let client = BrokerClient::new(broker, key)?;
    let mut answers = Vec::with_capacity(hosts.len());
    for host in hosts {
        let answer = client.host_by_key(*host).await;
        // A failure to register fails them all alike.
        if let Err(err @ ConnectError::NotRegistered { .. }) = answer {
            return Err(err);
        }
        answers.push(answer);
    }
    Ok(answers)
}

/// Looks one host up by ID.
pub async fn lookup_id(
    broker: &BrokerConfig,
    key: &DeviceKey,
    id: HostId,
) -> Result<HostInfo, ConnectError> {
    BrokerClient::new(broker, key)?.host(id).await
}
