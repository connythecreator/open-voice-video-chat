//! A UDP media peer carrying both video and audio.
//!
//! One actor owns the socket and one remote endpoint. It packetises and seals
//! outgoing VP9 frames and Opus frames on separate SSRC, sequence and key
//! spaces, and on receive it demultiplexes by payload type, extends the
//! wrapping sequence to a 64-bit counter, opens each packet and either
//! reassembles a video frame or emits an audio frame. Only datagrams from the
//! configured remote are accepted.
//!
//! The wire payload is the plaintext RTP header followed by the sealed body.
//! Audio bodies are the Opus packet; video bodies are the VP9 descriptor,
//! metadata on the first packet, and the fragment.

use std::net::SocketAddr;
use std::sync::Arc;

use ovvc_crypto::{PacketReplay, STREAM_TAG_BYTES, StreamSealer};
use ovvc_media::rtp::{
    CompletedFrame, FrameMeta, RTP_HEADER_BYTES, RtpDepacketiser, RtpHeader, RtpPacket,
    RtpPacketiser,
};
use tokio::net::UdpSocket;
use tokio::sync::mpsc;

/// The largest video datagram this actor sends unless configured otherwise.
pub const DEFAULT_VIDEO_MTU: usize = 1200;
/// The largest audio datagram. An Opus frame is under 1.3 KiB.
pub const DEFAULT_AUDIO_MTU: usize = 1400;
/// The dynamic payload type for VP9.
pub const VIDEO_PAYLOAD_TYPE: u8 = 96;
/// The dynamic payload type for Opus.
pub const OPUS_PAYLOAD_TYPE: u8 = 111;

/// A pre-media punch both peers run with the same nonce.
#[derive(Debug, Clone, Copy)]
pub struct Punch {
    pub nonce: [u8; 16],
    pub wait: std::time::Duration,
}

/// Where and how one UDP media peer runs.
#[derive(Debug, Clone)]
pub struct UdpMediaConfig {
    /// The peer's public UDP endpoint, learned from the candidate exchange.
    pub remote: SocketAddr,
    /// The stream identifier for this member's video.
    pub video_ssrc: u32,
    /// The stream identifier for this member's audio.
    pub audio_ssrc: u32,
    /// The largest complete video datagram, header and tag included.
    pub video_mtu: usize,
    /// The largest complete audio datagram.
    pub audio_mtu: usize,
    /// The first packet counter for each stream. The low 16 bits become the
    /// RTP sequence, and the peer's extended counter derives the nonce.
    pub start_counter: u64,
    /// Punch the endpoint before carrying media.
    pub punch: Option<Punch>,
    /// Endpoints the peer predicted for its NAT towards us, scanned when the
    /// punch fails.
    pub scan_targets: Vec<SocketAddr>,
    /// The shared punch nonce to echo when a peer scans our ports, even if
    /// this side is not punching.
    pub probe_nonce: Option<[u8; 16]>,
}

/// The first non-loopback IPv4 address, or loopback when there is none.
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
    /// Shared so one captured or forwarded frame is not copied once per peer.
    pub payload: Arc<[u8]>,
}

/// What the actor reports.
#[derive(Debug, Clone)]
pub enum UdpMediaEvent {
    Video(CompletedFrame),
    Audio {
        sequence: u16,
        timestamp_48k: u32,
        payload: Vec<u8>,
    },
}

enum Command {
    Video(OutgoingFrame),
    Audio {
        timestamp_48k: u32,
        payload: Vec<u8>,
    },
    Close,
}

/// The caller's handle to one media peer.
#[derive(Clone)]
pub struct UdpMediaHandle {
    commands: mpsc::Sender<Command>,
}

impl UdpMediaHandle {
    /// Packetise and send one video access unit.
    pub async fn send_frame(&self, frame: OutgoingFrame) -> Result<(), String> {
        self.commands
            .send(Command::Video(frame))
            .await
            .map_err(|_| "the media peer has stopped".to_string())
    }

