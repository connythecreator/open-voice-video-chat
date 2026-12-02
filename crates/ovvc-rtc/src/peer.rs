//! One str0m peer driver per remote author.
//!
//! The driver is the only owner of the `str0m::Rtc` instance and its UDP
//! socket. The manager talks to it through a command channel and reads the
//! shared state and counters. Keeping the sans-IO loop in one task is what
//! makes the single-mutation invariant in str0m easy to hold.

use std::net::{IpAddr, SocketAddr};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use ovvc_core::{AuthorId, CallId};
use ovvc_crypto::MediaKeyring;
use str0m::change::{SdpAnswer, SdpOffer, SdpPendingOffer};
use str0m::format::Codec;
use str0m::media::{Direction, Frequency, MediaKind, MediaTime, Mid};
use str0m::net::{Protocol, Receive};
use str0m::{Candidate, Event, IceConnectionState, Input, Output, Rtc};
use tokio::net::UdpSocket;
use tokio::sync::mpsc::{self, Sender};
use tokio::sync::oneshot;

use crate::candidates::local_host_addresses;
use crate::config::RtcConfig;
use crate::error::{Result, RtcError};
use crate::manager::{RtcEvent, RtcPeerStats, WireFingerprint};
use crate::signal::RtcSignal;

/// Bound on candidates buffered before the remote description is applied.
const MAX_PENDING_CANDIDATES: usize = 32;

/// What the driver reports about one peer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PeerState {
    New,
    Checking,
    Connected,
    Disconnected,
    Failed,
    Closed,
}

impl PeerState {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::New => "new",
            Self::Checking => "connecting",
            Self::Connected => "connected",
            Self::Disconnected => "disconnected",
            Self::Failed => "failed",
            Self::Closed => "closed",
        }
    }

    fn from_ice(state: IceConnectionState) -> Self {
        match state {
            IceConnectionState::New => Self::New,
            IceConnectionState::Checking => Self::Checking,
            IceConnectionState::Connected | IceConnectionState::Completed => Self::Connected,
            IceConnectionState::Disconnected => Self::Disconnected,
        }
    }
}

/// Caller commands for one peer driver.
pub(crate) enum PeerCommand {
    CreateOffer,
    ApplyOffer(SdpOffer),
    ApplyAnswer(SdpAnswer),
    AddCandidate(Candidate),
    WriteMedia {
        payload: Vec<u8>,
        frame_ms: u16,
    },
    WriteVideo {
        payload: Vec<u8>,
        timestamp_90k: u64,
    },
    Stats(oneshot::Sender<RtcPeerStats>),
    Close(oneshot::Sender<()>),
}

/// The crypto context shared by a manager and its peer drivers.
#[derive(Clone)]
pub(crate) struct MediaCrypto {
    pub(crate) keys: Arc<RwLock<MediaKeyring>>,
    pub(crate) decrypt_errors: Arc<AtomicU64>,
}

impl MediaCrypto {
    pub(crate) fn new(keys: Arc<RwLock<MediaKeyring>>, decrypt_errors: Arc<AtomicU64>) -> Self {
        Self {
            keys,
            decrypt_errors,
        }
    }
}

/// Counters and state shared with the manager.
pub(crate) struct PeerShared {
    state: Mutex<PeerState>,
    failed: AtomicBool,
    remote_applied: AtomicBool,
    decrypt_errors: AtomicU64,
    call_decrypt_errors: Arc<AtomicU64>,
    last_wire: Mutex<Option<WireFingerprint>>,
    stats: Mutex<PeerStatsCache>,
}

#[derive(Debug, Clone, Default)]
struct PeerStatsCache {
    rtt_ms: u32,
    packets_lost: i64,
    bytes_sent: u64,
    bytes_received: u64,
}

impl PeerShared {
    fn new(decrypt_errors: Arc<AtomicU64>) -> Self {
        Self {
            state: Mutex::new(PeerState::New),
            failed: AtomicBool::new(false),
            remote_applied: AtomicBool::new(false),
            decrypt_errors: AtomicU64::new(0),
            call_decrypt_errors: decrypt_errors,
            last_wire: Mutex::new(None),
            stats: Mutex::new(PeerStatsCache::default()),
        }
    }

    pub(crate) fn state(&self) -> PeerState {
        self.state
            .lock()
            .map(|state| *state)
            .unwrap_or(PeerState::Failed)
    }

