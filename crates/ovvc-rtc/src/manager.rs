//! One WebRTC peer connection per remote author, plus the signalling and media
//! events the daemon routes.
//!
//! The manager follows the offerer rule the rest of ovvc uses: the lower
//! [`AuthorId`] offers, the higher one answers. Every peer gets its own
//! `PeerConnection` with Opus registered and one sendrecv audio track, so the
//! same payload the interim [`MediaPacket`] path carries can be written as an
//! RTP sample and read back from the remote track.
//!
//! Nothing here is panic-driven. A peer that fails to apply a description, or
//! whose connection enters `Failed`, is reported as [`RtcEvent::Error`] and
//! removed from the map. The remaining peers keep running; `send_audio` and
//! `stats` skip any peer already marked failed while the connection state
//! settles.

use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use bytes::Bytes;
use ovvc_core::AuthorId;
use ovvc_media::call::CallId;
use ovvc_media::packet::{MAX_MEDIA_PAYLOAD, MediaKind, MediaPacket};
use rtc::media::Sample;
use rtc::media_stream::MediaStreamTrack;
use rtc::peer_connection::configuration::media_engine::MIME_TYPE_OPUS;
use rtc::rtp_transceiver::rtp_sender::{
    RTCRtpCodec, RTCRtpCodingParameters, RTCRtpEncodingParameters, RtpCodecKind,
};
use tokio::sync::Mutex as AsyncMutex;
use tokio::sync::mpsc::error::TrySendError;
use tokio::sync::mpsc::Sender;

use webrtc::media_stream::track_local::TrackLocal;
use webrtc::media_stream::track_local::static_sample::TrackLocalStaticSample;
use webrtc::media_stream::track_remote::{TrackRemote, TrackRemoteEvent};
use webrtc::peer_connection::{
    MediaEngine, PeerConnection, PeerConnectionBuilder, PeerConnectionEventHandler,
    RTCConfigurationBuilder, RTCIceCandidateInit, RTCIceCandidateType, RTCIceServer,
    RTCIceTransportPolicy, RTCPeerConnectionIceEvent, RTCPeerConnectionState,
    RTCSessionDescription, RTCStatsReportEntry, SettingEngineBuilder, StatsSelector,
};
use webrtc::rtp_transceiver::RtpSender;

use crate::config::RtcConfig;
use crate::error::{Result, RtcError};
use crate::signal::RtcSignal;

/// Audio is always 48 kHz in the codec the default MediaEngine registers.
const CLOCK_RATE: u32 = 48_000;

/// The Opus `fmtp` the default MediaEngine registers. Matching it exactly keeps
/// the local track codec discoverable during negotiation.
const OPUS_FMTP: &str = "minptime=10;useinbandfec=1";

/// Bound on candidates buffered for a peer that has not applied a remote
/// description yet. A normal session trickles one or two; the cap stops a
/// broken peer from growing the map without limit.
const MAX_PENDING_CANDIDATES: usize = 32;

/// UDP addresses bound by every peer connection.
///
/// The wildcard produces the LAN/interface candidates a real deployment needs.
/// Loopback is only added when [`RtcConfig::allow_loopback_candidates`] is set,
/// because advertising `127.0.0.1` in a production call lets a remote peer
/// direct the local ICE agent at services bound to this machine. Both bind to
/// an ephemeral port, so they never collide.
const UDP_BIND_ADDRS: [&str; 1] = ["0.0.0.0:0"];
const UDP_BIND_ADDRS_WITH_LOOPBACK: [&str; 2] = ["0.0.0.0:0", "127.0.0.1:0"];

/// Longest interval between rate-limited reports for one peer's invalid RTP.
const INVALID_RTP_REPORT_INTERVAL: Duration = Duration::from_secs(5);

/// Attempts after which the negotiation retry stops doubling.
const NEGOTIATION_MAX_DOUBLINGS: u32 = 3;

type PeerMap = HashMap<AuthorId, Arc<Peer>>;
type SharedPeers = Arc<Mutex<PeerMap>>;

/// What the manager reports to the daemon.
#[derive(Debug, Clone)]
pub enum RtcEvent {
    /// A signalling message to deliver to `to`.
    Signal { to: AuthorId, signal: RtcSignal },
    /// An Opus payload received from `from`.
    Media { from: AuthorId, packet: MediaPacket },
    /// A snapshot requested by the audio service.
    Stats(RtcStats),
    /// A peer-level failure. The affected peer is removed; other peers are
    /// unaffected.
    Error(String),
}

