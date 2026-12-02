pub use libp2p::{Multiaddr, PeerId};

pub mod announce;
// The generated `NetworkBehaviour` dispatch trips `unreachable_code` on recent
// compilers. The warning points into the derive expansion, not at this crate's
// code, so it is allowed for the module rather than every call site.
#[allow(unreachable_code)]
pub mod node;

use ovvc_core::AuthorId;

/// The identify protocol name shared by every ovvc transport node.
///
/// One constant keeps the daemon's per-guild nodes and the relay server from
/// drifting apart.
pub const IDENTIFY_PROTOCOL: &str = "/ovvc/identify/1";

/// The NAT profile measured by [`ovvc_nat`].
pub use ovvc_nat::{AllocationFunction, MappingBehavior, NatProfile};

/// Build the libp2p transport identity from an ovvc identity seed.
///
/// Both identities are built from the same ed25519 key, so this is a
/// deterministic mapping: dialing `/p2p/<peer>` pins the author key at the
/// transport layer. The relay server and every guild node use this one
/// constructor rather than deriving the key themselves.
pub fn transport_identity(seed: [u8; 32]) -> anyhow::Result<(libp2p::identity::Keypair, PeerId)> {
    let mut seed = seed;
    let keypair = libp2p::identity::Keypair::ed25519_from_bytes(&mut seed)
        .map_err(|error| anyhow::anyhow!("creating libp2p identity: {error}"))?;
    let peer_id = keypair.public().to_peer_id();
    Ok((keypair, peer_id))
}

/// Derive the libp2p transport identity from an ovvc author identity.
///
/// Both are built from the same ed25519 key, so this is a deterministic
/// mapping: dialing `/p2p/<peer>` pins the author key at the transport layer.
pub fn peer_id_for_author(author: AuthorId) -> Option<PeerId> {
    let key = libp2p::identity::ed25519::PublicKey::try_from_bytes(author.as_bytes()).ok()?;
    Some(libp2p::identity::PublicKey::from(key).to_peer_id())
}
