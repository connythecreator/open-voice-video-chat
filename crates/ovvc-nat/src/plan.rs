//! Order the traversal attempts for one peer.
//!
//! A prediction is computed by the peer for its own NAT and carried to us by
//! the signaller, so this planner only orders what the peer published. The
//! local [`crate::classify::predict`] result is what we publish to the peer.

use std::net::{IpAddr, SocketAddr};
use std::time::Duration;

use crate::classify::{MappingBehavior, NatProfile};

/// What the signaller learned about the peer.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct PeerTarget {
    /// A global IPv6 endpoint, which needs no NAT traversal.
    pub ipv6: Option<SocketAddr>,
    /// The peer's public IPv4 endpoint, used for scanning.
    pub ipv4: Option<SocketAddr>,
    /// Endpoints the peer published as observed or explicitly mapped.
    pub announced: Vec<SocketAddr>,
    /// An explicit router mapping for the peer, when it obtained one.
    pub mapped: Option<SocketAddr>,
    /// Ports the peer predicted for its own NAT towards this node.
    pub predicted: Vec<u16>,
}

/// One way to reach the peer, in the order it should be tried.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Attempt {
    Ipv6Direct(SocketAddr),
    Mapped(SocketAddr),
    Observed(SocketAddr),
    Predicted { remote: SocketAddr, ports: Vec<u16> },
    BirthdayScan { remote: IpAddr, budget: Duration },
    Coordinated,
}

/// Limits on the attempts, so a caller can bound the traffic it authorises.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PlanConfig {
    /// How long a birthday scan may run.
    pub scan_budget: Duration,
    /// Whether the optional coordinator may be the last resort.
    pub allow_coordinated: bool,
}

impl Default for PlanConfig {
    fn default() -> Self {
        Self {
            scan_budget: Duration::from_secs(2),
            allow_coordinated: true,
        }
    }
}

/// Order the attempts with the default budget.
pub fn plan(
    profile: &NatProfile,
    local_ipv6: Option<SocketAddr>,
    peer: &PeerTarget,
) -> Vec<Attempt> {
    plan_with(profile, local_ipv6, peer, PlanConfig::default())
}

/// Order the attempts, preferring the deterministic paths.
pub fn plan_with(
    profile: &NatProfile,
    local_ipv6: Option<SocketAddr>,
    peer: &PeerTarget,
    config: PlanConfig,
) -> Vec<Attempt> {
    let mut attempts = Vec::new();
    if local_ipv6.is_some()
        && let Some(remote) = peer.ipv6
    {
        attempts.push(Attempt::Ipv6Direct(remote));
    }
    if let Some(mapped) = peer.mapped {
        attempts.push(Attempt::Mapped(mapped));
    }
    if profile.mapping == MappingBehavior::EndpointIndependent
        && let Some(observed) = peer.announced.first()
    {
        attempts.push(Attempt::Observed(*observed));
    }
    if !peer.predicted.is_empty()
        && let Some(remote) = peer.ipv4.or_else(|| peer.announced.first().copied())
    {
        attempts.push(Attempt::Predicted {
            remote,
            ports: peer.predicted.clone(),
        });
    }
    if let Some(remote) = peer.ipv4 {
        attempts.push(Attempt::BirthdayScan {
            remote: remote.ip(),
            budget: config.scan_budget,
        });
    }
    if config.allow_coordinated {
        attempts.push(Attempt::Coordinated);
    }
    attempts
}

#[cfg(test)]
mod tests {
    use std::net::SocketAddr;
    use std::time::Duration;

    use super::{Attempt, PeerTarget, PlanConfig, plan, plan_with};
    use crate::classify::{Observation, classify};

    fn addr(value: &str) -> SocketAddr {
        value.parse().unwrap()
    }

    fn peer(ipv6: Option<&str>, ipv4: Option<&str>) -> PeerTarget {
        PeerTarget {
            ipv6: ipv6.map(addr),
            ipv4: ipv4.map(addr),
            announced: Vec::new(),
            mapped: None,
            predicted: Vec::new(),
        }
    }

