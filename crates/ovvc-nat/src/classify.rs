//! Classify a NAT from observations made towards several distinct endpoints.

use std::net::SocketAddr;

/// One external endpoint seen by one observer.
///
/// The slice order is the order the observations were made, which the
/// allocation fit uses as its time axis.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Observation {
    pub observer: SocketAddr,
    pub external: SocketAddr,
}

/// How the NAT chooses an external mapping as the destination changes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MappingBehavior {
    /// One external endpoint for every destination. Hole punching works.
    EndpointIndependent,
    /// The external endpoint depends on the destination address.
    AddressDependent,
    /// The external endpoint depends on both the destination address and
    /// port, which is the symmetric NAT case.
    AddressAndPortDependent,
    /// The observations do not distinguish the behaviours.
    Unknown,
}

/// How the NAT allocates the next external port.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AllocationFunction {
    /// The mapping does not change, so there is nothing to predict.
    Fixed,
    /// Each new mapping advances the port by a constant step.
    Incremental { step: i16, anchor: u16 },
    /// New mappings keep the parity of the anchor but the step varies.
    Parity { anchor: u16 },
    /// The ports are uncorrelated.
    Random,
    /// Too few samples to fit a function.
    Unknown,
}

/// The measured NAT behaviour.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NatProfile {
    pub mapping: MappingBehavior,
    pub allocation: AllocationFunction,
    /// How many observations the profile is based on.
    pub observations: usize,
}

/// Classify a NAT from observations towards several endpoints.
pub fn classify(observations: &[Observation]) -> NatProfile {
    NatProfile {
        mapping: classify_mapping(observations),
        allocation: classify_allocation(observations),
        observations: observations.len(),
    }
}

fn classify_mapping(observations: &[Observation]) -> MappingBehavior {
    if observations.len() < 2 {
        return MappingBehavior::Unknown;
    }
    if observations
        .iter()
        .all(|observation| observation.external == observations[0].external)
    {
        return MappingBehavior::EndpointIndependent;
    }

    let mut same_address = false;
    let mut port_matters = false;
    let mut address_matters = false;
    for (index, left) in observations.iter().enumerate() {
        for right in &observations[index + 1..] {
            if left.observer.ip() == right.observer.ip()
                && left.observer.port() != right.observer.port()
            {
                same_address = true;
                if left.external != right.external {
                    port_matters = true;
                }
            }
            if left.observer.ip() != right.observer.ip() && left.external != right.external {
                address_matters = true;
            }
        }
    }
    if port_matters {
        MappingBehavior::AddressAndPortDependent
    } else if same_address && address_matters {
        // The destination port does not matter, but the destination address
        // does, because one same-address pair held its mapping.
        MappingBehavior::AddressDependent
    } else {
        MappingBehavior::Unknown
    }
}

fn classify_allocation(observations: &[Observation]) -> AllocationFunction {
    if observations.len() < 2 {
        return AllocationFunction::Unknown;
    }
    if observations
        .iter()
        .all(|observation| observation.external == observations[0].external)
    {
        return AllocationFunction::Fixed;
    }
    if observations.len() < 3 {
        return AllocationFunction::Unknown;
    }

    let ports: Vec<u16> = observations
        .iter()
        .map(|observation| observation.external.port())
        .collect();
    let deltas: Vec<i32> = ports
        .windows(2)
        .map(|pair| i32::from(pair[1]) - i32::from(pair[0]))
        .collect();
    if deltas.iter().all(|delta| *delta == deltas[0]) && deltas[0] != 0 {
        return AllocationFunction::Incremental {
            step: deltas[0].clamp(i32::from(i16::MIN), i32::from(i16::MAX)) as i16,
            anchor: *ports.last().expect("at least two ports"),
        };
    }

    let parity = ports[0] % 2;
    let same_parity = ports.iter().all(|port| port % 2 == parity);
    let monotonic = ports.windows(2).all(|pair| pair[1] >= pair[0]);
    let changed = ports.windows(2).any(|pair| pair[1] > pair[0]);
    if same_parity && monotonic && changed {
        return AllocationFunction::Parity {
            anchor: *ports.last().expect("at least two ports"),
        };
    }
    AllocationFunction::Random
}