/// Per-peer counters and state read from the connection.
#[derive(Debug, Clone)]
pub struct RtcPeerStats {
    /// The remote author this peer connects to.
    pub author: AuthorId,
    /// The connection state, as WebRTC names it ("new", "connecting",
    /// "connected", "failed", ...).
    pub state: String,
    /// Current round-trip time in milliseconds, or 0 when ICE has not measured
    /// one yet.
    pub rtt_ms: u32,
    /// RTP packets reported lost on the inbound stream.
    pub packets_lost: i64,
    /// Whether the selected candidate pair uses a TURN relay.
    pub relayed: bool,
    /// RTP payload bytes sent.
    pub bytes_sent: u64,
    /// RTP payload bytes received.
    pub bytes_received: u64,
}

/// A snapshot of every live peer.
#[derive(Debug, Clone, Default)]
pub struct RtcStats {
    /// One entry per live peer, ordered by author id.
    pub peers: Vec<RtcPeerStats>,
}

/// The state shared with a peer's event handler.
struct PeerShared {
    state: Mutex<RTCPeerConnectionState>,
    failed: AtomicBool,
}

impl PeerShared {
    fn new() -> Self {
        Self {
            state: Mutex::new(RTCPeerConnectionState::New),
            failed: AtomicBool::new(false),
        }
    }

    fn state(&self) -> RTCPeerConnectionState {
        self.state
            .lock()
            .map(|state| *state)
            .unwrap_or(RTCPeerConnectionState::Unspecified)
    }
}

/// Everything one remote author needs.
struct Peer {
    pc: Arc<dyn PeerConnection>,
    track: Arc<TrackLocalStaticSample>,
    sender: Arc<dyn RtpSender>,
    ssrc: u32,
    shared: Arc<PeerShared>,
    /// Negotiated Opus payload type, resolved on first use.
    payload_type: AsyncMutex<Option<u8>>,
    /// Whether a remote description has been applied. Candidates that arrive
    /// before this point are buffered.
    has_remote: AtomicBool,
}

impl Peer {
    async fn payload_type(&self) -> Option<u8> {
        let mut cached = self.payload_type.lock().await;
        if let Some(payload_type) = *cached {
            return Some(payload_type);
        }
        let parameters = self.sender.get_parameters().await.ok()?;
        let payload_type = parameters
            .rtp_parameters
            .codecs
            .iter()
            .find(|codec| {
                codec
                    .rtp_codec
                    .mime_type
                    .eq_ignore_ascii_case(MIME_TYPE_OPUS)
            })
            .map(|codec| codec.payload_type)?;
        *cached = Some(payload_type);
        Some(payload_type)
    }
}

/// Events from one `PeerConnection`.
struct PeerHandler {
    remote: AuthorId,
    call_id: CallId,
    event_tx: Sender<RtcEvent>,
    shared: Arc<PeerShared>,
    peers: Weak<Mutex<PeerMap>>,
}

impl PeerHandler {
    /// Remove this peer from the manager's map and close its connection.
    ///
    /// Runs from a connection-driver callback, so it spawns the close instead of
    /// awaiting it: awaiting a command to the same driver from inside one of its
    /// callbacks would deadlock.
    fn remove_and_close(&self) {
        let Some(peers) = self.peers.upgrade() else {
            return;
        };
        let removed = peers
            .lock()
            .ok()
            .and_then(|mut peers| peers.remove(&self.remote));
        if let Some(peer) = removed {
            tokio::spawn(async move {
                let _ = peer.pc.close().await;
            });
        }
    }
}

#[async_trait]
impl PeerConnectionEventHandler for PeerHandler {
    async fn on_ice_candidate(&self, event: RTCPeerConnectionIceEvent) {
        if self.shared.failed.load(Ordering::SeqCst) {
            return;
        }
        let Ok(candidate) = event.candidate.to_json() else {
            return;
        };
        if candidate.candidate.is_empty() {
            // End-of-gathering sentinel emitted by the driver.
            return;
        }
        let mid = candidate.sdp_mid.filter(|mid| !mid.is_empty());
        // Signalling must not be lost, so it waits for capacity rather than
        // using try_send. The pump drains this channel continuously.
        let _ = self
            .event_tx
            .send(RtcEvent::Signal {
                to: self.remote,
                signal: RtcSignal::Candidate {
                    candidate: candidate.candidate,
                    mid,
                },
            })
            .await;
    }

    async fn on_connection_state_change(&self, state: RTCPeerConnectionState) {
        if let Ok(mut current) = self.shared.state.lock() {
            *current = state;
        }
        if state == RTCPeerConnectionState::Failed
            && !self.shared.failed.swap(true, Ordering::SeqCst)
        {
            let _ = self.event_tx.try_send(RtcEvent::Error(format!(
                "peer {} connection failed",
                self.remote.short()
            )));
            self.remove_and_close();
        }
    }

    async fn on_track(&self, track: Arc<dyn TrackRemote>) {
        spawn_track_reader(track, self.call_id, self.remote, self.event_tx.clone());
    }
}

