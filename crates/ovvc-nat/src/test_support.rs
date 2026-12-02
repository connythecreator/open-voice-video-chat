//! Test-only helpers that speak the small part of STUN the crate needs.

use std::net::SocketAddr;

use tokio::net::UdpSocket;
use tokio::task::JoinHandle;

const MAGIC: [u8; 4] = [0x21, 0x12, 0xa4, 0x42];

fn response(observed: SocketAddr, transaction: [u8; 12]) -> Vec<u8> {
    let mut value = Vec::new();
    value.push(0x00);
    value.push(match observed {
        SocketAddr::V4(_) => 0x01,
        SocketAddr::V6(_) => 0x02,
    });
    let port = observed.port() ^ u16::from_be_bytes([MAGIC[0], MAGIC[1]]);
    value.extend_from_slice(&port.to_be_bytes());
    match observed.ip() {
        std::net::IpAddr::V4(ip) => {
            for (index, byte) in ip.octets().iter().enumerate() {
                value.push(*byte ^ MAGIC[index]);
            }
        }
        std::net::IpAddr::V6(ip) => {
            let mut mask = [0u8; 16];
            mask[..4].copy_from_slice(&MAGIC);
            mask[4..].copy_from_slice(&transaction);
            for (index, byte) in ip.octets().iter().enumerate() {
                value.push(*byte ^ mask[index]);
            }
        }
    }

    let mut response = Vec::new();
    response.extend_from_slice(&[0x01, 0x01]);
    response.extend_from_slice(&((value.len() + 4) as u16).to_be_bytes());
    response.extend_from_slice(&MAGIC);
    response.extend_from_slice(&transaction);
    response.extend_from_slice(&[0x00, 0x20]);
    response.extend_from_slice(&(value.len() as u16).to_be_bytes());
    response.extend_from_slice(&value);
    response
}

/// Start a loopback STUN observer that reports each client's source address.
pub(crate) async fn spawn_stun_observer() -> (SocketAddr, JoinHandle<()>) {
    let socket = UdpSocket::bind("127.0.0.1:0").await.expect("observer bind");
    let address = socket.local_addr().expect("observer address");
    let task = tokio::spawn(async move {
        let mut buffer = [0u8; 1500];
        while let Ok((length, from)) = socket.recv_from(&mut buffer).await {
            if length < 20 {
                continue;
            }
            let transaction: [u8; 12] = buffer[8..20].try_into().expect("transaction");
            let _ = socket.send_to(&response(from, transaction), from).await;
        }
    });
    (address, task)
}
