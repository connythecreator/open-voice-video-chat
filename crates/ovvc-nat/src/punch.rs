//! Direct punching with a shared nonce.
//!
//! Both peers send the same nonce to each other's endpoint. The first reply
//! that carries the nonce proves a path in both directions, because it
//! traversed the mapping the peer's own send created.

use std::io::ErrorKind;
use std::net::SocketAddr;
use std::time::Duration;

use tokio::net::UdpSocket;
use tokio::time::{Instant, timeout};

use crate::{NatError, Result};

/// Send `nonce` to `remote` until a reply carries it back, then return the
/// source that answered.
pub async fn punch(
    socket: &UdpSocket,
    remote: SocketAddr,
    nonce: &[u8],
    wait: Duration,
) -> Result<SocketAddr> {
    let deadline = Instant::now() + wait;
    let mut buffer = [0u8; 1500];
    loop {
        if let Err(error) = socket.send_to(nonce, remote).await
            && error.kind() != ErrorKind::ConnectionRefused
        {
            return Err(error.into());
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(NatError::Timeout);
        }
        let step = remaining.min(Duration::from_millis(200));
        match timeout(step, socket.recv_from(&mut buffer)).await {
            Ok(Ok((length, from))) if &buffer[..length] == nonce => return Ok(from),
            Ok(Ok(_)) => {}
            Ok(Err(error)) if error.kind() == ErrorKind::ConnectionRefused => {}
            Ok(Err(error)) => return Err(error.into()),
            Err(_) => {}
        }
    }
}

/// Wait for a peer's nonce, echo it back and report the peer's endpoint.
pub async fn respond(socket: &UdpSocket, nonce: &[u8], wait: Duration) -> Result<SocketAddr> {
    let deadline = Instant::now() + wait;
    let mut buffer = [0u8; 1500];
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(NatError::Timeout);
        }
        match timeout(remaining, socket.recv_from(&mut buffer)).await {
            Ok(Ok((length, from))) if &buffer[..length] == nonce => {
                socket.send_to(nonce, from).await?;
                return Ok(from);
            }
            Ok(Ok(_)) => {}
            Ok(Err(error)) if error.kind() == ErrorKind::ConnectionRefused => {}
            Ok(Err(error)) => return Err(error.into()),
            Err(_) => return Err(NatError::Timeout),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use tokio::net::UdpSocket;

    use super::{punch, respond};

    #[tokio::test]
    async fn a_peer_that_answers_the_nonce_proves_a_path() {
        let responder = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let responder_addr = responder.local_addr().unwrap();
        let nonce = *b"ovvc-punch-test!";
        let task = tokio::spawn(async move {
            let mut buffer = [0u8; 64];
            let (length, from) = responder.recv_from(&mut buffer).await.unwrap();
            assert_eq!(&buffer[..length], &nonce);
            responder.send_to(&nonce, from).await.unwrap();
        });

        let initiator = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let observed = punch(&initiator, responder_addr, &nonce, Duration::from_secs(2))
            .await
            .expect("the answered nonce proves the path");
        assert_eq!(observed, responder_addr);
        task.await.unwrap();
    }

    #[tokio::test]
    async fn a_silent_peer_times_out() {
        let silent = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let silent_addr = silent.local_addr().unwrap();
        let initiator = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let result = punch(
            &initiator,
            silent_addr,
            b"ovvc-punch-test!",
            Duration::from_millis(150),
        )
        .await;
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn the_responder_reports_the_peer_that_punched() {
        let responder = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let responder_addr = responder.local_addr().unwrap();
        let nonce = *b"ovvc-punch-test!";
        let answer =
            tokio::spawn(async move { respond(&responder, &nonce, Duration::from_secs(2)).await });

        let initiator = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let initiator_addr = initiator.local_addr().unwrap();
        initiator.send_to(&nonce, responder_addr).await.unwrap();
        let peer = answer.await.unwrap().expect("the responder saw the nonce");
        assert_eq!(peer, initiator_addr);
    }
}
