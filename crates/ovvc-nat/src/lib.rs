//! NAT traversal for ovvc.
//!
//! The crate implements the layers a peer-to-peer node needs to establish a
//! direct path without a mandatory relay:
//!
//! * [`classify`] and [`predict`] measure a NAT's mapping behaviour and
//!   infer its port-allocation function from observations;
//! * [`stun`] discovers a socket's external endpoint without carrying any
//!   application traffic;
//! * [`mapping`] asks the router for an explicit mapping over UPnP, NAT-PMP
//!   or PCP, which is the deterministic path;
//! * [`punch`] and [`scan`] attempt a direct path for endpoint-independent
//!   mappings and for predictable or random symmetric mappings;
//! * [`plan`] orders the attempts for one peer, and [`signaller`] carries the
//!   candidate set when the caller has an out-of-band channel.
//!
//! Nothing here depends on libp2p or on the ovvc daemon, so the daemon can use
//! it for the guild transport and the call hub alike.
//!
//! # Example
//!
//! ```no_run
//! use std::time::Duration;
//!
//! use ovvc_nat::{classify, observe, plan};
//!
//! # async fn run() -> ovvc_nat::Result<()> {
//! let socket = tokio::net::UdpSocket::bind("0.0.0.0:0").await?;
//! let observations = observe(&socket, &[], Duration::from_secs(1)).await?;
//! let profile = classify(&observations);
//! let peer = ovvc_nat::PeerTarget::default();
//! let attempts = plan(&profile, None, &peer);
//! # let _ = attempts;
//! # Ok(())
//! # }
//! ```

pub mod classify;
pub mod discover;
pub mod error;
pub mod execute;
pub mod mapping;
pub mod plan;
pub mod punch;
pub mod scan;
pub mod signaller;
pub mod stun;

#[cfg(test)]
mod test_support;

pub use classify::{
    AllocationFunction, MappingBehavior, NatProfile, Observation, classify, predict,
};
pub use discover::observe;
pub use error::{NatError, Result};
pub use execute::{AttemptKind, Executed, execute};
pub use mapping::{Mapping, MappingProtocols, TransportProtocol, map_port};
pub use plan::{Attempt, PeerTarget, PlanConfig, plan, plan_with};
pub use punch::{punch, respond};
pub use scan::{answer, birthday_scan};
pub use signaller::{Candidate, CandidateKind, MemorySignaller, Signaller};
pub use stun::{encode_binding_request, parse_binding_response, stun_bind};