    /// Packetise and send one Opus frame.
    pub async fn send_audio(&self, timestamp_48k: u32, payload: Vec<u8>) -> Result<(), String> {
        self.commands
            .send(Command::Audio {
                timestamp_48k,
                payload,
            })
            .await
            .map_err(|_| "the media peer has stopped".to_string())
    }

    /// Send one video frame without waiting for a slow peer.
    ///
    /// A full queue drops the frame. Video recovers on the next keyframe, and
    /// a shared media pump must never block on one peer's punch or scan.
    pub fn try_send_frame(&self, frame: OutgoingFrame) -> Result<(), String> {
        match self.commands.try_send(Command::Video(frame)) {
            Ok(()) | Err(mpsc::error::TrySendError::Full(_)) => Ok(()),
            Err(mpsc::error::TrySendError::Closed(_)) => {
                Err("the media peer has stopped".to_string())
            }
        }
    }

    /// Send one Opus frame without waiting for a slow peer.
    pub fn try_send_audio(&self, timestamp_48k: u32, payload: Vec<u8>) -> Result<(), String> {
        match self.commands.try_send(Command::Audio {
            timestamp_48k,
            payload,
        }) {
            Ok(()) | Err(mpsc::error::TrySendError::Full(_)) => Ok(()),
            Err(mpsc::error::TrySendError::Closed(_)) => {
                Err("the media peer has stopped".to_string())
            }
        }
    }

    /// Stop the actor and close its socket.
    pub fn close(&self) {
        let _ = self.commands.try_send(Command::Close);
    }
}

/// Start one media peer.
///
/// The four sealers are this member's send and receive keys for the video and
/// audio streams, derived from the call keyring. Completed frames are
/// delivered on `events`.
#[allow(clippy::too_many_arguments)]
pub fn spawn(
    socket: Arc<UdpSocket>,
    config: UdpMediaConfig,
    video_send: StreamSealer,
    video_recv: StreamSealer,
    audio_send: StreamSealer,
    audio_recv: StreamSealer,
    events: mpsc::Sender<UdpMediaEvent>,
) -> UdpMediaHandle {
    let (commands, command_rx) = mpsc::channel(16);
    tokio::spawn(run(
        socket, config, video_send, video_recv, audio_send, audio_recv, events, command_rx,
    ));
    UdpMediaHandle { commands }
}

