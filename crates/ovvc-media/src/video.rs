//! Video fragmentation and reassembly over the audio-sized media packet.
//!
//! A sealed media packet carries at most 1200 plaintext bytes, while one AV1
//! access unit is often tens of kilobytes. A video frame is therefore split
//! into fragments before sealing, and each fragment is an ordinary
//! [`MediaPacket`] with its own sequence number, AEAD counter and replay-window
//! entry. The receiver reassembles by author, stream and frame id.
//!
//! The fragment header is forty-five bytes at the front of the (encrypted)
//! payload:
//!
//! ```text
//! byte 0      version in the high nibble, keyframe flag in bit 0
//! bytes 1-4   frame id, little endian
//! bytes 5-6   fragment index, little endian
//! bytes 7-8   fragment count, little endian
//! bytes 9-10  width, little endian
//! bytes 11-12 height, little endian
//! bytes 13-44 the author that produced the frame, so a hub can re-author a
//!             forwarded fragment for transport authentication and still show
//!             the original sharer
//! bytes 45..  fragment data
//! ```
//!
//! Reassembly is deliberately lossy: a missing fragment drops the frame, and
//! a frame that waits too long is evicted. Video prefers freshness over
//! completeness, and the next keyframe repairs the stream.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use ovvc_core::{AuthorId, MAX_MEDIA_PLAINTEXT_BYTES};

use crate::call::CallId;
use crate::error::{MediaError, Result};
use crate::packet::{MediaKind, MediaPacket};

/// The fragment format version carried in the payload.
pub const VIDEO_FRAGMENT_VERSION: u8 = 1;

/// Version/flags byte, frame id, index, count, dimensions and origin author.
pub const VIDEO_FRAGMENT_HEADER_LEN: usize = 13 + 32;

/// The largest data chunk that fits in one sealed media packet.
pub const MAX_VIDEO_FRAGMENT_BYTES: usize = MAX_MEDIA_PLAINTEXT_BYTES - VIDEO_FRAGMENT_HEADER_LEN;

/// The largest access unit this layer accepts. Larger units are rejected
/// rather than buffered, so a hostile or broken sender cannot exhaust memory.
pub const MAX_VIDEO_FRAME_BYTES: usize = 4 * 1024 * 1024;

/// The largest width or height this layer accepts from the wire. It matches
/// the video pipeline's dimension cap, so a fragment cannot make a frontend
/// allocate an enormous frame buffer.
pub const MAX_VIDEO_DIMENSION: u16 = 8192;

/// How many incomplete frames one reassembler holds by default.
pub const DEFAULT_MAX_PARTIAL_FRAMES: usize = 16;

/// How long an incomplete frame waits for its missing fragments.
pub const DEFAULT_PARTIAL_TIMEOUT: Duration = Duration::from_millis(500);

/// One complete encoded access unit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VideoUnit {
    pub kind: MediaKind,
    pub call_id: CallId,
    pub author: AuthorId,
    pub timestamp_ms: u64,
    pub width: u32,
    pub height: u32,
    pub keyframe: bool,
    pub payload: Vec<u8>,
}

/// Split one access unit into media packets.
///
/// `frame_id` must be unique for this author and stream while older frames
/// may still be in flight. `seq` advances once per fragment and wraps.
#[allow(clippy::too_many_arguments)]
pub fn fragment_video(
    kind: MediaKind,
    call_id: CallId,
    author: AuthorId,
    origin: AuthorId,
    frame_id: u32,
    timestamp_ms: u64,
    width: u16,
    height: u16,
    keyframe: bool,
    payload: &[u8],
    seq: &mut u16,
) -> Result<Vec<MediaPacket>> {
    if !is_video(kind) {
        return Err(MediaError::Malformed(
            "video fragments must be video or screen".to_string(),
        ));
    }
    if payload.is_empty() {
        return Err(MediaError::Malformed("empty video frame".to_string()));
    }
    if width == 0 || height == 0 || width > MAX_VIDEO_DIMENSION || height > MAX_VIDEO_DIMENSION {
        return Err(MediaError::Malformed(
            "video frame has no usable dimensions".to_string(),
        ));
    }
    if payload.len() > MAX_VIDEO_FRAME_BYTES {
        return Err(MediaError::PacketTooLarge(payload.len()));
    }
    let count = payload.len().div_ceil(MAX_VIDEO_FRAGMENT_BYTES);
    let count = u16::try_from(count)
        .map_err(|_| MediaError::Malformed("too many video fragments".to_string()))?;
    let mut packets = Vec::with_capacity(usize::from(count));
    for (index, chunk) in payload.chunks(MAX_VIDEO_FRAGMENT_BYTES).enumerate() {
        let index = u16::try_from(index)
            .map_err(|_| MediaError::Malformed("too many video fragments".to_string()))?;
        let mut fragment = Vec::with_capacity(VIDEO_FRAGMENT_HEADER_LEN + chunk.len());
        fragment.extend_from_slice(&header(
            keyframe, frame_id, index, count, width, height, origin,
        ));
        fragment.extend_from_slice(chunk);
        packets.push(MediaPacket::new(
            kind,
            call_id,
            author,
            *seq,
            timestamp_ms,
            fragment,
        )?);
        *seq = seq.wrapping_add(1);
    }
    Ok(packets)
}