/// Read RTP from a remote track and turn each payload into a [`MediaPacket`].
fn spawn_track_reader(
    track: Arc<dyn TrackRemote>,
    call_id: CallId,
    from: AuthorId,
    event_tx: Sender<RtcEvent>,
) {
    tokio::spawn(async move {
        // Invalid RTP is counted and reported at most once per interval. A
        // remote peer controls the packet rate, so one error event per packet
        // would let it flood the daemon and every attached frontend.
        let mut invalid = 0u64;
        let mut last_invalid_report = Instant::now();
        while let Some(event) = track.poll().await {
            match event {
                TrackRemoteEvent::OnRtpPacket(packet) => {
                    if packet.payload.is_empty() {
                        continue;
                    }
                    // MediaPacket carries milliseconds; RTP carries 48 kHz
                    // ticks. The conversion is lossy but monotonic within the
                    // 32-bit RTP timestamp wrap.
                    let timestamp_ms =
                        u64::from(packet.header.timestamp) * 1_000 / u64::from(CLOCK_RATE);
                    match MediaPacket::new(
                        MediaKind::Audio,
                        call_id,
                        from,
                        packet.header.sequence_number,
                        timestamp_ms,
                        packet.payload.to_vec(),
                    ) {
                        Ok(packet) => {
                            // Media is lossy and replaces itself: drop the
                            // frame when the daemon is behind rather than
                            // growing an unbounded queue.
                            match event_tx.try_send(RtcEvent::Media { from, packet }) {
                                Ok(()) | Err(TrySendError::Full(_)) => {}
                                Err(TrySendError::Closed(_)) => break,
                            }
                        }
                        Err(_) => {
                            invalid = invalid.saturating_add(1);
                            if last_invalid_report.elapsed() >= INVALID_RTP_REPORT_INTERVAL {
                                let message = format!(
                                    "dropped {invalid} invalid RTP packets from {}",
                                    from.short()
                                );
                                let _ = event_tx.try_send(RtcEvent::Error(message));
                                invalid = 0;
                                last_invalid_report = Instant::now();
                            }
                        }
                    }
                }
                TrackRemoteEvent::OnEnded => break,
                _ => {}
            }
        }
    });
}

/// How far one peer's negotiation has got, for the reconcile tick to re-drive.
struct Negotiation {
    started: Instant,
    attempts: u32,
}

impl Negotiation {
    fn timeout(&self, base: Duration) -> Duration {
        let factor = 1u32 << self.attempts.min(NEGOTIATION_MAX_DOUBLINGS);
        base.saturating_mul(factor)
    }
}

/// The WebRTC transport for one call.
pub struct RtcManager {
    local_author: AuthorId,
    call_id: CallId,
    config: RtcConfig,
    event_tx: Sender<RtcEvent>,
    peers: SharedPeers,
    /// Candidates that arrived before the peer or its remote description
    /// existed. Drained when the description is applied.
    pending_candidates: HashMap<AuthorId, Vec<RTCIceCandidateInit>>,
    /// When each peer's current negotiation started and how many attempts have
    /// already been made, so a lost offer or answer is retried with backoff.
    negotiation: HashMap<AuthorId, Negotiation>,
}

impl RtcManager {
    /// Create a manager for `call_id`.
    ///
    /// The configuration is validated here, so a bad frame size or ICE URL
    /// fails before any socket is opened.
    pub fn new(
        local_author: AuthorId,
        call_id: CallId,
        config: RtcConfig,
        event_tx: Sender<RtcEvent>,
    ) -> Result<Self> {
        config.validate()?;
        Ok(Self {
            local_author,
            call_id,
            config,
            event_tx,
            peers: Arc::new(Mutex::new(PeerMap::new())),
            pending_candidates: HashMap::new(),
            negotiation: HashMap::new(),
        })
    }

    /// Ensure a peer connection exists for `remote`.
    ///
    /// When `local_author < remote` this creates and emits an offer. When the
    /// local author is higher, it creates the connection and waits for the
    /// lower author's offer, as the offerer rule requires.
    pub async fn ensure_peer(&mut self, remote: AuthorId) -> Result<()> {
        if remote == self.local_author {
            return Err(RtcError::SelfPeer);
        }
        self.reap_failed(remote).await;
        if self.peer_opt(remote).is_some() {
            let connected = self
                .peer_opt(remote)
                .is_some_and(|peer| peer.shared.state() == RTCPeerConnectionState::Connected);
            if connected {
                // Keep a fresh, zero-attempt schedule so a later drop out of
                // `connected` is noticed and renegotiated rather than being
                // mistaken for a live peer forever.
                self.negotiation.insert(
                    remote,
                    Negotiation {
                        started: Instant::now(),
                        attempts: 0,
                    },
                );
                return Ok(());
            }
            if !self.negotiation_expired(remote) {
                return Ok(());
            }
            // The offer or answer was lost, or the peer stalled in
            // new/connecting. Drop it and build a fresh connection so a new
            // offer is sent; the attempts count backs the next retry off.
            self.recycle_peer(remote).await;
        }

        let attempts = self
            .negotiation
            .get(&remote)
            .map(|negotiation| negotiation.attempts + 1)
            .unwrap_or(0);
        let peer = build_peer(
            self.local_author,
            remote,
            self.call_id,
            &self.config,
            self.event_tx.clone(),
            Arc::downgrade(&self.peers),
        )
        .await?;
        self.insert_peer(remote, peer)?;
        self.negotiation.insert(
            remote,
            Negotiation {
                started: Instant::now(),
                attempts,
            },
        );

        if self.local_author < remote
            && let Err(err) = self.emit_offer(remote).await
        {
            self.drop_peer(remote).await;
            return Err(err);
        }
        Ok(())
    }