/// The next external ports the NAT is likely to allocate, at most `window`
/// of them.
///
/// The prediction comes from the observed allocation sequence. The NAT
/// allocates per destination, so the caller should treat the result as the
/// next ports the allocator is likely to hand out, not as a mapping that is
/// already known to work towards a particular peer.
///
/// An empty result means the profile does not justify a prediction, so the
/// caller should not waste probes on it.
pub fn predict(profile: &NatProfile, observations: &[Observation], window: usize) -> Vec<u16> {
    if window == 0 {
        return Vec::new();
    }
    match profile.allocation {
        AllocationFunction::Fixed => observations
            .last()
            .map(|observation| vec![observation.external.port()])
            .unwrap_or_default(),
        AllocationFunction::Incremental { step, anchor } => {
            if step == 0 {
                return Vec::new();
            }
            let mut ports = Vec::with_capacity(window);
            let mut current = i32::from(anchor);
            for _ in 0..window {
                current += i32::from(step);
                if !(0..=u16::MAX.into()).contains(&current) {
                    break;
                }
                ports.push(current as u16);
            }
            ports
        }
        AllocationFunction::Parity { anchor } => {
            let mut ports = Vec::with_capacity(window);
            let mut current = i32::from(anchor);
            for _ in 0..window {
                current += 2;
                if current > i32::from(u16::MAX) {
                    break;
                }
                ports.push(current as u16);
            }
            ports
        }
        AllocationFunction::Random | AllocationFunction::Unknown => Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};

    use super::{AllocationFunction, MappingBehavior, Observation, classify, predict};

    fn observer(ip: [u8; 4], port: u16) -> SocketAddr {
        SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::from(ip), port))
    }

    fn observed(external_port: u16) -> SocketAddr {
        SocketAddr::V4(SocketAddrV4::new(
            Ipv4Addr::new(203, 0, 113, 7),
            external_port,
        ))
    }

    #[test]
    fn one_observation_cannot_classify_a_nat() {
        let profile = classify(&[Observation {
            observer: observer([10, 0, 0, 1], 3478),
            external: observed(5000),
        }]);
        assert_eq!(profile.mapping, MappingBehavior::Unknown);
        assert_eq!(profile.allocation, AllocationFunction::Unknown);
        assert_eq!(profile.observations, 1);
    }

    #[test]
    fn a_stable_external_endpoint_is_endpoint_independent() {
        let observations = [
            Observation {
                observer: observer([10, 0, 0, 1], 3478),
                external: observed(5000),
            },
            Observation {
                observer: observer([10, 0, 0, 2], 3478),
                external: observed(5000),
            },
            Observation {
                observer: observer([10, 0, 0, 1], 3479),
                external: observed(5000),
            },
        ];
        let profile = classify(&observations);
        assert_eq!(profile.mapping, MappingBehavior::EndpointIndependent);
        assert_eq!(profile.allocation, AllocationFunction::Fixed);
    }

    #[test]
    fn a_changing_port_for_one_address_is_destination_port_dependent() {
        let observations = [
            Observation {
                observer: observer([10, 0, 0, 1], 3478),
                external: observed(5000),
            },
            Observation {
                observer: observer([10, 0, 0, 1], 3479),
                external: observed(5001),
            },
        ];
        let profile = classify(&observations);
        assert_eq!(profile.mapping, MappingBehavior::AddressAndPortDependent);
    }

    #[test]
    fn a_changing_port_across_addresses_is_address_dependent() {
        let observations = [
            Observation {
                observer: observer([10, 0, 0, 1], 3478),
                external: observed(5000),
            },
            Observation {
                observer: observer([10, 0, 0, 1], 3479),
                external: observed(5000),
            },
            Observation {
                observer: observer([10, 0, 0, 2], 3478),
                external: observed(5001),
            },
        ];
        let profile = classify(&observations);
        assert_eq!(profile.mapping, MappingBehavior::AddressDependent);
    }

    #[test]
    fn an_incrementing_allocation_is_fitted() {
        let observations = [
            Observation {
                observer: observer([10, 0, 0, 1], 3478),
                external: observed(5000),
            },
            Observation {
                observer: observer([10, 0, 0, 1], 3479),
                external: observed(5001),
            },
            Observation {
                observer: observer([10, 0, 0, 2], 3478),
                external: observed(5002),
            },
            Observation {
                observer: observer([10, 0, 0, 2], 3479),
                external: observed(5003),
            },
        ];
        let profile = classify(&observations);
        assert_eq!(
            profile.allocation,
            AllocationFunction::Incremental {
                step: 1,
                anchor: 5003
            }
        );
    }

    #[test]
    fn a_same_parity_allocation_is_fitted_when_the_step_varies() {
        let observations = [
            Observation {
                observer: observer([10, 0, 0, 1], 3478),
                external: observed(5000),
            },
            Observation {
                observer: observer([10, 0, 0, 2], 3478),
                external: observed(5004),
            },
            Observation {
                observer: observer([10, 0, 0, 3], 3478),
                external: observed(5006),
            },
        ];
        let profile = classify(&observations);
        assert_eq!(
            profile.allocation,
            AllocationFunction::Parity { anchor: 5006 }
        );
    }

    #[test]
    fn uncorrelated_ports_are_random() {
        let observations = [
            Observation {
                observer: observer([10, 0, 0, 1], 3478),
                external: observed(5000),
            },
            Observation {
                observer: observer([10, 0, 0, 2], 3478),
                external: observed(6100),
            },
            Observation {
                observer: observer([10, 0, 0, 3], 3478),
                external: observed(4200),
            },
        ];
        let profile = classify(&observations);
        assert_eq!(profile.allocation, AllocationFunction::Random);
    }

    #[test]
    fn an_endpoint_independent_nat_predicts_its_observed_port() {
        let observations = [
            Observation {
                observer: observer([10, 0, 0, 1], 3478),
                external: observed(5000),
            },
            Observation {
                observer: observer([10, 0, 0, 2], 3478),
                external: observed(5000),
            },
            Observation {
                observer: observer([10, 0, 0, 1], 3479),
                external: observed(5000),
            },
        ];
        let profile = classify(&observations);
        let ports = predict(&profile, &observations, 3);
        assert_eq!(ports, vec![5000]);
    }

    #[test]
    fn a_single_observation_predicts_nothing() {
        let observations = [Observation {
            observer: observer([10, 0, 0, 1], 3478),
            external: observed(5000),
        }];
        let profile = classify(&observations);
        assert!(
            predict(&profile, &observations, 3).is_empty(),
            "one sample cannot justify a prediction"
        );
    }

    #[test]
    fn an_incremental_allocation_predicts_the_next_ports() {
        let observations = [
            Observation {
                observer: observer([10, 0, 0, 1], 3478),
                external: observed(5000),
            },
            Observation {
                observer: observer([10, 0, 0, 2], 3478),
                external: observed(5001),
            },
            Observation {
                observer: observer([10, 0, 0, 3], 3478),
                external: observed(5002),
            },
        ];
        let profile = classify(&observations);
        let ports = predict(&profile, &observations, 3);
        assert_eq!(ports, vec![5003, 5004, 5005]);
    }

    #[test]
    fn a_random_allocation_predicts_nothing() {
        let observations = [
            Observation {
                observer: observer([10, 0, 0, 1], 3478),
                external: observed(5000),
            },
            Observation {
                observer: observer([10, 0, 0, 2], 3478),
                external: observed(6100),
            },
            Observation {
                observer: observer([10, 0, 0, 3], 3478),
                external: observed(4200),
            },
        ];
        let profile = classify(&observations);
        assert!(predict(&profile, &observations, 3).is_empty());
    }
}
