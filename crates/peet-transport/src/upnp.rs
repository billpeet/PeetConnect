//! A UPnP port mapping on the local router, for the iroh endpoint's UDP port.
//!
//! The router search is sent from the endpoint's own LAN address. From 0.0.0.0, on a Windows
//! machine with Hyper-V, Tailscale or VPN adapters, the multicast can leave by the wrong
//! adapter and no router answers (the M9 spike; it is also why iroh's own port mapper is
//! off).

use std::net::{IpAddr, Ipv4Addr, SocketAddr, SocketAddrV4};
use std::time::Duration;

use igd_next::aio::tokio::{search_gateway, Tokio};
use igd_next::aio::Gateway;
use igd_next::{PortMappingProtocol, SearchOptions};

/// How long the router keeps a mapping without renewal. Short enough that a host that dies
/// without cleaning up leaves nothing behind for long.
const LEASE: Duration = Duration::from_hours(1);
/// Renew well inside the lease.
pub(crate) const RENEW_EVERY: Duration = Duration::from_mins(20);
/// After a failed mapping, try again this much later.
pub(crate) const RETRY_AFTER: Duration = Duration::from_mins(5);
const SEARCH_TIMEOUT: Duration = Duration::from_secs(3);
const DESCRIPTION: &str = "PeetConnect";

/// A live mapping: `external` on the router forwards to `local`.
pub(crate) struct PortMapping {
    gateway: Gateway<Tokio>,
    local: SocketAddrV4,
    external: SocketAddr,
}

impl PortMapping {
    /// Finds the router and maps a UDP port to `local`, the same port number outside if the
    /// router allows, otherwise any port it picks.
    pub(crate) async fn create(local: SocketAddrV4) -> Result<Self, String> {
        let mut options = SearchOptions::default();
        options.bind_addr = SocketAddr::new(IpAddr::V4(*local.ip()), 0);
        options.timeout = Some(SEARCH_TIMEOUT);
        let gateway = search_gateway(options)
            .await
            .map_err(|e| format!("no UPnP router found: {e}"))?;
        let ip = gateway
            .get_external_ip()
            .await
            .map_err(|e| format!("the router did not give its external address: {e}"))?;
        if let IpAddr::V4(v4) = ip {
            if !is_public(v4) {
                return Err(format!(
                    "the router's external address {v4} is not public (another NAT beyond it)"
                ));
            }
        }
        let lease = lease_secs();
        let port = match gateway
            .add_port(
                PortMappingProtocol::UDP,
                local.port(),
                local.into(),
                lease,
                DESCRIPTION,
            )
            .await
        {
            Ok(()) => local.port(),
            Err(_) => gateway
                .add_any_port(PortMappingProtocol::UDP, local.into(), lease, DESCRIPTION)
                .await
                .map_err(|e| format!("the router refused a mapping: {e}"))?,
        };
        Ok(Self {
            gateway,
            local,
            external: SocketAddr::new(ip, port),
        })
    }

    pub(crate) fn external(&self) -> SocketAddr {
        self.external
    }

    /// Extends the lease on the same external port.
    pub(crate) async fn renew(&mut self) -> Result<(), String> {
        self.gateway
            .add_port(
                PortMappingProtocol::UDP,
                self.external.port(),
                self.local.into(),
                lease_secs(),
                DESCRIPTION,
            )
            .await
            .map_err(|e| e.to_string())
    }

    /// Removes the mapping, best effort.
    pub(crate) async fn remove(self) {
        let removed = tokio::time::timeout(
            SEARCH_TIMEOUT,
            self.gateway
                .remove_port(PortMappingProtocol::UDP, self.external.port()),
        )
        .await;
        match removed {
            Ok(Ok(())) => tracing::debug!(external = %self.external, "UPnP mapping removed"),
            Ok(Err(err)) => tracing::debug!(%err, "could not remove the UPnP mapping"),
            Err(_) => tracing::debug!("timed out removing the UPnP mapping"),
        }
    }
}

fn lease_secs() -> u32 {
    u32::try_from(LEASE.as_secs()).unwrap_or(u32::MAX)
}

/// Not private, loopback, link-local or carrier-grade NAT (100.64.0.0/10).
fn is_public(ip: Ipv4Addr) -> bool {
    let [a, b, ..] = ip.octets();
    let cgnat = a == 100 && (64..128).contains(&b);
    !(ip.is_private()
        || ip.is_loopback()
        || ip.is_link_local()
        || ip.is_unspecified()
        || ip.is_broadcast()
        || cgnat)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn public_addresses() {
        assert!(is_public(Ipv4Addr::new(121, 200, 13, 130)));
        assert!(!is_public(Ipv4Addr::new(192, 168, 1, 1)));
        assert!(!is_public(Ipv4Addr::new(10, 0, 0, 1)));
        assert!(!is_public(Ipv4Addr::new(100, 100, 1, 1)));
        assert!(is_public(Ipv4Addr::new(100, 128, 0, 1)));
    }
}