    /// Whether the current negotiation has burned its timeout. A peer with no
    /// schedule is treated as expired, so a connection that lost its entry is
    /// still re-driven rather than left alone.
    fn negotiation_expired(&self, remote: AuthorId) -> bool {
        match self.negotiation.get(&remote) {
            Some(negotiation) => {
                negotiation.started.elapsed() >= negotiation.timeout(self.retry_base())
            }
            None => true,
        }
    }

    fn retry_base(&self) -> Duration {
        Duration::from_millis(self.config.negotiation_timeout_ms)
    }

    /// Restart a stalled negotiation without resetting its backoff score.
    async fn recycle_peer(&mut self, remote: AuthorId) {
        let removed = self
            .peers
            .lock()
            .ok()
            .and_then(|mut peers| peers.remove(&remote));
        self.pending_candidates.remove(&remote);
        if let Some(peer) = removed {
            peer.shared.failed.store(true, Ordering::SeqCst);
            let _ = peer.pc.close().await;
        }
    }

    /// Apply a signalling message received from `from`.
    ///
    /// Malformed signals and messages for an author this manager has no peer
    /// for are returned as errors. A message that is well-formed but cannot be
    /// applied to the peer (a corrupt SDP, for example) is reported as
    /// [`RtcEvent::Error`] and the peer is removed; the remaining peers are
    /// untouched.
    pub async fn on_signal(&mut self, from: AuthorId, signal: RtcSignal) -> Result<()> {
        signal.validate()?;
        if from == self.local_author {
            return Err(RtcError::SelfPeer);
        }
        self.reap_failed(from).await;

        match signal {
            RtcSignal::Offer { sdp } => self.on_offer(from, sdp).await,
            RtcSignal::Answer { sdp } => self.on_answer(from, sdp).await,
            RtcSignal::Candidate { candidate, mid } => {
                let init = RTCIceCandidateInit {
                    candidate,
                    sdp_mid: mid,
                    sdp_mline_index: Some(0),
                    ..Default::default()
                };
                self.on_candidate(from, init).await;
                Ok(())
            }
        }
    }

    /// Write the Opus payload to every connected peer that has negotiated a
    /// payload type.
    ///
    /// A write failure marks that peer failed, reports it and closes it; the
    /// loop continues with the next peer, so one bad connection cannot stop the
    /// call for everyone else.
    pub async fn send_audio(&self, packet: &MediaPacket) -> Result<()> {
        if packet.kind != MediaKind::Audio {
            return Err(RtcError::Packet(
                "the RTC transport carries audio packets only".to_owned(),
            ));
        }
        if packet.payload.is_empty() {
            return Err(RtcError::Packet("empty Opus payload".to_owned()));
        }
        if packet.payload.len() > MAX_MEDIA_PAYLOAD {
            return Err(RtcError::Packet(format!(
                "payload is {} bytes, at most {MAX_MEDIA_PAYLOAD} are accepted",
                packet.payload.len()
            )));
        }

        let peers = self.peer_snapshot();
        let duration = Duration::from_millis(u64::from(self.config.audio_frame_ms));
        for (remote, peer) in peers {
            if peer.shared.failed.load(Ordering::SeqCst)
                || peer.shared.state() != RTCPeerConnectionState::Connected
            {
                continue;
            }
            let Some(payload_type) = peer.payload_type().await else {
                // Negotiation has not exposed the Opus payload type yet.
                continue;
            };
            let sample = Sample {
                data: Bytes::copy_from_slice(&packet.payload),
                duration,
                ..Sample::new(Instant::now())
            };
            if let Err(err) = peer
                .track
                .write_sample(peer.ssrc, payload_type, &sample, &[])
                .await
            {
                peer.shared.failed.store(true, Ordering::SeqCst);
                self.emit_error(format!("peer {} send failed: {err}", remote.short()));
                self.remove_shared(remote);
            }
        }
        Ok(())
    }

    /// Read the connection statistics for every live peer.
    ///
    /// `rtt_ms` comes from the selected (nominated) ICE candidate pair. Until
    /// ICE has measured one it is 0; no estimate is invented.
    pub async fn stats(&self) -> RtcStats {
        let mut peers = self.peer_snapshot();
        peers.sort_by_key(|(author, _)| *author);
        let mut out = Vec::with_capacity(peers.len());
        for (author, peer) in peers {
            if peer.shared.failed.load(Ordering::SeqCst) {
                continue;
            }
            out.push(peer_stats(author, &peer).await);
        }
        RtcStats { peers: out }
    }