/// Reassemble access units from fragments.
pub struct VideoReassembler {
    frames: HashMap<FrameKey, PartialFrame>,
    max_frames: usize,
    timeout: Duration,
}

impl Default for VideoReassembler {
    fn default() -> Self {
        Self::new(DEFAULT_MAX_PARTIAL_FRAMES, DEFAULT_PARTIAL_TIMEOUT)
    }
}

impl VideoReassembler {
    pub fn new(max_frames: usize, timeout: Duration) -> Self {
        Self {
            frames: HashMap::new(),
            max_frames: max_frames.max(1),
            timeout,
        }
    }

    /// Feed one fragment. Returns a unit when this packet completed a frame.
    ///
    /// A malformed fragment is an error the caller should drop; it never
    /// invalidates the frames already buffered.
    pub fn push(&mut self, packet: &MediaPacket, now: Instant) -> Result<Option<VideoUnit>> {
        if !is_video(packet.kind) {
            return Err(MediaError::Malformed(
                "not a video or screen packet".to_string(),
            ));
        }
        let payload = packet.payload.as_slice();
        if payload.len() <= VIDEO_FRAGMENT_HEADER_LEN {
            return Err(MediaError::Malformed(
                "video fragment has no data".to_string(),
            ));
        }
        let version = payload[0] >> 4;
        if version != VIDEO_FRAGMENT_VERSION {
            return Err(MediaError::Malformed(format!(
                "unsupported video fragment version {version}"
            )));
        }
        let keyframe = payload[0] & 1 != 0;
        let frame_id = u32::from_le_bytes([payload[1], payload[2], payload[3], payload[4]]);
        let index = u16::from_le_bytes([payload[5], payload[6]]);
        let count = u16::from_le_bytes([payload[7], payload[8]]);
        let width = u16::from_le_bytes([payload[9], payload[10]]);
        let height = u16::from_le_bytes([payload[11], payload[12]]);
        let mut origin = [0u8; 32];
        origin.copy_from_slice(&payload[13..45]);
        let origin = AuthorId(origin);
        if count == 0 || index >= count {
            return Err(MediaError::Malformed(
                "video fragment range is invalid".to_string(),
            ));
        }
        if width == 0 || height == 0 || width > MAX_VIDEO_DIMENSION || height > MAX_VIDEO_DIMENSION
        {
            return Err(MediaError::Malformed(
                "video frame has no usable dimensions".to_string(),
            ));
        }
        if usize::from(count) > MAX_VIDEO_FRAME_BYTES / MAX_VIDEO_FRAGMENT_BYTES + 1 {
            return Err(MediaError::Malformed(
                "video frame is too large".to_string(),
            ));
        }

        let key = FrameKey {
            author: origin,
            kind: kind_tag(packet.kind),
            frame_id,
        };
        self.evict(now);
        let partial = self.frames.entry(key).or_insert_with(|| PartialFrame {
            origin,
            timestamp_ms: packet.timestamp_ms,
            width,
            height,
            keyframe,
            count,
            parts: vec![None; usize::from(count)],
            received: 0,
            last_seen: now,
        });
        if partial.count != count
            || partial.timestamp_ms != packet.timestamp_ms
            || partial.keyframe != keyframe
            || partial.width != width
            || partial.height != height
        {
            self.frames.remove(&key);
            return Err(MediaError::Malformed(
                "video fragment disagrees with its frame".to_string(),
            ));
        }
        if partial.parts[usize::from(index)].is_some() {
            return Ok(None);
        }
        partial.parts[usize::from(index)] = Some(payload[VIDEO_FRAGMENT_HEADER_LEN..].to_vec());
        partial.received = partial.received.saturating_add(1);
        partial.last_seen = now;
        if partial.received < partial.count {
            return Ok(None);
        }

        let Some(partial) = self.frames.remove(&key) else {
            return Ok(None);
        };
        let capacity = partial.parts.iter().flatten().map(Vec::len).sum::<usize>();
        let mut assembled = Vec::with_capacity(capacity);
        for part in partial.parts {
            let Some(data) = part else {
                return Ok(None);
            };
            assembled.extend_from_slice(&data);
        }
        Ok(Some(VideoUnit {
            kind: packet.kind,
            call_id: packet.call_id,
            author: partial.origin,
            timestamp_ms: partial.timestamp_ms,
            width: u32::from(partial.width),
            height: u32::from(partial.height),
            keyframe: partial.keyframe,
            payload: assembled,
        }))
    }