#[allow(clippy::too_many_arguments)]
async fn run(
    socket: Arc<UdpSocket>,
    config: UdpMediaConfig,
    video_send: StreamSealer,
    video_recv: StreamSealer,
    audio_send: StreamSealer,
    audio_recv: StreamSealer,
    events: mpsc::Sender<UdpMediaEvent>,
    mut commands: mpsc::Receiver<Command>,
) {
    let mut remote = config.remote;
    let mut video_counter = config.start_counter;
    let mut audio_counter = config.start_counter;
    let mut video_replay = PacketReplay::new();
    let mut audio_replay = PacketReplay::new();
    let mut depacketiser = RtpDepacketiser::new();
    let mut video_sequence = StreamCounter::default();
    let mut audio_sequence = StreamCounter::default();
    let mut buffer = vec![
        0u8;
        config
            .video_mtu
            .max(config.audio_mtu)
            .max(DEFAULT_AUDIO_MTU)
            + 1
    ];

    if let Some(punch) = config.punch {
        // Both peers send the same nonce, so each side's first reply proves
        // the mapping. When that fails, scan the peer's predicted ports: a
        // symmetric NAT allocates one of them for the send that created the
        // mapping, and the scan's nonce finds it.
        let punched = crate::nat_punch::punch(&socket, remote, &punch.nonce, punch.wait).await;
        if let Ok(source) = punched {
            // The source that answered is the peer's real mapping for this
            // socket, which can differ from the advertised candidate.
            remote = source;
        } else if !config.scan_targets.is_empty() {
            let ports: Vec<u16> = config
                .scan_targets
                .iter()
                .map(|target| target.port())
                .collect();
            if let Ok(Some(source)) = ovvc_nat::birthday_scan(
                &socket,
                remote.ip(),
                ports,
                &punch.nonce,
                std::time::Duration::from_secs(2),
            )
            .await
            {
                remote = source;
            }
        }
    }

    loop {
        tokio::select! {
            command = commands.recv() => {
                match command {
                    Some(Command::Video(frame)) => {
                        send_video(&socket, &config, remote, &video_send, &frame, &mut video_counter).await;
                    }
                    Some(Command::Audio { timestamp_48k, payload }) => {
                        send_audio(&socket, &config, remote, &audio_send, timestamp_48k, &payload, &mut audio_counter).await;
                    }
                    Some(Command::Close) | None => return,
                }
            }
            received = socket.recv_from(&mut buffer) => {
                let Ok((length, from)) = received else {
                    return;
                };
                // A peer scanning our predicted ports sends the shared punch
                // nonce. Echo it before the media source check: the probe comes
                // from the port the NAT just allocated, so it may differ from
                // the candidate we know.
                if let Some(nonce) = config.probe_nonce
                    && length == nonce.len()
                    && buffer[..length] == nonce
                {
                    let _ = socket.send_to(&buffer[..length], from).await;
                    continue;
                }
                if from != remote || length <= RTP_HEADER_BYTES {
                    continue;
                }
                let Some(header) = RtpHeader::decode(&buffer[..length]) else {
                    continue;
                };
                let payload = &buffer[RTP_HEADER_BYTES..length];
                match header.payload_type {
                    VIDEO_PAYLOAD_TYPE => {
                        let counter = video_sequence.extend(header.sequence);
                        let Ok(plaintext) = video_replay.open(&video_recv, header.ssrc, counter, payload) else {
                            continue;
                        };
                        if let Some(frame) = depacketiser.push(RtpPacket { header, payload: plaintext })
                            && events.try_send(UdpMediaEvent::Video(frame)).is_err()
                        {
                            // A slow consumer drops a frame; the next keyframe
                            // repairs the picture.
                        }
                    }
                    OPUS_PAYLOAD_TYPE => {
                        let counter = audio_sequence.extend(header.sequence);
                        let Ok(plaintext) = audio_replay.open(&audio_recv, header.ssrc, counter, payload) else {
                            continue;
                        };
                        // Audio is lossy and replaces itself.
                        let _ = events.try_send(UdpMediaEvent::Audio {
                            sequence: header.sequence,
                            timestamp_48k: header.timestamp,
                            payload: plaintext,
                        });
                    }
                    _ => {}
                }
            }
        }
    }
}

async fn send_video(
    socket: &UdpSocket,
    config: &UdpMediaConfig,
    remote: SocketAddr,
    sealer: &StreamSealer,
    frame: &OutgoingFrame,
    counter: &mut u64,
) {
    let mut packetiser = RtpPacketiser::new(
        config.video_ssrc,
        VIDEO_PAYLOAD_TYPE,
        (*counter & 0xFFFF) as u16,
    );
    let Ok(packets) = packetiser.packetise(
        frame.timestamp_90k,
        frame.keyframe,
        frame.meta,
        &frame.payload,
        // Leave room for the AEAD tag so the datagram stays inside the MTU.
        config.video_mtu.saturating_sub(STREAM_TAG_BYTES),
    ) else {
        return;
    };
    let mut datagram = Vec::with_capacity(config.video_mtu);
    for packet in packets {
        let Ok(sealed) = sealer.seal(config.video_ssrc, *counter, &packet.payload) else {
            return;
        };
        datagram.clear();
        datagram.extend_from_slice(&packet.header.encode());
        datagram.extend_from_slice(&sealed);
        if socket.send_to(&datagram, remote).await.is_err() {
            return;
        }
        *counter = counter.saturating_add(1);
    }
}