    pub(crate) fn failed(&self) -> bool {
        self.failed.load(Ordering::SeqCst)
    }

    pub(crate) fn remote_applied(&self) -> bool {
        self.remote_applied.load(Ordering::SeqCst)
    }

    fn mark_remote_applied(&self) {
        self.remote_applied.store(true, Ordering::SeqCst);
    }

    pub(crate) fn record_wire_payload(&self, payload: &[u8]) {
        if let Ok(mut last) = self.last_wire.lock() {
            *last = Some(WireFingerprint::of(payload));
        }
    }

    pub(crate) fn count_decrypt_error(&self) {
        self.decrypt_errors.fetch_add(1, Ordering::Relaxed);
        self.call_decrypt_errors.fetch_add(1, Ordering::Relaxed);
    }

    pub(crate) fn last_wire_fingerprint(&self) -> Option<WireFingerprint> {
        self.last_wire.lock().ok().and_then(|last| *last)
    }

    fn set_state(&self, state: PeerState) {
        if let Ok(mut current) = self.state.lock() {
            *current = state;
        }
    }

    fn mark_failed(&self) {
        self.failed.store(true, Ordering::SeqCst);
        self.set_state(PeerState::Failed);
    }

    fn stats(&self, author: AuthorId) -> RtcPeerStats {
        let cache = self
            .stats
            .lock()
            .map(|stats| stats.clone())
            .unwrap_or_default();
        RtcPeerStats {
            author,
            state: self.state().as_str().to_string(),
            rtt_ms: cache.rtt_ms,
            packets_lost: cache.packets_lost,
            relayed: false,
            bytes_sent: cache.bytes_sent,
            bytes_received: cache.bytes_received,
            e2ee: false,
            key_epoch: None,
            decrypt_errors: self.decrypt_errors.load(Ordering::Relaxed),
        }
    }
}

/// The manager's handle for one driver.
#[derive(Clone)]
pub(crate) struct PeerHandle {
    tx: mpsc::Sender<PeerCommand>,
    shared: Arc<PeerShared>,
}

impl PeerHandle {
    pub(crate) fn state(&self) -> PeerState {
        self.shared.state()
    }

    pub(crate) fn failed(&self) -> bool {
        self.shared.failed()
    }

    pub(crate) fn remote_applied(&self) -> bool {
        self.shared.remote_applied()
    }

    pub(crate) fn last_wire_fingerprint(&self) -> Option<WireFingerprint> {
        self.shared.last_wire_fingerprint()
    }

    pub(crate) fn shared(&self) -> &Arc<PeerShared> {
        &self.shared
    }

    pub(crate) async fn create_offer(&self) -> Result<()> {
        self.send(PeerCommand::CreateOffer).await
    }

    pub(crate) async fn apply_offer(&self, offer: SdpOffer) -> Result<()> {
        self.send(PeerCommand::ApplyOffer(offer)).await
    }

    pub(crate) async fn apply_answer(&self, answer: SdpAnswer) -> Result<()> {
        self.send(PeerCommand::ApplyAnswer(answer)).await
    }

    pub(crate) async fn add_candidate(&self, candidate: Candidate) -> Result<()> {
        self.send(PeerCommand::AddCandidate(candidate)).await
    }

    pub(crate) async fn write_media(&self, payload: Vec<u8>, frame_ms: u16) -> Result<()> {
        self.send(PeerCommand::WriteMedia { payload, frame_ms })
            .await
    }

    pub(crate) async fn write_video(&self, payload: Vec<u8>, timestamp_90k: u64) -> Result<()> {
        self.send(PeerCommand::WriteVideo {
            payload,
            timestamp_90k,
        })
        .await
    }

    pub(crate) async fn stats(&self) -> Result<RtcPeerStats> {
        let (tx, rx) = oneshot::channel();
        self.send(PeerCommand::Stats(tx)).await?;
        rx.await
            .map_err(|_| RtcError::WebRtc("peer driver stopped before answering stats".to_string()))
    }

    pub(crate) async fn close(&self) {
        let (tx, rx) = oneshot::channel();
        if self.send(PeerCommand::Close(tx)).await.is_ok() {
            let _ = rx.await;
        }
    }

    async fn send(&self, command: PeerCommand) -> Result<()> {
        self.tx
            .send(command)
            .await
            .map_err(|_| RtcError::WebRtc("peer driver is closed".to_string()))
    }
}