    /// The number of incomplete frames currently buffered.
    pub fn pending(&self) -> usize {
        self.frames.len()
    }

    fn evict(&mut self, now: Instant) {
        let timeout = self.timeout;
        self.frames
            .retain(|_, frame| now.saturating_duration_since(frame.last_seen) < timeout);
        while self.frames.len() >= self.max_frames {
            let oldest = self
                .frames
                .iter()
                .min_by_key(|(_, frame)| frame.last_seen)
                .map(|(key, _)| *key);
            match oldest {
                Some(key) => {
                    self.frames.remove(&key);
                }
                None => break,
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct FrameKey {
    author: AuthorId,
    kind: u8,
    frame_id: u32,
}

struct PartialFrame {
    origin: AuthorId,
    timestamp_ms: u64,
    width: u16,
    height: u16,
    keyframe: bool,
    count: u16,
    parts: Vec<Option<Vec<u8>>>,
    received: u16,
    /// Refreshed by every accepted fragment, so a large frame is not evicted
    /// merely because its first fragment arrived long ago.
    last_seen: Instant,
}

fn is_video(kind: MediaKind) -> bool {
    matches!(kind, MediaKind::Video | MediaKind::Screen)
}

fn kind_tag(kind: MediaKind) -> u8 {
    match kind {
        MediaKind::Audio => 0,
        MediaKind::Video => 1,
        MediaKind::Screen => 2,
    }
}

fn header(
    keyframe: bool,
    frame_id: u32,
    index: u16,
    count: u16,
    width: u16,
    height: u16,
    origin: AuthorId,
) -> [u8; VIDEO_FRAGMENT_HEADER_LEN] {
    let mut header = [0u8; VIDEO_FRAGMENT_HEADER_LEN];
    header[0] = (VIDEO_FRAGMENT_VERSION << 4) | u8::from(keyframe);
    header[1..5].copy_from_slice(&frame_id.to_le_bytes());
    header[5..7].copy_from_slice(&index.to_le_bytes());
    header[7..9].copy_from_slice(&count.to_le_bytes());
    header[9..11].copy_from_slice(&width.to_le_bytes());
    header[11..13].copy_from_slice(&height.to_le_bytes());
    header[13..45].copy_from_slice(origin.as_bytes());
    header
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use ovvc_core::{AuthorId, ChannelId};

    use super::{MAX_VIDEO_FRAGMENT_BYTES, VideoReassembler, fragment_video};
    use crate::call::CallId;
    use crate::packet::{MediaKind, MediaPacket};

    fn call() -> CallId {
        CallId::for_channel(ChannelId([7; 16]))
    }

    fn author(byte: u8) -> AuthorId {
        AuthorId([byte; 32])
    }

    fn fragments(payload: &[u8], author_byte: u8) -> Vec<MediaPacket> {
        let mut seq = 1;
        fragment_video(
            MediaKind::Video,
            call(),
            author(author_byte),
            author(author_byte),
            42,
            1_700_000_000_000,
            640,
            480,
            true,
            payload,
            &mut seq,
        )
        .expect("fragments")
    }

    #[test]
    fn a_frame_round_trips_through_fragments() {
        let payload: Vec<u8> = (0..10_000u32).map(|value| value as u8).collect();
        let packets = fragments(&payload, 1);
        assert!(packets.len() > 1);
        assert!(packets.iter().all(|packet| packet.payload.len() <= 1200));
        let mut reassembler = VideoReassembler::default();
        let now = Instant::now();
        let mut unit = None;
        for packet in &packets {
            unit = reassembler.push(packet, now).expect("push");
        }
        let unit = unit.expect("unit");
        assert_eq!(unit.payload, payload);
        assert!(unit.keyframe);
        assert_eq!(unit.timestamp_ms, 1_700_000_000_000);
        assert_eq!(unit.width, 640);
        assert_eq!(unit.height, 480);
        assert_eq!(unit.kind, MediaKind::Video);
        assert_eq!(unit.author, author(1));
        assert_eq!(reassembler.pending(), 0);
    }

    #[test]
    fn a_forwarded_frame_keeps_its_origin() {
        let payload = vec![7u8; MAX_VIDEO_FRAGMENT_BYTES + 1];
        let mut seq = 1;
        let packets = fragment_video(
            MediaKind::Video,
            call(),
            author(9),
            author(1),
            5,
            0,
            640,
            480,
            true,
            &payload,
            &mut seq,
        )
        .expect("fragments");
        let mut reassembler = VideoReassembler::default();
        let now = Instant::now();
        let mut unit = None;
        for packet in &packets {
            unit = reassembler.push(packet, now).expect("push").or(unit);
        }
        assert_eq!(
            unit.expect("unit").author,
            author(1),
            "a hub re-authored the packet and lost the original sharer"
        );
    }

    #[test]
    fn fragments_may_arrive_out_of_order_and_twice() {
        let payload = vec![9u8; MAX_VIDEO_FRAGMENT_BYTES + 100];
        let packets = fragments(&payload, 2);
        let mut reassembler = VideoReassembler::default();
        let now = Instant::now();
        let mut unit = None;
        for packet in packets.iter().rev() {
            if let Some(complete) = reassembler.push(packet, now).expect("push") {
                unit = Some(complete);
            }
            assert!(reassembler.push(packet, now).expect("duplicate").is_none());
        }
        assert_eq!(unit.expect("unit").payload, payload);
    }

    #[test]
    fn a_missing_fragment_leaves_the_frame_incomplete() {
        let payload = vec![3u8; MAX_VIDEO_FRAGMENT_BYTES * 2 + 1];
        let packets = fragments(&payload, 3);
        let mut reassembler = VideoReassembler::default();
        let now = Instant::now();
        for packet in packets.iter().skip(1) {
            assert!(reassembler.push(packet, now).expect("push").is_none());
        }
        assert_eq!(reassembler.pending(), 1);
    }

    #[test]
    fn frames_from_different_authors_do_not_mix() {
        let payload = vec![5u8; MAX_VIDEO_FRAGMENT_BYTES + 1];
        let first = fragments(&payload, 4);
        let second = fragments(&payload, 5);
        let mut reassembler = VideoReassembler::default();
        let now = Instant::now();
        let mut completed = 0;
        for (a, b) in first.iter().zip(second.iter()) {
            if reassembler.push(a, now).expect("push").is_some() {
                completed += 1;
            }
            if reassembler.push(b, now).expect("push").is_some() {
                completed += 1;
            }
        }
        assert_eq!(completed, 2);
    }

    #[test]
    fn an_oversized_frame_is_refused() {
        let payload = vec![0u8; super::MAX_VIDEO_FRAME_BYTES + 1];
        let mut seq = 0;
        let error = fragment_video(
            MediaKind::Video,
            call(),
            author(1),
            author(1),
            1,
            0,
            640,
            480,
            true,
            &payload,
            &mut seq,
        )
        .expect_err("oversized");
        assert!(matches!(error, crate::error::MediaError::PacketTooLarge(_)));
    }

    #[test]
    fn audio_fragments_are_refused() {
        let mut seq = 0;
        let error = fragment_video(
            MediaKind::Audio,
            call(),
            author(1),
            author(1),
            1,
            0,
            640,
            480,
            true,
            &[1, 2, 3],
            &mut seq,
        )
        .expect_err("audio");
        assert!(matches!(error, crate::error::MediaError::Malformed(_)));
    }

    #[test]
    fn a_stale_partial_frame_is_evicted() {
        let payload = vec![1u8; MAX_VIDEO_FRAGMENT_BYTES * 2];
        let packets = fragments(&payload, 6);
        let mut reassembler = VideoReassembler::new(4, Duration::from_millis(10));
        let start = Instant::now();
        assert!(
            reassembler
                .push(&packets[0], start)
                .expect("push")
                .is_none()
        );
        assert_eq!(reassembler.pending(), 1);
        assert!(
            reassembler
                .push(&packets[1], start + Duration::from_millis(20))
                .expect("push")
                .is_none()
        );
        assert_eq!(reassembler.pending(), 1);
    }

    #[test]
    fn a_malformed_fragment_is_reported() {
        let packet = MediaPacket::new(MediaKind::Video, call(), author(1), 1, 0, vec![0u8; 9])
            .expect("packet");
        let mut reassembler = VideoReassembler::default();
        assert!(reassembler.push(&packet, Instant::now()).is_err());
    }
}
