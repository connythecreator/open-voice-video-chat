//! Execute one planned attempt on an existing socket.

use std::net::SocketAddr;
use std::time::Duration;

use tokio::net::UdpSocket;

use crate::plan::Attempt;
use crate::punch::punch;
use crate::scan::birthday_scan;
use crate::{NatError, Result};

/// Which attempt produced a path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AttemptKind {
    Ipv6,
    Mapped,
    Observed,
    Predicted,
    Scan,
}

/// A path that answered the nonce.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Executed {
    pub remote: SocketAddr,
    pub kind: AttemptKind,
}

/// Run one attempt and return the endpoint that answered.
///
/// `scan` is the bounded port set used for a blind [`Attempt::BirthdayScan`].
/// A coordinated attempt is refused here because it needs the caller's
/// signaller, not this crate.
pub async fn execute(
    socket: &UdpSocket,
    attempt: &Attempt,
    nonce: &[u8],
    wait: Duration,
    scan: &[u16],
) -> Result<Executed> {
    match attempt {
        Attempt::Ipv6Direct(remote) => {
            punch(socket, *remote, nonce, wait)
                .await
                .map(|remote| Executed {
                    remote,
                    kind: AttemptKind::Ipv6,
                })
        }
        Attempt::Mapped(remote) => {
            punch(socket, *remote, nonce, wait)
                .await
                .map(|remote| Executed {
                    remote,
                    kind: AttemptKind::Mapped,
                })
        }
        Attempt::Observed(remote) => {
            punch(socket, *remote, nonce, wait)
                .await
                .map(|remote| Executed {
                    remote,
                    kind: AttemptKind::Observed,
                })
        }
        Attempt::Predicted { remote, ports } => {
            birthday_scan(socket, remote.ip(), ports.iter().copied(), nonce, wait)
                .await?
                .map(|remote| Executed {
                    remote,
                    kind: AttemptKind::Predicted,
                })
                .ok_or(NatError::NoPath)
        }
        Attempt::BirthdayScan { remote, budget } => {
            birthday_scan(socket, *remote, scan.iter().copied(), nonce, *budget)
                .await?
                .map(|remote| Executed {
                    remote,
                    kind: AttemptKind::Scan,
                })
                .ok_or(NatError::NoPath)
        }
        Attempt::Coordinated => Err(NatError::Unsupported(
            "a coordinated attempt needs an external signaller",
        )),
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use tokio::net::UdpSocket;

    use super::{AttemptKind, execute};
    use crate::plan::Attempt;

    const NONCE: [u8; 16] = *b"ovvc-execute-tes";

    async fn responder() -> (UdpSocket, std::net::SocketAddr) {
        let socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let address = socket.local_addr().unwrap();
        (socket, address)
    }

    async fn answer_once(socket: UdpSocket) {
        let mut buffer = [0u8; 64];
        let (length, from) = socket.recv_from(&mut buffer).await.unwrap();
        assert_eq!(&buffer[..length], &NONCE);
        socket.send_to(&NONCE, from).await.unwrap();
    }

    #[tokio::test]
    async fn an_observed_attempt_punches_the_announced_endpoint() {
        let (responder, address) = responder().await;
        let task = tokio::spawn(answer_once(responder));
        let socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let done = execute(
            &socket,
            &Attempt::Observed(address),
            &NONCE,
            Duration::from_secs(1),
            &[],
        )
        .await
        .expect("the announced endpoint answers");
        assert_eq!(done.remote, address);
        assert_eq!(done.kind, AttemptKind::Observed);
        task.await.unwrap();
    }

    #[tokio::test]
    async fn a_predicted_attempt_scans_only_the_predicted_ports() {
        let (responder, address) = responder().await;
        let task = tokio::spawn(answer_once(responder));
        let socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let attempt = Attempt::Predicted {
            remote: address,
            ports: vec![address.port()],
        };
        let done = execute(&socket, &attempt, &NONCE, Duration::from_secs(1), &[])
            .await
            .expect("the predicted port answers");
        assert_eq!(done.kind, AttemptKind::Predicted);
        task.await.unwrap();
    }

    #[tokio::test]
    async fn a_birthday_attempt_uses_the_supplied_range() {
        let (responder, address) = responder().await;
        let task = tokio::spawn(answer_once(responder));
        let socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let attempt = Attempt::BirthdayScan {
            remote: address.ip(),
            budget: Duration::from_secs(1),
        };
        let done = execute(
            &socket,
            &attempt,
            &NONCE,
            Duration::from_secs(1),
            &[address.port()],
        )
        .await
        .expect("the scan finds the listener");
        assert_eq!(done.kind, AttemptKind::Scan);
        task.await.unwrap();
    }

    #[tokio::test]
    async fn a_coordinated_attempt_needs_an_external_signaller() {
        let socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let result = execute(
            &socket,
            &Attempt::Coordinated,
            &NONCE,
            Duration::from_millis(50),
            &[],
        )
        .await;
        assert!(matches!(result, Err(crate::NatError::Unsupported(_))));
    }
}