/// Build and start one peer driver.
pub(crate) async fn spawn_peer(
    local: AuthorId,
    remote: AuthorId,
    call_id: CallId,
    config: &RtcConfig,
    event_tx: Sender<RtcEvent>,
    crypto: MediaCrypto,
) -> Result<PeerHandle> {
    str0m::crypto::from_feature_flags().install_process_default();

    // Video over this transport is VP9 only: the encoder emits VP9, and
    // str0m 0.25's AV1 payloader is not enabled. Offering VP8 or H.264 would
    // let the answerer pick a codec the writer cannot packetise.
    let rtc_config = Rtc::builder()
        .set_stats_interval(Some(Duration::from_secs(1)))
        .set_dtls_cert(crate::dtls::certificate()?)
        .enable_vp8(false)
        .enable_h264(false)
        .enable_h265(false)
        .enable_av1(false)
        .enable_vp9(true);
    let mut rtc = rtc_config.build(Instant::now());

    let mut sockets: Vec<(SocketAddr, Arc<UdpSocket>)> = Vec::new();
    let addresses = local_host_addresses(config)?
        .into_iter()
        .filter(IpAddr::is_ipv4);
    for address in addresses {
        let Ok(socket) = UdpSocket::bind(SocketAddr::new(address, 0)).await else {
            continue;
        };
        let Ok(local_addr) = socket.local_addr() else {
            continue;
        };
        let candidate = Candidate::host(local_addr, "udp")
            .map_err(|err| RtcError::WebRtc(format!("local candidate: {err}")))?;
        if let Some(added) = rtc.add_local_candidate(candidate) {
            let signal = RtcSignal::Candidate {
                candidate: added.to_sdp_string(),
                mid: None,
            };
            let _ = event_tx.send(RtcEvent::Signal { to: remote, signal }).await;
        }
        sockets.push((local_addr, Arc::new(socket)));
    }

    if sockets.is_empty() {
        return Err(RtcError::WebRtc(
            "no IPv4 interface address could be bound for a local candidate".to_string(),
        ));
    }

    let (input_tx, input_rx) = mpsc::channel(64);
    let mut readers = Vec::new();
    for (_, socket) in &sockets {
        let socket = Arc::clone(socket);
        let input_tx = input_tx.clone();
        readers.push(tokio::spawn(async move {
            let mut buf = [0u8; 2000];
            while let Ok((n, source)) = socket.recv_from(&mut buf).await {
                let Ok(destination) = socket.local_addr() else {
                    break;
                };
                let inbound = Inbound {
                    source,
                    destination,
                    contents: buf[..n].to_vec(),
                };
                if input_tx.send(inbound).await.is_err() {
                    break;
                }
            }
        }));
    }
    drop(input_tx);

    let shared = Arc::new(PeerShared::new(Arc::clone(&crypto.decrypt_errors)));
    let (tx, rx) = mpsc::channel(32);
    tokio::spawn(driver(
        rtc,
        sockets,
        input_rx,
        readers,
        rx,
        Arc::clone(&shared),
        event_tx,
        remote,
        local,
        call_id,
        crypto,
    ));

    Ok(PeerHandle { tx, shared })
}

struct Inbound {
    source: SocketAddr,
    destination: SocketAddr,
    contents: Vec<u8>,
}

#[allow(clippy::too_many_arguments)]
async fn driver(
    rtc: Rtc,
    sockets: Vec<(SocketAddr, Arc<UdpSocket>)>,
    input_rx: mpsc::Receiver<Inbound>,
    readers: Vec<tokio::task::JoinHandle<()>>,
    commands: mpsc::Receiver<PeerCommand>,
    shared: Arc<PeerShared>,
    event_tx: Sender<RtcEvent>,
    remote: AuthorId,
    local: AuthorId,
    call_id: CallId,
    crypto: MediaCrypto,
) {
    driver_loop(
        rtc, sockets, input_rx, commands, shared, event_tx, remote, local, call_id, crypto,
    )
    .await;
    for reader in readers {
        reader.abort();
    }
}