    fn endpoint_independent() -> crate::classify::NatProfile {
        let observations = [
            Observation {
                observer: addr("10.0.0.1:3478"),
                external: addr("203.0.113.7:5000"),
            },
            Observation {
                observer: addr("10.0.0.2:3478"),
                external: addr("203.0.113.7:5000"),
            },
        ];
        classify(&observations)
    }

    fn symmetric() -> crate::classify::NatProfile {
        let observations = [
            Observation {
                observer: addr("10.0.0.1:3478"),
                external: addr("203.0.113.7:5000"),
            },
            Observation {
                observer: addr("10.0.0.2:3478"),
                external: addr("203.0.113.7:5001"),
            },
            Observation {
                observer: addr("10.0.0.3:3478"),
                external: addr("203.0.113.7:5002"),
            },
        ];
        classify(&observations)
    }

    #[test]
    fn ipv6_comes_before_every_ipv4_attempt() {
        let peer = peer(Some("[2001:db8::2]:5000"), Some("203.0.113.9:5000"));
        let attempts = plan(
            &endpoint_independent(),
            Some(addr("[2001:db8::1]:5000")),
            &peer,
        );
        assert_eq!(
            attempts.first(),
            Some(&Attempt::Ipv6Direct(addr("[2001:db8::2]:5000")))
        );
    }

    #[test]
    fn an_explicit_mapping_comes_before_punching() {
        let mut peer = peer(None, Some("203.0.113.9:5000"));
        peer.mapped = Some(addr("198.51.100.1:7000"));
        let attempts = plan(&endpoint_independent(), None, &peer);
        assert_eq!(
            attempts.first(),
            Some(&Attempt::Mapped(addr("198.51.100.1:7000")))
        );
    }

    #[test]
    fn an_announced_endpoint_is_used_when_the_mapping_is_stable() {
        let mut peer = peer(None, Some("203.0.113.9:5000"));
        peer.announced = vec![addr("198.51.100.9:6000")];
        let attempts = plan(&endpoint_independent(), None, &peer);
        assert_eq!(
            attempts.first(),
            Some(&Attempt::Observed(addr("198.51.100.9:6000")))
        );
    }

    #[test]
    fn a_peer_prediction_becomes_an_attempt() {
        let mut peer = peer(None, Some("203.0.113.9:5000"));
        peer.predicted = vec![5003, 5004, 5005];
        let attempts = plan(&symmetric(), None, &peer);
        let predicted = attempts
            .iter()
            .find_map(|attempt| match attempt {
                Attempt::Predicted { ports, .. } => Some(ports.clone()),
                _ => None,
            })
            .expect("the peer's prediction must be attempted");
        assert_eq!(predicted, vec![5003, 5004, 5005]);
    }

    #[test]
    fn no_peer_prediction_falls_through_to_a_bounded_scan() {
        let peer = peer(None, Some("203.0.113.9:5000"));
        let attempts = plan(&symmetric(), None, &peer);
        assert!(
            !attempts
                .iter()
                .any(|attempt| matches!(attempt, Attempt::Predicted { .. })),
            "a peer that published no prediction must not get one"
        );
        assert!(
            attempts
                .iter()
                .any(|attempt| matches!(attempt, Attempt::BirthdayScan { .. })),
            "the scan is the last direct resort"
        );
    }

    #[test]
    fn coordination_is_last_and_optional() {
        let peer = peer(None, Some("203.0.113.9:5000"));
        let with = plan(&symmetric(), None, &peer);
        assert_eq!(with.last(), Some(&Attempt::Coordinated));
        let without = plan_with(
            &symmetric(),
            None,
            &peer,
            PlanConfig {
                allow_coordinated: false,
                ..PlanConfig::default()
            },
        );
        assert!(!without.contains(&Attempt::Coordinated));
    }

    #[test]
    fn the_scan_budget_is_carried_into_the_attempt() {
        let peer = peer(None, Some("203.0.113.9:5000"));
        let attempts = plan_with(
            &symmetric(),
            None,
            &peer,
            PlanConfig {
                scan_budget: Duration::from_secs(3),
                ..PlanConfig::default()
            },
        );
        let budget = attempts
            .iter()
            .find_map(|attempt| match attempt {
                Attempt::BirthdayScan { budget, .. } => Some(*budget),
                _ => None,
            })
            .expect("a scan attempt");
        assert_eq!(budget, Duration::from_secs(3));
    }
}