    /// Close and forget the peer for `remote`. Safe to call when absent.
    pub async fn remove_peer(&mut self, remote: AuthorId) {
        self.drop_peer(remote).await;
    }

    /// Close every peer. Safe to call more than once.
    pub async fn close(&mut self) {
        let peers: Vec<Arc<Peer>> = match self.peers.lock() {
            Ok(mut peers) => peers.drain().map(|(_, peer)| peer).collect(),
            Err(_) => return,
        };
        self.pending_candidates.clear();
        self.negotiation.clear();
        for peer in peers {
            peer.shared.failed.store(true, Ordering::SeqCst);
            let _ = peer.pc.close().await;
        }
    }

    // --- internal helpers -------------------------------------------------

    fn insert_peer(&self, remote: AuthorId, peer: Peer) -> Result<()> {
        self.peers
            .lock()
            .map_err(|_| RtcError::Poisoned)?
            .insert(remote, Arc::new(peer));
        Ok(())
    }

    fn peer_opt(&self, remote: AuthorId) -> Option<Arc<Peer>> {
        self.peers
            .lock()
            .ok()
            .and_then(|peers| peers.get(&remote).cloned())
    }

    fn peer_snapshot(&self) -> Vec<(AuthorId, Arc<Peer>)> {
        self.peers
            .lock()
            .map(|peers| {
                peers
                    .iter()
                    .map(|(author, peer)| (*author, Arc::clone(peer)))
                    .collect()
            })
            .unwrap_or_default()
    }

    async fn emit_offer(&self, remote: AuthorId) -> Result<()> {
        let peer = self.peer_opt(remote).ok_or(RtcError::UnknownPeer(remote))?;
        let offer = peer
            .pc
            .create_offer(None)
            .await
            .map_err(|err| RtcError::WebRtc(err.to_string()))?;
        peer.pc
            .set_local_description(offer.clone())
            .await
            .map_err(|err| RtcError::WebRtc(err.to_string()))?;
        let _ = self
            .event_tx
            .send(RtcEvent::Signal {
                to: remote,
                signal: RtcSignal::Offer { sdp: offer.sdp },
            })
            .await;
        Ok(())
    }

    async fn on_offer(&mut self, from: AuthorId, sdp: String) -> Result<()> {
        // The lower author offers. An offer arriving from a higher author is
        // glare, which this manager does not implement.
        if from > self.local_author {
            return Err(RtcError::Signal(format!(
                "unexpected offer from {}: the lower author must offer",
                from.short()
            )));
        }
        if let Err(message) = validate_remote_sdp(&sdp, &self.config) {
            self.emit_error(format!("offer from {} rejected: {message}", from.short()));
            return Err(RtcError::Signal(message));
        }

        // An offer arriving on a peer that has already seen a remote
        // description but never connected means the offerer restarted
        // negotiation. Rebuild so the fresh ICE credentials can be applied.
        let stalled = self.peer_opt(from).is_some_and(|peer| {
            peer.has_remote.load(Ordering::SeqCst)
                && peer.shared.state() != RTCPeerConnectionState::Connected
        });
        if self.peer_opt(from).is_none() || stalled {
            if stalled {
                self.recycle_peer(from).await;
            }
            let peer = build_peer(
                self.local_author,
                from,
                self.call_id,
                &self.config,
                self.event_tx.clone(),
                Arc::downgrade(&self.peers),
            )
            .await?;
            self.insert_peer(from, peer)?;
            let attempts = self
                .negotiation
                .get(&from)
                .map(|negotiation| negotiation.attempts + 1)
                .unwrap_or(0);
            self.negotiation.insert(
                from,
                Negotiation {
                    started: Instant::now(),
                    attempts,
                },
            );
        }

        let peer = self.peer_opt(from).ok_or(RtcError::UnknownPeer(from))?;
        if peer.has_remote.load(Ordering::SeqCst) {
            // A duplicate offer on a connected peer is glare; ignore it.
            return Ok(());
        }
        let description = match RTCSessionDescription::offer(sdp) {
            Ok(description) => description,
            Err(err) => {
                return self
                    .fail_peer(from, format!("invalid offer SDP: {err}"))
                    .await;
            }
        };
        if let Err(err) = peer.pc.set_remote_description(description).await {
            return self
                .fail_peer(from, format!("failed to apply offer: {err}"))
                .await;
        }
        peer.has_remote.store(true, Ordering::SeqCst);

        let answer = match peer.pc.create_answer(None).await {
            Ok(answer) => answer,
            Err(err) => {
                return self
                    .fail_peer(from, format!("failed to create answer: {err}"))
                    .await;
            }
        };
        if let Err(err) = peer.pc.set_local_description(answer.clone()).await {
            return self
                .fail_peer(from, format!("failed to apply local answer: {err}"))
                .await;
        }
        // Buffer candidates until both descriptions exist; the ICE agent is
        // only started by the local description.
        self.drain_pending(from, &peer).await;
        self.touch_negotiation(from);
        let _ = self
            .event_tx
            .send(RtcEvent::Signal {
                to: from,
                signal: RtcSignal::Answer { sdp: answer.sdp },
            })
            .await;
        Ok(())
    }