#[allow(clippy::too_many_arguments)]
async fn driver_loop(
    mut rtc: Rtc,
    sockets: Vec<(SocketAddr, Arc<UdpSocket>)>,
    mut input_rx: mpsc::Receiver<Inbound>,
    mut commands: mpsc::Receiver<PeerCommand>,
    shared: Arc<PeerShared>,
    event_tx: Sender<RtcEvent>,
    remote: AuthorId,
    _local: AuthorId,
    call_id: CallId,
    crypto: MediaCrypto,
) {
    let mut pending_offer: Option<SdpPendingOffer> = None;
    let mut audio_mid: Option<Mid> = None;
    let mut video_mid: Option<Mid> = None;
    let mut rtp_time = MediaTime::new(0, Frequency::FORTY_EIGHT_KHZ);
    let mut remote_applied = false;
    let mut pending_candidates: Vec<Candidate> = Vec::new();

    loop {
        let timeout = match drain_output(
            &mut rtc, &sockets, &shared, &event_tx, remote, &crypto, call_id,
        )
        .await
        {
            Ok(timeout) => timeout,
            Err(message) => {
                fail(&shared, &event_tx, remote, message);
                return;
            }
        };

        let sleep = tokio::time::sleep_until(tokio::time::Instant::from_std(timeout));
        tokio::select! {
            command = commands.recv() => {
                let Some(command) = command else {
                    shared.set_state(PeerState::Closed);
                    return;
                };
                match command {
                    PeerCommand::CreateOffer => {
                        let mut change = rtc.sdp_api();
                        let new_audio_mid = change.add_media(
                            MediaKind::Audio,
                            Direction::SendRecv,
                            None,
                            None,
                            None,
                        );
                        let new_video_mid = change.add_media(
                            MediaKind::Video,
                            Direction::SendRecv,
                            None,
                            None,
                            None,
                        );
                        match change.apply() {
                            Some((offer, pending)) => {
                                pending_offer = Some(pending);
                                audio_mid = Some(new_audio_mid);
                                video_mid = Some(new_video_mid);
                                let signal = RtcSignal::Offer {
                                    sdp: offer.to_sdp_string(),
                                };
                                let _ = event_tx
                                    .send(RtcEvent::Signal { to: remote, signal })
                                    .await;
                            }
                            None => {
                                fail(&shared, &event_tx, remote, "could not create an offer".to_string());
                                return;
                            }
                        }
                    }
                    PeerCommand::ApplyOffer(offer) => {
                        // The answerer did not create the lines, so map each
                        // offered line by its codecs: a video line carries a
                        // video payload type, everything else is audio.
                        let mut offered_audio = None;
                        let mut offered_video = None;
                        for line in &offer.media_lines {
                            let is_video = line
                                .rtp_params()
                                .iter()
                                .any(|params| params.spec().codec.is_video());
                            if is_video {
                                offered_video = Some(line.mid());
                            } else {
                                offered_audio = Some(line.mid());
                            }
                        }
                        match rtc.sdp_api().accept_offer(offer) {
                            Ok(answer) => {
                                audio_mid = offered_audio;
                                video_mid = offered_video;
                                remote_applied = true;
                                shared.mark_remote_applied();
                                for candidate in pending_candidates.drain(..) {
                                    rtc.add_remote_candidate(candidate);
                                }
                                let signal = RtcSignal::Answer {
                                    sdp: answer.to_sdp_string(),
                                };
                                let _ = event_tx
                                    .send(RtcEvent::Signal { to: remote, signal })
                                    .await;
                            }
                            Err(err) => {
                                fail(&shared, &event_tx, remote, format!("invalid offer: {err}"));
                                return;
                            }
                        }
                    }
                    PeerCommand::ApplyAnswer(answer) => {
                        let Some(pending) = pending_offer.take() else {
                            // A duplicate or crossed answer on a peer that
                            // already applied one is stale signalling, not a
                            // session failure.
                            if remote_applied || shared.state() == PeerState::Connected {
                                continue;
                            }
                            fail(&shared, &event_tx, remote, "answer without a pending offer".to_string());
                            return;
                        };
                        if let Err(err) = rtc.sdp_api().accept_answer(pending, answer) {
                            fail(&shared, &event_tx, remote, format!("invalid answer: {err}"));
                            return;
                        }
                        remote_applied = true;
                        shared.mark_remote_applied();
                        for candidate in pending_candidates.drain(..) {
                            rtc.add_remote_candidate(candidate);
                        }
                    }
                    PeerCommand::AddCandidate(candidate) => {
                        if remote_applied {
                            rtc.add_remote_candidate(candidate);
                        } else if pending_candidates.len() < MAX_PENDING_CANDIDATES {
                            pending_candidates.push(candidate);
                        }
                    }
                    PeerCommand::WriteMedia { payload, frame_ms } => {
                        let Some(mid) = audio_mid else {
                            let _ = event_tx.try_send(RtcEvent::Error(format!(
                                "peer {} has no negotiated audio media yet",
                                remote.short()
                            )));
                            continue;
                        };
                        let Some(writer) = rtc.writer(mid) else {
                            let _ = event_tx.try_send(RtcEvent::Error(format!(
                                "peer {} has no writer for the audio media",
                                remote.short()
                            )));
                            continue;
                        };
                        let Some(pt) = writer
                            .payload_params()
                            .find(|params| params.spec().codec == Codec::Opus)
                            .map(|params| params.pt())
                        else {
                            let _ = event_tx.try_send(RtcEvent::Error(format!(
                                "peer {} has no negotiated Opus payload type",
                                remote.short()
                            )));
                            continue;
                        };
                        let media_time = rtp_time;
                        rtp_time = MediaTime::new(
                            media_time.numer() + u64::from(frame_ms) * 48,
                            Frequency::FORTY_EIGHT_KHZ,
                        );
                        if let Err(err) = writer.write(pt, Instant::now(), media_time, payload) {
                            fail(
                                &shared,
                                &event_tx,
                                remote,
                                format!("media write: {err}"),
                            );
                            return;
                        }
                    }
                    PeerCommand::WriteVideo {
                        payload,
                        timestamp_90k,
                    } => {
                        let Some(mid) = video_mid else {
                            let _ = event_tx.try_send(RtcEvent::Error(format!(
                                "peer {} has no negotiated video media yet",
                                remote.short()
                            )));
                            continue;
                        };
                        let Some(writer) = rtc.writer(mid) else {
                            let _ = event_tx.try_send(RtcEvent::Error(format!(
                                "peer {} has no writer for the video media",
                                remote.short()
                            )));
                            continue;
                        };
                        let Some(pt) = writer
                            .payload_params()
                            .find(|params| params.spec().codec == Codec::Vp9)
                            .map(|params| params.pt())
                        else {
                            let _ = event_tx.try_send(RtcEvent::Error(format!(
                                "peer {} has no negotiated VP9 payload type",
                                remote.short()
                            )));
                            continue;
                        };
                        let media_time = MediaTime::new(timestamp_90k, Frequency::NINETY_KHZ);
                        if let Err(err) = writer.write(pt, Instant::now(), media_time, payload) {
                            fail(&shared, &event_tx, remote, format!("video write: {err}"));
                            return;
                        }
                    }
                    PeerCommand::Stats(reply) => {
                        let _ = reply.send(shared.stats(remote));
                    }
                    PeerCommand::Close(reply) => {
                        rtc.disconnect();
                        shared.set_state(PeerState::Closed);
                        let _ = reply.send(());
                        return;
                    }
                }
            }
            inbound = input_rx.recv() => {
                let Some(Inbound { source, destination, contents }) = inbound else {
                    shared.set_state(PeerState::Closed);
                    return;
                };
                let contents = match contents.as_slice().try_into() {
                    Ok(contents) => contents,
                    // A malformed or unrelated datagram on the advertised port
                    // is not a session failure; drop it and keep reading.
                    Err(_) => continue,
                };
                let input = Input::Receive(
                    Instant::now(),
                    Receive {
                        proto: Protocol::Udp,
                        source,
                        destination,
                        contents,
                    },
                );
                if rtc.handle_input(input).is_err() {
                    // A single unparseable or unauthenticated datagram must not
                    // tear down the peer; the ICE/DTLS state machines keep
                    // their own timers and retries.
                    continue;
                }
            }
            _ = sleep => {
                if let Err(err) = rtc.handle_input(Input::Timeout(Instant::now())) {
                    fail(&shared, &event_tx, remote, format!("timeout input: {err}"));
                    return;
                }
            }
        }
    }
}

