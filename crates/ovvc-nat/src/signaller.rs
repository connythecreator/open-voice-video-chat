//! Candidate exchange for callers that have an out-of-band channel.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Mutex;

use serde::{Deserialize, Serialize};

use crate::Result;

/// One endpoint a peer can be reached on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Candidate {
    pub addr: SocketAddr,
    pub kind: CandidateKind,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum CandidateKind {
    /// A local interface address.
    Host,
    /// An endpoint an observer saw.
    Observed,
    /// An explicit router mapping.
    Mapped,
    /// A port the peer predicted for its own NAT.
    Predicted,
}

/// The exchange a caller implements over its control plane or DHT.
///
/// The trait is asynchronous but not object-safe, so the caller picks the
/// concrete signaller. The daemon can wrap its control-frame path here.
#[allow(async_fn_in_trait)]
pub trait Signaller {
    /// Replace the candidate set published for `peer`.
    async fn publish(&self, peer: &[u8], candidates: &[Candidate]) -> Result<()>;
    /// Read the candidate set `peer` published.
    async fn fetch(&self, peer: &[u8]) -> Result<Vec<Candidate>>;
}

/// An in-process signaller for tests and single-process callers.
#[derive(Debug, Default)]
pub struct MemorySignaller {
    peers: Mutex<HashMap<Vec<u8>, Vec<Candidate>>>,
}

impl Signaller for MemorySignaller {
    async fn publish(&self, peer: &[u8], candidates: &[Candidate]) -> Result<()> {
        self.peers
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(peer.to_vec(), candidates.to_vec());
        Ok(())
    }

    async fn fetch(&self, peer: &[u8]) -> Result<Vec<Candidate>> {
        Ok(self
            .peers
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(peer)
            .cloned()
            .unwrap_or_default())
    }
}

#[cfg(test)]
mod tests {
    use std::net::SocketAddr;

    use super::{Candidate, CandidateKind, MemorySignaller, Signaller};

    fn candidate() -> Candidate {
        Candidate {
            addr: "198.51.100.1:5000".parse::<SocketAddr>().unwrap(),
            kind: CandidateKind::Mapped,
        }
    }

    #[tokio::test]
    async fn published_candidates_are_returned() {
        let signaller = MemorySignaller::default();
        signaller.publish(b"peer", &[candidate()]).await.unwrap();
        assert_eq!(signaller.fetch(b"peer").await.unwrap(), vec![candidate()]);
        assert!(signaller.fetch(b"other").await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn publishing_replaces_the_previous_set() {
        let signaller = MemorySignaller::default();
        signaller.publish(b"peer", &[candidate()]).await.unwrap();
        signaller.publish(b"peer", &[]).await.unwrap();
        assert!(signaller.fetch(b"peer").await.unwrap().is_empty());
    }
}
