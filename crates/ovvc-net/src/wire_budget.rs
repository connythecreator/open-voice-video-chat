//! A deterministic byte counter for the low-bandwidth workload.
//!
//! The numbers are measured from the real encoders: postcard event bodies,
//! hybrid or Ed25519 signatures, signed control frames and the transport frame
//! compressor. They are not a model of a link: they count the payload bytes
//! this build puts on the wire for a fixed workload, so a default run and a
//! low-bandwidth run can be compared honestly.
//!
//! The fixed workload is 200 short chat messages, one minute of call metadata
//! (one heartbeat per second), 120 typing frames, 60 presence frames and 120
//! read markers. Timestamps, ids, nonces and seeds are constants, so the report
//! is stable across runs.

use ovvc_control::{ControlFrame, ControlKind, SessionId};
use ovvc_core::{
    ChannelId, CoalesceAction, Coalescer, EventBody, EventId, EventKind, EventSignaturePolicy,
    GuildId, Identity, LowBandwidthTransport,
};
use ovvc_media::VoiceProfile;

use crate::frame;

pub const MESSAGES: usize = 200;
pub const MESSAGE_TEXT: &str = "short message in a low-bandwidth channel";
/// One heartbeat per second for a minute.
pub const CALL_METADATA_FRAMES: usize = 60;
/// Typing is sent twice a second for a minute.
pub const TYPING_FRAMES: usize = 120;
/// Presence changes once a second for a minute.
pub const PRESENCE_FRAMES: usize = 60;
/// A read marker twice a second for a minute.
pub const READ_MARKERS: usize = 120;

/// The fixed workload settings.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Workload {
    pub signatures: EventSignaturePolicy,
    /// `None` means the default profile: no coalescing and no compression.
    pub transport: Option<LowBandwidthTransport>,
}

impl Default for Workload {
    fn default() -> Self {
        Self {
            signatures: EventSignaturePolicy::Hybrid,
            transport: None,
        }
    }
}

impl Workload {
    /// The low-bandwidth text profile: coalescing, compression and the default
    /// (hybrid) signatures.
    pub fn low_bandwidth() -> Self {
        Self {
            signatures: EventSignaturePolicy::Hybrid,
            transport: Some(LowBandwidthTransport::new()),
        }
    }

    /// The low-bandwidth profile with the explicit Ed25519-only signature
    /// downgrade.
    pub fn low_bandwidth_ed25519() -> Self {
        Self {
            signatures: EventSignaturePolicy::Ed25519,
            ..Self::low_bandwidth()
        }
    }
}

/// The measured payload bytes for one workload.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ByteReport {
    /// The 200 signed message events.
    pub messages: u64,
    /// One minute of signed call heartbeats.
    pub call_metadata: u64,
    /// Typing, presence and read-marker frames.
    pub ephemeral: u64,
    /// The bytes saved by compressing the message page (0 when off).
    pub compression_saved: u64,
}

impl ByteReport {
    /// Total payload bytes after compression.
    pub fn total(self) -> u64 {
        self.messages + self.call_metadata + self.ephemeral
    }
}

fn identity(policy: EventSignaturePolicy) -> Identity {
    Identity::from_seed([0x42; 32]).with_event_signatures(policy)
}

fn body(identity: &Identity, seq: u64, kind: EventKind, channel: ChannelId) -> EventBody {
    EventBody {
        version: ovvc_core::EVENT_VERSION,
        guild_id: GuildId([1; 32]),
        channel_id: Some(channel),
        author: identity.author_id(),
        seq,
        lamport: seq,
        timestamp: 0,
        prev: None,
        kind,
    }
}

fn message_event(identity: &Identity, channel: ChannelId, seq: u64) -> ovvc_core::SignedEvent {
    identity
        .sign_body(body(
            identity,
            seq,
            EventKind::Message {
                body: format!("{MESSAGE_TEXT} #{seq}"),
            },
            channel,
        ))
        .expect("sign message")
}

