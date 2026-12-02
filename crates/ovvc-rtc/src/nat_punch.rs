//! UDP hole punching for the custom media transport.
//!
//! Both peers send the same nonce to each other's candidate endpoint. The
//! first reply that carries the nonce proves a bidirectional path, because it
//! traversed the mapping the peer's own send created. The nonce is derived
//! from the call and the sorted author pair, so both sides compute it without
//! another round trip.

use std::net::SocketAddr;
use std::time::Duration;

use ovvc_core::{AuthorId, CallId};
use tokio::net::UdpSocket;

/// The shared nonce for one call between two authors.
pub fn punch_nonce(call: CallId, first: AuthorId, second: AuthorId) -> [u8; 16] {
    let (low, high) = if first.as_bytes() <= second.as_bytes() {
        (first, second)
    } else {
        (second, first)
    };
    let mut hasher = blake3::Hasher::new();
    hasher.update(b"ovvc/rtp/punch/v1");
    hasher.update(&call.0);
    hasher.update(low.as_bytes());
    hasher.update(high.as_bytes());
    let digest = hasher.finalize();
    let mut nonce = [0u8; 16];
    nonce.copy_from_slice(&digest.as_bytes()[..16]);
    nonce
}

/// Punch towards `remote` until it echoes `nonce`, returning the source that
/// answered.
pub async fn punch(
    socket: &UdpSocket,
    remote: SocketAddr,
    nonce: &[u8],
    wait: Duration,
) -> Result<SocketAddr, String> {
    ovvc_nat::punch(socket, remote, nonce, wait)
        .await
        .map_err(|error| error.to_string())
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use ovvc_core::{AuthorId, CallId};
    use tokio::net::UdpSocket;

    use super::{punch, punch_nonce};

    #[tokio::test]
    async fn two_peers_punch_each_other_on_loopback() {
        let a = UdpSocket::bind("127.0.0.1:0").await.expect("a");
        let b = UdpSocket::bind("127.0.0.1:0").await.expect("b");
        let a_addr = a.local_addr().expect("a addr");
        let b_addr = b.local_addr().expect("b addr");
        let nonce = punch_nonce(CallId([1; 16]), AuthorId([2; 32]), AuthorId([3; 32]));

        let (from_a, from_b) = tokio::join!(
            punch(&a, b_addr, &nonce, Duration::from_secs(2)),
            punch(&b, a_addr, &nonce, Duration::from_secs(2)),
        );
        assert_eq!(from_a.expect("a punched"), b_addr);
        assert_eq!(from_b.expect("b punched"), a_addr);
    }

    #[test]
    fn the_nonce_is_the_same_from_either_side() {
        let call = CallId([1; 16]);
        let a = AuthorId([2; 32]);
        let b = AuthorId([3; 32]);
        assert_eq!(punch_nonce(call, a, b), punch_nonce(call, b, a));
        assert_ne!(
            punch_nonce(call, a, b),
            punch_nonce(call, a, AuthorId([4; 32]))
        );
    }
}
