//! Bounded birthday-paradox scanning for symmetric NATs.

use std::io::ErrorKind;
use std::net::{IpAddr, SocketAddr};
use std::time::Duration;

use tokio::net::UdpSocket;
use tokio::time::{Instant, timeout};

use crate::Result;

/// The peer side of a scan: wait for the shared nonce and echo it back.
pub use crate::punch::respond as answer;

/// Probe `ports` on `remote` with `nonce` and return the first source that
/// echoes it, or `None` when the budget runs out.
///
/// The scan is deliberately bounded: a symmetric-to-symmetric birthday search
/// is expensive, and the caller decides how much traffic is justified before
/// falling back to a relay or failing.
pub async fn birthday_scan(
    socket: &UdpSocket,
    remote: IpAddr,
    ports: impl IntoIterator<Item = u16>,
    nonce: &[u8],
    wait: Duration,
) -> Result<Option<SocketAddr>> {
    for port in ports {
        let _ = socket.send_to(nonce, SocketAddr::new(remote, port)).await;
    }

    let deadline = Instant::now() + wait;
    let mut buffer = [0u8; 1500];
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Ok(None);
        }
        match timeout(remaining, socket.recv_from(&mut buffer)).await {
            Ok(Ok((length, from))) if &buffer[..length] == nonce => {
                let _ = socket.send_to(nonce, from).await;
                return Ok(Some(from));
            }
            Ok(Ok(_)) => {}
            Ok(Err(error)) if error.kind() == ErrorKind::ConnectionRefused => {}
            Ok(Err(error)) => return Err(error.into()),
            Err(_) => return Ok(None),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use tokio::net::UdpSocket;

    use super::{answer, birthday_scan};

    #[tokio::test]
    async fn a_bounded_scan_finds_a_listening_peer() {
        let target = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let target_addr = target.local_addr().unwrap();
        let nonce = *b"ovvc-scan-test!!";
        let task = tokio::spawn(async move {
            let peer = answer(&target, &nonce, Duration::from_secs(2))
                .await
                .expect("the target saw the probe");
            assert_eq!(peer.ip(), std::net::Ipv4Addr::LOCALHOST);
        });

        let scanner = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let start = target_addr.port().saturating_sub(4);
        let ports = start..=start.saturating_add(16);
        let found = birthday_scan(
            &scanner,
            target_addr.ip(),
            ports,
            &nonce,
            Duration::from_secs(2),
        )
        .await
        .expect("the scan completed");
        assert_eq!(found, Some(target_addr));
        task.await.unwrap();
    }

    #[tokio::test]
    async fn a_scan_with_no_answer_returns_none() {
        let scanner = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let ports = 49_000..=49_008;
        let found = birthday_scan(
            &scanner,
            std::net::Ipv4Addr::LOCALHOST.into(),
            ports,
            b"ovvc-scan-test!!",
            Duration::from_millis(150),
        )
        .await
        .expect("a quiet scan is still a completed scan");
        assert_eq!(found, None);
    }
}