fn read_event(identity: &Identity, channel: ChannelId, seq: u64) -> ovvc_core::SignedEvent {
    identity
        .sign_body(body(
            identity,
            seq,
            EventKind::ReadUpTo {
                event_id: EventId([3; 32]),
            },
            channel,
        ))
        .expect("sign read marker")
}

fn control_frame(
    identity: &Identity,
    guild: GuildId,
    channel: ChannelId,
    kind: ControlKind,
    nonce: u64,
    timestamp_ms: u64,
) -> ControlFrame {
    ControlFrame::sign_at(
        identity,
        guild,
        SessionId::for_voice_channel(guild, channel),
        0,
        kind,
        nonce,
        timestamp_ms,
    )
    .expect("sign control frame")
}

/// Count how many sends a coalescer actually makes for `times` (ms).
fn coalesced_sends<T: PartialEq>(interval_ms: u64, mut values: Vec<(u64, T)>) -> usize {
    values.sort_by_key(|(at, _)| *at);
    let mut coalescer = Coalescer::new(interval_ms);
    let mut sends = 0;
    let mut last = 0;
    for (at, value) in values {
        last = at;
        if let CoalesceAction::Send(_) = coalescer.offer(at, value) {
            sends += 1;
        }
    }
    if coalescer.tick(last.saturating_add(interval_ms)).is_some() {
        sends += 1;
    }
    sends
}

