pub use libp2p::{Multiaddr, PeerId};

pub use courier::{
    Courier, CourierBatch, CourierBridge, CourierConfig, CourierDelivery, CourierExpiry,
    CourierPoll, CourierWireError, EmulatedCourier, Impairment, MAX_BATCH_EVENTS,
};

pub mod announce;
pub mod courier;
pub mod firewall;
pub mod frame;
pub mod wire_budget;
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

/// Recover the author a transport peer id pins, when its key is inline.
///
/// libp2p builds an Ed25519 `PeerId` as the identity multihash of the protobuf
/// public key, so parsing the multihash back to the key is not a new trust
/// assumption: the Noise handshake already proved possession of that key before
/// any request is served. Returning `None` for a hashed (non-inline) peer id
/// keeps the function honest for keys libp2p cannot recover.
///
/// This is the inverse of [`peer_id_for_author`] for identities built from the
/// same seed, so a roster check can map a connection to an author without
/// trusting a Hello field.
pub fn author_for_peer(peer: PeerId) -> Option<AuthorId> {
    let bytes = peer.to_bytes();
    // multihash = unsigned-varint(code) || unsigned-varint(digest length) || digest
    let (code, rest) = read_varint(&bytes)?;
    if code != MULTIHASH_IDENTITY {
        return None;
    }
    let (length, body) = read_varint(rest)?;
    if length as usize != body.len() {
        return None;
    }
    let key = libp2p::identity::PublicKey::try_decode_protobuf(body).ok()?;
    let ed25519 = key.try_into_ed25519().ok()?;
    Some(AuthorId(ed25519.to_bytes()))
}

/// The multihash code for an inline (identity) digest.
const MULTIHASH_IDENTITY: u64 = 0;

/// Read one unsigned LEB128 varint, returning the value and the remaining bytes.
fn read_varint(bytes: &[u8]) -> Option<(u64, &[u8])> {
    let mut value = 0u64;
    let mut shift = 0u32;
    for (index, byte) in bytes.iter().enumerate() {
        if shift >= 64 {
            return None;
        }
        value |= u64::from(byte & 0x7f) << shift;
        if byte & 0x80 == 0 {
            return Some((value, &bytes[index + 1..]));
        }
        shift += 7;
    }
    None
}