async fn send_audio(
    socket: &UdpSocket,
    config: &UdpMediaConfig,
    remote: SocketAddr,
    sealer: &StreamSealer,
    timestamp_48k: u32,
    payload: &[u8],
    counter: &mut u64,
) {
    let mut packetiser = RtpPacketiser::new(
        config.audio_ssrc,
        OPUS_PAYLOAD_TYPE,
        (*counter & 0xFFFF) as u16,
    );
    let Ok(packet) = packetiser.packetise_audio(
        timestamp_48k,
        payload,
        // Leave room for the AEAD tag so the datagram stays inside the MTU.
        config.audio_mtu.saturating_sub(STREAM_TAG_BYTES),
    ) else {
        return;
    };
    let Ok(sealed) = sealer.seal(config.audio_ssrc, *counter, &packet.payload) else {
        return;
    };
    let mut datagram = Vec::with_capacity(RTP_HEADER_BYTES + sealed.len());
    datagram.extend_from_slice(&packet.header.encode());
    datagram.extend_from_slice(&sealed);
    if socket.send_to(&datagram, remote).await.is_ok() {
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

    use ovvc_crypto::{STREAM_KEY_BYTES, STREAM_TAG_BYTES, StreamSealer};
    use ovvc_media::rtp::{FrameMeta, FrameSource, RTP_HEADER_BYTES};
    use tokio::net::UdpSocket;
    use tokio::sync::mpsc;
    use tokio::time::{Duration, timeout};

    use super::{
        DEFAULT_AUDIO_MTU, DEFAULT_VIDEO_MTU, OutgoingFrame, UdpMediaConfig, UdpMediaEvent,
        UdpMediaHandle, spawn,
    };

    fn frame(len: usize) -> Vec<u8> {
        (0..len).map(|index| (index % 251) as u8).collect()
    }

    async fn socket() -> (Arc<UdpSocket>, SocketAddr) {
        let socket = Arc::new(UdpSocket::bind("127.0.0.1:0").await.expect("bind"));
        let address = socket.local_addr().expect("local");
        (socket, address)
    }

    fn config(remote: SocketAddr, start_counter: u64) -> UdpMediaConfig {
        UdpMediaConfig {
            remote,
            video_ssrc: 1,
            audio_ssrc: 2,
            video_mtu: DEFAULT_VIDEO_MTU,
            audio_mtu: DEFAULT_AUDIO_MTU,
            start_counter,
            punch: None,
            scan_targets: Vec::new(),
            probe_nonce: None,
        }
    }

    fn sealer() -> StreamSealer {
        StreamSealer::new([5u8; STREAM_KEY_BYTES])
    }

    #[tokio::test]
    async fn a_sealed_video_frame_crosses_two_udp_peers() {
        let (a_socket, a_addr) = socket().await;
        let (b_socket, b_addr) = socket().await;
        let (a_tx, _a_rx) = mpsc::channel(4);
        let (b_tx, mut b_rx) = mpsc::channel(4);
        let a = spawn(
            a_socket,
            config(b_addr, 1_000),
            sealer(),
            sealer(),
            sealer(),
            sealer(),
            a_tx,
        );
        let _b = spawn(
            b_socket,
            config(a_addr, 7_000),
            sealer(),
            sealer(),
            sealer(),
            sealer(),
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
            payload: data.clone().into(),
        })
        .await
        .expect("send");

        let event = timeout(Duration::from_secs(2), b_rx.recv())
            .await
            .expect("a frame arrives")
            .expect("a frame");
        let UdpMediaEvent::Video(completed) = event else {
            panic!("expected video");
        };
        assert!(completed.keyframe);
        assert_eq!(completed.meta, meta);
        assert_eq!(completed.payload, data);
    }

    #[tokio::test]
    async fn a_sealed_audio_frame_crosses_two_udp_peers() {
        let (a_socket, a_addr) = socket().await;
        let (b_socket, b_addr) = socket().await;
        let (a_tx, _a_rx) = mpsc::channel(4);
        let (b_tx, mut b_rx) = mpsc::channel(4);
        let a = spawn(
            a_socket,
            config(b_addr, 1),
            sealer(),
            sealer(),
            sealer(),
            sealer(),
            a_tx,
        );
        let _b = spawn(
            b_socket,
            config(a_addr, 1),
            sealer(),
            sealer(),
            sealer(),
            sealer(),
            b_tx,
        );

        a.send_audio(960, b"opus-frame".to_vec())
            .await
            .expect("send");
        let event = timeout(Duration::from_secs(2), b_rx.recv())
            .await
            .expect("an audio frame arrives")
            .expect("an audio frame");
        let UdpMediaEvent::Audio {
            timestamp_48k,
            payload,
            ..
        } = event
        else {
            panic!("expected audio");
        };
        assert_eq!(timestamp_48k, 960);
        assert_eq!(payload, b"opus-frame");
    }
    #[tokio::test]
    async fn a_failed_punch_falls_back_to_the_predicted_port_scan() {
        let (a_socket, a_addr) = socket().await;
        let (b_socket, b_addr) = socket().await;
        // A keeps a dummy remote so its punch cannot succeed.
        let (dummy_socket, dummy_addr) = socket().await;
        drop(dummy_socket);
        let nonce = [9u8; 16];
        let wait = Duration::from_millis(250);

        let (a_tx, _a_rx) = mpsc::channel(4);
        let (b_tx, mut b_rx) = mpsc::channel(4);
        let a = spawn(
            a_socket,
            UdpMediaConfig {
                remote: dummy_addr,
                video_ssrc: 1,
                audio_ssrc: 2,
                video_mtu: DEFAULT_VIDEO_MTU,
                audio_mtu: DEFAULT_AUDIO_MTU,
                start_counter: 1,
                punch: Some(super::Punch { nonce, wait }),
                scan_targets: vec![b_addr],
                probe_nonce: Some(nonce),
            },
            sealer(),
            sealer(),
            sealer(),
            sealer(),
            a_tx,
        );
        let _b = spawn(
            b_socket,
            UdpMediaConfig {
                remote: a_addr,
                video_ssrc: 3,
                audio_ssrc: 4,
                video_mtu: DEFAULT_VIDEO_MTU,
                audio_mtu: DEFAULT_AUDIO_MTU,
                start_counter: 1,
                punch: None,
                scan_targets: Vec::new(),
                probe_nonce: Some(nonce),
            },
            sealer(),
            sealer(),
            sealer(),
            sealer(),
            b_tx,
        );

        // After the punch timeout the actor scans B's port, B echoes the
        // nonce, and the adopted endpoint carries media.
        tokio::time::sleep(Duration::from_millis(1_500)).await;
        a.send_audio(960, b"scanned".to_vec()).await.expect("send");
        let event = timeout(Duration::from_secs(3), b_rx.recv())
            .await
            .expect("a scanned frame arrives")
            .expect("a frame");
        let UdpMediaEvent::Audio { payload, .. } = event else {
            panic!("expected audio");
        };
        assert_eq!(payload, b"scanned");
    }

    #[tokio::test]
    async fn a_full_media_queue_drops_instead_of_blocking() {
        let (commands, _receiver) = mpsc::channel(1);
        let handle = UdpMediaHandle { commands };
        handle
            .try_send_audio(0, b"first".to_vec())
            .expect("the first frame queues");
        handle
            .try_send_audio(0, b"second".to_vec())
            .expect("a full queue drops the frame without blocking");
    }

    #[tokio::test]
    async fn an_audio_datagram_stays_inside_the_audio_mtu() {
        let (a_socket, a_addr) = socket().await;
        let receiver = UdpSocket::bind("127.0.0.1:0").await.expect("receiver");
        let receiver_addr = receiver.local_addr().expect("receiver addr");
        let (a_tx, _a_rx) = mpsc::channel(4);
        let a = spawn(
            a_socket,
            config(receiver_addr, 1),
            sealer(),
            sealer(),
            sealer(),
            sealer(),
            a_tx,
        );
        let payload = vec![7u8; DEFAULT_AUDIO_MTU - STREAM_TAG_BYTES - RTP_HEADER_BYTES];
        a.send_audio(960, payload).await.expect("send");

        let mut buffer = vec![0u8; DEFAULT_AUDIO_MTU + 64];
        let (length, source) = timeout(Duration::from_secs(2), receiver.recv_from(&mut buffer))
            .await
            .expect("a datagram arrives")
            .expect("recv");
        assert_eq!(source, a_addr);
        assert_eq!(
            length, DEFAULT_AUDIO_MTU,
            "the tag must fit inside the audio MTU"
        );
    }
}