/// Measure the fixed workload.
pub fn measure(workload: Workload) -> ByteReport {
    let identity = identity(workload.signatures);
    let guild = GuildId([1; 32]);
    let channel = ChannelId([2; 16]);

    let messages: Vec<ovvc_core::SignedEvent> = (0..MESSAGES as u64)
        .map(|seq| message_event(&identity, channel, seq))
        .collect();
    let mut message_bytes: u64 = messages
        .iter()
        .map(|event| {
            event
                .to_bytes()
                .map(|bytes| bytes.len() as u64)
                .unwrap_or(0)
        })
        .sum();

    // A sync response carries the page as one postcard payload. Compression is
    // at the transport frame, so the page is what shrinks, not any event body.
    let mut compression_saved = 0u64;
    if workload
        .transport
        .is_some_and(|transport| transport.compress)
    {
        let page = postcard::to_allocvec(&messages).expect("postcard page");
        if let Some(frame) = frame::compress(&page) {
            let wrapped = frame.payload.len() as u64 + 6;
            compression_saved = (page.len() as u64).saturating_sub(wrapped);
            message_bytes = message_bytes.saturating_sub(compression_saved);
        }
    }

    let call_metadata: u64 = (0..CALL_METADATA_FRAMES)
        .map(|second| {
            let frame = control_frame(
                &identity,
                guild,
                channel,
                ControlKind::VoiceHeartbeat {
                    channel_id: channel,
                    profile: VoiceProfile::Low,
                },
                second as u64 + 1,
                second as u64 * 1_000,
            );
            postcard::to_allocvec(&frame)
                .map(|bytes| bytes.len() as u64)
                .unwrap_or(0)
        })
        .sum();

    let typing: Vec<(u64, ControlFrame)> = (0..TYPING_FRAMES)
        .map(|index| {
            let at = index as u64 * 500;
            let frame = control_frame(
                &identity,
                guild,
                channel,
                ControlKind::Typing {
                    channel_id: channel,
                    until_ms: at + 5_000,
                },
                index as u64 + 10_000,
                at,
            );
            (at, frame)
        })
        .collect();
    let presence: Vec<(u64, ControlFrame)> = (0..PRESENCE_FRAMES)
        .map(|index| {
            let at = index as u64 * 1_000;
            let frame = control_frame(
                &identity,
                guild,
                channel,
                ControlKind::Presence {
                    status: if index % 2 == 0 {
                        ovvc_control::PresenceStatus::Online
                    } else {
                        ovvc_control::PresenceStatus::Away
                    },
                    until_ms: 0,
                },
                index as u64 + 20_000,
                at,
            );
            (at, frame)
        })
        .collect();
    let read_markers: Vec<(u64, ovvc_core::SignedEvent)> = (0..READ_MARKERS)
        .map(|index| {
            let at = index as u64 * 500;
            (at, read_event(&identity, channel, index as u64))
        })
        .collect();

    let (typing_sends, presence_sends, read_sends) = match workload.transport {
        Some(transport) => (
            coalesced_sends(transport.coalesce_ms, typing.clone()),
            coalesced_sends(transport.coalesce_ms, presence.clone()),
            coalesced_sends(transport.coalesce_ms, read_markers.clone()),
        ),
        None => (typing.len(), presence.len(), read_markers.len()),
    };

    let frame_bytes = |frame: &ControlFrame| {
        postcard::to_allocvec(frame)
            .map(|bytes| bytes.len() as u64)
            .unwrap_or(0)
    };
    let event_bytes = |event: &ovvc_core::SignedEvent| {
        event
            .to_bytes()
            .map(|bytes| bytes.len() as u64)
            .unwrap_or(0)
    };

    // The coalescers keep the newest value per key, so send the last frame of
    // each run. The count is what the transport would send, and the bytes are
    // a representative frame of that size.
    let last_typing = typing
        .last()
        .map(|(_, frame)| frame_bytes(frame))
        .unwrap_or(0);
    let last_presence = presence
        .last()
        .map(|(_, frame)| frame_bytes(frame))
        .unwrap_or(0);
    let last_read = read_markers
        .last()
        .map(|(_, event)| event_bytes(event))
        .unwrap_or(0);
    let ephemeral = typing_sends as u64 * last_typing
        + presence_sends as u64 * last_presence
        + read_sends as u64 * last_read;

    ByteReport {
        messages: message_bytes,
        call_metadata,
        ephemeral,
        compression_saved,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The honest pre-optimisation baseline: the report a default
    /// configuration produces. It is pinned so a change to event encoding,
    /// signature shape or control framing is visible in the byte count, not
    /// only in a test that happens to still pass.
    const DEFAULT_TOTAL: u64 = 1_789_516;

    #[test]
    fn the_default_configuration_produces_the_pinned_byte_count() {
        let report = measure(Workload::default());
        println!("default workload: {report:?} total={}", report.total());
        assert_eq!(report.total(), DEFAULT_TOTAL);
        assert_eq!(report.compression_saved, 0);
    }

    #[test]
    fn low_bandwidth_is_strictly_smaller_and_reports_the_ratio() {
        let default = measure(Workload::default());
        let low = measure(Workload::low_bandwidth());
        let ed = measure(Workload::low_bandwidth_ed25519());
        println!(
            "default total={} bytes; low-bandwidth(hybrid) total={} bytes ({}x); \
             low-bandwidth(ed25519) total={} bytes ({}x)",
            default.total(),
            low.total(),
            ratio(default.total(), low.total()),
            ed.total(),
            ratio(default.total(), ed.total()),
        );
        println!("low-bandwidth(hybrid) report: {low:?}");
        println!("low-bandwidth(ed25519) report: {ed:?}");
        assert!(
            low.total() < default.total(),
            "low bandwidth must be smaller: {} vs {}",
            low.total(),
            default.total()
        );
        assert!(
            ed.total() * 20 < default.total(),
            "the Ed25519 downgrade should dominate the saving: {} vs {}",
            ed.total(),
            default.total()
        );
        assert!(low.compression_saved > 0, "compression should save bytes");
    }

    fn ratio(default: u64, low: u64) -> String {
        if low == 0 {
            return "n/a".to_string();
        }
        format!("{:.2}", default as f64 / low as f64)
    }
}
