//! STUN binding requests and responses.
//!
//! Only the binding method and the XOR-MAPPED-ADDRESS attribute are needed:
//! the NAT layer asks an observer what endpoint it sees, and carries no
//! application traffic through it.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::time::Duration;

use rand::RngCore;
use tokio::net::UdpSocket;
use tokio::time::timeout;

use crate::{NatError, Result};

const MAGIC: [u8; 4] = [0x21, 0x12, 0xa4, 0x42];
const BINDING_REQUEST: u16 = 0x0001;
const BINDING_SUCCESS: u16 = 0x0101;
const XOR_MAPPED_ADDRESS: u16 = 0x0020;

/// Build a 20-byte binding request with `transaction` as its transaction id.
pub fn encode_binding_request(transaction: [u8; 12]) -> Vec<u8> {
    let mut request = Vec::with_capacity(20);
    request.extend_from_slice(&BINDING_REQUEST.to_be_bytes());
    request.extend_from_slice(&0u16.to_be_bytes());
    request.extend_from_slice(&MAGIC);
    request.extend_from_slice(&transaction);
    request
}

/// Read the XOR-MAPPED-ADDRESS from a binding success response.
///
/// The caller is responsible for matching the transaction id when it sent the
/// request itself, because a response without a matching id is not evidence
/// about this socket.
pub fn parse_binding_response(bytes: &[u8]) -> Result<SocketAddr> {
    if bytes.len() < 20 {
        return Err(NatError::Protocol(
            "STUN response is shorter than its header",
        ));
    }
    if bytes[4..8] != MAGIC {
        return Err(NatError::Protocol("STUN magic cookie is missing"));
    }
    if u16::from_be_bytes([bytes[0], bytes[1]]) != BINDING_SUCCESS {
        return Err(NatError::Protocol("STUN response is not a binding success"));
    }
    let length = usize::from(u16::from_be_bytes([bytes[2], bytes[3]]));
    let end = 20usize
        .checked_add(length)
        .filter(|end| *end <= bytes.len())
        .ok_or(NatError::Protocol(
            "STUN response length exceeds the datagram",
        ))?;
    let transaction: [u8; 12] = bytes[8..20].try_into().expect("twelve bytes");

    let mut offset = 20;
    while offset + 4 <= end {
        let kind = u16::from_be_bytes([bytes[offset], bytes[offset + 1]]);
        let value_length = usize::from(u16::from_be_bytes([bytes[offset + 2], bytes[offset + 3]]));
        let value_start = offset + 4;
        let value_end = value_start
            .checked_add(value_length)
            .filter(|value_end| *value_end <= end)
            .ok_or(NatError::Protocol("STUN attribute exceeds the response"))?;
        if kind == XOR_MAPPED_ADDRESS {
            return parse_xor_mapped(&bytes[value_start..value_end], transaction);
        }
        let padded = value_length.div_ceil(4) * 4;
        offset = value_start
            .checked_add(padded)
            .ok_or(NatError::Protocol("STUN attribute offset overflow"))?;
    }
    Err(NatError::Protocol(
        "STUN response has no XOR-MAPPED-ADDRESS",
    ))
}

fn parse_xor_mapped(value: &[u8], transaction: [u8; 12]) -> Result<SocketAddr> {
    if value.len() < 4 {
        return Err(NatError::Protocol("XOR-MAPPED-ADDRESS is too short"));
    }
    let family = value[1];
    let port = u16::from_be_bytes([value[2], value[3]]) ^ u16::from_be_bytes([MAGIC[0], MAGIC[1]]);
    match (family, value.len()) {
        (0x01, 8) => {
            let mut octets = [0u8; 4];
            for (index, byte) in value[4..8].iter().enumerate() {
                octets[index] = *byte ^ MAGIC[index];
            }
            Ok(SocketAddr::new(IpAddr::V4(Ipv4Addr::from(octets)), port))
        }
        (0x02, 20) => {
            let mut mask = [0u8; 16];
            mask[..4].copy_from_slice(&MAGIC);
            mask[4..].copy_from_slice(&transaction);
            let mut octets = [0u8; 16];
            for (index, byte) in value[4..20].iter().enumerate() {
                octets[index] = *byte ^ mask[index];
            }
            Ok(SocketAddr::new(IpAddr::V6(Ipv6Addr::from(octets)), port))
        }
        _ => Err(NatError::Protocol("unsupported XOR-MAPPED-ADDRESS family")),
    }
}