    async fn on_answer(&mut self, from: AuthorId, sdp: String) -> Result<()> {
        if let Err(message) = validate_remote_sdp(&sdp, &self.config) {
            self.emit_error(format!("answer from {} rejected: {message}", from.short()));
            return Err(RtcError::Signal(message));
        }
        let peer = self.peer_opt(from).ok_or(RtcError::UnknownPeer(from))?;
        if peer.has_remote.load(Ordering::SeqCst) {
            return Ok(());
        }
        let description = match RTCSessionDescription::answer(sdp) {
            Ok(description) => description,
            Err(err) => {
                return self
                    .fail_peer(from, format!("invalid answer SDP: {err}"))
                    .await;
            }
        };
        if let Err(err) = peer.pc.set_remote_description(description).await {
            return self
                .fail_peer(from, format!("failed to apply answer: {err}"))
                .await;
        }
        peer.has_remote.store(true, Ordering::SeqCst);
        self.drain_pending(from, &peer).await;
        self.touch_negotiation(from);
        Ok(())
    }

    async fn on_candidate(&mut self, from: AuthorId, candidate: RTCIceCandidateInit) {
        if let Err(reason) = validate_candidate(&candidate.candidate, &self.config) {
            self.emit_error(format!("candidate from {} rejected: {reason}", from.short()));
            return;
        }
        let Some(peer) = self.peer_opt(from) else {
            self.buffer_candidate(from, candidate);
            return;
        };
        if !peer.has_remote.load(Ordering::SeqCst) {
            self.buffer_candidate(from, candidate);
            return;
        }
        // A rejected candidate is normally a stale one; it does not take the
        // peer down.
        if let Err(err) = peer.pc.add_ice_candidate(candidate).await {
            self.emit_error(format!("candidate from {} rejected: {err}", from.short()));
        }
    }

    fn buffer_candidate(&mut self, from: AuthorId, candidate: RTCIceCandidateInit) {
        let buffered = self.pending_candidates.entry(from).or_default();
        if buffered.len() < MAX_PENDING_CANDIDATES {
            buffered.push(candidate);
        }
    }

    async fn drain_pending(&mut self, from: AuthorId, peer: &Arc<Peer>) {
        let Some(candidates) = self.pending_candidates.remove(&from) else {
            return;
        };
        for candidate in candidates {
            if let Err(err) = peer.pc.add_ice_candidate(candidate).await {
                self.emit_error(format!(
                    "buffered candidate from {} rejected: {err}",
                    from.short()
                ));
            }
        }
    }

    async fn fail_peer(&mut self, remote: AuthorId, message: String) -> Result<()> {
        self.emit_error(format!("peer {}: {message}", remote.short()));
        self.drop_peer(remote).await;
        Ok(())
    }

    /// Report a peer-level failure without blocking on the event channel.
    ///
    /// Errors are already summarised or rate-limited, and the retry machinery
    /// re-drives the peer, so dropping one under extreme pressure loses a log
    /// line rather than stalling the RTC lock.
    fn emit_error(&self, message: String) {
        let _ = self.event_tx.try_send(RtcEvent::Error(message));
    }

    /// Give the current negotiation a fresh timeout after a description was
    /// applied, so a slow ICE check is not mistaken for a stranded peer.
    fn touch_negotiation(&mut self, remote: AuthorId) {
        if let Some(negotiation) = self.negotiation.get_mut(&remote) {
            negotiation.started = Instant::now();
        }
    }

    async fn reap_failed(&mut self, remote: AuthorId) {
        let failed = self
            .peer_opt(remote)
            .map(|peer| peer.shared.failed.load(Ordering::SeqCst))
            .unwrap_or(false);
        if failed {
            self.drop_peer(remote).await;
        }
    }

    async fn drop_peer(&mut self, remote: AuthorId) {
        let removed = self
            .peers
            .lock()
            .ok()
            .and_then(|mut peers| peers.remove(&remote));
        self.pending_candidates.remove(&remote);
        self.negotiation.remove(&remote);
        if let Some(peer) = removed {
            peer.shared.failed.store(true, Ordering::SeqCst);
            let _ = peer.pc.close().await;
        }
    }

