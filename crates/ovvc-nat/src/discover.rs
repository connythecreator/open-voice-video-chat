//! Observe a socket from several endpoints and classify the NAT.

use std::net::SocketAddr;
use std::time::Duration;

use tokio::net::UdpSocket;

use crate::classify::Observation;
use crate::stun::stun_bind;
use crate::{NatError, Result};

/// Ask each observer what endpoint it sees for `socket`.
///
/// An observer that does not answer is skipped, because one unreachable STUN
/// server must not hide the others. If none answer, there is no evidence to
/// classify the NAT.
pub async fn observe(
    socket: &UdpSocket,
    observers: &[SocketAddr],
    wait: Duration,
) -> Result<Vec<Observation>> {
    let mut observations = Vec::with_capacity(observers.len());
    for observer in observers {
        match stun_bind(socket, *observer, wait).await {
            Ok(external) => observations.push(Observation {
                observer: *observer,
                external,
            }),
            Err(NatError::Timeout) => {}
            Err(error) => return Err(error),
        }
    }
    if observations.is_empty() {
        return Err(NatError::NoPath);
    }
    Ok(observations)
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use tokio::net::UdpSocket;

    use super::observe;
    use crate::classify::{MappingBehavior, classify};
    use crate::test_support::spawn_stun_observer;

    #[tokio::test]
    async fn two_observers_reveal_an_endpoint_independent_nat() {
        let (first, first_task) = spawn_stun_observer().await;
        let (second, second_task) = spawn_stun_observer().await;
        let socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let observations = observe(&socket, &[first, second], Duration::from_secs(1))
            .await
            .expect("two observations");
        assert_eq!(observations.len(), 2);
        assert_eq!(
            classify(&observations).mapping,
            MappingBehavior::EndpointIndependent
        );
        first_task.abort();
        second_task.abort();
    }

    #[tokio::test]
    async fn a_silent_observer_is_skipped() {
        let (live, live_task) = spawn_stun_observer().await;
        let silent = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let silent_address = silent.local_addr().unwrap();
        let socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let observations = observe(&socket, &[live, silent_address], Duration::from_millis(150))
            .await
            .expect("one observation survives");
        assert_eq!(observations.len(), 1);
        live_task.abort();
        drop(silent);
    }

    #[tokio::test]
    async fn no_answer_is_no_path() {
        let silent = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let address = silent.local_addr().unwrap();
        let socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let result = observe(&socket, &[address], Duration::from_millis(100)).await;
        assert!(matches!(result, Err(crate::NatError::NoPath)));
    }
}
