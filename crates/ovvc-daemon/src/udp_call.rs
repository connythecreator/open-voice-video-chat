//! Per-call state for the custom UDP media transport.
//!
//! One UDP socket belongs to each media peer, because the candidate exchange
//! and punch are per endpoint. The socket is handed to `ovvc_rtc::udp_media`
//! once the peer's candidate arrives.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Instant;

use ovvc_core::{AuthorId, ChannelId, GuildId};
use ovvc_rtc::udp_media::{UdpMediaEvent, UdpMediaHandle};
use tokio::net::UdpSocket;

/// One peer's media socket and, once punched, its actor.
pub struct UdpPeer {
    pub socket: Arc<UdpSocket>,
    /// The endpoint this member advertised for the peer.
    pub endpoint: String,
    pub remote: Option<SocketAddr>,
    pub handle: Option<UdpMediaHandle>,
    /// This member's RTP stream id, used in the stream-key label.
    pub ssrc: u32,
    /// Ports the peer predicted for its NAT, scanned when the punch fails.
    pub predicted: Vec<u16>,
}

/// Every UDP media peer in one call.
pub struct UdpCall {
    pub peers: HashMap<AuthorId, UdpPeer>,
    /// When the exchange began, so candidates are retried for a short window
    /// even after one side has an actor.
    pub started_at: Instant,
}

/// A completed frame from a UDP peer, tagged with its call.
pub struct UdpFrameEvent {
    pub guild_id: GuildId,
    pub channel_id: ChannelId,
    pub from: AuthorId,
    pub event: UdpMediaEvent,
}

/// The RTP stream id for a member's video.
///
/// Both sides derive it from the author id, so the candidate frame carries the
/// same value the sender's headers use.
pub fn stream_ssrc(author: AuthorId) -> u32 {
    let bytes = author.as_bytes();
    u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]])
}

/// The stream-key label for one SSRC.
pub fn stream_label(ssrc: u32) -> String {
    format!("video/{ssrc:08x}")
}

/// The audio stream id for a member's video stream id.
pub fn audio_ssrc(video_ssrc: u32) -> u32 {
    !video_ssrc
}

/// The stream-key label for one audio SSRC.
pub fn audio_label(ssrc: u32) -> String {
    format!("audio/{ssrc:08x}")
}
