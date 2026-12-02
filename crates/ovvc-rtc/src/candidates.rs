//! ICE candidate address policy.
//!
//! The address is the only part of a candidate that can direct the local ICE
//! agent at another endpoint, so the policy here refuses loopback, private,
//! link-local, unspecified, multicast and broadcast addresses unless the
//! configuration explicitly allows them.

use std::net::IpAddr;

use str0m::Candidate;

use crate::config::RtcConfig;
use crate::error::RtcError;

/// Refuse a trickled candidate whose address the configuration does not allow.
pub(crate) fn validate_remote_candidate(
    candidate: &str,
    config: &RtcConfig,
) -> std::result::Result<(), String> {
    let Some(address) = candidate_address(candidate) else {
        return Err("candidate address is missing or not an IP literal".to_string());
    };
    if !address_allowed(address, config) {
        return Err(format!("candidate address {address} is not permitted"));
    }
    Ok(())
}

/// Refuse an SDP that embeds a candidate the ICE agent must not dial.
pub(crate) fn validate_remote_sdp(
    sdp: &str,
    config: &RtcConfig,
) -> std::result::Result<(), String> {
    for line in sdp.lines() {
        let line = line.trim();
        if let Some(candidate) = line.strip_prefix("a=candidate:") {
            validate_remote_candidate(&format!("candidate:{candidate}"), config)?;
        }
    }
    Ok(())
}

/// Parse a signalling candidate into the type str0m's ICE agent expects.
pub(crate) fn remote_candidate(candidate: &str) -> std::result::Result<Candidate, String> {
    let line = candidate.strip_prefix("a=").unwrap_or(candidate);
    Candidate::from_sdp_string(line).map_err(|err| err.to_string())
}

/// Keep only the interface addresses the configuration permits.
pub(crate) fn filter_local_addresses(
    addrs: impl IntoIterator<Item = IpAddr>,
    config: &RtcConfig,
) -> Vec<IpAddr> {
    addrs
        .into_iter()
        .filter(|address| address_allowed(*address, config))
        .collect()
}

/// Enumerate the host addresses this machine may advertise as local candidates.
pub(crate) fn local_host_addresses(config: &RtcConfig) -> Result<Vec<IpAddr>, RtcError> {
    let interfaces = if_addrs::get_if_addrs().map_err(|err| RtcError::WebRtc(err.to_string()))?;
    Ok(filter_local_addresses(
        interfaces.into_iter().map(|interface| interface.ip()),
        config,
    ))
}

/// Pull the address field out of `candidate:<foundation> <component>
/// <transport> <priority> <address> <port> typ <type>`.
fn candidate_address(candidate: &str) -> Option<IpAddr> {
    let line = candidate.strip_prefix("a=").unwrap_or(candidate);
    let mut fields = line.split_whitespace();
    if !fields.next()?.starts_with("candidate:") {
        return None;
    }
    let _component = fields.next()?;
    let _transport = fields.next()?;
    let _priority = fields.next()?;
    fields.next()?.parse().ok()
}