    /// Remove a peer from the shared map without awaiting its close. Used from
    /// `send_audio`, which has only `&self`; the close runs in a task.
    fn remove_shared(&self, remote: AuthorId) {
        let removed = self
            .peers
            .lock()
            .ok()
            .and_then(|mut peers| peers.remove(&remote));
        if let Some(peer) = removed {
            tokio::spawn(async move {
                let _ = peer.pc.close().await;
            });
        }
    }
}

/// Validate a trickled candidate before it reaches the ICE agent.
///
/// The address is the only field that can direct the local agent at another
/// endpoint, so loopback, link-local, unspecified, multicast and (when LAN
/// candidates are disabled) private addresses are refused.
fn validate_candidate(candidate: &str, config: &RtcConfig) -> std::result::Result<(), String> {
    let Some(address) = candidate_address(candidate) else {
        return Err("candidate address is missing or not an IP literal".to_string());
    };
    if !address_allowed(address, config) {
        return Err(format!("candidate address {address} is not permitted"));
    }
    Ok(())
}

/// Pull the address field out of `candidate:<foundation> <component>
/// <transport> <priority> <address> <port> typ <type>`.
fn candidate_address(candidate: &str) -> Option<IpAddr> {
    let line = candidate.strip_prefix("a=").unwrap_or(candidate);
    let mut fields = line.split_whitespace();
    if !fields.next()?.starts_with("candidate:") {
        return None;
    }
    let _component = fields.next()?;
    let _transport = fields.next()?;
    let _priority = fields.next()?;
    fields.next()?.parse().ok()
}

/// Check one remote candidate address against the configured classes.
fn address_allowed(address: IpAddr, config: &RtcConfig) -> bool {
    match address {
        IpAddr::V4(v4) => {
            if v4.is_loopback() {
                return config.allow_loopback_candidates;
            }
            if v4.is_unspecified() || v4.is_multicast() || v4.is_broadcast() || v4.is_link_local()
            {
                return false;
            }
            if v4.is_private() {
                return config.allow_lan_candidates;
            }
            true
        }
        IpAddr::V6(v6) => {
            if let Some(v4) = v6.to_ipv4_mapped() {
                return address_allowed(IpAddr::V4(v4), config);
            }
            if v6.is_loopback() {
                return config.allow_loopback_candidates;
            }
            if v6.is_unspecified() || v6.is_multicast() {
                return false;
            }
            let first = v6.segments()[0];
            if first & 0xffc0 == 0xfe80 {
                // Link-local: never a useful call endpoint.
                return false;
            }
            if first & 0xfe00 == 0xfc00 {
                // Unique local addresses behave like private IPv4.
                return config.allow_lan_candidates;
            }
            true
        }
    }
}

/// Refuse a description that embeds a candidate the ICE agent must not dial.
///
/// Trickle ICE is preferred, but a peer can still put `a=candidate:` lines in
/// its SDP, and `set_remote_description` hands those to the agent.
fn validate_remote_sdp(sdp: &str, config: &RtcConfig) -> std::result::Result<(), String> {
    for line in sdp.lines() {
        let line = line.trim();
        if let Some(candidate) = line.strip_prefix("a=candidate:") {
            validate_candidate(&format!("candidate:{candidate}"), config)?;
        }
    }
    Ok(())
}

/// Build the `PeerConnection`, local Opus track and sender for one remote.
async fn build_peer(
    local: AuthorId,
    remote: AuthorId,
    call_id: CallId,
    config: &RtcConfig,
    event_tx: Sender<RtcEvent>,
    peers: Weak<Mutex<PeerMap>>,
) -> Result<Peer> {
    let mut media = MediaEngine::default();
    media
        .register_default_codecs()
        .map_err(|err| RtcError::WebRtc(err.to_string()))?;

    let settings = SettingEngineBuilder::new()
        .with_include_loopback_candidate(config.allow_loopback_candidates)
        .build();

    let mut configuration = RTCConfigurationBuilder::default();
    if !config.ice_servers.is_empty() {
        let servers = config
            .ice_servers
            .iter()
            .map(|url| RTCIceServer {
                urls: vec![url.clone()],
                // rtc validates these only for turn:/turns: URLs; a STUN
                // server ignores them. RtcConfig::validate already refused a
                // TURN URL without both values.
                username: config.turn_username.clone(),
                credential: config.turn_credential.clone(),
            })
            .collect();
        configuration = configuration.with_ice_servers(servers);
    }
    if config.force_relay {
        configuration = configuration.with_ice_transport_policy(RTCIceTransportPolicy::Relay);
    }
    let configuration = configuration.build();

    let shared = Arc::new(PeerShared::new());
    let handler = Arc::new(PeerHandler {
        remote,
        call_id,
        event_tx,
        shared: Arc::clone(&shared),
        peers,
    });

    let udp_addrs = if config.allow_loopback_candidates {
        UDP_BIND_ADDRS_WITH_LOOPBACK.to_vec()
    } else {
        UDP_BIND_ADDRS.to_vec()
    };
    let pc = PeerConnectionBuilder::new()
        .with_configuration(configuration)
        .with_media_engine(media)
        .with_setting_engine(settings)
        .with_handler(handler)
        .with_udp_addrs(udp_addrs)
        .build()
        .await
        .map_err(|err| RtcError::WebRtc(err.to_string()))?;
    let pc: Arc<dyn PeerConnection> = Arc::new(pc);

    let ssrc = derive_ssrc(local, remote, call_id);
    let media_track = MediaStreamTrack::new(
        format!("ovvc-stream-{}", call_id.to_hex()),
        format!("ovvc-track-{}", remote.short()),
        "ovvc-audio".to_owned(),
        RtpCodecKind::Audio,
        vec![RTCRtpEncodingParameters {
            rtp_coding_parameters: RTCRtpCodingParameters {
                ssrc: Some(ssrc),
                ..Default::default()
            },
            codec: opus_codec(),
            max_bitrate: u32::from(config.audio_bitrate_kbps) * 1_000,
            ..Default::default()
        }],
    );
    let track = Arc::new(
        TrackLocalStaticSample::new(Instant::now(), media_track)
            .map_err(|err| RtcError::WebRtc(err.to_string()))?,
    );
    let sender = pc
        .add_track(Arc::clone(&track) as Arc<dyn TrackLocal>)
        .await
        .map_err(|err| RtcError::WebRtc(err.to_string()))?;

    Ok(Peer {
        pc,
        track,
        sender,
        ssrc,
        shared,
        payload_type: AsyncMutex::new(None),
        has_remote: AtomicBool::new(false),
    })
}