async fn drain_output(
    rtc: &mut Rtc,
    sockets: &[(SocketAddr, Arc<UdpSocket>)],
    shared: &PeerShared,
    event_tx: &Sender<RtcEvent>,
    remote: AuthorId,
    crypto: &MediaCrypto,
    call_id: CallId,
) -> std::result::Result<Instant, String> {
    loop {
        match rtc.poll_output().map_err(|err| err.to_string())? {
            Output::Timeout(timeout) => return Ok(timeout),
            Output::Transmit(transmit) => {
                let socket = sockets
                    .iter()
                    .find(|(local, _)| *local == transmit.source)
                    .map(|(_, socket)| socket)
                    .ok_or_else(|| format!("no local socket for source {}", transmit.source))?;
                socket
                    .send_to(&transmit.contents, transmit.destination)
                    .await
                    .map_err(|err| format!("peer socket send: {err}"))?;
            }
            Output::Event(event) => match event {
                Event::Connected => shared.set_state(PeerState::Connected),
                Event::IceConnectionStateChange(ice_state) => {
                    apply_ice_state(shared, ice_state);
                }
                Event::MediaData(data) => {
                    let seq = **data.seq_range.start() as u16;
                    let timestamp_ms = data.time.numer() * 1_000 / u64::from(data.time.denom());
                    let video = data.params.spec().codec.is_video();
                    let _ = crate::media::deliver_media(
                        crypto,
                        shared,
                        call_id,
                        remote,
                        seq,
                        timestamp_ms,
                        data.data.as_ref(),
                        video,
                        event_tx,
                    );
                }
                Event::PeerStats(peer) => {
                    if let Ok(mut cache) = shared.stats.lock() {
                        let rtt = peer.rtt.or_else(|| {
                            peer.selected_candidate_pair
                                .and_then(|pair| pair.current_round_trip_time)
                        });
                        cache.rtt_ms = rtt.map(|duration| duration.as_millis() as u32).unwrap_or(0);
                    }
                }
                Event::MediaIngressStats(stats) => {
                    if let Ok(mut cache) = shared.stats.lock() {
                        cache.bytes_received = stats.bytes;
                        if let Some(lost) = estimate_packets_lost(stats.loss, stats.packets) {
                            cache.packets_lost = lost;
                        }
                    }
                }
                Event::MediaEgressStats(stats) => {
                    if let Ok(mut cache) = shared.stats.lock() {
                        cache.bytes_sent = stats.bytes;
                    }
                }
                _ => {}
            },
        }
    }
}

