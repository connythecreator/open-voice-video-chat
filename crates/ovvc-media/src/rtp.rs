//! A minimal RTP packetiser and depacketiser for one video m-line.
//!
//! This is the video transport's own RTP layer, used where a frame must be
//! packetised before per-packet encryption. The fixed 12-byte RTP header is
//! plaintext; the body is a VP9 payload descriptor plus one fragment of an
//! access unit.
//!
//! Only single-layer VP9 is described: the descriptor is one byte and carries
//! the beginning/end bits and the inter-picture flag. A keyframe clears `P`;
//! an inter-frame sets it. Spatial layers are a later stage.
//!
//! The layer is transport- and crypto-free. A caller supplies the MTU and a
//! 90 kHz timestamp, and wraps each packet's payload with its own AEAD before
//! it reaches a socket.

use std::collections::{BTreeMap, HashMap};

use crate::{MediaError, Result};

/// The fixed RTP header this layer writes and reads.
pub const RTP_HEADER_BYTES: usize = 12;
/// The VP9 payload descriptor length for a single-layer frame.
pub const VP9_DESCRIPTOR_BYTES: usize = 1;
/// Pending incomplete frames retained before the table is reset.
const MAX_PENDING_FRAMES: usize = 64;

const VP9_P: u8 = 0x40;
const VP9_B: u8 = 0x08;
const VP9_E: u8 = 0x04;

/// The fixed RTP header.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RtpHeader {
    /// Set on the last packet of an access unit.
    pub marker: bool,
    /// The negotiated dynamic payload type.
    pub payload_type: u8,
    /// Wraps at 16 bits.
    pub sequence: u16,
    /// The 90 kHz timestamp shared by every packet of one access unit.
    pub timestamp: u32,
    /// The sender's stream identifier.
    pub ssrc: u32,
}

impl RtpHeader {
    /// Write the header. Version 2, no padding, extension, CSRCs or marker
    /// extension.
    pub fn encode(&self) -> [u8; RTP_HEADER_BYTES] {
        let mut bytes = [0u8; RTP_HEADER_BYTES];
        bytes[0] = 0x80;
        bytes[1] = (u8::from(self.marker) << 7) | (self.payload_type & 0x7f);
        bytes[2..4].copy_from_slice(&self.sequence.to_be_bytes());
        bytes[4..8].copy_from_slice(&self.timestamp.to_be_bytes());
        bytes[8..12].copy_from_slice(&self.ssrc.to_be_bytes());
        bytes
    }

    /// Read a header, refusing a version other than 2 or a packet with
    /// padding, an extension or CSRCs.
    pub fn decode(bytes: &[u8]) -> Option<Self> {
        if bytes.len() < RTP_HEADER_BYTES || bytes[0] != 0x80 {
            return None;
        }
        Some(Self {
            marker: bytes[1] & 0x80 != 0,
            payload_type: bytes[1] & 0x7f,
            sequence: u16::from_be_bytes([bytes[2], bytes[3]]),
            timestamp: u32::from_be_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]),
            ssrc: u32::from_be_bytes([bytes[8], bytes[9], bytes[10], bytes[11]]),
        })
    }
}

/// One RTP packet.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RtpPacket {
    pub header: RtpHeader,
    /// The VP9 descriptor followed by one fragment of the access unit.
    pub payload: Vec<u8>,
}

/// Splits access units into RTP packets with per-stream sequence state.
pub struct RtpPacketiser {
    ssrc: u32,
    payload_type: u8,
    next_sequence: u16,
}

impl RtpPacketiser {
    pub fn new(ssrc: u32, payload_type: u8, first_sequence: u16) -> Self {
        Self {
            ssrc,
            payload_type,
            next_sequence: first_sequence,
        }
    }

    /// Packetise one VP9 access unit.
    ///
    /// `mtu` bounds the complete wire packet, so the fragment size leaves room
    /// for the RTP header and the descriptor. An empty frame or an MTU that
    /// leaves no room for one payload byte is refused.
    pub fn packetise(
        &mut self,
        timestamp_90k: u32,
        keyframe: bool,
        frame: &[u8],
        mtu: usize,
    ) -> Result<Vec<RtpPacket>> {
        if frame.is_empty() {
            return Err(MediaError::Malformed("empty video access unit".to_string()));
        }
        let max_fragment = mtu.saturating_sub(RTP_HEADER_BYTES + VP9_DESCRIPTOR_BYTES);
        if max_fragment == 0 {
            return Err(MediaError::Malformed(format!(
                "an MTU of {mtu} leaves no room for a video payload"
            )));
        }

        let fragments: Vec<&[u8]> = frame.chunks(max_fragment).collect();
        let last = fragments.len() - 1;
        let mut packets = Vec::with_capacity(fragments.len());
        for (index, fragment) in fragments.iter().enumerate() {
            let mut descriptor = if keyframe { 0 } else { VP9_P };
            if index == 0 {
                descriptor |= VP9_B;
            }
            if index == last {
                descriptor |= VP9_E;
            }
            let mut payload = Vec::with_capacity(VP9_DESCRIPTOR_BYTES + fragment.len());
            payload.push(descriptor);
            payload.extend_from_slice(fragment);

            let sequence = self.next_sequence;
            self.next_sequence = self.next_sequence.wrapping_add(1);
            packets.push(RtpPacket {
                header: RtpHeader {
                    marker: index == last,
                    payload_type: self.payload_type,
                    sequence,
                    timestamp: timestamp_90k,
                    ssrc: self.ssrc,
                },
                payload,
            });
        }
        Ok(packets)
    }
}