/// Ask `observer` how it sees `socket`, giving up after `wait`.
pub async fn stun_bind(
    socket: &UdpSocket,
    observer: SocketAddr,
    wait: Duration,
) -> Result<SocketAddr> {
    let mut transaction = [0u8; 12];
    rand::thread_rng().fill_bytes(&mut transaction);
    let request = encode_binding_request(transaction);
    socket.send_to(&request, observer).await?;

    let deadline = tokio::time::Instant::now() + wait;
    let mut buffer = [0u8; 1500];
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            return Err(NatError::Timeout);
        }
        let (length, _from) = timeout(remaining, socket.recv_from(&mut buffer))
            .await
            .map_err(|_| NatError::Timeout)??;
        // The transaction id is the evidence. Some observers answer from a
        // different port, so the source address is not part of the check.
        if length < 20 || buffer[8..20] != transaction {
            continue;
        }
        return parse_binding_response(&buffer[..length]);
    }
}

#[cfg(test)]
mod tests {
    use std::net::{IpAddr, Ipv6Addr, SocketAddr};
    use std::time::Duration;

    use tokio::net::UdpSocket;

    use super::{encode_binding_request, parse_binding_response, stun_bind};

    const MAGIC: [u8; 4] = [0x21, 0x12, 0xa4, 0x42];

    fn xor_mapped(addr: SocketAddr, transaction: [u8; 12]) -> Vec<u8> {
        let mut attribute = Vec::new();
        attribute.push(0x00);
        match addr.ip() {
            IpAddr::V4(_) => attribute.push(0x01),
            IpAddr::V6(_) => attribute.push(0x02),
        }
        let xport = addr.port() ^ u16::from_be_bytes([MAGIC[0], MAGIC[1]]);
        attribute.extend_from_slice(&xport.to_be_bytes());
        match addr.ip() {
            IpAddr::V4(ip) => {
                let raw = ip.octets();
                for (index, byte) in raw.iter().enumerate() {
                    attribute.push(*byte ^ MAGIC[index]);
                }
            }
            IpAddr::V6(ip) => {
                let raw = ip.octets();
                let mut mask = [0u8; 16];
                mask[..4].copy_from_slice(&MAGIC);
                mask[4..].copy_from_slice(&transaction);
                for (index, byte) in raw.iter().enumerate() {
                    attribute.push(*byte ^ mask[index]);
                }
            }
        }
        attribute
    }

    fn response_with(addr: SocketAddr, transaction: [u8; 12]) -> Vec<u8> {
        let attribute = xor_mapped(addr, transaction);
        let mut response = Vec::new();
        response.extend_from_slice(&[0x01, 0x01]);
        response.extend_from_slice(&((attribute.len() + 4) as u16).to_be_bytes());
        response.extend_from_slice(&MAGIC);
        response.extend_from_slice(&transaction);
        response.extend_from_slice(&[0x00, 0x20]);
        response.extend_from_slice(&(attribute.len() as u16).to_be_bytes());
        response.extend_from_slice(&attribute);
        response
    }

    #[test]
    fn a_binding_request_has_the_magic_cookie_and_the_transaction() {
        let transaction = [7u8; 12];
        let request = encode_binding_request(transaction);
        assert_eq!(request.len(), 20);
        assert_eq!(u16::from_be_bytes([request[0], request[1]]), 0x0001);
        assert_eq!(&request[4..8], &MAGIC);
        assert_eq!(&request[8..20], &transaction);
    }

    #[test]
    fn an_ipv4_xor_mapped_address_is_decoded() {
        let transaction = [9u8; 12];
        let expected: SocketAddr = "203.0.113.7:5000".parse().unwrap();
        let response = response_with(expected, transaction);
        assert_eq!(
            parse_binding_response(&response).expect("valid response"),
            expected
        );
    }

    #[test]
    fn an_ipv6_xor_mapped_address_is_decoded() {
        let transaction = [11u8; 12];
        let expected: SocketAddr = SocketAddr::new(
            IpAddr::V6(Ipv6Addr::new(0x2001, 0xdb8, 0, 0, 0, 0, 0, 7)),
            5000,
        );
        let response = response_with(expected, transaction);
        assert_eq!(
            parse_binding_response(&response).expect("valid response"),
            expected
        );
    }

    #[test]
    fn a_truncated_response_is_rejected() {
        assert!(parse_binding_response(&[]).is_err());
        assert!(parse_binding_response(&[0x01, 0x01, 0, 0]).is_err());
    }

    #[tokio::test]
    async fn a_loopback_observer_reports_the_client_endpoint() {
        let observer = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let observer_addr = observer.local_addr().unwrap();
        let task = tokio::spawn(async move {
            let mut buffer = [0u8; 128];
            let (length, from) = observer.recv_from(&mut buffer).await.unwrap();
            assert!(length >= 20);
            let transaction: [u8; 12] = buffer[8..20].try_into().unwrap();
            observer
                .send_to(&response_with(from, transaction), from)
                .await
                .unwrap();
        });

        let client = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let local = client.local_addr().unwrap();
        let mapped = stun_bind(&client, observer_addr, Duration::from_secs(2))
            .await
            .expect("mapped address");
        assert_eq!(mapped, local);
        task.await.unwrap();
    }
}