fn apply_ice_state(shared: &PeerShared, ice_state: IceConnectionState) {
    shared.set_state(PeerState::from_ice(ice_state));
}

/// Estimate the cumulative lost packet count from the RTCP loss fraction and
/// the total packets received. str0m exposes a fraction, not a count.
fn estimate_packets_lost(loss: Option<f32>, packets: u64) -> Option<i64> {
    loss.filter(|loss| loss.is_finite() && *loss >= 0.0)
        .map(|loss| (f64::from(loss) * packets as f64).round() as i64)
}

fn fail(shared: &PeerShared, event_tx: &Sender<RtcEvent>, remote: AuthorId, message: String) {
    shared.mark_failed();
    let _ = event_tx.try_send(RtcEvent::Error(format!(
        "peer {}: {message}",
        remote.short()
    )));
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::candidates::remote_candidate;
    use ovvc_core::ChannelId;
    use tokio::sync::mpsc;

    fn test_config() -> RtcConfig {
        RtcConfig {
            allow_loopback_candidates: true,
            ..RtcConfig::default()
        }
    }

    async fn wait_for_signal(
        rx: &mut mpsc::Receiver<RtcEvent>,
        want_offer: bool,
        route_to: &PeerHandle,
    ) -> RtcSignal {
        for _ in 0..200 {
            match tokio::time::timeout(Duration::from_millis(25), rx.recv()).await {
                Ok(Some(RtcEvent::Signal { signal, .. })) => match &signal {
                    RtcSignal::Candidate { candidate, .. } => {
                        let candidate = remote_candidate(candidate).expect("candidate parses");
                        route_to
                            .add_candidate(candidate)
                            .await
                            .expect("add candidate");
                    }
                    RtcSignal::Offer { .. } if want_offer => return signal,
                    RtcSignal::Answer { .. } if !want_offer => return signal,
                    _ => continue,
                },
                Ok(Some(RtcEvent::Error(message))) => panic!("peer error: {message}"),
                Ok(Some(_)) | Ok(None) => continue,
                Err(_) => continue,
            }
        }
        panic!("timed out waiting for a signalling message");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn two_peer_handles_connect_and_report_connected() {
        let low = AuthorId([1; 32]);
        let high = AuthorId([2; 32]);
        let call_id = CallId::for_channel(ChannelId([7; 16]));
        let keyring = Arc::new(RwLock::new(MediaKeyring::generate(low, call_id)));

        let (a_tx, mut a_rx) = mpsc::channel(64);
        let (b_tx, mut b_rx) = mpsc::channel(64);
        let a_crypto = MediaCrypto::new(Arc::clone(&keyring), Arc::new(AtomicU64::new(0)));
        let b_crypto = MediaCrypto::new(Arc::clone(&keyring), Arc::new(AtomicU64::new(0)));

        let a = spawn_peer(low, high, call_id, &test_config(), a_tx, a_crypto)
            .await
            .expect("peer a");
        let b = spawn_peer(high, low, call_id, &test_config(), b_tx, b_crypto)
            .await
            .expect("peer b");

        a.create_offer().await.expect("create offer");
        let offer = match wait_for_signal(&mut a_rx, true, &b).await {
            RtcSignal::Offer { sdp } => sdp,
            _ => unreachable!(),
        };
        b.apply_offer(SdpOffer::from_sdp_string(&offer).expect("parse offer"))
            .await
            .expect("apply offer");

        let answer = match wait_for_signal(&mut b_rx, false, &a).await {
            RtcSignal::Answer { sdp } => sdp,
            _ => unreachable!(),
        };
        a.apply_answer(SdpAnswer::from_sdp_string(&answer).expect("parse answer"))
            .await
            .expect("apply answer");

        for _ in 0..1000 {
            if a.state() == PeerState::Connected && b.state() == PeerState::Connected {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }

        assert_eq!(
            (a.state(), b.state()),
            (PeerState::Connected, PeerState::Connected)
        );
        assert!(!a.failed());
        assert!(!b.failed());
    }

    #[test]
    fn lost_packets_are_estimated_from_the_ingress_fraction() {
        assert_eq!(estimate_packets_lost(Some(0.1), 100), Some(10));
        assert_eq!(estimate_packets_lost(Some(0.0), 100), Some(0));
        assert_eq!(estimate_packets_lost(None, 100), None);
        assert_eq!(estimate_packets_lost(Some(-0.1), 100), None);
        assert_eq!(estimate_packets_lost(Some(f32::NAN), 100), None);
    }

    #[test]
    fn a_transient_disconnect_is_not_reported_as_a_failure() {
        let shared = PeerShared::new(Arc::new(AtomicU64::new(0)));
        apply_ice_state(&shared, IceConnectionState::Disconnected);
        assert_eq!(shared.state(), PeerState::Disconnected);
        assert!(!shared.failed());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_malformed_datagram_does_not_fail_the_peer() {
        let low = AuthorId([3; 32]);
        let high = AuthorId([4; 32]);
        let call_id = CallId::for_channel(ChannelId([12; 16]));
        let keyring = Arc::new(RwLock::new(MediaKeyring::generate(low, call_id)));
        let crypto = MediaCrypto::new(Arc::clone(&keyring), Arc::new(AtomicU64::new(0)));
        let (tx, mut rx) = mpsc::channel(64);
        let peer = spawn_peer(low, high, call_id, &test_config(), tx, crypto)
            .await
            .expect("peer");

        let mut loopback = None;
        for _ in 0..8 {
            match tokio::time::timeout(Duration::from_millis(100), rx.recv()).await {
                Ok(Some(RtcEvent::Signal {
                    signal: RtcSignal::Candidate { candidate, .. },
                    ..
                })) => {
                    let fields: Vec<&str> = candidate.split_whitespace().collect();
                    if fields.len() >= 6 {
                        let ip: std::net::IpAddr = fields[4].parse().expect("candidate ip");
                        let port: u16 = fields[5].parse().expect("candidate port");
                        if ip.is_loopback() {
                            loopback = Some(SocketAddr::new(ip, port));
                            break;
                        }
                    }
                }
                Ok(Some(_)) | Ok(None) | Err(_) => continue,
            }
        }
        let address = loopback.expect("a loopback candidate");
        let socket = std::net::UdpSocket::bind("127.0.0.1:0").expect("socket");
        socket
            .send_to(&[0xff], address)
            .expect("malformed datagram");
        socket
            .send_to(&[0x16, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0], address)
            .expect("dtls-looking datagram");

        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(
            !peer.failed(),
            "a malformed datagram must not fail the peer"
        );
        peer.close().await;
    }
}
