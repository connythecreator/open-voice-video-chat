//! Explicit router mappings over UPnP, PCP or NAT-PMP.
//!
//! An explicit mapping reserves an external port and forwards it regardless of
//! the destination, which is the deterministic way past a symmetric NAT at the
//! home router. The mapping library tries every enabled protocol and reports
//! the first external address it obtains.

use std::net::SocketAddr;
use std::num::NonZeroU16;
use std::time::Duration;

use tokio::time::timeout;

use crate::{NatError, Result};

/// The transport the mapping is for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransportProtocol {
    Udp,
    Tcp,
}

/// Which mapping protocols may be tried.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MappingProtocols {
    pub upnp: bool,
    pub pcp: bool,
    pub nat_pmp: bool,
    pub transport: TransportProtocol,
}

impl Default for MappingProtocols {
    fn default() -> Self {
        Self {
            upnp: true,
            pcp: true,
            nat_pmp: true,
            transport: TransportProtocol::Udp,
        }
    }
}

impl MappingProtocols {
    fn to_portmapper(self) -> portmapper::Config {
        portmapper::Config {
            enable_upnp: self.upnp,
            enable_pcp: self.pcp,
            enable_nat_pmp: self.nat_pmp,
            protocol: match self.transport {
                TransportProtocol::Udp => portmapper::Protocol::Udp,
                TransportProtocol::Tcp => portmapper::Protocol::Tcp,
            },
        }
    }
}

/// A live explicit mapping. Dropping it asks the router to remove the mapping.
pub struct Mapping {
    /// The external endpoint the router reserved.
    pub external: SocketAddr,
    client: Option<portmapper::Client>,
}

impl Mapping {
    /// Ask the router to remove the mapping now.
    pub fn release(&mut self) {
        if let Some(client) = self.client.take() {
            client.deactivate();
        }
    }
}

impl Drop for Mapping {
    fn drop(&mut self) {
        self.release();
    }
}

/// Ask the router for an explicit mapping for `local_port`, giving up after
/// `wait`.
///
/// The mapping library probes UPnP, PCP and NAT-PMP, whichever are enabled,
/// and reports the first external address it obtains. Mappings are IPv4 only,
/// because an IPv6 endpoint does not need one.
pub async fn map_port(
    protocols: MappingProtocols,
    local_port: u16,
    wait: Duration,
) -> Result<Mapping> {
    let port = NonZeroU16::new(local_port)
        .ok_or(NatError::Protocol("a mapping needs a non-zero local port"))?;
    let client = portmapper::Client::new(protocols.to_portmapper());
    client.update_local_port(port);
    let mut watcher = client.watch_external_address();
    let external = timeout(wait, async {
        loop {
            if let Some(address) = *watcher.borrow_and_update() {
                return Ok::<_, NatError>(address);
            }
            watcher.changed().await.map_err(|_| NatError::NoPath)?;
        }
    })
    .await
    .map_err(|_| NatError::Timeout)??;
    Ok(Mapping {
        external: SocketAddr::V4(external),
        client: Some(client),
    })
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::{MappingProtocols, TransportProtocol, map_port};
    use crate::NatError;

    #[test]
    fn every_mapping_protocol_is_enabled_by_default() {
        let protocols = MappingProtocols::default();
        assert!(protocols.upnp);
        assert!(protocols.pcp);
        assert!(protocols.nat_pmp);
        assert_eq!(protocols.transport, TransportProtocol::Udp);
    }

    #[test]
    fn a_tcp_mapping_selects_the_tcp_protocol() {
        let config = MappingProtocols {
            transport: TransportProtocol::Tcp,
            ..MappingProtocols::default()
        }
        .to_portmapper();
        assert!(matches!(config.protocol, portmapper::Protocol::Tcp));
        assert!(config.enable_upnp && config.enable_pcp && config.enable_nat_pmp);
    }

    #[tokio::test]
    async fn a_zero_budget_mapping_times_out() {
        let result = map_port(MappingProtocols::default(), 40_000, Duration::ZERO).await;
        assert!(matches!(result, Err(NatError::Timeout)));
    }

    #[tokio::test]
    async fn a_zero_port_is_refused() {
        let result = map_port(MappingProtocols::default(), 0, Duration::from_secs(1)).await;
        assert!(matches!(result, Err(NatError::Protocol(_))));
    }
}
