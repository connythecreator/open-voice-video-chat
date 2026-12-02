//! A UDP media peer: packetise, seal, send; receive, open, reassemble.
//!
//! One actor owns the socket and both stream keys for one remote author. The
//! actor is the only place the send counter and the receive replay window are
//! touched, so neither can race. The remote endpoint is supplied by the
//! candidate exchange; this module does not discover it.
//!
//! The wire payload is the plaintext RTP header followed by the sealed body
//! (descriptor plus fragment plus tag). Only datagrams from the configured
//! remote are accepted.

use std::net::SocketAddr;
use std::sync::Arc;

use ovvc_crypto::{PacketReplay, STREAM_TAG_BYTES, StreamSealer};
use ovvc_media::rtp::{
    CompletedFrame, FrameMeta, RTP_HEADER_BYTES, RtpDepacketiser, RtpHeader, RtpPacket,
    RtpPacketiser,
};
use tokio::net::UdpSocket;
use tokio::sync::mpsc;

/// The largest datagram this actor sends unless configured otherwise.
pub const DEFAULT_MTU: usize = 1200;

/// A pre-media punch both peers run with the same nonce.
#[derive(Debug, Clone, Copy)]
pub struct Punch {
    pub nonce: [u8; 16],
    pub wait: std::time::Duration,
}

/// Where and how one UDP media peer runs.
#[derive(Debug, Clone, Copy)]
pub struct UdpMediaConfig {
    /// The peer's public UDP endpoint, learned from the candidate exchange.
    pub remote: SocketAddr,
    /// The stream identifier the header and the per-packet nonce use.
    pub ssrc: u32,
    /// The negotiated dynamic payload type.
    pub payload_type: u8,
    /// The largest complete datagram, header and tag included.
    pub mtu: usize,
    /// The first packet counter. The low 16 bits become the RTP sequence, and
    /// the peer's extended counter derives the nonce.
    pub start_counter: u64,
    /// Punch the endpoint before carrying media.
    pub punch: Option<Punch>,
}

/// The first non-loopback IPv4 address, or loopback when there is none.
///
/// A socket bound to `0.0.0.0` advertises this address in its candidate.
pub fn primary_ipv4() -> std::net::IpAddr {
    if_addrs::get_if_addrs()
        .ok()
        .and_then(|interfaces| {
            interfaces
                .into_iter()
                .map(|interface| interface.ip())
                .find(|ip| ip.is_ipv4() && !ip.is_loopback())
        })
        .unwrap_or(std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST))
}

/// A frame to send.
#[derive(Debug, Clone)]
pub struct OutgoingFrame {
    pub timestamp_90k: u32,
    pub keyframe: bool,
    pub meta: FrameMeta,
    pub payload: Vec<u8>,
}

enum Command {
    Send(OutgoingFrame),
    Close,
}

/// The caller's handle to one media peer.
#[derive(Clone)]
pub struct UdpMediaHandle {
    commands: mpsc::Sender<Command>,
}

impl UdpMediaHandle {
    /// Packetise and send one access unit.
    pub async fn send_frame(&self, frame: OutgoingFrame) -> Result<(), String> {
        self.commands
            .send(Command::Send(frame))
            .await
            .map_err(|_| "the media peer has stopped".to_string())
    }

    /// Stop the actor and close its socket.
    pub fn close(&self) {
        let _ = self.commands.try_send(Command::Close);
    }
}

/// Start one media peer.
///
/// `send` seals outgoing packets and `recv` opens incoming ones; the caller
/// derives them from the call keyring for opposite directions. Completed
/// frames are delivered on `frames`.
pub fn spawn(
    socket: Arc<UdpSocket>,
    config: UdpMediaConfig,
    send: StreamSealer,
    recv: StreamSealer,
    frames: mpsc::Sender<CompletedFrame>,
) -> UdpMediaHandle {
    let (commands, command_rx) = mpsc::channel(8);
    tokio::spawn(run(socket, config, send, recv, frames, command_rx));
    UdpMediaHandle { commands }
}

async fn run(
    socket: Arc<UdpSocket>,
    config: UdpMediaConfig,
    send: StreamSealer,
    recv: StreamSealer,
    frames: mpsc::Sender<CompletedFrame>,
    mut commands: mpsc::Receiver<Command>,
) {
    let mut counter = config.start_counter;
    let mut replay = PacketReplay::new();
    let mut depacketiser = RtpDepacketiser::new();
    let mut extender = StreamCounter::default();
    let mut buffer = vec![0u8; config.mtu.max(DEFAULT_MTU) + 1];

    if let Some(punch) = config.punch {
        // Both peers send the same nonce, so each side's first reply proves
        // the mapping. A failed punch is not fatal: the first media frame may
        // still traverse an endpoint that is reachable already.
        let outcome =
            crate::nat_punch::punch(&socket, config.remote, &punch.nonce, punch.wait).await;
        eprintln!("udp actor: punch {outcome:?} remote={}", config.remote);
    }

    loop {
        tokio::select! {
            command = commands.recv() => {
                match command {
                    Some(Command::Send(frame)) => {
                        send_frame(
                            &socket,
                            &config,
                            &send,
                            &frame,
                            &mut counter,
                        )
                        .await;
                    }
                    Some(Command::Close) | None => return,
                }
            }
            received = socket.recv_from(&mut buffer) => {
                let Ok((length, from)) = received else {
                    return;
                };
                if from != config.remote || length <= RTP_HEADER_BYTES {
                    continue;
                }
                let Some(header) = RtpHeader::decode(&buffer[..length]) else {
                    continue;
                };
                let payload = &buffer[RTP_HEADER_BYTES..length];
                let counter = extender.extend(header.sequence);
                let Ok(plaintext) = replay.open(&recv, header.ssrc, counter, payload) else {
                    continue;
                };
                if let Some(frame) = depacketiser.push(RtpPacket {
                    header,
                    payload: plaintext,
                }) {
                    // A slow consumer drops a frame; the next keyframe
                    // repairs the picture.
                    let _ = frames.try_send(frame);
                }
            }
        }
    }
}

