//! The custom video packet path: VP9 RTP fragments, sealed per packet.
//!
//! The RTP header stays readable; the VP9 descriptor and fragment are sealed
//! with a nonce of SSRC plus an extended packet counter. Packets may arrive out
//! of order, and each one authenticates on its own.

use ovvc_crypto::{PacketReplay, STREAM_KEY_BYTES, StreamSealer};
use ovvc_media::rtp::{FrameMeta, FrameSource, RtpDepacketiser, RtpPacket, RtpPacketiser};

const SSRC: u32 = 0xAABB_CCDD;

fn frame(len: usize) -> Vec<u8> {
    (0..len).map(|index| (index % 251) as u8).collect()
}

#[test]
fn sealed_packets_reassemble_out_of_order() {
    let sealer = StreamSealer::new([9u8; STREAM_KEY_BYTES]);
    let data = frame(3_000);
    let meta = FrameMeta {
        author: ovvc_core::AuthorId([4; 32]),
        source: FrameSource::Screen,
        width: 1920,
        height: 1080,
    };
    let mut packetiser = RtpPacketiser::new(SSRC, 96, 1);
    let packets = packetiser
        .packetise(90_000, true, meta, &data, 500)
        .expect("packetise");
    assert!(packets.len() > 1);

    // Seal each packet's body. The counter is the packet's sequence extended
    // to 64 bits; a real receiver extends the wrapping u16 the same way.
    let mut wire: Vec<(RtpPacket, u64, Vec<u8>)> = packets
        .into_iter()
        .map(|packet| {
            let counter = u64::from(packet.header.sequence);
            let sealed = sealer
                .seal(packet.header.ssrc, counter, &packet.payload)
                .expect("seal");
            (packet, counter, sealed)
        })
        .collect();
    wire.reverse();

    let mut replay = PacketReplay::new();
    let mut depacketiser = RtpDepacketiser::new();
    let mut completed = None;
    for (packet, counter, sealed) in wire {
        let payload = replay
            .open(&sealer, packet.header.ssrc, counter, &sealed)
            .expect("open");
        let packet = RtpPacket {
            header: packet.header,
            payload,
        };
        completed = depacketiser.push(packet).or(completed);
    }
    let completed = completed.expect("a complete keyframe");
    assert!(completed.keyframe);
    assert_eq!(completed.meta, meta);
    assert_eq!(completed.payload, data);
}

#[test]
fn a_packet_sealed_for_one_stream_does_not_open_for_another() {
    let sealer = StreamSealer::new([3u8; STREAM_KEY_BYTES]);
    let sealed = sealer.seal(SSRC, 7, b"fragment").expect("seal");
    let mut replay = PacketReplay::new();
    assert!(replay.open(&sealer, SSRC + 1, 7, &sealed).is_err());
}