/// Check one remote candidate address against the configured classes.
fn address_allowed(address: IpAddr, config: &RtcConfig) -> bool {
    match address {
        IpAddr::V4(v4) => {
            if v4.is_loopback() {
                return config.allow_loopback_candidates;
            }
            if v4.is_unspecified() || v4.is_multicast() || v4.is_broadcast() || v4.is_link_local() {
                return false;
            }
            if v4.is_private() {
                return config.allow_lan_candidates;
            }
            true
        }
        IpAddr::V6(v6) => {
            if let Some(v4) = v6.to_ipv4_mapped() {
                return address_allowed(IpAddr::V4(v4), config);
            }
            if v6.is_loopback() {
                return config.allow_loopback_candidates;
            }
            if v6.is_unspecified() || v6.is_multicast() {
                return false;
            }
            let first = v6.segments()[0];
            if first & 0xffc0 == 0xfe80 {
                // Link-local: never a useful call endpoint.
                return false;
            }
            if first & 0xfe00 == 0xfc00 {
                // Unique local addresses behave like private IPv4.
                return config.allow_lan_candidates;
            }
            true
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::Ipv4Addr;

    #[test]
    fn filter_local_addresses_respects_the_config() {
        let addrs = [
            IpAddr::V4(Ipv4Addr::LOCALHOST),
            IpAddr::V4(Ipv4Addr::new(192, 168, 1, 2)),
            IpAddr::V4(Ipv4Addr::new(8, 8, 8, 8)),
        ];
        let quiet = RtcConfig::default();
        assert_eq!(
            filter_local_addresses(addrs, &quiet),
            vec![
                IpAddr::V4(Ipv4Addr::new(192, 168, 1, 2)),
                IpAddr::V4(Ipv4Addr::new(8, 8, 8, 8))
            ]
        );
        let local = RtcConfig {
            allow_loopback_candidates: true,
            ..RtcConfig::default()
        };
        assert_eq!(filter_local_addresses(addrs, &local), addrs.to_vec());
    }

    #[test]
    fn loopback_candidates_are_refused_unless_enabled() {
        let candidate = "candidate:1 1 udp 1 127.0.0.1 5000 typ host";
        assert!(validate_remote_candidate(candidate, &RtcConfig::default()).is_err());
        let local = RtcConfig {
            allow_loopback_candidates: true,
            ..RtcConfig::default()
        };
        assert!(validate_remote_candidate(candidate, &local).is_ok());
    }

    #[test]
    fn private_candidates_are_refused_when_lan_is_off() {
        let candidate = "candidate:1 1 udp 1 192.168.1.2 5000 typ host";
        let public_only = RtcConfig {
            allow_lan_candidates: false,
            ..RtcConfig::default()
        };
        assert!(validate_remote_candidate(candidate, &public_only).is_err());
        assert!(validate_remote_candidate(candidate, &RtcConfig::default()).is_ok());
    }

    #[test]
    fn link_local_unspecified_and_multicast_are_always_refused() {
        for address in [
            "169.254.1.1",
            "0.0.0.0",
            "224.0.0.1",
            "255.255.255.255",
            "fe80::1",
            "::",
            "ff02::1",
        ] {
            let candidate = format!("candidate:1 1 udp 1 {address} 5000 typ host");
            assert!(
                validate_remote_candidate(&candidate, &RtcConfig::default()).is_err(),
                "{address} must be refused"
            );
        }
    }

    #[test]
    fn a_public_candidate_parses_into_a_str0m_candidate() {
        let candidate = remote_candidate("candidate:1 1 udp 1 8.8.8.8 5000 typ host")
            .expect("candidate parses");
        assert_eq!(
            candidate.addr(),
            "8.8.8.8:5000"
                .parse::<std::net::SocketAddr>()
                .expect("addr")
        );
    }

    #[test]
    fn remote_sdp_candidates_are_validated() {
        let sdp = "v=0\r\na=candidate:1 1 udp 1 127.0.0.1 5000 typ host\r\n";
        assert!(validate_remote_sdp(sdp, &RtcConfig::default()).is_err());
        let local = RtcConfig {
            allow_loopback_candidates: true,
            ..RtcConfig::default()
        };
        assert!(validate_remote_sdp(sdp, &local).is_ok());
    }

    #[test]
    fn ipv6_unique_local_addresses_follow_the_lan_switch() {
        let candidate = "candidate:1 1 udp 1 fd00::2 5000 typ host";
        let public_only = RtcConfig {
            allow_lan_candidates: false,
            ..RtcConfig::default()
        };
        assert!(validate_remote_candidate(candidate, &public_only).is_err());
        assert!(validate_remote_candidate(candidate, &RtcConfig::default()).is_ok());
        assert!(
            validate_remote_candidate(
                "candidate:1 1 udp 1 ::1 5000 typ host",
                &RtcConfig::default()
            )
            .is_err()
        );
    }
}