/// A complete access unit recovered from RTP packets.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompletedFrame {
    pub ssrc: u32,
    pub timestamp: u32,
    pub keyframe: bool,
    pub payload: Vec<u8>,
}

struct Assembly {
    first: Option<u16>,
    last: Option<u16>,
    fragments: BTreeMap<u16, Vec<u8>>,
    keyframe: bool,
}

/// Reassembles access units by SSRC and timestamp.
pub struct RtpDepacketiser {
    frames: HashMap<(u32, u32), Assembly>,
}

impl Default for RtpDepacketiser {
    fn default() -> Self {
        Self::new()
    }
}

impl RtpDepacketiser {
    pub fn new() -> Self {
        Self {
            frames: HashMap::new(),
        }
    }

    /// Feed one packet. Returns the frame once every fragment is present.
    ///
    /// A missing fragment leaves the assembly pending, so a later duplicate or
    /// out-of-order packet can still complete it. A bounded table drops the
    /// oldest pending assemblies rather than growing without limit.
    pub fn push(&mut self, packet: RtpPacket) -> Option<CompletedFrame> {
        let (&descriptor, fragment) = packet.payload.split_first()?;
        let key = (packet.header.ssrc, packet.header.timestamp);
        if self.frames.len() >= MAX_PENDING_FRAMES && !self.frames.contains_key(&key) {
            self.frames.clear();
        }
        let keyframe = descriptor & VP9_P == 0;
        let assembly = self.frames.entry(key).or_insert_with(|| Assembly {
            first: None,
            last: None,
            fragments: BTreeMap::new(),
            keyframe,
        });
        if descriptor & VP9_B != 0 {
            assembly.first = Some(packet.header.sequence);
        }
        if descriptor & VP9_E != 0 {
            assembly.last = Some(packet.header.sequence);
        }
        assembly
            .fragments
            .insert(packet.header.sequence, fragment.to_vec());

        let (Some(first), Some(last)) = (assembly.first, assembly.last) else {
            return None;
        };
        let mut payload = Vec::new();
        let mut sequence = first;
        loop {
            payload.extend_from_slice(assembly.fragments.get(&sequence)?);
            if sequence == last {
                break;
            }
            sequence = sequence.wrapping_add(1);
        }
        let Assembly { keyframe, .. } = self.frames.remove(&key)?;
        Some(CompletedFrame {
            ssrc: key.0,
            timestamp: key.1,
            keyframe,
            payload,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::{RTP_HEADER_BYTES, RtpDepacketiser, RtpHeader, RtpPacketiser};

    fn frame(len: usize) -> Vec<u8> {
        (0..len).map(|index| (index % 251) as u8).collect()
    }

    #[test]
    fn the_header_round_trips() {
        let header = RtpHeader {
            marker: true,
            payload_type: 96,
            sequence: 65535,
            timestamp: 90_000,
            ssrc: 0x00C0_FFEE,
        };
        assert_eq!(RtpHeader::decode(&header.encode()), Some(header));
        assert_eq!(
            RtpHeader::decode(&[0x80; RTP_HEADER_BYTES - 1]),
            None,
            "a short header is refused"
        );
        assert_eq!(RtpHeader::decode(&[0x40; RTP_HEADER_BYTES]), None);
    }

    #[test]
    fn a_keyframe_round_trips_across_packets() {
        let data = frame(2_000);
        let mut packetiser = RtpPacketiser::new(7, 96, 1_000);
        let packets = packetiser
            .packetise(90_000, true, &data, 500)
            .expect("packetise");
        assert!(packets.len() > 1);
        assert!(packets.last().expect("last").header.marker);
        assert!(!packets.first().expect("first").header.marker);

        let mut depacketiser = RtpDepacketiser::new();
        let mut completed = None;
        for packet in packets {
            completed = depacketiser.push(packet).or(completed);
        }
        let completed = completed.expect("a complete keyframe");
        assert!(completed.keyframe);
        assert_eq!(completed.payload, data);
        assert_eq!(completed.timestamp, 90_000);
        assert_eq!(completed.ssrc, 7);
    }

    #[test]
    fn out_of_order_packets_still_complete() {
        let data = frame(1_000);
        let mut packetiser = RtpPacketiser::new(9, 96, 1);
        let mut packets = packetiser
            .packetise(1_800, false, &data, 300)
            .expect("packetise");
        packets.reverse();
        let mut depacketiser = RtpDepacketiser::new();
        let mut completed = None;
        for packet in packets {
            completed = depacketiser.push(packet).or(completed);
        }
        let completed = completed.expect("a complete inter-frame");
        assert!(!completed.keyframe);
        assert_eq!(completed.payload, data);
    }

    #[test]
    fn a_lost_packet_leaves_the_frame_incomplete() {
        let data = frame(1_000);
        let mut packetiser = RtpPacketiser::new(9, 96, 1);
        let mut packets = packetiser
            .packetise(1_800, true, &data, 300)
            .expect("packetise");
        let dropped = packets.remove(1);
        assert!(dropped.header.sequence > 1);
        let mut depacketiser = RtpDepacketiser::new();
        for packet in packets {
            assert!(
                depacketiser.push(packet).is_none(),
                "a frame with a hole must not complete"
            );
        }
    }

    #[test]
    fn an_empty_frame_or_too_small_mtu_is_refused() {
        let mut packetiser = RtpPacketiser::new(1, 96, 0);
        assert!(packetiser.packetise(0, true, &[], 500).is_err());
        assert!(packetiser.packetise(0, true, b"frame", 12).is_err());
    }
}
