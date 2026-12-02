//! Per-call state for the custom UDP media transport.
//!
//! One UDP socket belongs to each media peer, because the candidate exchange
//! and punch are per endpoint. The socket is handed to `ovvc_rtc::udp_media`
//! once the peer's candidate arrives.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;

use ovvc_core::{AuthorId, ChannelId, GuildId};
use ovvc_media::rtp::CompletedFrame;
use ovvc_rtc::udp_media::UdpMediaHandle;
use tokio::net::UdpSocket;

/// One peer's media socket and, once punched, its actor.
pub struct UdpPeer {
    pub socket: Arc<UdpSocket>,
    pub remote: Option<SocketAddr>,
    pub handle: Option<UdpMediaHandle>,
    /// This member's RTP stream id, used in the stream-key label.
    pub ssrc: u32,
}

/// Every UDP media peer in one call.
pub struct UdpCall {
    pub peers: HashMap<AuthorId, UdpPeer>,
}

/// A completed frame from a UDP peer, tagged with its call.
pub struct UdpFrameEvent {
    pub guild_id: GuildId,
    pub channel_id: ChannelId,
    pub from: AuthorId,
    pub frame: CompletedFrame,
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
