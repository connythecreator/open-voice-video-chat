//! The E2EE bridge between str0m media and `MediaPacket`s.
//!
//! A frame is recorded as a ciphertext fingerprint before decryption, then
//! authenticated and decrypted with the peer's current epoch key. A missing
//! key, a wrong epoch, a replay or a tampered tag is a counted drop; plaintext
//! is never emitted for a frame that failed to authenticate.

use ovvc_core::{AuthorId, CallId};
use ovvc_media::packet::{MediaKind, MediaPacket};
use tokio::sync::mpsc::Sender;
use tokio::sync::mpsc::error::TrySendError;

use crate::manager::RtcEvent;
use crate::peer::{MediaCrypto, PeerShared};

/// What became of one received RTP payload.
pub(crate) enum DeliverOutcome {
    /// The frame decrypted and was handed to the event channel.
    Delivered,
    /// The frame was dropped and counted.
    Failed,
    /// The event channel is closed.
    Closed,
}

/// Decrypt one RTP payload and, when it authenticates, emit it.
#[allow(clippy::too_many_arguments)]
pub(crate) fn deliver_media(
    crypto: &MediaCrypto,
    shared: &PeerShared,
    call_id: CallId,
    from: AuthorId,
    seq: u16,
    timestamp_ms: u64,
    payload: &[u8],
    video: bool,
    event_tx: &Sender<RtcEvent>,
) -> DeliverOutcome {
    shared.record_wire_payload(payload);

    if video {
        let keys = match crypto.keys.read() {
            Ok(keys) => keys,
            Err(_) => return drop_frame(shared),
        };
        match crate::video_e2ee::open(&keys, from, payload) {
            Ok(Some((keyframe, access_unit))) => {
                match event_tx.try_send(RtcEvent::Video {
                    from,
                    timestamp_ms,
                    keyframe,
                    payload: access_unit,
                }) {
                    Ok(()) | Err(TrySendError::Full(_)) => DeliverOutcome::Delivered,
                    Err(TrySendError::Closed(_)) => DeliverOutcome::Closed,
                }
            }
            // A sample without the synthetic header, or one that fails
            // authentication, is dropped and counted like any other bad frame.
            Ok(None) | Err(_) => drop_frame(shared),
        }
    } else {
        let plaintext = match crypto.keys.read() {
            Ok(keys) => keys.decrypt_from(from, payload),
            Err(_) => return drop_frame(shared),
        };
        let plaintext = match plaintext {
            Ok(plaintext) => plaintext,
            Err(_) => return drop_frame(shared),
        };
        let packet = match MediaPacket::new(
            MediaKind::Audio,
            call_id,
            from,
            seq,
            timestamp_ms,
            plaintext,
        ) {
            Ok(packet) => packet,
            Err(_) => return drop_frame(shared),
        };

        // Media is lossy and replaces itself: drop the frame when the daemon is
        // behind rather than growing an unbounded queue.
        match event_tx.try_send(RtcEvent::Media { from, packet }) {
            Ok(()) | Err(TrySendError::Full(_)) => DeliverOutcome::Delivered,
            Err(TrySendError::Closed(_)) => DeliverOutcome::Closed,
        }
    }
}

fn drop_frame(shared: &PeerShared) -> DeliverOutcome {
    shared.count_decrypt_error();
    DeliverOutcome::Failed
}