/// Read one peer's stats into the public shape.
async fn peer_stats(author: AuthorId, peer: &Peer) -> RtcPeerStats {
    let state = peer.shared.state().to_string();
    let report = peer.pc.get_stats(Instant::now(), StatsSelector::None).await;

    let mut relayed_local: HashMap<String, bool> = HashMap::new();
    for entry in report.iter() {
        if let RTCStatsReportEntry::LocalCandidate(candidate) = entry {
            relayed_local.insert(
                candidate.stats.id.clone(),
                matches!(candidate.candidate_type, RTCIceCandidateType::Relay),
            );
        }
    }

    let mut rtt_ms = 0u32;
    let mut relayed = false;
    for entry in report.iter() {
        if let RTCStatsReportEntry::IceCandidatePair(pair) = entry {
            // The nominated pair is the one carrying media.
            if !pair.nominated {
                continue;
            }
            let seconds = if pair.current_round_trip_time > 0.0 {
                pair.current_round_trip_time
            } else if pair.responses_received > 0 {
                pair.total_round_trip_time / pair.responses_received as f64
            } else {
                0.0
            };
            rtt_ms = (seconds * 1_000.0).round().clamp(0.0, u32::MAX as f64) as u32;
            relayed = relayed_local
                .get(&pair.local_candidate_id)
                .copied()
                .unwrap_or(false);
        }
    }

    let mut packets_lost = 0i64;
    let mut bytes_sent = 0u64;
    let mut bytes_received = 0u64;
    for entry in report.iter() {
        match entry {
            RTCStatsReportEntry::OutboundRtp(outbound) => {
                bytes_sent = bytes_sent.saturating_add(outbound.sent_rtp_stream_stats.bytes_sent);
            }
            RTCStatsReportEntry::InboundRtp(inbound) => {
                bytes_received = bytes_received.saturating_add(inbound.bytes_received);
                packets_lost =
                    packets_lost.saturating_add(inbound.received_rtp_stream_stats.packets_lost);
            }
            _ => {}
        }
    }

    RtcPeerStats {
        author,
        state,
        rtt_ms,
        packets_lost,
        relayed,
        bytes_sent,
        bytes_received,
    }
}

/// The Opus codec the default MediaEngine registers.
fn opus_codec() -> RTCRtpCodec {
    RTCRtpCodec {
        mime_type: MIME_TYPE_OPUS.to_owned(),
        clock_rate: CLOCK_RATE,
        channels: 2,
        sdp_fmtp_line: OPUS_FMTP.to_owned(),
        rtcp_feedback: vec![],
    }
}

/// Deterministic, non-zero SSRC for the local track towards one remote.
///
/// The remote author is part of the hash, so two peers on the same call do not
/// share an SSRC inside one `PeerConnection` (they have separate connections
/// anyway, but a stable value makes logs and tests reproducible).
fn derive_ssrc(local: AuthorId, remote: AuthorId, call_id: CallId) -> u32 {
    let mut hash = 0x811c_9dc5u32;
    for byte in local
        .as_bytes()
        .iter()
        .chain(remote.as_bytes())
        .chain(call_id.0.iter())
    {
        hash ^= u32::from(*byte);
        hash = hash.wrapping_mul(0x0100_0193);
    }
    hash | 1
}