async fn send_frame(
    socket: &UdpSocket,
    config: &UdpMediaConfig,
    sealer: &StreamSealer,
    frame: &OutgoingFrame,
    counter: &mut u64,
) {
    let mut packetiser =
        RtpPacketiser::new(config.ssrc, config.payload_type, (*counter & 0xFFFF) as u16);
    let Ok(packets) = packetiser.packetise(
        frame.timestamp_90k,
        frame.keyframe,
        frame.meta,
        &frame.payload,
        // The packetiser sizes the plaintext fragment; leave room for the
        // AEAD tag so the complete datagram stays inside the MTU.
        config.mtu.saturating_sub(STREAM_TAG_BYTES),
    ) else {
        return;
    };
    let mut datagram = Vec::with_capacity(config.mtu);
    for packet in packets {
        let Ok(sealed) = sealer.seal(config.ssrc, *counter, &packet.payload) else {
            return;
        };
        datagram.clear();
        datagram.extend_from_slice(&packet.header.encode());
        datagram.extend_from_slice(&sealed);
        if socket.send_to(&datagram, config.remote).await.is_err() {
            return;
        }
        *counter = counter.saturating_add(1);
    }
}

/// Extends a wrapping RTP sequence to a monotonic 64-bit counter.
#[derive(Debug, Default)]
struct StreamCounter {
    highest: Option<u64>,
}

impl StreamCounter {
    fn extend(&mut self, sequence: u16) -> u64 {
        let Some(highest) = self.highest else {
            let first = u64::from(sequence);
            self.highest = Some(first);
            return first;
        };
        let mut candidate = (highest & !0xFFFF) | u64::from(sequence);
        if candidate + 0x8000 < highest {
            candidate += 0x10000;
        } else if candidate > highest + 0x8000 {
            candidate = candidate.saturating_sub(0x10000);
        }
        self.highest = Some(candidate.max(highest));
        candidate
    }
}

#[cfg(test)]
mod tests {
    use std::net::SocketAddr;
    use std::sync::Arc;

    use ovvc_crypto::{STREAM_KEY_BYTES, StreamSealer};
    use ovvc_media::rtp::{FrameMeta, FrameSource};
    use tokio::net::UdpSocket;
    use tokio::sync::mpsc;
    use tokio::time::{Duration, timeout};

    use super::{DEFAULT_MTU, OutgoingFrame, UdpMediaConfig, spawn};

    fn frame(len: usize) -> Vec<u8> {
        (0..len).map(|index| (index % 251) as u8).collect()
    }

    async fn socket() -> (Arc<UdpSocket>, SocketAddr) {
        let socket = Arc::new(UdpSocket::bind("127.0.0.1:0").await.expect("bind"));
        let address = socket.local_addr().expect("local");
        (socket, address)
    }

    #[tokio::test]
    async fn a_sealed_frame_crosses_two_udp_peers() {
        let (a_socket, a_addr) = socket().await;
        let (b_socket, b_addr) = socket().await;
        let key = [5u8; STREAM_KEY_BYTES];
        let (a_to_b, b_from_a) = (StreamSealer::new(key), StreamSealer::new(key));
        let (b_to_a, a_from_b) = (StreamSealer::new(key), StreamSealer::new(key));

        let (a_tx, _a_rx) = mpsc::channel(4);
        let (b_tx, mut b_rx) = mpsc::channel(4);
        let a = spawn(
            a_socket,
            UdpMediaConfig {
                remote: b_addr,
                ssrc: 1,
                payload_type: 96,
                mtu: DEFAULT_MTU,
                start_counter: 1_000,
                punch: None,
            },
            a_to_b,
            a_from_b,
            a_tx,
        );
        let _b = spawn(
            b_socket,
            UdpMediaConfig {
                remote: a_addr,
                ssrc: 2,
                payload_type: 96,
                mtu: DEFAULT_MTU,
                start_counter: 7_000,
                punch: None,
            },
            b_to_a,
            b_from_a,
            b_tx,
        );

        let data = frame(3_000);
        let meta = FrameMeta {
            author: ovvc_core::AuthorId([1; 32]),
            source: FrameSource::Camera,
            width: 160,
            height: 120,
        };
        a.send_frame(OutgoingFrame {
            timestamp_90k: 90_000,
            keyframe: true,
            meta,
            payload: data.clone(),
        })
        .await
        .expect("send");

        let completed = timeout(Duration::from_secs(2), b_rx.recv())
            .await
            .expect("a frame arrives")
            .expect("a frame");
        assert!(completed.keyframe);
        assert_eq!(completed.meta, meta);
        assert_eq!(completed.payload, data);
        assert_eq!(completed.timestamp, 90_000);
    }
}
