//! Shared daemon state, request dispatch, and client-event fanout.
//!
//! One process owns the `Client` (and therefore the redb store and every
//! libp2p node). Attached frontends only ever see this request/event surface,
//! so a CLI, TUI, GUI and web shell can run side by side against one identity
//! without fighting over the store lock.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Instant;

use ovvc_audio::{
    AudioCallConfig, AudioCommand, AudioEvent, AudioEventEnvelope, AudioHandle, AudioStats,
    BackendKind, EngineConfig, HubMixer, ListenerFrame, ListenerOutcome, SendOutcome,
};
use ovvc_client::{Client, ClientError, ClientEvent, Invite, MAX_PAGE, NetworkOptions};
use ovvc_control::{
    ControlFrame, ControlKind, Priority, SessionId, VoiceChange, VoiceSnapshot, now_ms,
};
use ovvc_core::model::now_unix;
use ovvc_core::{
    AuthorId, ChannelId, ChannelKind, Diagnostic, ErrorClass, EventKind, FriendEntry, GuildId,
    GuildPolicy, RequestPolicy, SearchHit as CoreSearchHit, SocialGraph, SocialSettings,
    SyncCursor, has_mention_syntax, toggle_id,
};
use ovvc_crypto::StreamSealer;
use ovvc_crypto::{CryptoError, KeyTopology, MediaKeyring};
use ovvc_ipc::{
    AudioDeviceDto, ChannelTreeDto, ConnectionStateDto, DAEMON_CAPABILITIES, DaemonCapabilities,
    DaemonEvent, DaemonStatusDto, Endpoint, IpcError, NatProfileDto, NetworkOptionsDto,
    NotificationSettings, Op, PEER_BLOCKED, PeerSnapshot, PolicyView, Reply, VideoOptions,
    VideoSourceKind, VideoStatus, VoiceAudioStats,
};
use ovvc_media::call::CallId;
use ovvc_media::rtp::{FrameMeta, FrameSource};
use ovvc_media::{
    CallTopology, MediaKind, MediaLimits, MediaPacket, PeerQuality, ProfileSet, VideoReassembler,
    VoiceProfile, common_profiles,
};
use ovvc_rtc::nat_punch::punch_nonce;
use ovvc_rtc::udp_media::{
    DEFAULT_AUDIO_MTU, DEFAULT_VIDEO_MTU, OutgoingFrame, Punch, UdpMediaConfig, UdpMediaEvent,
    primary_ipv4, spawn as spawn_udp_media,
};
use ovvc_rtc::{
    RtcEvent, RtcManager, RtcSignal, RtcStats,
    video_e2ee::{VideoFrameMeta, VideoSource},
};

use crate::udp_call::{
    UdpCall, UdpFrameEvent, UdpPeer, audio_label, audio_ssrc, stream_label, stream_ssrc,
};
use ovvc_video::{FfmpegSettings, ScreenSettings};
use tokio::sync::{broadcast, mpsc, watch};

use crate::audio_devices::{self, AudioDevices};
use crate::capacity::{CapacitySampler, FailureCounter, SampleInput, TransportSample};
use crate::control_hub::{ControlHub, HubOutcome};
use crate::daemon_log::DaemonLog;
use crate::network_state::{self, SavedNetwork};
use crate::notifications::{NotificationFilter, notification_reason};
use crate::plugins::{CommandRequest, PluginRuntime, parse_slash};
use crate::settings;
use crate::video::{VideoEventEnvelope, VideoServiceConfig, VideoServiceEvent};

/// How many events a slow frontend may fall behind before it sees a lag
/// notification. Events are best-effort by design: a frontend that needs an
/// exact history reloads it from storage.
const EVENT_CAPACITY: usize = 512;

/// How many encoded video frames a frontend may fall behind before the oldest
/// is dropped. Video has its own broadcast so a 4 MiB frame cannot push chat,
/// control or voice events out of the shared ring or pin gigabytes of them.
const VIDEO_FRAME_RING_CAPACITY: usize = 8;

/// How many RTC events one call or the shared pump may buffer.
///
/// Signalling and stats are delivered in order, while RTP is dropped by the
/// manager when this fills. A capacity well above the audio jitter buffer
/// keeps a normal burst intact without letting a flooding peer grow memory.
const RTC_EVENT_CAPACITY: usize = 256;

/// How many encoded video units may wait for the daemon's video pump.
///
/// The capture thread blocks when this fills, which backpressures the encoder
/// instead of letting a slow network path grow memory. The screen source still
/// drops frames in its own two-frame capture queue.
const VIDEO_EVENT_CAPACITY: usize = 64;

/// How far ahead of an aligned local keyring a received `VoiceKey` epoch may
/// be.
///
/// Epochs advance by one per roster change, so a gap bigger than this is a
/// stale or hostile frame that would otherwise force a long rotation loop. A
/// keyring that has not yet aligned with the call may adopt the first
/// authenticated epoch it sees, however far ahead, so a joiner is not locked
/// out of a long-lived call.
const MAX_KEY_EPOCH_ADVANCE: u32 = 64;

/// How many remote-driven epoch advances an aligned keyring accepts between
/// two roster rotations.
///
/// One is not enough: every member rotates its own epoch when the roster
/// changes, so after a join or a hub move the peers can be several epochs
/// apart. A member that stopped at the first higher epoch it heard would stay
/// on a key the others had already rotated past, and every downlink would fail
/// to decrypt. The budget is small enough that a member sending increasing
/// epochs cannot spin the rotation indefinitely.
const MAX_EPOCH_ADVANCES_PER_ROTATION: u8 = 8;

/// How often the current epoch key is republished while a call is live.
///
/// The control plane is best effort: a `VoiceKey` that is never delivered, or
/// a publish the hub rate-limits, leaves the peer without a key until the
/// roster changes again. A periodic republish costs one small signed frame
/// every few seconds and recovers on its own.
const KEY_REPUBLISH_INTERVAL_MS: u64 = 3_000;

/// How long a join waits for the audio service's first report.
///
/// The service publishes its first stats sample immediately after opening the
/// backend, so this is only a bound on a device that hangs. A timeout is
/// reported to the joiner instead of leaving a silent call.
const START_AUDIO_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

/// Packets the jitter buffer collects before playout starts.
///
/// Three frames cover ordinary network jitter while keeping the added latency
/// to about three frame periods. Every audio path shares this value.
const DEFAULT_JITTER_DEPTH: usize = 3;

/// How long a daemon waits for an audio service thread to close its device.
const STOP_AUDIO_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(2);

/// How long a daemon that stopped being the media hub ranks behind its peers.
const HUB_COOLDOWN_MS: u64 = 30_000;

/// How long one call must wait between automatic resync announcements.
///
/// A late joiner exposes the roster divergence on every frame it sends, so a
/// burst would otherwise produce one re-announcement and key republish per
/// frame. Each announce consumes the local author's control rate tokens, and
/// the session checks membership before its limiter, so an unthrottled burst
/// can starve the heartbeat that keeps the local member in the call. One
/// repair per second converges just as fast and cannot be used to evict the
/// local member.
const VOICE_RESYNC_COOLDOWN_MS: u64 = 1_000;

#[derive(Debug, Default)]
struct GuildConnection {
    listen: Vec<String>,
    external: Vec<String>,
    peers: Vec<String>,
}

#[derive(Debug, Default)]
struct NetworkState {
    guilds: HashMap<GuildId, GuildConnection>,
}

impl NetworkState {
    fn entry(&mut self, guild_id: GuildId) -> &mut GuildConnection {
        self.guilds.entry(guild_id).or_default()
    }

    fn remove(&mut self, guild_id: GuildId) {
        self.guilds.remove(&guild_id);
    }

    fn add_listen(&mut self, guild_id: GuildId, address: String) {
        push_unique(&mut self.entry(guild_id).listen, address);
    }

    fn add_external(&mut self, guild_id: GuildId, address: String) {
        push_unique(&mut self.entry(guild_id).external, address);
    }

    fn remove_external(&mut self, guild_id: GuildId, address: &str) {
        if let Some(connection) = self.guilds.get_mut(&guild_id) {
            connection.external.retain(|existing| existing != address);
        }
    }

    fn add_peer(&mut self, guild_id: GuildId, peer: String) {
        push_unique(&mut self.entry(guild_id).peers, peer);
    }

    fn remove_peer(&mut self, guild_id: GuildId, peer: &str) {
        if let Some(connection) = self.guilds.get_mut(&guild_id) {
            connection.peers.retain(|existing| existing != peer);
        }
    }
}

fn push_unique(list: &mut Vec<String>, value: String) {
    if !list.iter().any(|existing| existing == &value) {
        list.push(value);
    }
}

/// Keep only the quality samples about the local sender.
fn local_quality_reports(local: AuthorId, reports: &[PeerQuality]) -> Vec<PeerQuality> {
    reports
        .iter()
        .filter(|report| report.sender == local)
        .copied()
        .collect()
}

/// The profiles a call may choose between: the roster's common set, capped by
/// the configured ceiling, and limited to the codecs this build encodes.
fn allowed_profiles(
    members: impl IntoIterator<Item = ProfileSet>,
    ceiling: VoiceProfile,
) -> ProfileSet {
    common_profiles(members)
        .intersection(ProfileSet::at_or_below(ceiling))
        .intersection(ProfileSet::OPUS)
}

/// Why a call whose roster leaves no encodable profile cannot start or
/// continue.
const NO_COMMON_PROFILE: &str = "no common voice profile: every call member \
    must advertise Opus Standard or Low (Codec 2 is not implemented)";

/// Reject an empty allowed set before it reaches an encoder.
///
/// The spec's anti-goal forbids a silent fallback that reports a profile the
/// call cannot encode. A join is refused and a call that loses its last
/// common profile has its audio stopped rather than left on the old encoder.
fn require_profiles(allowed: ProfileSet) -> Result<ProfileSet, &'static str> {
    if allowed == ProfileSet::NONE {
        Err(NO_COMMON_PROFILE)
    } else {
        Ok(allowed)
    }
}

/// One running audio service and the last counters it reported.
struct AudioCall {
    handle: AudioHandle,
    /// The service thread, joined on stop so a slow device close finishes
    /// instead of being abandoned mid-teardown.
    thread: Option<std::thread::JoinHandle<()>>,
    /// Distinguishes this service from a replacement on the same call key, so
    /// a late `Stopped` or `Error` from the old thread cannot retire the new
    /// one.
    generation: u64,
    last_stats: Option<VoiceAudioStats>,
    /// The newest receive-quality samples from this call's audio service.
    quality: Vec<PeerQuality>,
    /// When the daemon last broadcast a quality frame for this call.
    last_quality_sent_ms: u64,
    /// The profile the local encoder currently targets.
    profile: VoiceProfile,
    /// The profiles this call may choose between.
    allowed: ProfileSet,
}

/// One running video capture service and the source it is running.
struct VideoCall {
    handle: crate::video::VideoHandle,
    /// The capture thread, joined on stop.
    thread: Option<std::thread::JoinHandle<()>>,
    /// Matches the audio rule: a late event from a replaced service must not
    /// retire the service that replaced it.
    generation: u64,
    source: ovvc_ipc::VideoSourceKind,
}

/// The fragment ids and sequence number for one call's outgoing video.
#[derive(Debug, Default)]
struct VideoCounters {
    frame_id: u32,
    seq: u16,
}

/// One running WebRTC transport and the last peer snapshot sampled from it.
struct RtcCall {
    manager: RtcManager,
    /// Matches `AudioCall::generation`'s purpose: a late event from a closed
    /// manager must not act on the transport that replaced it.
    generation: u64,
    last_stats: RtcStats,
}

/// An RTC event tagged with the call that produced it, carried to the pump.
#[derive(Debug, Clone)]
pub struct RtcEventEnvelope {
    guild_id: GuildId,
    channel_id: ChannelId,
    generation: u64,
    event: RtcEvent,
}

/// Per-call media encryption state shared by the libp2p and WebRTC paths.
struct CallCrypto {
    /// The one keyring every transport for this call uses. The RTC manager
    /// holds a clone, so a rotation here is visible to its RTP path.
    keyring: Arc<RwLock<MediaKeyring>>,
    /// The call roster the current epoch key was published for.
    roster: BTreeSet<AuthorId>,
    /// The hub this keyring's pairwise keys were selected for. A change means
    /// a takeover: the old leaf-to-hub ciphers are useless and the epoch must
    /// advance so the leaves install the new hub's keys.
    hub: Option<AuthorId>,
    /// Peer public keys already installed, so a repeated `VoiceKey` frame does
    /// not rebuild a cipher and reset its send counter and replay window.
    installed: HashMap<AuthorId, (u32, Vec<u8>)>,
    /// The epoch and public key last accepted by the hub, with the time it was
    /// published. `None` means the publish failed or was lost before it could
    /// be confirmed, so the reconcile tick must publish again.
    published: Option<(u32, Vec<u8>, u64)>,
    /// Whether this keyring has ever converged with the call's epoch, either
    /// by installing a peer key or by adopting a peer's epoch. A fresh keyring
    /// may jump straight to the call's epoch once; after that the advance cap
    /// applies.
    aligned: bool,
    /// How many remote `VoiceKey` frames have forced an advance since the last
    /// local roster rotation. A small budget lets a member climb to the
    /// highest epoch the call has reached after a join or takeover without
    /// letting one peer spin the rotation forever.
    advances_since_rotation: u8,
    /// Frames this daemon dropped for a missing key, wrong epoch, replay or
    /// AEAD failure, plus frames it could not encrypt for a target.
    errors: u64,
}

/// The hub mixer and downlink sequence counters for one star call in which the
/// local author is the hub.
struct HubCallState {
    /// Decodes every leaf and the hub microphone, mixes per listener and owns
    /// the hub's local playback.
    mixer: HubMixer,
    /// The next sequence number to stamp on each listener's mixed stream. Each
    /// listener is a separate downlink, so a shared counter would look like a
    /// reordered stream.
    seq: HashMap<AuthorId, u16>,
    /// Listeners already refused for capacity, so the media tick logs once per
    /// author rather than fifty times a second.
    refused: HashSet<AuthorId>,
}

/// Whether this daemon has recently served as a star hub.
///
/// The election gives a peer a short cooldown after it stops serving so the
/// role does not immediately churn back to the same overloaded machine.
#[derive(Debug, Default)]
struct HubDuty {
    serving: bool,
    stopped_at_ms: Option<u64>,
}

/// Where a media frame came from, which decides the non-hub path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MediaDirection {
    /// The local capture service produced a packet for the network.
    Outgoing,
    /// A decrypted packet arrived over the libp2p transport.
    IncomingLibp2p,
    /// A decrypted RTP payload arrived over WebRTC.
    IncomingRtc,
}

/// What a received `VoiceKey` epoch should do to the local keyring.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EpochUpdate {
    /// The epoch is stale, too far ahead of an aligned keyring, or this roster
    /// term has already been advanced once.
    Ignore,
    /// Move straight to this epoch with a fresh local secret.
    Advance(u32),
}

/// The repair a divergent call view needs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum VoiceResync {
    /// Re-announce the local `VoiceJoin`. The sender is a member the local
    /// call is missing and the local author is already in the call, so the
    /// sender needs to learn about us.
    Announce,
    /// Ask the call to announce itself. The sender is sending call traffic
    /// but the local roster has not caught up, so the sender holds membership
    /// information we are missing.
    Request,
}

/// A detected divergence and whether the rate-limited repair may run now.
///
/// `allowed` is false when a repair for this call already ran inside the
/// cooldown. The frame is still a divergence, so it must be swallowed rather
/// than surfaced as a rejected control frame, but it needs no second announce.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct VoiceResyncDue {
    channel_id: ChannelId,
    action: VoiceResync,
    allowed: bool,
}

/// Decide how a received epoch relates to the local keyring.
///
/// A fresh keyring may adopt the first authenticated epoch it sees, however
/// far ahead it is, because a joiner starts at epoch one while the call may
/// have rotated hundreds of times. Once aligned, the advance cap applies and
/// at most [`MAX_EPOCH_ADVANCES_PER_ROTATION`] remote-driven advances are
/// accepted per roster rotation. The budget is what lets every member reach
/// the highest epoch after a join or takeover; without it a member that
/// stopped at an intermediate epoch would keep keys the others had rotated
/// past and every downlink would fail to decrypt.
fn plan_epoch_update(
    current: u32,
    observed: u32,
    aligned: bool,
    advances_since_rotation: u8,
) -> EpochUpdate {
    if observed <= current {
        return EpochUpdate::Ignore;
    }
    if !aligned {
        return EpochUpdate::Advance(observed);
    }
    if advances_since_rotation >= MAX_EPOCH_ADVANCES_PER_ROTATION
        || observed - current > MAX_KEY_EPOCH_ADVANCE
    {
        return EpochUpdate::Ignore;
    }
    EpochUpdate::Advance(observed)
}

/// Whether the current epoch key still needs publishing.
///
/// A missing record means the last publish was rejected or never confirmed. A
/// changed epoch or key always needs a publish. Otherwise the key is
/// republished after [`KEY_REPUBLISH_INTERVAL_MS`], which recovers from a
/// frame the network dropped.
fn key_publication_due(
    published: Option<(u32, Vec<u8>, u64)>,
    epoch: u32,
    encapsulation_key: &[u8],
    now: u64,
) -> bool {
    match published {
        None => true,
        Some((published_epoch, published_key, published_at)) => {
            published_epoch != epoch
                || published_key.as_slice() != encapsulation_key
                || now.saturating_sub(published_at) >= KEY_REPUBLISH_INTERVAL_MS
        }
    }
}

/// What a slash command resolved to.
///
/// The only action a plugin can request is the invoking user's reaction; there
/// is no message-body variant, so a resolved command can never post.
#[derive(Debug, Clone, PartialEq, Eq)]
enum CommandAction {
    /// Not a plugin command (or no plugin surface): post the body unchanged.
    Pass(String),
    /// Add this reaction as the invoking author through the reaction path.
    React(String),
}

pub struct Daemon {
    pub client: Arc<Client>,
    /// The layered configuration this process started with.
    pub config: Arc<ovvc_config::Config>,
    pub data_dir: PathBuf,
    /// The transport frontends attach to. Its `Display` form is the status
    /// line's socket/pipe label.
    pub endpoint: Endpoint,
    pub started_at: u64,
    pub events: broadcast::Sender<DaemonEvent>,
    /// Encoded video frames, separate from the control event ring because they
    /// are large and only a frontend with `CAP_VIDEO` consumes them.
    video_frames: broadcast::Sender<DaemonEvent>,
    /// Audio service events, consumed by the audio pump.
    audio_events: broadcast::Sender<AudioEventEnvelope>,
    /// Audio services keyed by the call they carry.
    audio: tokio::sync::Mutex<HashMap<(GuildId, ChannelId), AudioCall>>,
    /// Next audio service generation, so events can be matched to the thread
    /// that produced them.
    audio_generation: AtomicU64,
    /// The device names the daemon opens, chosen at runtime and persisted
    /// beside the store. This overrides the configuration file's device
    /// fields; the file itself is never rewritten.
    audio_devices: Mutex<AudioDevices>,
    /// The local input mode, sensitivity and capture-processing toggles,
    /// persisted beside the store and applied to every running call.
    voice_input: Mutex<ovvc_ipc::VoiceInputSettings>,
    /// WebRTC transports keyed by the call they carry. Empty unless
    /// `media.transport` is `"webrtc"`.
    rtc: tokio::sync::Mutex<HashMap<(GuildId, ChannelId), RtcCall>>,
    /// Next WebRTC generation, matching the audio service rule above.
    rtc_generation: AtomicU64,
    /// Video capture services keyed by the call they serve.
    video: tokio::sync::Mutex<HashMap<(GuildId, ChannelId), VideoCall>>,
    /// Camera and screen capture settings for the next capture. Seeded from
    /// the configuration and changed at runtime by [`Op::SetVideoOptions`].
    video_options: Mutex<VideoOptions>,
    /// What each running capture actually opened, for `Op::GetVideoStatus`.
    video_status: Mutex<HashMap<(GuildId, ChannelId), VideoStatus>>,
    /// Next video service generation, matching the audio rule.
    video_generation: AtomicU64,
    /// Serialises start and stop, so two concurrent IPC requests cannot each
    /// observe no service and then both insert one.
    video_control: tokio::sync::Mutex<()>,
    /// Video service events, drained by the video pump.
    video_events: mpsc::Sender<VideoEventEnvelope>,
    video_event_rx: tokio::sync::Mutex<Option<mpsc::Receiver<VideoEventEnvelope>>>,
    /// UDP media peers keyed by the call they serve.
    udp: tokio::sync::Mutex<HashMap<(GuildId, ChannelId), UdpCall>>,
    /// Completed UDP frames, drained by the UDP pump.
    udp_frames: mpsc::Sender<UdpFrameEvent>,
    udp_frame_rx: tokio::sync::Mutex<Option<mpsc::Receiver<UdpFrameEvent>>>,
    /// The configured STUN observers, resolved once so a call join does not
    /// repeat DNS per media peer.
    stun_observers: tokio::sync::OnceCell<Vec<std::net::SocketAddr>>,
    /// Incoming fragment reassembly per call.
    video_reassembly: Mutex<HashMap<(GuildId, ChannelId), VideoReassembler>>,
    /// Outgoing fragment ids and sequence numbers per call.
    video_counters: Mutex<HashMap<(GuildId, ChannelId), VideoCounters>>,
    /// Media keyrings keyed by the call they belong to. Voice media is always
    /// encrypted, so a call without an entry has no usable media path.
    crypto: tokio::sync::Mutex<HashMap<(GuildId, ChannelId), CallCrypto>>,
    /// Hub mixers for star calls this daemon is currently serving. Empty for a
    /// leaf, a mesh call or a direct pair.
    hub_mix: Mutex<HashMap<(GuildId, ChannelId), HubCallState>>,
    /// When this daemon last stopped serving as a star hub, for the election
    /// cooldown.
    hub_duty: Mutex<HubDuty>,
    /// The measured capacity advertised in the election. Replaced every
    /// control tick, never left as the constant placeholder.
    capacity: Mutex<CapacitySampler>,
    /// Media-path failures since start. The capacity sampler turns the delta
    /// between ticks into `Priority::recent_failures`, so a hub that keeps
    /// failing to decode or send loses its role.
    media_failures: FailureCounter,
    /// Synthetic tone the null backend should emit, supplied once at the
    /// process boundary. `None` is a silent null device.
    audio_test_tone_hz: Option<f32>,
    /// Raw libp2p media bytes, for the bandwidth sample on the transport that
    /// does not expose socket counters. WebRTC uses its own RTP counters.
    media_bytes_sent: AtomicU64,
    media_bytes_received: AtomicU64,
    /// RTC events from every call's manager, drained by the RTC pump.
    rtc_events: mpsc::Sender<RtcEventEnvelope>,
    /// Taken once by the RTC pump at startup.
    rtc_event_rx: tokio::sync::Mutex<Option<mpsc::Receiver<RtcEventEnvelope>>>,
    network: Mutex<NetworkState>,
    control: tokio::sync::Mutex<ControlHub>,
    /// Event ids already raised as notifications, bounded so a resync does not
    /// notify twice and memory stays flat.
    notifications: Mutex<NotificationFilter>,
    /// Notification preferences, shared with the desktop notifier so a mute
    /// applies to both the in-app alert and the popup.
    settings: Arc<Mutex<NotificationSettings>>,
    /// The locally configured plugin host. Inactive (and doing no work) unless
    /// `plugins.dirs` names a directory and the policy allows third-party code.
    plugins: PluginRuntime,
    /// The local friend graph, folded from signed friend events.
    social: Mutex<SocialGraph>,
    /// Local-only social preferences: privacy settings and the block list.
    social_store: Mutex<ovvc_config::SocialStore>,
    /// Which guilds were online when the daemon last stopped, so a restart
    /// rejoins the peer network instead of silently going offline.
    saved_network: Mutex<Vec<SavedNetwork>>,
    /// Guilds a frontend took offline in this session. Resume must not bring
    /// one of these back while it is still working through its list: the click
    /// wins over the saved intent, and the intent is kept for the next start.
    session_offline: Mutex<HashSet<GuildId>>,
    /// Filesystem root the firewall check reads. Production is `/`; a unit test
    /// swaps in a fixture directory so the check is deterministic without
    /// touching the host.
    firewall_root: PathBuf,
    /// Ports already reported as firewall-blocked, so a repair retry does not
    /// repeat the same warning every interval.
    firewall_warned: Mutex<HashSet<u16>>,
    /// Last automatic voice resync per call, so a burst of diverging frames
    /// produces one announcement rather than one per frame.
    voice_resync_at: Mutex<HashMap<(GuildId, ChannelId), u64>>,
    /// The bounded diagnostic log beside the store.
    log: DaemonLog,
    /// Whether the low-bandwidth transport/media profile is on. Start value
    /// comes from the configuration; [`Op::SetLowBandwidth`] may toggle it.
    low_bandwidth: AtomicBool,
    shutdown: watch::Sender<bool>,
}

/// Seed the runtime capture options from the layered configuration.
fn video_options_from_config(video: &ovvc_config::VideoConfig) -> VideoOptions {
    VideoOptions {
        camera_index: video.camera_index,
        camera_width: video.camera_width,
        camera_height: video.camera_height,
        camera_fps: video.camera_fps,
        hardware_accel: video.hardware_accel,
        bitrate_kbps: video.bitrate_kbps,
        screen_width: video.screen_width,
        screen_height: video.screen_height,
        screen_fps: video.screen_fps,
        screen_cursor: video.screen_cursor,
        screen_quality: video.screen_quality,
        screen_audio: video.screen_audio,
    }
}

/// Map the stored input mode to the engine's copy of it.
fn audio_input_mode(mode: ovvc_ipc::VoiceInputMode) -> ovvc_audio::InputMode {
    match mode {
        ovvc_ipc::VoiceInputMode::OpenMicrophone => ovvc_audio::InputMode::OpenMic,
        ovvc_ipc::VoiceInputMode::PushToTalk => ovvc_audio::InputMode::PushToTalk,
        ovvc_ipc::VoiceInputMode::VoiceActivity => ovvc_audio::InputMode::VoiceActivity,
    }
}

/// Whether a request policy accepts an incoming friend request.
///
/// `Nobody` ignores the request entirely, so it creates no relationship row.
/// `FriendsOfFriends` needs an accepted edge on both sides of one shared
/// friend; that is computed from signed edges only, never from a peer's claim.
fn friend_request_allowed(
    graph: &SocialGraph,
    settings: &SocialSettings,
    me: AuthorId,
    requester: AuthorId,
) -> bool {
    if graph.is_blocked(requester) {
        return false;
    }
    match settings.requests {
        RequestPolicy::Everyone => true,
        RequestPolicy::Nobody => false,
        RequestPolicy::FriendsOfFriends => graph.mutual_friend(me, requester),
    }
}

/// Fold one event into `graph`, dropping an inbound request the policy says to
/// ignore.
///
/// An ignored request creates no relationship row; the signed event remains in
/// the guild log and a later request that the policy accepts still works.
fn apply_social_event(
    graph: &mut SocialGraph,
    settings: &SocialSettings,
    me: AuthorId,
    event: &ovvc_core::SignedEvent,
) -> bool {
    if let EventKind::FriendRequested { peer } = &event.body.kind
        && event.body.author != me
        && *peer == me
        && !friend_request_allowed(graph, settings, me, event.body.author)
    {
        return false;
    }
    graph.apply(event, me)
}

/// Fold friend events from the known guilds into a fresh graph.
///
/// A full scan of every guild is bounded to [`SOCIAL_SCAN_PAGES`] pages of
/// [`SOCIAL_SCAN_PAGE`] events per guild, which is far beyond the number of
/// friend events a normal community records. A deployment with a larger log
/// still converges for every event that arrives live; older relationship rows
/// beyond the bound are simply not preloaded on startup. The client's store
/// also indexes per guild, so an absent or unreadable guild is skipped rather
/// than failing the daemon.
fn build_social_graph(client: &Client, store: &ovvc_config::SocialStore) -> SocialGraph {
    const SOCIAL_SCAN_PAGE: usize = 500;
    const SOCIAL_SCAN_PAGES: usize = 64;

    let me = client.author_id();
    let settings = store.settings().clone();
    let mut graph = SocialGraph::default();
    // Seed blocks first: a blocked row is never replaced by an event, even
    // while the historical log is being folded.
    for author in store.blocked() {
        graph.block(author);
    }
    let Ok(guilds) = client.list_guilds() else {
        return graph;
    };
    for guild in guilds {
        let mut cursor = SyncCursor::start();
        for _ in 0..SOCIAL_SCAN_PAGES {
            let Ok(page) = client.events_since(guild.id, Some(cursor), SOCIAL_SCAN_PAGE) else {
                break;
            };
            for event in &page.events {
                if let EventKind::FriendRequested { peer } = &event.body.kind
                    && event.body.author != me
                    && *peer == me
                    && !friend_request_allowed(&graph, &settings, me, event.body.author)
                {
                    continue;
                }
                graph.apply(event, me);
            }
            let Some(last) = page.events.last() else {
                break;
            };
            if !page.more {
                break;
            }
            match SyncCursor::after(last) {
                Ok(next) => cursor = next,
                Err(_) => break,
            }
        }
    }
    graph
}

/// Whether this host can capture the desktop monitor.
///
/// The FFmpeg worker needs a monitor source name from `pactl` or `wpctl`, and
/// it needs FFmpeg itself. Advertising the capability without both would offer
/// a toggle that cannot work.
fn screen_audio_supported() -> bool {
    // The handshake runs once per connection; probing the tools each time
    // would add two process spawns to every client attach.
    static SUPPORTED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *SUPPORTED.get_or_init(|| {
        #[cfg(target_os = "linux")]
        {
            let has_tool = |binary: &str, args: &[&str]| {
                std::process::Command::new(binary)
                    .args(args)
                    .output()
                    .map(|output| output.status.success())
                    .unwrap_or(false)
            };
            has_tool("ffmpeg", &["-version"])
                && (has_tool("pactl", &["--version"]) || has_tool("wpctl", &["--version"]))
        }
        #[cfg(not(target_os = "linux"))]
        {
            false
        }
    })
}

/// The first hardware VP9 encoder worth trying on this platform.
///
/// The wire carries VP9, so only a VP9-capable device encoder helps. NVENC has
/// no VP9 encoder; VAAPI and QSV do. A missing render node or an FFmpeg build
/// without the encoder falls back to software in [`AutoEncoder::select`].
fn hardware_vp9_encoder() -> Option<(String, Vec<String>)> {
    #[cfg(target_os = "linux")]
    {
        let node = "/dev/dri/renderD128";
        if std::path::Path::new(node).exists() {
            return Some((
                "vp9_vaapi".to_string(),
                vec![
                    "-vaapi_device".to_string(),
                    node.to_string(),
                    "-vf".to_string(),
                    "format=nv12,hwupload".to_string(),
                ],
            ));
        }
        None
    }
    #[cfg(windows)]
    {
        Some(("vp9_qsv".to_string(), Vec::new()))
    }
    #[cfg(not(any(target_os = "linux", windows)))]
    {
        None
    }
}

/// Build the capture thread's settings from the live options.
///
/// This is separate from [`Daemon::start_video`] so a unit test can prove the
/// mapping without opening a real capture device.
fn video_service_config(
    guild_id: GuildId,
    channel_id: ChannelId,
    source: VideoSourceKind,
    generation: u64,
    options: &VideoOptions,
) -> VideoServiceConfig {
    let screen = ScreenSettings {
        width: options.screen_width,
        height: options.screen_height,
        frame_rate_num: options.screen_fps,
        frame_rate_den: 1,
        cursor: options.screen_cursor,
        multiple: false,
    };
    let keyframe_interval = match source {
        // One second of frames: the worst recovery after a dropped frame
        // stays inside the latency budget without forcing a keyframe.
        VideoSourceKind::Screen => u64::from(screen.frame_rate_num.max(1)),
        VideoSourceKind::Camera => 60,
    };
    VideoServiceConfig {
        guild_id,
        channel_id,
        source,
        camera_index: options.camera_index as usize,
        camera: ovvc_video::CameraSettings {
            width: options.camera_width,
            height: options.camera_height,
            frame_rate: options.camera_fps,
        },
        screen,
        keyframe_interval,
        encoder: {
            let mut encoder = FfmpegSettings {
                crf: u32::from(options.screen_quality),
                bitrate_kbps: options.bitrate_kbps,
                keyframe_interval,
                ..FfmpegSettings::default()
            };
            if options.hardware_accel
                && let Some((codec, extra_args)) = hardware_vp9_encoder()
            {
                encoder.codec = codec;
                encoder.extra_args = extra_args;
            }
            encoder
        },
        generation,
    }
}

/// Whether a running capture of `source` needs restarting for `new`.
///
/// A camera keeps its own native size and rate, so only its index and the
/// shared encoder quality matter. A screen capture uses every screen field.
fn video_options_affect_source(
    source: VideoSourceKind,
    old: &VideoOptions,
    new: &VideoOptions,
) -> bool {
    match source {
        VideoSourceKind::Camera => {
            old.camera_index != new.camera_index
                || old.camera_width != new.camera_width
                || old.camera_height != new.camera_height
                || old.camera_fps != new.camera_fps
                || old.hardware_accel != new.hardware_accel
                || old.bitrate_kbps != new.bitrate_kbps
                || old.screen_quality != new.screen_quality
        }
        VideoSourceKind::Screen => {
            old.screen_width != new.screen_width
                || old.screen_height != new.screen_height
                || old.screen_fps != new.screen_fps
                || old.screen_cursor != new.screen_cursor
                || old.hardware_accel != new.hardware_accel
                || old.bitrate_kbps != new.bitrate_kbps
                || old.screen_quality != new.screen_quality
                || old.screen_audio != new.screen_audio
        }
    }
}

impl Daemon {
    pub fn new(
        client: Arc<Client>,
        config: Arc<ovvc_config::Config>,
        data_dir: PathBuf,
        endpoint: Endpoint,
        shutdown: watch::Sender<bool>,
        audio_test_tone_hz: Option<f32>,
    ) -> Self {
        let (events, _) = broadcast::channel(EVENT_CAPACITY);
        let (video_frames, _) = broadcast::channel(VIDEO_FRAME_RING_CAPACITY);
        let (audio_events, _) = broadcast::channel(EVENT_CAPACITY);
        let (rtc_events, rtc_event_rx) = mpsc::channel(RTC_EVENT_CAPACITY);
        let (video_events, video_event_rx) = mpsc::channel(VIDEO_EVENT_CAPACITY);
        let (udp_frames, udp_frame_rx) = mpsc::channel(VIDEO_EVENT_CAPACITY);
        let low_bandwidth_enabled = config.low_bandwidth.enabled;
        let media_limits = if low_bandwidth_enabled {
            MediaLimits::low_bandwidth()
        } else {
            MediaLimits::default()
        };
        client.set_low_bandwidth(config.low_bandwidth_transport());
        let control = ControlHub::with_media_policy_and_limits(
            client.identity().clone(),
            config.effective_media_policy(),
            media_limits,
        );
        let settings = Arc::new(Mutex::new(settings::load(&data_dir)));
        let saved_network = Mutex::new(network_state::load(&data_dir));
        let audio_devices = Mutex::new(audio_devices::load(&data_dir));
        let voice_input = Mutex::new(crate::voice_input::load(&data_dir));
        let video_options = Mutex::new(
            crate::video_options::load(&data_dir)
                .unwrap_or_else(|| video_options_from_config(&config.video)),
        );
        let log = DaemonLog::new(&data_dir, env!("CARGO_PKG_VERSION"), std::process::id());
        let (plugins, plugin_messages) = PluginRuntime::load(&config.plugins);
        let social_store = ovvc_config::SocialStore::load_from(data_dir.join("social.json"));
        // Ruling: the bounded startup scan is accepted. `build_social_graph`
        // reads at most 32 x 500 events per guild and only folds the two small
        // friend event kinds; it must be ready before the first inbound DM can
        // be gated, and moving it behind the first `ListFriends` would let a
        // frontend that never asks (TUI/CLI) miss a friend's DM while the
        // setting is off. A later lazy pass can keep this same bound and merge
        // with `is_newer`; until then the cost is bounded and measured at
        // daemon start, not per frame.
        let social = build_social_graph(&client, &social_store);
        let allowed = social_store.settings().allow_non_friend_dms;
        let friends: Vec<_> = social
            .entries()
            .into_iter()
            .filter(|entry| entry.state == ovvc_core::FriendState::Friends)
            .map(|entry| entry.author)
            .collect();
        let blocked = social_store.blocked();
        client.set_direct_policy(allowed, &friends, &blocked);
        let daemon = Self {
            client,
            config,
            data_dir,
            endpoint,
            started_at: now_unix(),
            events,
            video_frames,
            audio_events,
            audio: tokio::sync::Mutex::new(HashMap::new()),
            audio_generation: AtomicU64::new(0),
            audio_devices,
            voice_input,
            rtc: tokio::sync::Mutex::new(HashMap::new()),
            rtc_generation: AtomicU64::new(0),
            video: tokio::sync::Mutex::new(HashMap::new()),
            video_options,
            video_status: Mutex::new(HashMap::new()),
            video_generation: AtomicU64::new(0),
            video_control: tokio::sync::Mutex::new(()),
            video_events,
            video_event_rx: tokio::sync::Mutex::new(Some(video_event_rx)),
            udp: tokio::sync::Mutex::new(HashMap::new()),
            udp_frames,
            udp_frame_rx: tokio::sync::Mutex::new(Some(udp_frame_rx)),
            stun_observers: tokio::sync::OnceCell::new(),
            video_reassembly: Mutex::new(HashMap::new()),
            video_counters: Mutex::new(HashMap::new()),
            crypto: tokio::sync::Mutex::new(HashMap::new()),
            hub_mix: Mutex::new(HashMap::new()),
            hub_duty: Mutex::new(HubDuty::default()),
            capacity: Mutex::new(CapacitySampler::new()),
            media_failures: FailureCounter::default(),
            audio_test_tone_hz,
            media_bytes_sent: AtomicU64::new(0),
            media_bytes_received: AtomicU64::new(0),
            rtc_events,
            rtc_event_rx: tokio::sync::Mutex::new(Some(rtc_event_rx)),
            network: Mutex::new(NetworkState::default()),
            control: tokio::sync::Mutex::new(control),
            notifications: Mutex::new(NotificationFilter::new()),
            settings,
            plugins,
            social: Mutex::new(social),
            social_store: Mutex::new(social_store),
            saved_network,
            session_offline: Mutex::new(HashSet::new()),
            firewall_root: PathBuf::from("/"),
            firewall_warned: Mutex::new(HashSet::new()),
            voice_resync_at: Mutex::new(HashMap::new()),
            log,
            low_bandwidth: AtomicBool::new(low_bandwidth_enabled),
            shutdown,
        };
        // Plugin refusals and start failures are logged with their distinct
        // error and never stop the daemon.
        for message in plugin_messages {
            daemon.log_only(ErrorClass::Operational, None, "plugin", message);
        }
        daemon
    }

    /// The shared settings handle, for the desktop notifier.
    pub fn settings_handle(&self) -> Arc<Mutex<NotificationSettings>> {
        Arc::clone(&self.settings)
    }

    pub fn notification_settings(&self) -> NotificationSettings {
        self.settings
            .lock()
            .expect("settings mutex poisoned")
            .clone()
    }

    /// The local privacy settings.
    fn social_settings(&self) -> SocialSettings {
        self.social_store
            .lock()
            .expect("social store mutex poisoned")
            .settings()
            .clone()
    }

    /// Every non-empty relationship row, sorted by author.
    fn friend_entries(&self) -> Vec<FriendEntry> {
        self.social
            .lock()
            .expect("social graph mutex poisoned")
            .entries()
    }

    /// Fold one signed friend event into the live graph, honouring the local
    /// request policy. Returns whether the local view changed.
    fn apply_social_event(&self, event: &ovvc_core::SignedEvent) -> bool {
        let me = self.client.author_id();
        let settings = self.social_settings();
        let changed = {
            let mut graph = self.social.lock().expect("social graph mutex poisoned");
            apply_social_event(&mut graph, &settings, me, event)
        };
        if changed {
            self.refresh_direct_policy();
        }
        changed
    }

    /// Push the current settings, friends and blocks into the client's inbound
    /// DM gate. Turning non-friend DMs on also resumes the announcements that
    /// were stored while they were hidden.
    fn refresh_direct_policy(&self) {
        let (allowed, blocked) = {
            let store = self
                .social_store
                .lock()
                .expect("social store mutex poisoned");
            (store.settings().allow_non_friend_dms, store.blocked())
        };
        let friends: Vec<_> = self
            .friend_entries()
            .into_iter()
            .filter(|entry| entry.state == ovvc_core::FriendState::Friends)
            .map(|entry| entry.author)
            .collect();
        self.client.set_direct_policy(allowed, &friends, &blocked);
        if allowed {
            let client = std::sync::Arc::clone(&self.client);
            tokio::spawn(async move {
                let _ = client.resume_direct_messages().await;
            });
        }
    }

    /// Tell frontends the friend list changed, if it did.
    fn emit_friends_if_changed(&self, changed: bool) {
        if changed {
            self.emit(DaemonEvent::FriendsChanged {
                friends: self.friend_entries(),
            });
        }
    }

    /// The local friend graph as a sorted list.
    pub fn friends(&self) -> Vec<FriendEntry> {
        self.social
            .lock()
            .expect("social graph mutex poisoned")
            .entries()
    }

    /// Replace the persisted privacy settings.
    fn set_social_settings(&self, settings: SocialSettings) -> Result<(), IpcError> {
        self.social_store
            .lock()
            .expect("social store mutex poisoned")
            .set_settings(settings)
            .map_err(|error| IpcError::internal(format!("save social settings: {error}")))?;
        self.refresh_direct_policy();
        Ok(())
    }

    /// Apply a local block change to the store and the live graph, then tell
    /// frontends the list moved.
    fn set_peer_blocked(&self, peer: AuthorId, blocked: bool) -> Result<(), IpcError> {
        {
            let mut store = self
                .social_store
                .lock()
                .expect("social store mutex poisoned");
            if blocked {
                store.block(peer)
            } else {
                store.unblock(peer)
            }
            .map_err(|error| IpcError::internal(format!("save social block: {error}")))?;
        }
        {
            let mut graph = self.social.lock().expect("social graph mutex poisoned");
            if blocked {
                graph.block(peer);
            } else {
                graph.unblock(peer);
            }
        }
        self.refresh_direct_policy();
        self.emit(DaemonEvent::FriendsChanged {
            friends: self.friends(),
        });
        Ok(())
    }

    /// Enforce the friendship and block rules for starting or opening a direct
    /// message with `peer`.
    ///
    /// `context` is the shared guild an open names. The guild founder is
    /// allowed even when the friendship rules would otherwise refuse, which is
    /// the one trusted introduction a community already has. A direct call
    /// passes `None`: it lives inside a conversation that was already allowed,
    /// so only the local block can refuse it.
    fn dm_privacy_check(&self, _context: Option<GuildId>, peer: AuthorId) -> Result<(), IpcError> {
        if peer == self.client.author_id() {
            return Ok(());
        }
        let blocked = self
            .social_store
            .lock()
            .expect("social store mutex poisoned")
            .is_blocked(peer);
        if blocked {
            return Err(IpcError::invalid(format!(
                "{PEER_BLOCKED}: this person is blocked"
            )));
        }
        // `allow_non_friend_dms` is inbound consent. An outbound message to a
        // member of a shared commune is never refused here; the client gate
        // decides whether an incoming unsolicited DM is shown.
        Ok(())
    }

    /// Apply one preference change to the daemon's copy and persist it.
    ///
    /// The read, the change and the write happen under the same lock, so two
    /// frontends changing different fields cannot clobber one another with a
    /// stale whole-struct copy. If the write fails the in-memory copy is left
    /// untouched, so the daemon never reports a setting it has not saved.
    fn update_notification_settings(
        &self,
        change: impl FnOnce(&mut NotificationSettings),
    ) -> Result<(), IpcError> {
        let mut current = self.settings.lock().expect("settings mutex poisoned");
        let mut next = current.clone();
        change(&mut next);
        settings::save(&self.data_dir, &next)
            .map_err(|error| IpcError::internal(format!("save notification settings: {error}")))?;
        *current = next;
        Ok(())
    }

    pub fn emit(&self, event: DaemonEvent) {
        let _ = self.events.send(event);
    }

    /// The daemon's diagnostic log path, for status and a bug report.
    pub fn log_path(&self) -> String {
        self.log.path().display().to_string()
    }

    /// Classify, log and broadcast one condition.
    ///
    /// The class is passed by the emission site, which is the only place that
    /// knows whether a transport failure is expected or an invariant broke.
    /// Every diagnostic carries the log path, and a bug also carries a stable
    /// report hint so a frontend never has to guess.
    pub fn report(
        &self,
        class: ErrorClass,
        guild_id: Option<GuildId>,
        context: &str,
        message: impl Into<String>,
    ) {
        let diagnostic = Diagnostic::new(class, message)
            .with_guild(guild_id)
            .with_context(context);
        self.report_diagnostic(diagnostic);
    }

    /// Log and broadcast a diagnostic that the caller already built.
    pub fn report_diagnostic(&self, mut diagnostic: Diagnostic) {
        if diagnostic.log_path.is_none() {
            diagnostic.log_path = Some(self.log_path());
        }
        if diagnostic.class.is_bug() && diagnostic.report_hint.is_none() {
            diagnostic.report_hint =
                Some("unexpected internal failure; report it with this log file".to_string());
        }
        self.log.write(&diagnostic);
        self.emit(DaemonEvent::Diagnostic(diagnostic));
    }

    /// Write a diagnostic to the log without broadcasting it.
    ///
    /// Used for retry loops and connection lifecycle noise: an operator can
    /// still see the reason, but a frontend is not woken every thirty seconds
    /// for a condition it already knows about.
    pub fn log_only(
        &self,
        class: ErrorClass,
        guild_id: Option<GuildId>,
        context: &str,
        message: impl Into<String>,
    ) {
        let diagnostic = Diagnostic::new(class, message)
            .with_guild(guild_id)
            .with_context(context)
            .with_log_path(self.log_path());
        self.log.write(&diagnostic);
    }

    pub fn request_shutdown(&self) {
        let _ = self.shutdown.send(true);
    }

    /// Warn once when an active host firewall would block the inbound listen
    /// port a node was started with.
    ///
    /// This never blocks startup and never changes a rule. It reads the files
    /// a non-root user can read and reports `Blocked` or `Unknown` with the
    /// exact command a person can run. A port already warned in this process
    /// is skipped, so the repair tick cannot repeat the line.
    fn warn_if_firewall_blocks(&self, guild_id: Option<GuildId>, listen: &[String]) {
        for port in ovvc_net::firewall::concrete_tcp_ports(listen) {
            let report = ovvc_net::firewall::check_in(&self.firewall_root, port);
            if !report.verdict.needs_warning() {
                continue;
            }
            let first = self
                .firewall_warned
                .lock()
                .expect("firewall warning mutex poisoned")
                .insert(port);
            if !first {
                continue;
            }
            let mut message = format!(
                "host firewall may block inbound TCP {port}: {}",
                report.summary_line()
            );
            if let ovvc_net::firewall::Verdict::Unknown(reason) = &report.verdict {
                message.push_str(&format!(" ({reason})"));
            }
            let commands = report.commands_line();
            if !commands.is_empty() {
                message.push_str(&format!("; allow it with: {commands}"));
            }
            self.report(ErrorClass::Operational, guild_id, "firewall", message);
        }
    }

    // --- peer-network intent ----------------------------------------------

    /// Remember that this guild should be online, and with which addresses.
    ///
    /// Called only after the client accepted the request, so a refused listen
    /// address is never written into the next start. The lock is held across
    /// the write: two frontends connecting at once must not overwrite each
    /// other with a stale whole-file snapshot, the same rule the settings file
    /// follows.
    fn remember_online(&self, intent: SavedNetwork) {
        let mut saved = self
            .saved_network
            .lock()
            .expect("network intent mutex poisoned");
        saved.retain(|existing| existing.guild_id != intent.guild_id);
        saved.push(intent);
        persist_network_intent(&self.data_dir, &saved);
    }

    /// Drop a guild's record, for a guild the person left.
    ///
    /// [ go offline ] is deliberately not recorded: it stops the node for this
    /// session, but the intent that the guild belongs online stays, so the next
    /// start rejoins it. Otherwise a frontend that disconnects on exit (the CLI
    /// chat does) would quietly strand the machine.
    fn forget_guild(&self, guild_id: GuildId) {
        let hex = guild_id.to_hex();
        let mut saved = self
            .saved_network
            .lock()
            .expect("network intent mutex poisoned");
        saved.retain(|existing| existing.guild_id != hex);
        persist_network_intent(&self.data_dir, &saved);
    }

    /// Take a guild offline for the rest of this session, without forgetting
    /// that it belongs online next time.
    fn mark_session_offline(&self, guild_id: GuildId) {
        self.session_offline
            .lock()
            .expect("session offline mutex poisoned")
            .insert(guild_id);
    }

    /// A frontend asked for the guild again, so resume may connect it.
    fn mark_session_online(&self, guild_id: GuildId) {
        self.session_offline
            .lock()
            .expect("session offline mutex poisoned")
            .remove(&guild_id);
    }

    fn is_session_offline(&self, guild_id: GuildId) -> bool {
        self.session_offline
            .lock()
            .expect("session offline mutex poisoned")
            .contains(&guild_id)
    }

    /// Rejoin the guilds this daemon was online in before it last stopped.
    ///
    /// `online_by_default` is set by an interactive frontend that spawned the
    /// daemon (the GUI or TUI). It means "I opened the app, bring my guilds
    /// up", so guilds with no saved intent are connected on an ephemeral port.
    /// A daemon started by a one-shot CLI command leaves guilds it has never
    /// seen online alone, because `ovvc history` should not open a socket.
    pub async fn resume_network(&self, online_by_default: bool) {
        let guilds = match self.client.list_guilds() {
            Ok(guilds) => guilds,
            Err(error) => {
                eprintln!("ovvc-daemon: could not list guilds to resume the network: {error}");
                return;
            }
        };

        // Prune, merge and persist under one lock. Holding it across the write
        // stops a concurrent connect from being overwritten by this task's
        // older snapshot.
        let targets: Vec<SavedNetwork> = {
            let mut saved = self
                .saved_network
                .lock()
                .expect("network intent mutex poisoned");
            let before = (
                saved.len(),
                saved
                    .iter()
                    .map(|entry| entry.guild_id.clone())
                    .collect::<Vec<_>>(),
            );
            // A guild that was left, or whose store was reset, must not keep a
            // record that makes every future start try to rejoin it.
            saved.retain(|entry| {
                entry
                    .guild_id()
                    .is_some_and(|guild_id| guilds.iter().any(|guild| guild.id == guild_id))
            });
            if online_by_default {
                let options = online_network_options(&self.config);
                for guild in &guilds {
                    if !saved
                        .iter()
                        .any(|entry| entry.guild_id == guild.id.to_hex())
                    {
                        saved.push(SavedNetwork::new(guild.id, true, &options));
                    }
                }
            }
            let after = (
                saved.len(),
                saved
                    .iter()
                    .map(|entry| entry.guild_id.clone())
                    .collect::<Vec<_>>(),
            );
            if before != after {
                persist_network_intent(&self.data_dir, &saved);
            }
            saved.iter().filter(|entry| entry.online).cloned().collect()
        };
        let had_targets = !targets.is_empty();

        for intent in targets {
            let Some(guild_id) = intent.guild_id() else {
                continue;
            };
            // A frontend can attach and take the guild offline while this
            // task is still working through the list. The click wins.
            if self.is_session_offline(guild_id) {
                continue;
            }
            let still_online = self
                .saved_network
                .lock()
                .expect("network intent mutex poisoned")
                .iter()
                .any(|entry| entry.guild_id == intent.guild_id && entry.online);
            if !still_online {
                continue;
            }
            let options = match network_options(intent.options()) {
                Ok(options) => options,
                Err(error) => {
                    self.report(
                        ErrorClass::User,
                        Some(guild_id),
                        "resume network",
                        format!("could not rejoin commune {}: {error}", guild_id.short()),
                    );
                    continue;
                }
            };
            let listen = intent.listen.clone();
            match self.client.connect(guild_id, options).await {
                Ok(()) => {
                    // The connect itself takes time. A frontend may have sent
                    // [ go offline ] or left the guild while it was starting;
                    // in that case undo the node rather than leave it running.
                    let cancelled = self.is_session_offline(guild_id);
                    if cancelled {
                        self.client.disconnect(guild_id);
                        self.network
                            .lock()
                            .expect("network state mutex poisoned")
                            .remove(guild_id);
                        continue;
                    }
                    self.warn_if_firewall_blocks(Some(guild_id), &listen);
                    self.network
                        .lock()
                        .expect("network state mutex poisoned")
                        .entry(guild_id);
                }
                Err(error) => {
                    // A frontend may not be attached yet, and the event
                    // broadcast has no replay, so a failed resume would
                    // otherwise leave no trace at all. The repair pass retries
                    // it; this line is what tells an operator why.
                    self.report(
                        ErrorClass::Operational,
                        Some(guild_id),
                        "resume network",
                        format!(
                            "could not rejoin the peer network for commune {}: {error}",
                            guild_id.short()
                        ),
                    );
                }
            }
        }

        // A DM is not in the saved intent list, so its node would otherwise
        // stay down after a restart even though the announcement is in the
        // store. Only do this when this daemon is doing network work anyway;
        // a one-shot `ovvc history` with everything offline must not open a
        // socket.
        if (online_by_default || had_targets)
            && let Err(error) = self.client.resume_direct_messages().await
        {
            self.log_only(
                ErrorClass::Operational,
                None,
                "direct messages",
                format!("could not resume direct messages: {error}"),
            );
        }
    }

    /// Bring back any guild that is meant to be online but whose node is gone.
    ///
    /// A start can fail because a saved port was busy, and a node loop can
    /// exit on its own. Without this the guild stays offline until the daemon
    /// is restarted or a person clicks, so the ticker retries every
    /// `NETWORK_REPAIR_INTERVAL`. A guild a frontend took offline in this
    /// session is left alone, and a connect that finishes after such a click
    /// is undone, so the retry can never resurrect it.
    pub async fn repair_network(&self) {
        let targets: Vec<SavedNetwork> = self
            .saved_network
            .lock()
            .expect("network intent mutex poisoned")
            .iter()
            .filter(|entry| entry.online)
            .cloned()
            .collect();
        for intent in targets {
            let Some(guild_id) = intent.guild_id() else {
                continue;
            };
            if self.is_session_offline(guild_id) || self.client.is_connected(guild_id) {
                continue;
            }
            let options = match network_options(intent.options()) {
                Ok(options) => options,
                Err(error) => {
                    self.log_only(
                        ErrorClass::User,
                        Some(guild_id),
                        "resume network",
                        format!("could not retry guild {}: {error}", guild_id.short()),
                    );
                    continue;
                }
            };
            let listen = intent.listen.clone();
            match self.client.connect(guild_id, options).await {
                Ok(()) => {
                    if self.is_session_offline(guild_id) {
                        self.client.disconnect(guild_id);
                        self.network
                            .lock()
                            .expect("network state mutex poisoned")
                            .remove(guild_id);
                    } else {
                        self.warn_if_firewall_blocks(Some(guild_id), &listen);
                        self.network
                            .lock()
                            .expect("network state mutex poisoned")
                            .entry(guild_id);
                    }
                }
                Err(error) => self.log_only(
                    ErrorClass::Operational,
                    Some(guild_id),
                    "resume network",
                    format!(
                        "could not bring guild {} back online: {error}",
                        guild_id.short()
                    ),
                ),
            }
        }
    }

    pub fn subscribe(&self) -> broadcast::Receiver<DaemonEvent> {
        self.events.subscribe()
    }

    /// Subscribe to encoded video frames, which have their own ring.
    pub fn subscribe_video(&self) -> broadcast::Receiver<DaemonEvent> {
        self.video_frames.subscribe()
    }

    // --- call audio ------------------------------------------------------

    /// Subscribe to the audio services' media, speaking and stats events.
    pub fn subscribe_audio(&self) -> broadcast::Receiver<AudioEventEnvelope> {
        self.audio_events.subscribe()
    }
}

/// The codec, jitter and pipeline settings every audio path for a call shares.
///
/// The mesh engine, the RTC manager and the star hub mixer are all built from
/// these values, so a hub's per-listener encoders match the leaves' decoders.
/// An unknown profile is an error rather than a silent bitrate fallback; the
/// configuration layer validates the name too, so this only fires for a config
/// assembled in code.
/// The network options the daemon uses when it brings a guild online.
///
/// A configured listen address is used as written, so an invite can name a
/// stable endpoint. With no configured address the node binds an ephemeral
/// wildcard port, which is what a desktop wants by default.
fn online_network_options(config: &ovvc_config::Config) -> NetworkOptionsDto {
    let network = &config.daemon.network;
    NetworkOptionsDto {
        listen: if network.listen.is_empty() {
            vec!["/ip4/0.0.0.0/tcp/0".to_string()]
        } else {
            network.listen.clone()
        },
        relay: network.relay.clone(),
        upnp: network.upnp,
        natpmp: network.natpmp,
        stun_servers: network.stun_servers.clone(),
        ..NetworkOptionsDto::default()
    }
}

/// Map the measured NAT into the frontend-facing strings.
fn nat_profile_dto(profile: ovvc_net::NatProfile) -> NatProfileDto {
    use ovvc_net::{AllocationFunction, MappingBehavior};
    NatProfileDto {
        mapping: match profile.mapping {
            MappingBehavior::EndpointIndependent => "endpoint-independent",
            MappingBehavior::AddressDependent => "address-dependent",
            MappingBehavior::AddressAndPortDependent => "address-and-port-dependent",
            MappingBehavior::Unknown => "unknown",
        }
        .to_string(),
        allocation: match profile.allocation {
            AllocationFunction::Fixed => "fixed",
            AllocationFunction::Incremental { .. } => "incremental",
            AllocationFunction::Parity { .. } => "parity",
            AllocationFunction::Random => "random",
            AllocationFunction::Unknown => "unknown",
        }
        .to_string(),
        observations: profile.observations,
    }
}

fn engine_config(
    config: &ovvc_config::Config,
    allowed: ProfileSet,
    profile_name: &str,
) -> Result<EngineConfig, String> {
    let settings = &config.audio;
    let profile = ovvc_media::VoiceProfile::from_name(profile_name)
        .ok_or_else(|| format!("unknown voice profile {profile_name:?}"))?;
    let pipelines = match &settings.pipeline {
        Some(path) => ovvc_audio::pipeline_config::load(path).map_err(|error| {
            format!(
                "could not load the audio pipeline from {}: {error}",
                path.display()
            )
        })?,
        None => ovvc_audio::default_pipelines(),
    };
    Ok(EngineConfig {
        sample_rate: settings.sample_rate,
        frame_ms: settings.frame_ms,
        channels: 1,
        profile_ceiling: profile,
        allowed_profiles: allowed,
        jitter_depth: DEFAULT_JITTER_DEPTH,
        capture_pipeline: pipelines.capture,
        playback_pipeline: pipelines.playback,
        capture_device: settings.capture_device.clone(),
        playback_device: settings.playback_device.clone(),
    })
}

/// Map one backend device into the picker shape the wire protocol carries.
fn audio_device_dto(device: ovvc_audio::AudioDevice) -> AudioDeviceDto {
    let (input, output) = match device.direction {
        ovvc_audio::DeviceDirection::Input => (true, false),
        ovvc_audio::DeviceDirection::Output => (false, true),
        ovvc_audio::DeviceDirection::Both => (true, true),
    };
    AudioDeviceDto {
        name: device.name,
        description: device.description,
        input,
        output,
    }
}

impl Daemon {
    /// Start every per-call resource in the one order the daemon uses.
    ///
    /// Creates and publishes the media key, starts the audio service with the
    /// join gates already applied, then reconciles the WebRTC transport. Any
    /// failure rolls back what this call started and returns the reason, so a
    /// join never leaves a half-open call behind. A new per-call resource
    /// belongs in this pair, not at each call site.
    async fn start_call(
        &self,
        guild_id: GuildId,
        channel_id: ChannelId,
        muted: bool,
        deafened: bool,
        push_to_talk: bool,
    ) -> Result<(), String> {
        // A call whose key this daemon could not publish would encrypt for
        // peers that never receive the key, so refuse rather than start
        // silent audio.
        match self.refresh_call_keys(guild_id, channel_id, true).await {
            Ok(true) => {}
            Ok(false) => {
                self.stop_call(guild_id, channel_id).await;
                return Err("the call has no published media key".to_string());
            }
            Err(error) => {
                self.stop_call(guild_id, channel_id).await;
                return Err(error);
            }
        }
        if let Err(error) = self
            .start_audio(guild_id, channel_id, muted, deafened, push_to_talk)
            .await
        {
            self.stop_call(guild_id, channel_id).await;
            return Err(error);
        }
        // The roster join already carries these flags, but the audio engine
        // starts with them off. Apply them to the new service (or an existing
        // one, since start_audio is idempotent) so a member who was muted,
        // deafened or on push-to-talk before this call does not transmit or
        // play until they change it.
        self.set_audio_state(guild_id, channel_id, muted, deafened, push_to_talk)
            .await;
        self.reconcile_rtc(guild_id, channel_id).await;
        Ok(())
    }

    /// Close every transport and drop the keys for one call.
    async fn stop_call(&self, guild_id: GuildId, channel_id: ChannelId) {
        self.stop_video(guild_id, channel_id).await;
        self.stop_audio(guild_id, channel_id).await;
        self.stop_rtc(guild_id, channel_id).await;
        self.stop_udp_call(guild_id, channel_id).await;
        self.drop_call_crypto(guild_id, channel_id).await;
    }

    /// Close every call in a guild, for leaving and disconnect.
    async fn stop_guild_calls(&self, guild_id: GuildId) {
        self.stop_video_guild(guild_id).await;
        self.stop_audio_guild(guild_id).await;
        self.stop_rtc_guild(guild_id).await;
        self.drop_guild_crypto(guild_id).await;
    }

    /// Close every call, for daemon shutdown.
    pub async fn stop_all_calls(&self) {
        self.stop_all_video().await;
        self.stop_all_audio().await;
        self.stop_all_rtc().await;
        self.clear_all_crypto().await;
    }

    /// Start the audio service for a call, idempotently.
    ///
    /// The service thread builds its own backend, which is required for the
    /// `!Send` PipeWire backend. This function stores the command handle and
    /// waits for the service's first stats sample, so a backend that cannot
    /// open is reported to the joiner in the `VoiceJoin` reply rather than
    /// only on the event stream. The central pump still turns the service's
    /// events into network traffic and frontend events.
    pub async fn start_audio(
        &self,
        guild_id: GuildId,
        channel_id: ChannelId,
        muted: bool,
        deafened: bool,
        push_to_talk: bool,
    ) -> Result<(), String> {
        let key = (guild_id, channel_id);
        let allowed = match require_profiles(self.call_allowed_profiles(guild_id, channel_id).await)
        {
            Ok(allowed) => allowed,
            Err(message) => {
                self.report(ErrorClass::User, Some(guild_id), "voice profile", message);
                return Err(message.to_string());
            }
        };
        // Hold the audio map lock across the check, the service spawn and the
        // insert. `spawn` is synchronous, so no await happens while the lock
        // is held, and two concurrent `VoiceJoin` requests cannot both spawn a
        // service for the same call and then drop one of the two handles.
        let mut audio = self.audio.lock().await;
        if audio.contains_key(&key) {
            return Ok(());
        }

        let mut engine = match engine_config(&self.config, allowed, self.effective_audio_profile())
        {
            Ok(engine) => engine,
            Err(message) => {
                self.report(
                    ErrorClass::User,
                    Some(guild_id),
                    "audio pipeline",
                    message.clone(),
                );
                return Err(message);
            }
        };
        // A device chosen in a picker outranks the configuration file for this
        // process. The file is the fallback and is never rewritten here.
        {
            let devices = self
                .audio_devices
                .lock()
                .expect("audio devices mutex poisoned");
            engine.capture_device = devices.capture.clone();
            engine.playback_device = devices.playback.clone();
        }

        let settings = &self.config.audio;
        let backend = BackendKind::parse(&settings.backend).unwrap_or_default();
        let starting_profile = allowed.preferred().unwrap_or(engine.profile_ceiling);
        // An explicit backend this build cannot open must fail here rather
        // than start a service that immediately exits.
        if let Err(error) = ovvc_audio::validate_backend(backend) {
            let message = format!("could not start call audio: {error}");
            self.report(
                ErrorClass::User,
                Some(guild_id),
                "audio backend",
                message.clone(),
            );
            return Err(message);
        }
        let generation = self.audio_generation.fetch_add(1, Ordering::Relaxed) + 1;
        let input = self
            .voice_input
            .lock()
            .expect("voice input mutex poisoned")
            .clone();
        let config = AudioCallConfig {
            guild_id,
            channel_id,
            call_id: CallId::for_channel(channel_id),
            local_author: self.client.author_id(),
            engine,
            backend,
            test_tone_hz: self
                .audio_test_tone_hz
                .filter(|hz| hz.is_finite() && *hz > 0.0),
            muted,
            deafened,
            push_to_talk,
            output_volume: f32::from(self.config.audio.output_volume_percent) / 100.0,
            input_mode: audio_input_mode(input.mode),
            input_sensitivity: input.sensitivity_percent,
            noise_gate: input.noise_gate,
            agc: input.agc,
            echo_cancellation: input.echo_cancellation,
            priority_speaker: input.priority_speaker,
            events: self.audio_events.clone(),
            generation,
        };
        // Subscribe before spawning so the first sample cannot be missed.
        let mut events = self.audio_events.subscribe();
        let (handle, thread) = match ovvc_audio::spawn(config) {
            Ok(pair) => pair,
            Err(error) => {
                let message = format!("could not start call audio: {error}");
                self.report(
                    ErrorClass::Operational,
                    Some(guild_id),
                    "audio service",
                    message.clone(),
                );
                return Err(message);
            }
        };
        audio.insert(
            key,
            AudioCall {
                handle,
                thread: Some(thread),
                generation,
                last_stats: None,
                quality: Vec::new(),
                last_quality_sent_ms: 0,
                profile: starting_profile,
                allowed,
            },
        );
        // Release the map before waiting on the service's first report, which
        // is an await and must not hold the lock.
        drop(audio);
        // A screen share can start before the voice service if the user joins
        // in that order; attach the monitor now that there is a handle.
        let screen_sharing = self
            .video
            .lock()
            .await
            .get(&(guild_id, channel_id))
            .is_some_and(|call| call.source == VideoSourceKind::Screen);
        if screen_sharing && self.video_options().screen_audio {
            self.set_screen_audio(guild_id, channel_id, true).await;
        }

        // The service publishes its first stats sample immediately after the
        // backend opens. A sample means the call has media; an error or a
        // timeout means it does not, and the caller must not be told the join
        // succeeded silently.
        let deadline = tokio::time::Instant::now() + START_AUDIO_TIMEOUT;
        loop {
            match tokio::time::timeout_at(deadline, events.recv()).await {
                Ok(Ok(envelope))
                    if envelope.guild_id == guild_id
                        && envelope.channel_id == channel_id
                        && envelope.generation == generation =>
                {
                    match envelope.event {
                        AudioEvent::Stats(_) => return Ok(()),
                        AudioEvent::Error(message) => return Err(message),
                        AudioEvent::Stopped => {
                            return Err("the audio service stopped before it reported a backend"
                                .to_string());
                        }
                        _ => {}
                    }
                }
                Ok(Ok(_)) | Ok(Err(broadcast::error::RecvError::Lagged(_))) => continue,
                Ok(Err(broadcast::error::RecvError::Closed)) => {
                    return Err("the audio event channel closed".to_string());
                }
                Err(_) => {
                    return Err(format!(
                        "the audio service did not report within {}s",
                        START_AUDIO_TIMEOUT.as_secs()
                    ));
                }
            }
        }
    }

    /// Stop the audio service for a call, if one is running.
    ///
    /// The service is sent `Stop` and its thread is joined with a bounded
    /// wait, so a device that takes a moment to close finishes instead of
    /// being abandoned, while a hung device cannot stall shutdown forever.
    pub async fn stop_audio(&self, guild_id: GuildId, channel_id: ChannelId) {
        let call = self.audio.lock().await.remove(&(guild_id, channel_id));
        let Some(call) = call else {
            return;
        };
        let _ = call.handle.send(AudioCommand::Stop);
        drop(call.handle);
        let Some(thread) = call.thread else {
            return;
        };
        let joined = tokio::time::timeout(
            STOP_AUDIO_TIMEOUT,
            tokio::task::spawn_blocking(move || thread.join()),
        )
        .await;
        match joined {
            Ok(Ok(Ok(()))) => {}
            Ok(Ok(Err(_))) => self.report(
                ErrorClass::Operational,
                Some(guild_id),
                "audio service",
                "the audio service thread panicked while closing",
            ),
            Ok(Err(error)) => self.report(
                ErrorClass::Operational,
                Some(guild_id),
                "audio service",
                format!("could not join the audio service thread: {error}"),
            ),
            Err(_) => self.report(
                ErrorClass::Operational,
                Some(guild_id),
                "audio service",
                format!(
                    "the audio service did not close its device within {}s",
                    STOP_AUDIO_TIMEOUT.as_secs()
                ),
            ),
        }
    }

    /// Start camera or screen capture for a call, replacing any existing
    /// service on the same call.
    pub async fn start_video(
        &self,
        guild_id: GuildId,
        channel_id: ChannelId,
        source: VideoSourceKind,
    ) -> Result<(), String> {
        let _control = self.video_control.lock().await;
        let local = self.client.author_id();
        let Some(call) = self.call_snapshot(guild_id, channel_id).await else {
            return Err("not in a voice call".to_string());
        };
        if !call.members.iter().any(|member| member.author == local) {
            return Err("not in a voice call".to_string());
        }
        if source == VideoSourceKind::Camera && !cfg!(all(target_os = "linux", feature = "v4l2")) {
            return Err(
                "this daemon build has no camera backend; rebuild with --features v4l2".to_string(),
            );
        }
        self.stop_video_locked(guild_id, channel_id).await;
        let generation = self.video_generation.fetch_add(1, Ordering::SeqCst) + 1;
        let options = self.video_options();
        let config = video_service_config(guild_id, channel_id, source, generation, &options);
        let (handle, thread) = crate::video::spawn(config, self.video_events.clone())?;
        self.video.lock().await.insert(
            (guild_id, channel_id),
            VideoCall {
                handle,
                thread: Some(thread),
                generation,
                source,
            },
        );
        if source == VideoSourceKind::Screen && options.screen_audio {
            self.set_screen_audio(guild_id, channel_id, true).await;
        }
        // The roster flag is published when the source has actually opened
        // (`Started`), not when the thread is spawned. A camera that is busy or
        // a portal the user cancels must not leave the call claiming video.
        Ok(())
    }

    /// The capture settings currently in force.
    fn video_options(&self) -> VideoOptions {
        self.video_options
            .lock()
            .expect("video options mutex poisoned")
            .clone()
    }

    /// Apply new capture settings and restart any live capture they affect.
    ///
    /// Validation happens before the slot changes, so a refused write leaves
    /// the old settings and every running capture untouched. A capture that
    /// fails to restart is logged and left stopped: the roster flag is cleared
    /// by the stop path, so the call never claims video it is no longer sending.
    pub async fn set_video_options(&self, options: VideoOptions) -> Result<VideoOptions, String> {
        options.validate()?;
        let previous = {
            let mut slot = self
                .video_options
                .lock()
                .expect("video options mutex poisoned");
            if *slot == options {
                return Ok(options);
            }
            crate::video_options::save(&self.data_dir, &options)
                .map_err(|error| format!("save video options: {error}"))?;
            let previous = slot.clone();
            *slot = options.clone();
            previous
        };
        let running: Vec<(GuildId, ChannelId, VideoSourceKind)> = self
            .video
            .lock()
            .await
            .iter()
            .map(|((guild_id, channel_id), call)| (*guild_id, *channel_id, call.source))
            .collect();
        for (guild_id, channel_id, source) in running {
            if !video_options_affect_source(source, &previous, &options) {
                continue;
            }
            if let Err(error) = self.start_video(guild_id, channel_id, source).await {
                self.report(
                    ErrorClass::Operational,
                    Some(guild_id),
                    "video options",
                    format!("could not restart the capture with the new settings: {error}"),
                );
            }
        }
        Ok(options)
    }

    /// Stop the video capture for a call, if one is running.
    pub async fn stop_video(&self, guild_id: GuildId, channel_id: ChannelId) {
        let _control = self.video_control.lock().await;
        self.stop_video_locked(guild_id, channel_id).await;
    }

    /// The stop body, under the start/stop lock held by the caller.
    async fn stop_video_locked(&self, guild_id: GuildId, channel_id: ChannelId) {
        // A call can end without this daemon ever capturing, but its receive
        // reassembler may still hold partial frames from a peer.
        if let Ok(mut frames) = self.video_reassembly.lock() {
            frames.remove(&(guild_id, channel_id));
        }
        if let Ok(mut counters) = self.video_counters.lock() {
            counters.remove(&(guild_id, channel_id));
        }
        if let Ok(mut status) = self.video_status.lock() {
            status.remove(&(guild_id, channel_id));
        }
        let call = self.video.lock().await.remove(&(guild_id, channel_id));
        let Some(call) = call else {
            return;
        };
        call.handle.stop();
        let source = call.source;
        if source == VideoSourceKind::Screen {
            self.set_screen_audio(guild_id, channel_id, false).await;
        }
        if let Some(thread) = call.thread {
            let _ = tokio::time::timeout(
                std::time::Duration::from_secs(2),
                tokio::task::spawn_blocking(move || thread.join()),
            )
            .await;
        }
        self.publish_video_flag(guild_id, channel_id, source, false)
            .await;
    }

    /// Stop every video capture in a guild, including receive-only calls that
    /// never started a local service.
    pub async fn stop_video_guild(&self, guild_id: GuildId) {
        let mut keys: HashSet<(GuildId, ChannelId)> = self
            .video
            .lock()
            .await
            .keys()
            .filter(|(guild, _)| *guild == guild_id)
            .copied()
            .collect();
        if let Ok(frames) = self.video_reassembly.lock() {
            keys.extend(
                frames
                    .keys()
                    .filter(|(guild, _)| *guild == guild_id)
                    .copied(),
            );
        }
        if let Ok(counters) = self.video_counters.lock() {
            keys.extend(
                counters
                    .keys()
                    .filter(|(guild, _)| *guild == guild_id)
                    .copied(),
            );
        }
        for (guild_id, channel_id) in keys {
            self.stop_video(guild_id, channel_id).await;
        }
    }

    /// Stop every video capture and forget every receive buffer, for shutdown.
    pub async fn stop_all_video(&self) {
        let mut keys: HashSet<(GuildId, ChannelId)> =
            self.video.lock().await.keys().copied().collect();
        if let Ok(frames) = self.video_reassembly.lock() {
            keys.extend(frames.keys().copied());
        }
        if let Ok(counters) = self.video_counters.lock() {
            keys.extend(counters.keys().copied());
        }
        for (guild_id, channel_id) in keys {
            self.stop_video(guild_id, channel_id).await;
        }
    }

    /// Hand the video event receiver to the pump. Called once at startup.
    pub async fn take_video_events(&self) -> Option<mpsc::Receiver<VideoEventEnvelope>> {
        self.video_event_rx.lock().await.take()
    }

    /// Apply one service event. A late event from a replaced service is
    /// ignored by generation, the same rule the audio and RTC pumps use.
    pub async fn handle_video_event(&self, envelope: VideoEventEnvelope) {
        let key = (envelope.guild_id, envelope.channel_id);
        let (generation, source) = {
            let video = self.video.lock().await;
            let Some(call) = video.get(&key) else {
                return;
            };
            (call.generation, call.source)
        };
        if generation != envelope.generation {
            return;
        }
        match envelope.event {
            VideoServiceEvent::Started {
                width,
                height,
                frame_rate_num,
                frame_rate_den,
                backend,
                encoder,
            } => {
                self.log_only(
                    ErrorClass::Operational,
                    Some(envelope.guild_id),
                    "video capture",
                    format!(
                        "{source:?} started at {width}x{height} {frame_rate_num}/{frame_rate_den} using {encoder} on {backend}"
                    ),
                );
                if let Ok(mut status) = self.video_status.lock() {
                    status.insert(
                        (envelope.guild_id, envelope.channel_id),
                        VideoStatus {
                            encoder: encoder.clone(),
                            width,
                            height,
                            frame_rate_num,
                            frame_rate_den,
                        },
                    );
                }
                self.publish_video_flag(envelope.guild_id, envelope.channel_id, source, true)
                    .await;
            }
            VideoServiceEvent::Unit {
                timestamp_ms,
                width,
                height,
                keyframe,
                payload,
            } => {
                self.broadcast_local_video(
                    envelope.guild_id,
                    envelope.channel_id,
                    source,
                    timestamp_ms,
                    width,
                    height,
                    keyframe,
                    payload,
                )
                .await;
            }
            VideoServiceEvent::Stats { latency_ms } => {
                // Keep audio in step with the encoder: a video frame reaches
                // the picture only after this much encoding and queueing, so
                // playing audio immediately would run it ahead.
                self.set_audio_playback_delay(envelope.guild_id, envelope.channel_id, latency_ms)
                    .await;
            }
            VideoServiceEvent::Error(error) => {
                self.report(
                    ErrorClass::Operational,
                    Some(envelope.guild_id),
                    "video capture",
                    format!("{source:?} stopped: {error}"),
                );
                // Only remove the service this event belongs to. A replacement
                // may have been inserted while the error was in flight.
                let removed = {
                    let mut video = self.video.lock().await;
                    if video
                        .get(&key)
                        .is_some_and(|call| call.generation == envelope.generation)
                    {
                        video.remove(&key);
                        true
                    } else {
                        false
                    }
                };
                if removed {
                    self.publish_video_flag(envelope.guild_id, envelope.channel_id, source, false)
                        .await;
                    self.set_audio_playback_delay(envelope.guild_id, envelope.channel_id, 0)
                        .await;
                }
            }
            VideoServiceEvent::Stopped => {
                let removed = {
                    let mut video = self.video.lock().await;
                    if video
                        .get(&key)
                        .is_some_and(|call| call.generation == envelope.generation)
                    {
                        video.remove(&key);
                        true
                    } else {
                        false
                    }
                };
                if removed {
                    self.publish_video_flag(envelope.guild_id, envelope.channel_id, source, false)
                        .await;
                    self.set_audio_playback_delay(envelope.guild_id, envelope.channel_id, 0)
                        .await;
                }
            }
        }
    }

    /// Apply the video encoder's latency to the call's audio playback.
    ///
    /// A video frame reaches the picture only after encoding and queueing, so
    /// the decoded audio must be held back by the same amount to stay in step.
    /// Zero restores immediate playback when no local camera or share runs.
    async fn set_audio_playback_delay(
        &self,
        guild_id: GuildId,
        channel_id: ChannelId,
        millis: u64,
    ) {
        let audio = self.audio.lock().await;
        if let Some(call) = audio.get(&(guild_id, channel_id)) {
            let _ = call.handle.send(AudioCommand::SetPlaybackDelay { millis });
        }
    }

    /// Fragment one local access unit, show it locally and send it to the
    /// call's media neighbours.
    #[allow(clippy::too_many_arguments)]
    async fn broadcast_local_video(
        &self,
        guild_id: GuildId,
        channel_id: ChannelId,
        source: VideoSourceKind,
        timestamp_ms: u64,
        width: u32,
        height: u32,
        keyframe: bool,
        payload: Vec<u8>,
    ) {
        let Some(call) = self.call_snapshot(guild_id, channel_id).await else {
            return;
        };
        let local = self.client.author_id();
        if self.udp_enabled() {
            self.send_udp_video(
                guild_id,
                channel_id,
                &call,
                local,
                source,
                timestamp_ms,
                width,
                height,
                keyframe,
                &payload,
            )
            .await;
            self.emit_video_frame(
                guild_id,
                channel_id,
                local,
                source,
                timestamp_ms,
                width,
                height,
                keyframe,
                payload,
            );
            return;
        }
        if self.rtc_enabled() {
            // The WebRTC path carries video as whole sealed access units with
            // their metadata; the libp2p fragment path below is the fallback.
            self.send_rtc_video(
                guild_id,
                channel_id,
                &call,
                local,
                source,
                timestamp_ms,
                width,
                height,
                keyframe,
                &payload,
            )
            .await;
            self.emit_video_frame(
                guild_id,
                channel_id,
                local,
                source,
                timestamp_ms,
                width,
                height,
                keyframe,
                payload,
            );
            return;
        }
        let kind = match source {
            VideoSourceKind::Camera => MediaKind::Video,
            VideoSourceKind::Screen => MediaKind::Screen,
        };
        let (Ok(width16), Ok(height16)) = (u16::try_from(width), u16::try_from(height)) else {
            self.report(
                ErrorClass::Operational,
                Some(guild_id),
                "video capture",
                format!("frame dimensions {width}x{height} do not fit the wire header"),
            );
            return;
        };
        let (frame_id, mut seq) = {
            let mut counters = match self.video_counters.lock() {
                Ok(counters) => counters,
                Err(poisoned) => poisoned.into_inner(),
            };
            let counter = counters.entry((guild_id, channel_id)).or_default();
            let frame_id = counter.frame_id;
            counter.frame_id = counter.frame_id.wrapping_add(1);
            (frame_id, counter.seq)
        };
        let fragments = match ovvc_media::fragment_video(
            kind,
            CallId::for_channel(channel_id),
            local,
            local,
            frame_id,
            timestamp_ms,
            width16,
            height16,
            keyframe,
            &payload,
            &mut seq,
        ) {
            Ok(fragments) => fragments,
            Err(error) => {
                self.report(
                    ErrorClass::Operational,
                    Some(guild_id),
                    "video capture",
                    format!("could not fragment a frame: {error}"),
                );
                return;
            }
        };
        if let Ok(mut counters) = self.video_counters.lock()
            && let Some(counter) = counters.get_mut(&(guild_id, channel_id))
        {
            counter.seq = seq;
        }
        self.emit_video_frame(
            guild_id,
            channel_id,
            local,
            source,
            timestamp_ms,
            width,
            height,
            keyframe,
            payload,
        );
        for fragment in fragments {
            self.route_video_fragment(
                guild_id,
                channel_id,
                fragment,
                MediaDirection::Outgoing,
                &call,
            )
            .await;
        }
    }

    /// Reassemble incoming fragments for local display and forward fragments
    /// when this daemon is the star hub.
    async fn route_video_fragment(
        &self,
        guild_id: GuildId,
        channel_id: ChannelId,
        packet: MediaPacket,
        direction: MediaDirection,
        call: &VoiceSnapshot,
    ) {
        let local = self.client.author_id();
        let author = packet.author;
        if matches!(
            direction,
            MediaDirection::IncomingLibp2p | MediaDirection::IncomingRtc
        ) && let Some(unit) = self.push_video_fragment(guild_id, channel_id, &packet)
        {
            let source = if unit.kind == MediaKind::Screen {
                VideoSourceKind::Screen
            } else {
                VideoSourceKind::Camera
            };
            self.emit_video_frame(
                guild_id,
                channel_id,
                unit.author,
                source,
                unit.timestamp_ms,
                unit.width,
                unit.height,
                unit.keyframe,
                unit.payload,
            );
        }
        match direction {
            MediaDirection::Outgoing => {
                self.forward_media(guild_id, channel_id, packet, call, None)
                    .await;
            }
            MediaDirection::IncomingLibp2p | MediaDirection::IncomingRtc
                if local_is_hub(call, local) =>
            {
                // The transport authenticates the sender of a sealed packet, so
                // the hub must send a forwarded fragment as itself. The
                // fragment header keeps the original author for display.
                let mut forwarded = packet;
                forwarded.author = local;
                self.forward_media(guild_id, channel_id, forwarded, call, Some(author))
                    .await;
            }
            _ => {}
        }
    }

    fn push_video_fragment(
        &self,
        guild_id: GuildId,
        channel_id: ChannelId,
        packet: &MediaPacket,
    ) -> Option<ovvc_media::VideoUnit> {
        let mut frames = match self.video_reassembly.lock() {
            Ok(frames) => frames,
            Err(poisoned) => poisoned.into_inner(),
        };
        let reassembler = frames.entry((guild_id, channel_id)).or_default();
        match reassembler.push(packet, Instant::now()) {
            Ok(unit) => unit,
            Err(_) => {
                // A malformed fragment is a media-path failure, not a reason to
                // raise a per-packet frontend event.
                self.media_failures.record();
                None
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn emit_video_frame(
        &self,
        guild_id: GuildId,
        channel_id: ChannelId,
        author: AuthorId,
        source: VideoSourceKind,
        timestamp_ms: u64,
        width: u32,
        height: u32,
        keyframe: bool,
        payload: Vec<u8>,
    ) {
        let _ = self.video_frames.send(DaemonEvent::VideoFrame {
            guild_id,
            channel_id,
            author,
            source,
            timestamp_ms,
            width,
            height,
            keyframe,
            payload,
        });
    }

    /// Publish the local member's video/screen flag after a capture starts or
    /// stops, so the roster and every frontend agree with the service.
    async fn publish_video_flag(
        &self,
        guild_id: GuildId,
        channel_id: ChannelId,
        source: VideoSourceKind,
        enabled: bool,
    ) {
        let local = self.client.author_id();
        let members = self.members(guild_id);
        let outcome = {
            let mut hub = self.control.lock().await;
            let snapshot = hub.voice_snapshot(guild_id, channel_id, &members, now_ms());
            let Some(call) = voice_call(&snapshot, channel_id) else {
                return;
            };
            let Some(member) = call.members.iter().find(|member| member.author == local) else {
                return;
            };
            let mut state = member.state;
            match source {
                VideoSourceKind::Camera => state.video = enabled,
                VideoSourceKind::Screen => state.screen_share = enabled,
            }
            match hub.set_voice_state(guild_id, channel_id, &members, state, now_ms()) {
                Ok(outcome) => outcome,
                Err(_) => return,
            }
        };
        self.broadcast_outcome(outcome).await;
    }

    /// Stop every call running in a guild, for disconnect and leaving.
    pub async fn stop_audio_guild(&self, guild_id: GuildId) {
        let keys = self.audio_keys(guild_id).await;
        for (guild_id, channel_id) in keys {
            self.stop_audio(guild_id, channel_id).await;
        }
    }

    /// Stop every audio service, for daemon shutdown.
    pub async fn stop_all_audio(&self) {
        let keys: Vec<(GuildId, ChannelId)> = self.audio.lock().await.keys().copied().collect();
        for (guild_id, channel_id) in keys {
            self.stop_audio(guild_id, channel_id).await;
        }
    }

    async fn audio_keys(&self, guild_id: GuildId) -> Vec<(GuildId, ChannelId)> {
        self.audio
            .lock()
            .await
            .keys()
            .filter(|(call_guild, _)| *call_guild == guild_id)
            .copied()
            .collect()
    }

    // --- per-call media keys ---------------------------------------------

    /// The keyring for one call, if media keys have been set up.
    async fn call_keyring(
        &self,
        guild_id: GuildId,
        channel_id: ChannelId,
    ) -> Option<Arc<RwLock<MediaKeyring>>> {
        self.crypto
            .lock()
            .await
            .get(&(guild_id, channel_id))
            .map(|call| Arc::clone(&call.keyring))
    }

    /// Ensure the call has a keyring and rotate it when the roster changed or
    /// `force_rotate` is set. Returns the shared keyring and whether a new
    /// epoch key must be published.
    ///
    /// A fresh keyring starts at epoch one; a join request forces one rotation
    /// so the first epoch published is tied to the roster the join produced.
    /// A poisoned keyring lock or a refused rotation is an error: media must
    /// not start on a key set this daemon cannot read or advance.
    async fn sync_call_crypto(
        &self,
        guild_id: GuildId,
        channel_id: ChannelId,
        roster: &[AuthorId],
        hub: Option<AuthorId>,
        announced_epoch: u32,
        force_rotate: bool,
    ) -> Result<(Arc<RwLock<MediaKeyring>>, bool), String> {
        let roster: BTreeSet<AuthorId> = roster.iter().copied().collect();
        let key = (guild_id, channel_id);
        let mut crypto = self.crypto.lock().await;
        let Some(entry) = crypto.get_mut(&key) else {
            let mut keyring =
                MediaKeyring::generate(self.client.author_id(), CallId::for_channel(channel_id));
            if force_rotate {
                // Start above the epoch the call already announced, not at a
                // fixed two: a rejoin into a mature call would otherwise
                // publish a key every peer ignores as stale.
                let next = announced_epoch.saturating_add(1).max(2);
                keyring
                    .adopt_hub(hub, next)
                    .map_err(|error| format!("could not rotate the call key: {error}"))?;
            }
            let keyring = Arc::new(RwLock::new(keyring));
            crypto.insert(
                key,
                CallCrypto {
                    keyring: Arc::clone(&keyring),
                    roster,
                    hub,
                    installed: HashMap::new(),
                    published: None,
                    aligned: false,
                    advances_since_rotation: 0,
                    errors: 0,
                },
            );
            return Ok((keyring, true));
        };
        // A changed hub is a takeover: the pairwise key set changes from the
        // old hub's leaves to the new hub's leaves, so every old cipher must
        // go and the epoch must advance past anything the call has announced.
        // Without the floor a new hub whose local epoch lagged would publish a
        // key the leaves ignore as stale.
        let hub_changed = entry.hub != hub;
        let changed = force_rotate || entry.roster != roster || hub_changed;
        if changed {
            // A rotation clears every peer cipher; peers republish their keys
            // for the new epoch when they see ours. The new epoch is a fresh
            // roster term, so one remote advance is allowed again.
            let mut keys = entry
                .keyring
                .write()
                .map_err(|_| "the call keyring lock is poisoned".to_string())?;
            if hub_changed || force_rotate {
                let next = keys.epoch().max(announced_epoch).saturating_add(1).max(1);
                keys.adopt_hub(hub, next)
                    .map_err(|error| format!("could not rotate the call key: {error}"))?;
            } else {
                let next = keys.epoch().saturating_add(1).max(1);
                keys.adopt_hub(hub, next)
                    .map_err(|error| format!("could not rotate the call key: {error}"))?;
            }
            drop(keys);
            entry.roster = roster;
            entry.hub = hub;
            entry.installed.clear();
            entry.published = None;
            entry.advances_since_rotation = 0;
            // A new roster term is a new transcript; errors counted against
            // the key set that just retired must not follow the call.
            entry.errors = 0;
        }
        Ok((Arc::clone(&entry.keyring), changed))
    }

    /// Publish the local media public key for the call's current epoch.
    ///
    /// Returns whether the hub accepted the frame. The acceptance is recorded
    /// on the call so a rejected publish is retried on the next reconcile
    /// tick; the periodic republish also recovers a frame the network lost
    /// after the hub accepted it.
    async fn publish_call_key(
        &self,
        guild_id: GuildId,
        channel_id: ChannelId,
        members: &[AuthorId],
        keyring: Arc<RwLock<MediaKeyring>>,
    ) -> bool {
        let published = match keyring.read() {
            Ok(keys) => Some((keys.epoch(), keys.encapsulation_key().to_vec())),
            Err(_) => None,
        };
        let Some((epoch, encapsulation_key)) = published else {
            return false;
        };
        let outcome = {
            let mut hub = self.control.lock().await;
            hub.publish_voice_key(
                guild_id,
                channel_id,
                members,
                epoch,
                encapsulation_key.clone(),
                now_ms(),
            )
        };
        match outcome {
            Ok(outcome) => {
                self.broadcast_outcome(outcome).await;
                if let Some(entry) = self.crypto.lock().await.get_mut(&(guild_id, channel_id)) {
                    let still_current = match entry.keyring.read() {
                        Ok(keys) => {
                            keys.epoch() == epoch
                                && keys.encapsulation_key() == encapsulation_key.as_slice()
                        }
                        Err(_) => false,
                    };
                    if still_current {
                        entry.published = Some((epoch, encapsulation_key, now_ms()));
                    }
                }
                true
            }
            Err(error) => {
                if let Some(entry) = self.crypto.lock().await.get_mut(&(guild_id, channel_id)) {
                    entry.published = None;
                }
                self.report(
                    ErrorClass::Operational,
                    Some(guild_id),
                    "media key",
                    format!("could not publish the media key: {error}"),
                );
                false
            }
        }
    }

    /// Align the call's keyring with the voice roster and publish a new epoch
    /// key when it changed, when the last publish was not confirmed, or when
    /// the periodic republish is due.
    ///
    /// A local join forces a rotation; a remote join or leave rotates because
    /// the roster changed. A call the local author is not in has no keyring at
    /// all, so a stale key cannot keep a dead transport usable.
    ///
    /// Returns whether the local key for the current epoch is published. A
    /// call with no keyring, or a publish the hub did not accept, is `Ok(false)`
    /// so a join can refuse to start silent audio. A keyring that cannot be
    /// read or rotated is an `Err`.
    async fn refresh_call_keys(
        &self,
        guild_id: GuildId,
        channel_id: ChannelId,
        force_rotate: bool,
    ) -> Result<bool, String> {
        let members = self.members(guild_id);
        let snapshot = {
            let mut hub = self.control.lock().await;
            hub.voice_snapshot(guild_id, channel_id, &members, now_ms())
        };
        let local_author = self.client.author_id();
        let Some(call) = voice_call(&snapshot, channel_id) else {
            self.drop_call_crypto(guild_id, channel_id).await;
            return Ok(false);
        };
        if !call
            .members
            .iter()
            .any(|member| member.author == local_author)
        {
            self.drop_call_crypto(guild_id, channel_id).await;
            return Ok(false);
        }
        let roster: Vec<AuthorId> = call.members.iter().map(|member| member.author).collect();
        let (keyring, changed) = self
            .sync_call_crypto(
                guild_id,
                channel_id,
                &roster,
                call.hub,
                call.key_epoch,
                force_rotate,
            )
            .await?;
        let republish = {
            let crypto = self.crypto.lock().await;
            match crypto.get(&(guild_id, channel_id)) {
                Some(entry) => match entry.keyring.read() {
                    Ok(keys) => key_publication_due(
                        entry.published.clone(),
                        keys.epoch(),
                        keys.encapsulation_key(),
                        now_ms(),
                    ),
                    Err(_) => {
                        return Err("the call keyring lock is poisoned".to_string());
                    }
                },
                None => false,
            }
        };
        if changed || republish {
            Ok(self
                .publish_call_key(guild_id, channel_id, &members, keyring)
                .await)
        } else {
            Ok(true)
        }
    }

    /// Install a peer's authenticated media key and converge on its epoch.
    ///
    /// An older epoch is ignored. A newer epoch advances the local keyring and
    /// republishes the local key, so the two sides meet on one epoch rather
    /// than one silently keeping media for a past epoch. The session has
    /// already verified the signature and that the sender is a call member.
    async fn handle_remote_voice_key(&self, guild_id: GuildId, frame: &ControlFrame) {
        let ControlKind::VoiceKey {
            channel_id,
            epoch,
            encapsulation_key,
        } = &frame.kind
        else {
            return;
        };
        let (channel_id, epoch, encapsulation_key) =
            (*channel_id, *epoch, encapsulation_key.clone());
        let members = self.members(guild_id);
        let snapshot = {
            let mut hub = self.control.lock().await;
            hub.voice_snapshot(guild_id, channel_id, &members, now_ms())
        };
        let local_author = self.client.author_id();
        let Some(call) = voice_call(&snapshot, channel_id) else {
            return;
        };
        if !call
            .members
            .iter()
            .any(|member| member.author == local_author)
        {
            return;
        }
        if !call
            .members
            .iter()
            .any(|member| member.author == frame.from)
        {
            return;
        }
        let members: Vec<AuthorId> = call.members.iter().map(|member| member.author).collect();
        // Only a key peer for this member's side of the topology may install a
        // handshake. In a star a leaf accepts the hub's key and nothing else.
        let key_topology = KeyTopology::for_call_with_hub(call.topology.hub(), call.hub_policy);
        if !key_topology.includes(local_author, frame.from, &members) {
            return;
        }
        let Ok((keyring, local_changed)) = self
            .sync_call_crypto(
                guild_id,
                channel_id,
                &members,
                call.hub,
                call.key_epoch,
                false,
            )
            .await
        else {
            self.log_only(
                ErrorClass::Operational,
                Some(guild_id),
                "media key",
                format!(
                    "could not align the call key with a key from {}",
                    frame.from.short()
                ),
            );
            return;
        };
        let advanced = {
            let mut crypto = self.crypto.lock().await;
            let Some(entry) = crypto.get_mut(&(guild_id, channel_id)) else {
                return;
            };
            let already =
                entry
                    .installed
                    .get(&frame.from)
                    .is_some_and(|(installed_epoch, installed_key)| {
                        *installed_epoch == epoch && installed_key == &encapsulation_key
                    });
            if already {
                false
            } else {
                let mut keys = match entry.keyring.write() {
                    Ok(keys) => keys,
                    Err(_) => return,
                };
                let mut advanced = false;
                let was_aligned = entry.aligned;
                if let EpochUpdate::Advance(target) = plan_epoch_update(
                    keys.epoch(),
                    epoch,
                    entry.aligned,
                    entry.advances_since_rotation,
                ) && keys.adopt_hub(call.hub, target).is_ok()
                {
                    advanced = true;
                    entry.aligned = true;
                    // Initial alignment does not use up this roster term's
                    // budget; each later advance does.
                    if was_aligned {
                        entry.advances_since_rotation =
                            entry.advances_since_rotation.saturating_add(1);
                    }
                    entry.installed.clear();
                }
                if epoch == keys.epoch() {
                    match keys.install_peer_key(frame.from, epoch, &encapsulation_key) {
                        Ok(()) => {
                            entry
                                .installed
                                .insert(frame.from, (epoch, encapsulation_key.clone()));
                            entry.aligned = true;
                        }
                        Err(error) => {
                            // A KeyConflict at the current epoch is the
                            // restart window: the author is the same, so the
                            // keyring refused to replace its old key. It is a
                            // control-plane divergence we can repair by
                            // rotating, not a media frame we dropped, so it
                            // must not be surfaced as a user-visible error
                            // when the rotation succeeds. Only a conflict we
                            // cannot repair (budget exhausted or a refused
                            // rotation) is recorded.
                            let mut repaired = false;
                            if matches!(error, CryptoError::KeyConflict)
                                && entry.advances_since_rotation < MAX_EPOCH_ADVANCES_PER_ROTATION
                            {
                                let next = keys.epoch().max(epoch).saturating_add(1).max(1);
                                if keys.adopt_hub(call.hub, next).is_ok() {
                                    advanced = true;
                                    entry.aligned = true;
                                    entry.installed.clear();
                                    entry.advances_since_rotation =
                                        entry.advances_since_rotation.saturating_add(1);
                                    entry.published = None;
                                    entry.errors = 0;
                                    repaired = true;
                                }
                            }
                            if !repaired {
                                entry.errors = entry.errors.saturating_add(1);
                            }
                        }
                    }
                }
                advanced
            }
        };
        if advanced || local_changed {
            self.publish_call_key(guild_id, channel_id, &members, keyring.clone())
                .await;
        }
        if advanced {
            // The audio service may have been stopped by the failure that
            // forced this rotation. `start_audio` is a no-op when it is live.
            self.restart_call_audio(guild_id, channel_id).await;
        }

        // Exactly one side encapsulates for a pair. Author order is the only
        // tie-break both peers agree on while a takeover is still converging;
        // deciding from the hub or the local topology can make both sides
        // encapsulate at the same epoch, which leaves two transcripts and a
        // failed confirmation. A repeated VoiceKey resends the existing
        // ciphertext, which recovers a lost frame without re-encapsulating.
        let local_encapsulates = local_author.as_bytes() < frame.from.as_bytes();
        if !local_encapsulates {
            return;
        }
        let ciphertext = {
            let mut keys = match keyring.write() {
                Ok(keys) => keys,
                Err(_) => return,
            };
            if keys.epoch() != epoch {
                return;
            }
            match keys.encapsulate_for(frame.from, epoch) {
                Ok(ciphertext) => ciphertext,
                Err(_) => return,
            }
        };
        self.publish_key_ciphertext(
            guild_id, channel_id, &members, epoch, frame.from, ciphertext,
        )
        .await;
        // The encapsulator confirms the same transcript in the other
        // direction. The receiver's tag proves its copy of the key; this tag
        // proves the encapsulator's, so both sides can decrypt. Sending it
        // here also recovers a lost tag when a repeated VoiceKey resends the
        // ciphertext.
        let tag = match keyring.read() {
            Ok(keys) => keys.confirmation_tag(frame.from, epoch).ok(),
            Err(_) => None,
        };
        if let Some(tag) = tag {
            self.publish_key_confirm(guild_id, channel_id, &members, epoch, frame.from, tag)
                .await;
        }
    }

    /// Decapsulate a KEM ciphertext addressed to the local member.
    ///
    /// A decapsulation failure is a security report and stops the call audio,
    /// matching the empty-profile policy: the call must not continue on a key
    /// the peer cannot share.
    async fn handle_remote_voice_key_ciphertext(&self, guild_id: GuildId, frame: &ControlFrame) {
        let ControlKind::VoiceKeyCiphertext {
            channel_id,
            epoch,
            to,
            ciphertext,
        } = &frame.kind
        else {
            return;
        };
        let local_author = self.client.author_id();
        if *to != local_author {
            return;
        }
        let members = self.members(guild_id);
        let snapshot = {
            let mut hub = self.control.lock().await;
            hub.voice_snapshot(guild_id, *channel_id, &members, now_ms())
        };
        let Some(call) = voice_call(&snapshot, *channel_id) else {
            return;
        };
        if !call
            .members
            .iter()
            .any(|member| member.author == local_author)
            || !call
                .members
                .iter()
                .any(|member| member.author == frame.from)
        {
            return;
        }
        let members: Vec<AuthorId> = call.members.iter().map(|member| member.author).collect();
        let key_topology = KeyTopology::for_call_with_hub(call.topology.hub(), call.hub_policy);
        if !key_topology.includes(local_author, frame.from, &members) {
            return;
        }
        let Some(keyring) = self.call_keyring(guild_id, *channel_id).await else {
            return;
        };
        let result = {
            let mut keys = match keyring.write() {
                Ok(keys) => keys,
                Err(_) => return,
            };
            if keys.epoch() != *epoch {
                return;
            }
            keys.install_ciphertext(frame.from, *epoch, ciphertext)
        };
        match result {
            Ok(tag) => {
                self.publish_key_confirm(guild_id, *channel_id, &members, *epoch, frame.from, tag)
                    .await;
            }
            Err(CryptoError::InvalidKey) | Err(CryptoError::Confirmation) => {
                // A restart can leave two peers holding different keys at the
                // same epoch. Rotating is the repair; stopping the audio alone
                // left the call silent after the keys later converged.
                self.recover_call_keys(
                    guild_id,
                    *channel_id,
                    "a ciphertext that did not decapsulate",
                )
                .await;
            }
            Err(_) => {}
        }
    }

    /// Verify a peer's key-confirmation tag and allow media for that peer.
    ///
    /// A mismatch is a security report and stops the call audio. A tag that
    /// arrives before the ciphertext is buffered by the keyring.
    async fn handle_remote_voice_key_confirm(&self, guild_id: GuildId, frame: &ControlFrame) {
        let ControlKind::VoiceKeyConfirm {
            channel_id,
            epoch,
            to,
            tag,
        } = &frame.kind
        else {
            return;
        };
        if *to != self.client.author_id() {
            return;
        }
        let Some(keyring) = self.call_keyring(guild_id, *channel_id).await else {
            return;
        };
        let result = {
            let mut keys = match keyring.write() {
                Ok(keys) => keys,
                Err(_) => return,
            };
            if keys.epoch() != *epoch {
                return;
            }
            keys.verify_confirmation(frame.from, *epoch, *tag)
        };
        match result {
            Ok(()) => {}
            Err(CryptoError::Confirmation) => {
                self.recover_call_keys(guild_id, *channel_id, "a confirmation that did not match")
                    .await;
            }
            Err(_) => {}
        }
    }

    /// Rotate a call past a key divergence and bring the local audio back.
    ///
    /// A restart can leave two peers with different keys at the same epoch, so
    /// a ciphertext or confirmation from that window fails. Rotating is the
    /// only repair; stopping the audio alone leaves the call silent after the
    /// keys later converge. The advance budget bounds how often a peer can
    /// provoke this.
    async fn recover_call_keys(&self, guild_id: GuildId, channel_id: ChannelId, reason: &str) {
        let members = self.members(guild_id);
        let snapshot = {
            let mut hub = self.control.lock().await;
            hub.voice_snapshot(guild_id, channel_id, &members, now_ms())
        };
        let Some(call) = voice_call(&snapshot, channel_id) else {
            return;
        };
        let local = self.client.author_id();
        if !call.members.iter().any(|member| member.author == local) {
            return;
        }
        {
            let mut crypto = self.crypto.lock().await;
            let Some(entry) = crypto.get_mut(&(guild_id, channel_id)) else {
                return;
            };
            if entry.advances_since_rotation >= MAX_EPOCH_ADVANCES_PER_ROTATION {
                return;
            }
            let mut keys = match entry.keyring.write() {
                Ok(keys) => keys,
                Err(_) => return,
            };
            let next = keys.epoch().max(call.key_epoch).saturating_add(1).max(1);
            if keys.adopt_hub(call.hub, next).is_err() {
                return;
            }
            entry.installed.clear();
            entry.published = None;
            entry.aligned = true;
            entry.advances_since_rotation = entry.advances_since_rotation.saturating_add(1);
            // The rotation discards the divergent transcript, so the media
            // drops that revealed it are repaired, not outstanding.
            entry.errors = 0;
        }
        self.log_only(
            ErrorClass::Operational,
            Some(guild_id),
            "media key",
            format!("rotated the call key after {reason}"),
        );
        if let Some(keyring) = self.call_keyring(guild_id, channel_id).await {
            self.publish_call_key(guild_id, channel_id, &members, keyring)
                .await;
        }
        self.restart_call_audio(guild_id, channel_id).await;
    }

    /// Start the local audio service for a call again if it is not running.
    async fn restart_call_audio(&self, guild_id: GuildId, channel_id: ChannelId) {
        let members = self.members(guild_id);
        let snapshot = {
            let mut hub = self.control.lock().await;
            hub.voice_snapshot(guild_id, channel_id, &members, now_ms())
        };
        let Some(call) = voice_call(&snapshot, channel_id) else {
            return;
        };
        let local = self.client.author_id();
        let Some(member) = call.members.iter().find(|member| member.author == local) else {
            return;
        };
        let state = member.state;
        if let Err(error) = self
            .start_audio(
                guild_id,
                channel_id,
                state.muted,
                state.deafened,
                state.push_to_talk,
            )
            .await
        {
            self.log_only(
                ErrorClass::Operational,
                Some(guild_id),
                "audio service",
                format!("could not restart call audio: {error}"),
            );
        }
    }

    async fn publish_key_ciphertext(
        &self,
        guild_id: GuildId,
        channel_id: ChannelId,
        members: &[AuthorId],
        epoch: u32,
        to: AuthorId,
        ciphertext: Vec<u8>,
    ) {
        let outcome = {
            let mut hub = self.control.lock().await;
            hub.publish_voice_key_ciphertext(
                guild_id,
                channel_id,
                members,
                epoch,
                to,
                ciphertext,
                now_ms(),
            )
        };
        match outcome {
            Ok(outcome) => self.broadcast_outcome(outcome).await,
            Err(error) => self.report(
                ErrorClass::Operational,
                Some(guild_id),
                "media key",
                format!("could not publish the key ciphertext: {error}"),
            ),
        }
    }

    async fn publish_key_confirm(
        &self,
        guild_id: GuildId,
        channel_id: ChannelId,
        members: &[AuthorId],
        epoch: u32,
        to: AuthorId,
        tag: [u8; 32],
    ) {
        let outcome = {
            let mut hub = self.control.lock().await;
            hub.publish_voice_key_confirm(guild_id, channel_id, members, epoch, to, tag, now_ms())
        };
        match outcome {
            Ok(outcome) => self.broadcast_outcome(outcome).await,
            Err(error) => self.report(
                ErrorClass::Operational,
                Some(guild_id),
                "media key",
                format!("could not publish the key confirmation: {error}"),
            ),
        }
    }

    /// Decrypt one wire media packet for the local call.
    ///
    /// A packet with no keyring, no peer key, the wrong epoch, a replayed
    /// counter or a bad tag returns `None` and is counted. Plaintext never
    /// leaves this function for a frame that did not authenticate.
    async fn decrypt_media(
        &self,
        guild_id: GuildId,
        channel_id: ChannelId,
        packet: &ovvc_media::MediaPacket,
        key_author: AuthorId,
    ) -> Option<ovvc_media::MediaPacket> {
        let keyring = self.call_keyring(guild_id, channel_id).await?;
        // The pairwise key belongs to the transport sender, which in a star
        // is the only peer this member shares a key with. The packet's author
        // is preserved so the audio path still attributes the stream.
        let plaintext = match keyring.read() {
            Ok(keys) => keys.decrypt_from(key_author, &packet.payload),
            Err(_) => Err(CryptoError::NoPeerKey),
        };
        match plaintext {
            Ok(payload) => ovvc_media::MediaPacket::new(
                packet.kind,
                packet.call_id,
                packet.author,
                packet.seq,
                packet.timestamp_ms,
                payload,
            )
            .ok(),
            Err(_) => {
                self.record_crypto_errors(guild_id, channel_id, 1).await;
                None
            }
        }
    }

    /// Count dropped or unencryptable frames for one call.
    async fn record_crypto_errors(&self, guild_id: GuildId, channel_id: ChannelId, count: u64) {
        if let Some(call) = self.crypto.lock().await.get_mut(&(guild_id, channel_id)) {
            call.errors = call.errors.saturating_add(count);
        }
        // A per-frame key miss during roster convergence is media noise, not a
        // health failure. The election's `recent_failures` field counts
        // peer-level and send failures instead, which are naturally bounded;
        // otherwise one joining member's first second would look like a hub
        // health breach.
    }

    /// Forget one call's keyring and every peer key in it.
    async fn drop_call_crypto(&self, guild_id: GuildId, channel_id: ChannelId) {
        self.crypto.lock().await.remove(&(guild_id, channel_id));
        self.hub_mixers().remove(&(guild_id, channel_id));
    }

    /// Forget every call keyring in a guild, for disconnect and leaving.
    async fn drop_guild_crypto(&self, guild_id: GuildId) {
        self.crypto
            .lock()
            .await
            .retain(|(call_guild, _), _| *call_guild != guild_id);
    }

    /// Forget every call keyring, for daemon shutdown.
    pub async fn clear_all_crypto(&self) {
        self.crypto.lock().await.clear();
        self.hub_mixers().clear();
    }

    // --- WebRTC media -----------------------------------------------------

    /// Whether this daemon carries call media over WebRTC.
    fn rtc_enabled(&self) -> bool {
        self.config.media.transport == "webrtc"
    }

    /// Whether this daemon carries video over the custom UDP transport.
    fn udp_enabled(&self) -> bool {
        self.config.media.transport == "udp"
    }

    /// Hand the UDP frame receiver to the pump. Called once at startup.
    pub async fn take_udp_frames(&self) -> Option<mpsc::Receiver<UdpFrameEvent>> {
        self.udp_frame_rx.lock().await.take()
    }

    /// Create a UDP socket and candidate for every media peer in a call.
    async fn start_udp_call(&self, guild_id: GuildId, channel_id: ChannelId) {
        if !self.udp_enabled() {
            return;
        }
        let Some(call) = self.call_snapshot(guild_id, channel_id).await else {
            return;
        };
        let local = self.client.author_id();
        let peers = media_peers(&call, local);
        // One socket per peer still observes separately, but the observations
        // do not need to run one after another. A dead STUN server must not
        // delay signalling for every other peer in the call.
        let setups = peers
            .into_iter()
            .map(|peer| self.ensure_udp_peer(guild_id, channel_id, peer));
        futures::future::join_all(setups).await;
    }

    /// Bind one peer's socket and publish this member's candidate for it.
    async fn ensure_udp_peer(&self, guild_id: GuildId, channel_id: ChannelId, peer: AuthorId) {
        {
            let udp = self.udp.lock().await;
            let existing = udp.get(&(guild_id, channel_id)).and_then(|call| {
                call.peers.get(&peer).map(|p| {
                    (
                        p.handle.is_some(),
                        p.endpoint.clone(),
                        p.ssrc,
                        p.predicted.clone(),
                        call.started_at,
                    )
                })
            });
            if let Some((has_handle, endpoint, ssrc, predicted, started_at)) = existing {
                // A candidate can race the peer's VoiceJoin and be refused as
                // outside the call. Both sides resend for a short window so a
                // lost first frame is recovered. Once the peer's actor exists,
                // its candidate already triggered this side's send, so no
                // further retry can change anything.
                if !candidate_retry_due(has_handle, started_at.elapsed()) {
                    return;
                }
                drop(udp);
                self.send_nat_candidate(guild_id, channel_id, peer, endpoint, ssrc, predicted)
                    .await;
                return;
            }
        }
        let socket = match tokio::net::UdpSocket::bind("0.0.0.0:0").await {
            Ok(socket) => socket,
            Err(error) => {
                self.report(
                    ErrorClass::Operational,
                    Some(guild_id),
                    "udp media",
                    format!("could not bind a media socket: {error}"),
                );
                return;
            }
        };
        let port = socket
            .local_addr()
            .map(|address| address.port())
            .unwrap_or(0);
        // With STUN configured, publish the public mapping the router gave
        // this socket. Without it, a host address is the only candidate, which
        // works on a LAN and not across a NAT.
        let (external, predicted) = self.observe_media(&socket).await;
        let endpoint = match external {
            Some(external) => external.to_string(),
            None => format!("{}:{port}", primary_ipv4()),
        };
        let ssrc = stream_ssrc(self.client.author_id());
        {
            let mut udp = self.udp.lock().await;
            let call = udp
                .entry((guild_id, channel_id))
                .or_insert_with(|| UdpCall {
                    peers: HashMap::new(),
                    started_at: std::time::Instant::now(),
                });
            call.peers.insert(
                peer,
                UdpPeer {
                    socket: Arc::new(socket),
                    endpoint: endpoint.clone(),
                    remote: None,
                    handle: None,
                    ssrc,
                    predicted: predicted.clone(),
                },
            );
        }
        self.send_nat_candidate(guild_id, channel_id, peer, endpoint, ssrc, predicted)
            .await;
    }

    /// The configured STUN servers, resolved once for the process.
    ///
    /// A call join used to resolve every server again for every media peer,
    /// with DNS outside the observation timeout, so a slow resolver could
    /// stall the control pump.
    async fn stun_observers(&self) -> &[std::net::SocketAddr] {
        self.stun_observers
            .get_or_init(|| async {
                let mut observers = Vec::new();
                for server in &self.config.daemon.network.stun_servers {
                    if let Ok(addresses) = tokio::net::lookup_host(server.as_str()).await
                        && let Some(address) =
                            addresses.into_iter().find(|address| address.is_ipv4())
                    {
                        observers.push(address);
                    }
                }
                observers
            })
            .await
    }

    /// The public endpoint and predicted ports of one media socket, observed
    /// through the configured STUN servers. Both are empty when none are
    /// configured or none answer.
    async fn observe_media(
        &self,
        socket: &tokio::net::UdpSocket,
    ) -> (Option<std::net::SocketAddr>, Vec<u16>) {
        if self.config.daemon.network.stun_servers.is_empty() {
            return (None, Vec::new());
        }
        let observers = self.stun_observers().await;
        if observers.len() < 2 {
            return (None, Vec::new());
        }
        let Ok(Ok(observations)) = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            ovvc_nat::observe(socket, observers, std::time::Duration::from_secs(1)),
        )
        .await
        else {
            return (None, Vec::new());
        };
        let profile = ovvc_nat::classify(&observations);
        let predicted = ovvc_nat::predict(&profile, &observations, 32);
        (
            observations.first().map(|observation| observation.external),
            predicted,
        )
    }

    async fn send_nat_candidate(
        &self,
        guild_id: GuildId,
        channel_id: ChannelId,
        to: AuthorId,
        endpoint: String,
        ssrc: u32,
        predicted: Vec<u16>,
    ) {
        let members = self.members(guild_id);
        let kind = ControlKind::NatCandidate {
            channel_id,
            to,
            endpoint,
            predicted,
            ssrc,
        };
        let outcome = {
            let mut hub = self.control.lock().await;
            hub.rtc_signal(guild_id, channel_id, &members, kind, now_ms())
        };
        match outcome {
            Ok(outcome) => self.broadcast_outcome(outcome).await,
            Err(error) => self.report(
                ErrorClass::Operational,
                Some(guild_id),
                "udp media",
                format!("could not sign a NAT candidate: {error}"),
            ),
        }
    }

    /// Route an authenticated NAT candidate to the punch and media actor.
    async fn handle_nat_control(&self, guild_id: GuildId, frame: &ControlFrame) {
        if !self.udp_enabled() {
            return;
        }
        let Some((channel_id, to)) = frame.kind.nat_target() else {
            return;
        };
        if to != self.client.author_id() {
            return;
        }
        // Only a current media neighbour may advertise an endpoint. Without
        // this a stale mesh peer or a leaf in a star could open a direct path
        // the topology does not allow, and could point the punch or scan at an
        // address of its choosing.
        let local = self.client.author_id();
        let Some(call) = self.call_snapshot(guild_id, channel_id).await else {
            return;
        };
        if !media_peers(&call, local).contains(&frame.from) {
            return;
        }
        let ControlKind::NatCandidate {
            endpoint,
            ssrc,
            predicted,
            ..
        } = &frame.kind
        else {
            return;
        };
        let Ok(remote) = endpoint.parse::<std::net::SocketAddr>() else {
            self.report(
                ErrorClass::Operational,
                Some(guild_id),
                "udp media",
                format!("a NAT candidate named an invalid endpoint: {endpoint}"),
            );
            return;
        };
        self.handle_nat_candidate(
            guild_id,
            channel_id,
            frame.from,
            remote,
            *ssrc,
            predicted.clone(),
        )
        .await;
    }

    async fn handle_nat_candidate(
        &self,
        guild_id: GuildId,
        channel_id: ChannelId,
        from: AuthorId,
        remote: std::net::SocketAddr,
        peer_ssrc: u32,
        predicted: Vec<u16>,
    ) {
        // The control frame is already validated, but cap again here so a
        // directly constructed call cannot hand the scan an unbounded list.
        let predicted: Vec<u16> = predicted
            .into_iter()
            .take(ovvc_control::MAX_NAT_PREDICTED_PORTS)
            .collect();
        self.ensure_udp_peer(guild_id, channel_id, from).await;
        let scan_targets: Vec<std::net::SocketAddr> = predicted
            .iter()
            .filter(|port| **port != remote.port())
            .map(|port| std::net::SocketAddr::new(remote.ip(), *port))
            .collect();
        let (socket, our_ssrc) = {
            let mut udp = self.udp.lock().await;
            let Some(peer) = udp
                .get_mut(&(guild_id, channel_id))
                .and_then(|call| call.peers.get_mut(&from))
            else {
                return;
            };
            if peer.handle.is_some() {
                peer.predicted = predicted.clone();
                return;
            }
            (Arc::clone(&peer.socket), peer.ssrc)
        };
        let Some(keys) = self.call_keyring(guild_id, channel_id).await else {
            return;
        };
        let our_audio = audio_ssrc(our_ssrc);
        let peer_audio = audio_ssrc(peer_ssrc);
        let (video_send, video_recv, audio_send, audio_recv) = {
            let keys = keys.read().unwrap_or_else(|poisoned| poisoned.into_inner());
            let video_send = keys.stream_send_key(from, stream_label(our_ssrc).as_bytes());
            let video_recv = keys.stream_recv_key(from, stream_label(peer_ssrc).as_bytes());
            let audio_send = keys.stream_send_key(from, audio_label(our_audio).as_bytes());
            let audio_recv = keys.stream_recv_key(from, audio_label(peer_audio).as_bytes());
            match (video_send, video_recv, audio_send, audio_recv) {
                (Ok(vs), Ok(vr), Ok(asend), Ok(arecv)) => (
                    StreamSealer::new(vs),
                    StreamSealer::new(vr),
                    StreamSealer::new(asend),
                    StreamSealer::new(arecv),
                ),
                _ => {
                    self.report(
                        ErrorClass::Operational,
                        Some(guild_id),
                        "udp media",
                        "no stream key for the UDP media peer".to_string(),
                    );
                    return;
                }
            }
        };
        let local = self.client.author_id();
        let nonce = punch_nonce(CallId::for_channel(channel_id), local, from);
        let (frame_tx, mut frame_rx) = mpsc::channel(8);
        let events = self.udp_frames.clone();
        tokio::spawn(async move {
            while let Some(event) = frame_rx.recv().await {
                let envelope = UdpFrameEvent {
                    guild_id,
                    channel_id,
                    from,
                    event,
                };
                if events.send(envelope).await.is_err() {
                    return;
                }
            }
        });
        let handle = spawn_udp_media(
            socket,
            UdpMediaConfig {
                remote,
                video_ssrc: our_ssrc,
                audio_ssrc: our_audio,
                video_mtu: DEFAULT_VIDEO_MTU,
                audio_mtu: DEFAULT_AUDIO_MTU,
                start_counter: 1,
                punch: Some(Punch {
                    nonce,
                    wait: std::time::Duration::from_secs(3),
                }),
                scan_targets: scan_targets.clone(),
                probe_nonce: Some(nonce),
            },
            video_send,
            video_recv,
            audio_send,
            audio_recv,
            frame_tx,
        );
        let mut udp = self.udp.lock().await;
        if let Some(peer) = udp
            .get_mut(&(guild_id, channel_id))
            .and_then(|call| call.peers.get_mut(&from))
        {
            peer.remote = Some(remote);
            peer.handle = Some(handle);
            peer.predicted = predicted;
        }
    }

    /// Send one local video frame to every UDP media peer.
    #[allow(clippy::too_many_arguments)]
    async fn send_udp_video(
        &self,
        guild_id: GuildId,
        channel_id: ChannelId,
        call: &VoiceSnapshot,
        local: AuthorId,
        source: VideoSourceKind,
        timestamp_ms: u64,
        width: u32,
        height: u32,
        keyframe: bool,
        payload: &[u8],
    ) {
        let (Ok(width16), Ok(height16)) = (u16::try_from(width), u16::try_from(height)) else {
            return;
        };
        let meta = FrameMeta {
            author: local,
            source: match source {
                VideoSourceKind::Camera => FrameSource::Camera,
                VideoSourceKind::Screen => FrameSource::Screen,
            },
            width: width16,
            height: height16,
        };
        let allowed: HashSet<AuthorId> = media_peers(call, local).into_iter().collect();
        let handles: Vec<ovvc_rtc::udp_media::UdpMediaHandle> = {
            let udp = self.udp.lock().await;
            udp.get(&(guild_id, channel_id))
                .map(|udp_call| {
                    udp_call
                        .peers
                        .iter()
                        .filter(|(author, peer)| allowed.contains(author) && peer.handle.is_some())
                        .filter_map(|(_, peer)| peer.handle.clone())
                        .collect()
                })
                .unwrap_or_default()
        };
        let frame = OutgoingFrame {
            timestamp_90k: (timestamp_ms.saturating_mul(90) & u64::from(u32::MAX)) as u32,
            keyframe,
            meta,
            payload: Arc::from(payload),
        };
        for handle in handles {
            let _ = handle.try_send_frame(frame.clone());
        }
    }

    /// Display a completed UDP frame and forward it when this daemon is the hub.
    pub async fn handle_udp_frame(&self, envelope: UdpFrameEvent) {
        let local = self.client.author_id();
        let Some(call) = self
            .call_snapshot(envelope.guild_id, envelope.channel_id)
            .await
        else {
            return;
        };
        if !media_peers(&call, local).contains(&envelope.from) {
            return;
        }
        match envelope.event {
            UdpMediaEvent::Video(frame) => {
                if !call
                    .members
                    .iter()
                    .any(|member| member.author == frame.meta.author)
                {
                    return;
                }
                // Only the hub may relay another author's frame.
                if frame.meta.author != envelope.from && call.hub != Some(envelope.from) {
                    return;
                }
                let source = match frame.meta.source {
                    FrameSource::Camera => VideoSourceKind::Camera,
                    FrameSource::Screen => VideoSourceKind::Screen,
                };
                let timestamp_ms = u64::from(frame.timestamp).saturating_mul(1_000) / 90_000;
                if local_is_hub(&call, local) && frame.meta.author != local {
                    let allowed: HashSet<AuthorId> =
                        media_peers(&call, local).into_iter().collect();
                    let handles: Vec<ovvc_rtc::udp_media::UdpMediaHandle> = {
                        let udp = self.udp.lock().await;
                        udp.get(&(envelope.guild_id, envelope.channel_id))
                            .map(|udp_call| {
                                udp_call
                                    .peers
                                    .iter()
                                    .filter(|(author, peer)| {
                                        **author != envelope.from
                                            && allowed.contains(author)
                                            && peer.handle.is_some()
                                    })
                                    .filter_map(|(_, peer)| peer.handle.clone())
                                    .collect()
                            })
                            .unwrap_or_default()
                    };
                    let outgoing = OutgoingFrame {
                        timestamp_90k: frame.timestamp,
                        keyframe: frame.keyframe,
                        meta: frame.meta,
                        payload: Arc::from(frame.payload.as_slice()),
                    };
                    for handle in handles {
                        let _ = handle.try_send_frame(outgoing.clone());
                    }
                }
                self.emit_video_frame(
                    envelope.guild_id,
                    envelope.channel_id,
                    frame.meta.author,
                    source,
                    timestamp_ms,
                    u32::from(frame.meta.width),
                    u32::from(frame.meta.height),
                    frame.keyframe,
                    frame.payload,
                );
            }
            UdpMediaEvent::Audio {
                sequence,
                timestamp_48k,
                payload,
            } => {
                let timestamp_ms = u64::from(timestamp_48k).saturating_mul(1_000) / 48_000;
                let Ok(packet) = ovvc_media::MediaPacket::new(
                    MediaKind::Audio,
                    CallId::for_channel(envelope.channel_id),
                    envelope.from,
                    sequence,
                    timestamp_ms,
                    payload,
                ) else {
                    return;
                };
                self.route_media(
                    envelope.guild_id,
                    envelope.channel_id,
                    packet,
                    MediaDirection::IncomingRtc,
                    &call,
                )
                .await;
            }
        }
    }

    /// Close every UDP media actor for a call.
    async fn stop_udp_call(&self, guild_id: GuildId, channel_id: ChannelId) {
        if let Some(call) = self.udp.lock().await.remove(&(guild_id, channel_id)) {
            for peer in call.peers.values() {
                if let Some(handle) = &peer.handle {
                    handle.close();
                }
            }
        }
    }

    /// Hand the RTC event receiver to the pump. Called once at startup.
    pub async fn take_rtc_events(&self) -> Option<mpsc::Receiver<RtcEventEnvelope>> {
        self.rtc_event_rx.lock().await.take()
    }

    /// Start the WebRTC transport for a call, idempotently.
    ///
    /// The manager needs the call, the local author and the media settings; the
    /// per-call event stream is forwarded to the central pump so the manager
    /// itself stays free of daemon types.
    async fn start_rtc(&self, guild_id: GuildId, channel_id: ChannelId) -> bool {
        if !self.rtc_enabled() {
            return false;
        }
        // The daemon owns the keyring so the same keys serve both transports.
        // Without one there is no end-to-end key to publish, and starting a
        // manager would silently create an unshared one.
        let Some(keyring) = self.call_keyring(guild_id, channel_id).await else {
            self.report(
                ErrorClass::Operational,
                Some(guild_id),
                "webrtc media",
                "call media keys are not ready; WebRTC media was not started",
            );
            return false;
        };
        let mut rtc = self.rtc.lock().await;
        if rtc.contains_key(&(guild_id, channel_id)) {
            return true;
        }
        let audio = match engine_config(
            &self.config,
            ProfileSet::ALL,
            self.effective_audio_profile(),
        ) {
            Ok(audio) => audio,
            Err(message) => {
                self.report(ErrorClass::User, Some(guild_id), "webrtc media", message);
                return false;
            }
        };
        let config = ovvc_rtc::RtcConfig {
            ice_servers: self.config.media.ice_servers.clone(),
            turn_username: self.config.media.turn_username.clone().unwrap_or_default(),
            turn_credential: self
                .config
                .media
                .turn_credential
                .clone()
                .unwrap_or_default(),
            force_relay: self.config.media.force_relay,
            allow_loopback_candidates: self.config.media.allow_loopback_candidates,
            allow_lan_candidates: self.config.media.allow_lan_candidates,
            audio_frame_ms: audio.frame_ms,
            audio_bitrate_kbps: audio.profile_ceiling.bitrate_kbps(),
            negotiation_timeout_ms: 5_000,
        };
        let generation = self.rtc_generation.fetch_add(1, Ordering::Relaxed) + 1;
        let (tx, mut rx) = mpsc::channel(RTC_EVENT_CAPACITY);
        let manager = match RtcManager::new(
            self.client.author_id(),
            CallId::for_channel(channel_id),
            config,
            keyring,
            tx,
        ) {
            Ok(manager) => manager,
            Err(error) => {
                self.report(
                    ErrorClass::Operational,
                    Some(guild_id),
                    "webrtc media",
                    format!("could not start WebRTC media: {error}"),
                );
                return false;
            }
        };
        rtc.insert(
            (guild_id, channel_id),
            RtcCall {
                manager,
                generation,
                last_stats: RtcStats::default(),
            },
        );
        let events = self.rtc_events.clone();
        tokio::spawn(async move {
            while let Some(event) = rx.recv().await {
                let envelope = RtcEventEnvelope {
                    guild_id,
                    channel_id,
                    generation,
                    event,
                };
                // RTP and the (rate-limited) error reports may be dropped when
                // the pump is behind; they replace themselves or are already
                // summarised. SDP/ICE and stats are awaited so a full queue
                // cannot lose the negotiation.
                let sent = match &envelope.event {
                    RtcEvent::Signal { .. } | RtcEvent::Stats(_) => {
                        events.send(envelope).await.is_ok()
                    }
                    RtcEvent::Media { .. } | RtcEvent::Video { .. } | RtcEvent::Error(_) => {
                        matches!(
                            events.try_send(envelope),
                            Ok(()) | Err(mpsc::error::TrySendError::Full(_))
                        )
                    }
                };
                if !sent {
                    return;
                }
            }
        });
        true
    }

    /// Close the WebRTC transport for one call, if one is running.
    async fn stop_rtc(&self, guild_id: GuildId, channel_id: ChannelId) {
        let call = self.rtc.lock().await.remove(&(guild_id, channel_id));
        if let Some(mut call) = call {
            call.manager.close().await;
        }
    }

    /// Close every WebRTC transport in a guild, for disconnect and leaving.
    async fn stop_rtc_guild(&self, guild_id: GuildId) {
        let keys: Vec<(GuildId, ChannelId)> = self
            .rtc
            .lock()
            .await
            .keys()
            .filter(|(call_guild, _)| *call_guild == guild_id)
            .copied()
            .collect();
        for (call_guild, channel_id) in keys {
            self.stop_rtc(call_guild, channel_id).await;
            self.stop_udp_call(call_guild, channel_id).await;
        }
    }

    /// Close every WebRTC transport, for daemon shutdown.
    pub async fn stop_all_rtc(&self) {
        let keys: Vec<(GuildId, ChannelId)> = self.rtc.lock().await.keys().copied().collect();
        let udp_keys: Vec<(GuildId, ChannelId)> = self.udp.lock().await.keys().copied().collect();
        for (guild_id, channel_id) in keys {
            self.stop_rtc(guild_id, channel_id).await;
        }
        for (guild_id, channel_id) in udp_keys {
            self.stop_udp_call(guild_id, channel_id).await;
        }
    }

    /// Close UDP actors whose authors are no longer media neighbours.
    ///
    /// A call that grows from a mesh into a star, or elects a new hub, changes
    /// the set every member may send to. The actors for the old set would
    /// otherwise keep receiving this member's audio and video.
    async fn reconcile_udp(
        &self,
        guild_id: GuildId,
        channel_id: ChannelId,
        allowed: &HashSet<AuthorId>,
    ) {
        if !self.udp_enabled() {
            return;
        }
        let mut udp = self.udp.lock().await;
        let Some(call) = udp.get_mut(&(guild_id, channel_id)) else {
            return;
        };
        let stale: Vec<AuthorId> = call
            .peers
            .keys()
            .copied()
            .filter(|author| !allowed.contains(author))
            .collect();
        for author in stale {
            if let Some(peer) = call.peers.remove(&author)
                && let Some(handle) = peer.handle
            {
                handle.close();
            }
        }
    }

    /// Align the call's peer connections with its current voice roster.
    ///
    /// The lower author offers, which [`RtcManager::ensure_peer`] handles. A
    /// member who left is closed; a member who joined (or whose previous
    /// connection failed) is dialled again. When the local author is no longer
    /// in the call the whole transport is closed.
    async fn reconcile_rtc(&self, guild_id: GuildId, channel_id: ChannelId) {
        // The roster drives both transports. This also creates the keyring on
        // the first reconcile and rotates it after a membership change, so a
        // rotation gap can never leave a transport running on old keys.
        if let Err(error) = self.refresh_call_keys(guild_id, channel_id, false).await {
            self.report(
                ErrorClass::Operational,
                Some(guild_id),
                "media key",
                format!("could not refresh the call key: {error}"),
            );
            return;
        }
        let local_author = self.client.author_id();
        let members = self.members(guild_id);
        let snapshot = {
            let mut hub = self.control.lock().await;
            hub.voice_snapshot(guild_id, channel_id, &members, now_ms())
        };
        let Some(call) = voice_call(&snapshot, channel_id) else {
            self.stop_rtc(guild_id, channel_id).await;
            self.stop_udp_call(guild_id, channel_id).await;
            return;
        };
        if !call
            .members
            .iter()
            .any(|member| member.author == local_author)
        {
            self.stop_rtc(guild_id, channel_id).await;
            self.stop_udp_call(guild_id, channel_id).await;
            return;
        }
        // A star is a flat hub: the hub dials every leaf and a leaf dials only
        // the hub. A mesh (including the two-member direct pair) dials every
        // other member. This is the media-peer half of the topology; the key
        // set is narrowed separately in `handle_remote_voice_key`.
        let remotes: HashSet<AuthorId> = media_peers(&call, local_author).into_iter().collect();
        // The custom UDP transport keeps one actor per peer. Close the ones the
        // current topology no longer names before the hub mixer and RTC pass
        // look at the call.
        self.reconcile_udp(guild_id, channel_id, &remotes).await;
        // Keep the hub mixer's listener set equal to the current leaves, and
        // drop the mixer entirely when this daemon is not the hub.
        self.reconcile_hub_mixer(guild_id, &call, local_author);
        if !self.start_rtc(guild_id, channel_id).await {
            return;
        }

        let mut failure = None;
        {
            let mut rtc = self.rtc.lock().await;
            let Some(rtc_call) = rtc.get_mut(&(guild_id, channel_id)) else {
                return;
            };
            // `stats` names every live peer; a failed one is already gone from
            // the manager's map, so this is the truthful current set.
            let live: Vec<AuthorId> = rtc_call
                .manager
                .stats()
                .await
                .peers
                .iter()
                .map(|peer| peer.author)
                .collect();
            for author in live {
                if !remotes.contains(&author) {
                    rtc_call.manager.remove_peer(author).await;
                }
            }
            for author in remotes {
                if let Err(error) = rtc_call.manager.ensure_peer(author).await {
                    failure = Some(format!(
                        "could not connect WebRTC peer {}: {error}",
                        author.short()
                    ));
                }
            }
        }
        if let Some(message) = failure {
            self.report(
                ErrorClass::Operational,
                Some(guild_id),
                "webrtc media",
                message,
            );
        }
    }

    /// The transport fields for a `VoiceAudioStats` sample.
    async fn rtc_metrics(
        &self,
        guild_id: GuildId,
        channel_id: ChannelId,
    ) -> (String, u32, i64, bool) {
        let transport = self.config.media.transport.clone();
        if transport != "webrtc" {
            return (transport, 0, 0, false);
        }
        let rtc = self.rtc.lock().await;
        let Some(call) = rtc.get(&(guild_id, channel_id)) else {
            return (transport, 0, 0, false);
        };
        let rtt_ms = call
            .last_stats
            .peers
            .iter()
            .map(|peer| peer.rtt_ms)
            .max()
            .unwrap_or(0);
        let packets_lost = call
            .last_stats
            .peers
            .iter()
            .fold(0i64, |total, peer| total.saturating_add(peer.packets_lost));
        let relayed = call.last_stats.peers.iter().any(|peer| peer.relayed);
        (transport, rtt_ms, packets_lost, relayed)
    }

    /// The end-to-end encryption fields for a `VoiceAudioStats` sample.
    ///
    /// `epoch` and the local error counter come from the call's keyring; the
    /// WebRTC peer state and its decrypt counter come from the last transport
    /// sample. On both transports `e2ee` is true only when every live call
    /// peer has a key for the current epoch, so a keyless peer that causes
    /// every frame to be dropped cannot be reported as a sealed call. A call
    /// with no keyring reports `e2ee = false` rather than pretending the
    /// plaintext it is dropping was secure.
    ///
    /// `call` is the same snapshot the caller used for the rest of the sample,
    /// so the peer count and the sealed state describe one roster.
    async fn e2ee_metrics(
        &self,
        guild_id: GuildId,
        channel_id: ChannelId,
        call: Option<&VoiceSnapshot>,
    ) -> (bool, u32, u64) {
        let (keyring, roster, local_errors) = {
            let crypto = self.crypto.lock().await;
            match crypto.get(&(guild_id, channel_id)) {
                Some(call) => (
                    Some(Arc::clone(&call.keyring)),
                    call.roster.clone(),
                    call.errors,
                ),
                None => (None, BTreeSet::new(), 0),
            }
        };
        let Some(keyring) = keyring else {
            return (false, 0, local_errors);
        };
        let local_author = self.client.author_id();
        // A star call intentionally holds only the leaf-to-hub keys, so the
        // sealed state is "every key peer has a cipher", not "every call
        // member does". A leaf that cannot decrypt another leaf is correct,
        // not an unsealed call. When no live snapshot exists yet, the crypto
        // roster is the best available member list and the all-pairs rule is
        // the conservative reading.
        let key_peers = match call {
            Some(call) => {
                let members: Vec<AuthorId> =
                    call.members.iter().map(|member| member.author).collect();
                KeyTopology::for_call_with_hub(call.topology.hub(), call.hub_policy)
                    .peers_for(local_author, &members)
            }
            None => roster
                .iter()
                .copied()
                .filter(|author| *author != local_author)
                .collect(),
        };
        let live = self.live_media_authors(guild_id).await;
        let (epoch, peers_have_keys) = match keyring.read() {
            Ok(keys) => {
                let epoch = keys.epoch();
                // A member with no live transport peer cannot be sealed for;
                // its key is not required until it reconnects. Without this a
                // hub that just died would hold the call at `e2ee = false`
                // for the rest of the voice member lease.
                let peers_have_keys = key_peers
                    .iter()
                    .filter(|author| live.as_ref().is_none_or(|live| live.contains(author)))
                    .all(|author| keys.peer_epoch(*author) == Some(epoch));
                (epoch, peers_have_keys)
            }
            Err(_) => (0, false),
        };
        if !self.rtc_enabled() {
            return (epoch != 0 && peers_have_keys, epoch, local_errors);
        }
        let rtc = self.rtc.lock().await;
        let stats = rtc
            .get(&(guild_id, channel_id))
            .map(|call| call.last_stats.clone())
            .unwrap_or_default();
        // A call with no peers yet is still encrypted. Once peers exist, every
        // live one must have a key for the transport to count as sealed. The
        // WebRTC transport reports each live peer's key state directly; the
        // libp2p path has no such list, so its roster check above is the only
        // signal that a member is still keyless.
        // A peer that is no longer connected is not part of the sealed call,
        // even though the voice roster keeps it until its lease expires.
        let e2ee = epoch != 0
            && stats
                .peers
                .iter()
                .filter(|peer| peer.state == "connected")
                .all(|peer| peer.e2ee);
        let errors = stats.decrypt_errors.saturating_add(local_errors);
        (e2ee, epoch, errors)
    }

    /// Poll every live transport once and fold the snapshot into its call.
    pub async fn sample_rtc_stats(&self) {
        let mut samples = Vec::new();
        // A dropped video sample leaves the next inter-frame undecodable. Ask
        // the local capture for a keyframe as soon as any peer reports it,
        // instead of waiting for the GOP interval.
        let mut keyframes = Vec::new();
        {
            let rtc = self.rtc.lock().await;
            for ((guild_id, channel_id), call) in rtc.iter() {
                samples.push((
                    *guild_id,
                    *channel_id,
                    call.generation,
                    call.manager.stats().await,
                ));
                if call.manager.take_keyframe_request() {
                    keyframes.push((*guild_id, *channel_id));
                }
            }
        }
        for (guild_id, channel_id) in keyframes {
            self.request_video_keyframe(guild_id, channel_id).await;
        }
        for (guild_id, channel_id, generation, stats) in samples {
            self.handle_rtc_event(RtcEventEnvelope {
                guild_id,
                channel_id,
                generation,
                event: RtcEvent::Stats(stats),
            })
            .await;
        }
    }

    /// Apply one WebRTC event from a call's manager.
    pub async fn handle_rtc_event(&self, envelope: RtcEventEnvelope) {
        let RtcEventEnvelope {
            guild_id,
            channel_id,
            generation,
            event,
        } = envelope;
        let current = self
            .rtc
            .lock()
            .await
            .get(&(guild_id, channel_id))
            .is_some_and(|call| call.generation == generation);
        if !current {
            return;
        }
        // A peer that lost a picture asks for a keyframe. Drain the request on
        // the RTC event itself, not on the one-second stats tick, so recovery
        // starts on the next frame instead of up to a second later.
        let wants_keyframe = {
            let mut rtc = self.rtc.lock().await;
            rtc.get_mut(&(guild_id, channel_id)).is_some_and(|call| {
                call.generation == generation && call.manager.take_keyframe_request()
            })
        };
        if wants_keyframe {
            self.request_video_keyframe(guild_id, channel_id).await;
        }
        match event {
            RtcEvent::Signal { to, signal } => {
                self.send_rtc_signal(guild_id, channel_id, to, signal).await;
            }
            RtcEvent::Media { from: _, packet } => {
                self.deliver_rtc_media(guild_id, channel_id, packet).await;
            }
            RtcEvent::Video {
                from,
                meta,
                payload,
            } => {
                self.handle_rtc_video(guild_id, channel_id, from, meta, payload)
                    .await;
            }
            RtcEvent::Stats(stats) => {
                let mut rtc = self.rtc.lock().await;
                if let Some(call) = rtc.get_mut(&(guild_id, channel_id))
                    && call.generation == generation
                {
                    call.last_stats = stats;
                }
            }
            RtcEvent::Error(message) => {
                // The manager has already closed the failed peer by the time
                // this lands. The call and every other peer keep running.
                self.media_failures.record();
                self.report(
                    ErrorClass::Operational,
                    Some(guild_id),
                    "webrtc media",
                    message,
                );
            }
        }
    }

    /// Seal and send one local video access unit over WebRTC.
    #[allow(clippy::too_many_arguments)]
    async fn send_rtc_video(
        &self,
        guild_id: GuildId,
        channel_id: ChannelId,
        call: &VoiceSnapshot,
        local: AuthorId,
        source: VideoSourceKind,
        timestamp_ms: u64,
        width: u32,
        height: u32,
        keyframe: bool,
        payload: &[u8],
    ) {
        let meta = VideoFrameMeta {
            author: local,
            source: match source {
                VideoSourceKind::Camera => VideoSource::Camera,
                VideoSourceKind::Screen => VideoSource::Screen,
            },
            timestamp_ms,
            width,
            height,
            keyframe,
        };
        let all = media_peers(call, local);
        let targets = self
            .confirmed_rtc_targets(guild_id, channel_id, all.clone())
            .await
            .unwrap_or(all);
        let rtc = self.rtc.lock().await;
        if let Some(rtc_call) = rtc.get(&(guild_id, channel_id)) {
            let _ = rtc_call
                .manager
                .send_video_to(&meta, payload, timestamp_ms.saturating_mul(90), &targets)
                .await;
        }
    }

    /// Display an RTC video frame and forward it when this daemon is the hub.
    async fn handle_rtc_video(
        &self,
        guild_id: GuildId,
        channel_id: ChannelId,
        from: AuthorId,
        meta: VideoFrameMeta,
        payload: Vec<u8>,
    ) {
        let local = self.client.author_id();
        let Some(call) = self.call_snapshot(guild_id, channel_id).await else {
            return;
        };
        // Only a media peer may send call video, and the frame's claimed origin
        // must actually be a member of this call.
        if !media_peers(&call, local).contains(&from)
            || !call
                .members
                .iter()
                .any(|member| member.author == meta.author)
        {
            return;
        }
        // Only the hub may relay another author's frame. A direct peer that
        // claims a different origin is impersonating that author.
        if meta.author != from && call.hub != Some(from) {
            return;
        }
        let source = match meta.source {
            VideoSource::Camera => VideoSourceKind::Camera,
            VideoSource::Screen => VideoSourceKind::Screen,
        };
        if local_is_hub(&call, local) && meta.author != local {
            // The hub re-seals each access unit for the other leaves. The
            // envelope keeps the original author, so forwarding does not
            // relabel the picture as the hub's.
            let all: Vec<AuthorId> = media_peers(&call, local)
                .into_iter()
                .filter(|author| *author != from)
                .collect();
            let targets = self
                .confirmed_rtc_targets(guild_id, channel_id, all.clone())
                .await
                .unwrap_or(all);
            let rtc = self.rtc.lock().await;
            if let Some(rtc_call) = rtc.get(&(guild_id, channel_id)) {
                let _ = rtc_call
                    .manager
                    .send_video_to(
                        &meta,
                        &payload,
                        meta.timestamp_ms.saturating_mul(90),
                        &targets,
                    )
                    .await;
            }
        }
        self.emit_video_frame(
            guild_id,
            channel_id,
            meta.author,
            source,
            meta.timestamp_ms,
            meta.width,
            meta.height,
            meta.keyframe,
            payload,
        );
    }

    /// Write a captured Opus payload to every confirmed RTC peer.
    async fn send_rtc_audio(
        &self,
        guild_id: GuildId,
        channel_id: ChannelId,
        call: &VoiceSnapshot,
        packet: ovvc_media::MediaPacket,
    ) {
        let local = self.client.author_id();
        let candidates = media_peers(call, local);
        let confirmed = self
            .confirmed_rtc_targets(guild_id, channel_id, candidates.clone())
            .await;
        let rtc = self.rtc.lock().await;
        let Some(rtc_call) = rtc.get(&(guild_id, channel_id)) else {
            return;
        };
        match confirmed {
            // A peer whose key is installed but not confirmed yet is
            // mid-handshake after a join or restart. Real-time audio skips it
            // for this frame rather than making the transport log a
            // media-key error.
            Some(targets) => {
                let _ = rtc_call.manager.send_audio_to(&packet, &targets).await;
            }
            // No readable keyring is a genuine failure; let the transport
            // report it through its own rate-limited path.
            None => {
                let _ = rtc_call.manager.send_audio(&packet).await;
            }
        }
    }

    /// The `targets` whose media key has confirmed.
    ///
    /// `None` means the call has no readable keyring, so the caller should let
    /// the RTC transport report the genuine failure instead of silently
    /// dropping the frame. A peer still waiting for its confirmation is
    /// removed: that state is normal right after a join or restart.
    async fn confirmed_rtc_targets(
        &self,
        guild_id: GuildId,
        channel_id: ChannelId,
        targets: impl IntoIterator<Item = AuthorId>,
    ) -> Option<Vec<AuthorId>> {
        let keyring = self.call_keyring(guild_id, channel_id).await?;
        let keys = keyring.read().ok()?;
        Some(
            targets
                .into_iter()
                .filter(|author| keys.is_confirmed(*author))
                .collect(),
        )
    }

    /// Offer one media packet to the call's audio service.
    ///
    /// Returns whether the packet reached the bounded media queue. A full
    /// queue is a real loss, so it is recorded in the capacity sampler's
    /// failure counter instead of disappearing silently.
    async fn send_audio_media(
        &self,
        guild_id: GuildId,
        channel_id: ChannelId,
        packet: ovvc_media::MediaPacket,
    ) -> bool {
        let audio = self.audio.lock().await;
        let Some(call) = audio.get(&(guild_id, channel_id)) else {
            return false;
        };
        match call.handle.send(AudioCommand::Media(packet)) {
            Ok(SendOutcome::Delivered) => true,
            Ok(SendOutcome::Dropped) => {
                self.media_failures.record();
                false
            }
            Err(_) => {
                self.media_failures.record();
                false
            }
        }
    }

    /// Route one packet through the call's media path.
    ///
    /// On a star hub the mixer owns the call: the hub's own capture feeds the
    /// mix, and an incoming leaf does too, never the mesh engine as well.
    /// Everywhere else an outgoing packet takes the transport the call uses
    /// and an incoming packet goes to the local engine. The caller passes the
    /// snapshot its membership and topology checks used, so one packet cannot
    /// be accepted against one roster and routed against another.
    async fn route_media(
        &self,
        guild_id: GuildId,
        channel_id: ChannelId,
        packet: ovvc_media::MediaPacket,
        direction: MediaDirection,
        call: &VoiceSnapshot,
    ) {
        if packet.kind != MediaKind::Audio {
            self.route_video_fragment(guild_id, channel_id, packet, direction, call)
                .await;
            return;
        }
        let local = self.client.author_id();
        if local_is_hub(call, local) {
            self.reconcile_hub_mixer(guild_id, call, local);
            self.hub_receive(guild_id, channel_id, &packet);
            return;
        }
        match direction {
            MediaDirection::Outgoing if self.udp_enabled() => {
                self.send_udp_audio(guild_id, channel_id, call, &packet)
                    .await;
            }
            MediaDirection::Outgoing if self.rtc_enabled() => {
                self.send_rtc_audio(guild_id, channel_id, call, packet)
                    .await;
            }
            MediaDirection::Outgoing => {
                self.forward_media(guild_id, channel_id, packet, call, None)
                    .await;
            }
            MediaDirection::IncomingLibp2p | MediaDirection::IncomingRtc => {
                self.send_audio_media(guild_id, channel_id, packet).await;
            }
        }
    }

    /// Hand a decrypted RTP payload to the call's media path.
    ///
    /// A leaf plays one mixed stream from the hub. The hub feeds each leaf's
    /// plaintext frame into its mixer instead and never hands it to the mesh
    /// engine, because the mixer owns the hub's local playback.
    async fn deliver_rtc_media(
        &self,
        guild_id: GuildId,
        channel_id: ChannelId,
        packet: ovvc_media::MediaPacket,
    ) {
        let local = self.client.author_id();
        let Some(call) = self.call_snapshot(guild_id, channel_id).await else {
            return;
        };
        if !media_peers(&call, local).contains(&packet.author) {
            return;
        }
        self.route_media(
            guild_id,
            channel_id,
            packet,
            MediaDirection::IncomingRtc,
            &call,
        )
        .await;
    }

    /// Sign one RTC signalling frame for `to` and send it to that peer only.
    async fn send_rtc_signal(
        &self,
        guild_id: GuildId,
        channel_id: ChannelId,
        to: AuthorId,
        signal: RtcSignal,
    ) {
        let kind = match signal {
            RtcSignal::Offer { sdp } => ControlKind::RtcOffer {
                channel_id,
                to,
                sdp,
            },
            RtcSignal::Answer { sdp } => ControlKind::RtcAnswer {
                channel_id,
                to,
                sdp,
            },
            RtcSignal::Candidate { candidate, mid } => ControlKind::RtcCandidate {
                channel_id,
                to,
                candidate,
                mid,
            },
        };
        let members = self.members(guild_id);
        let outcome = {
            let mut hub = self.control.lock().await;
            hub.rtc_signal(guild_id, channel_id, &members, kind, now_ms())
        };
        match outcome {
            Ok(outcome) => self.broadcast_outcome(outcome).await,
            Err(error) => self.report(
                ErrorClass::Operational,
                Some(guild_id),
                "rtc signalling",
                format!("could not sign RTC signalling: {error}"),
            ),
        }
    }

    /// Route an authenticated RTC control frame to the call's manager.
    ///
    /// The control hub has already verified the signature, session, freshness,
    /// membership and replay nonce. This only filters by target and translates
    /// the frame into the transport's signalling type.
    async fn handle_rtc_control(&self, guild_id: GuildId, frame: &ControlFrame) {
        if !self.rtc_enabled() {
            return;
        }
        let Some((channel_id, to)) = frame.kind.rtc_target() else {
            return;
        };
        if to != self.client.author_id() {
            return;
        }
        let key = (guild_id, channel_id);
        if !self.rtc.lock().await.contains_key(&key) {
            self.reconcile_rtc(guild_id, channel_id).await;
        }
        let mut failure = None;
        {
            let mut rtc = self.rtc.lock().await;
            let Some(call) = rtc.get_mut(&key) else {
                return;
            };
            let result = match &frame.kind {
                ControlKind::RtcOffer { sdp, .. } => {
                    call.manager
                        .on_signal(frame.from, RtcSignal::Offer { sdp: sdp.clone() })
                        .await
                }
                ControlKind::RtcAnswer { sdp, .. } => {
                    call.manager
                        .on_signal(frame.from, RtcSignal::Answer { sdp: sdp.clone() })
                        .await
                }
                ControlKind::RtcCandidate { candidate, mid, .. } => {
                    call.manager
                        .on_signal(
                            frame.from,
                            RtcSignal::Candidate {
                                candidate: candidate.clone(),
                                mid: mid.clone(),
                            },
                        )
                        .await
                }
                ControlKind::RtcBye { .. } => {
                    call.manager.remove_peer(frame.from).await;
                    Ok(())
                }
                _ => return,
            };
            if let Err(error) = result {
                failure = Some(format!(
                    "WebRTC signal from {} failed: {error}",
                    frame.from.short()
                ));
            }
        }
        if let Some(message) = failure {
            self.report(
                ErrorClass::Operational,
                Some(guild_id),
                "rtc signalling",
                message,
            );
        }
    }

    /// Pass new mute/deafen/push-to-talk gates to a running call.
    async fn set_audio_state(
        &self,
        guild_id: GuildId,
        channel_id: ChannelId,
        muted: bool,
        deafened: bool,
        push_to_talk: bool,
    ) {
        let audio = self.audio.lock().await;
        if let Some(call) = audio.get(&(guild_id, channel_id)) {
            let _ = call.handle.send(AudioCommand::SetState {
                muted,
                deafened,
                push_to_talk,
            });
        }
    }

    /// Tell a running call whether the push-to-talk key is held.
    async fn set_push_to_talk_held(&self, guild_id: GuildId, channel_id: ChannelId, held: bool) {
        let audio = self.audio.lock().await;
        if let Some(call) = audio.get(&(guild_id, channel_id)) {
            let _ = call.handle.send(AudioCommand::PushToTalkHeld(held));
        }
    }

    /// Silence the local microphone while the push-to-mute key is held.
    async fn set_push_to_mute_held(&self, guild_id: GuildId, channel_id: ChannelId, held: bool) {
        let audio = self.audio.lock().await;
        if let Some(call) = audio.get(&(guild_id, channel_id)) {
            let _ = call.handle.send(AudioCommand::PushToMuteHeld(held));
        }
    }

    /// Set the master output volume (0-200%) on a running call.
    async fn set_output_volume(&self, guild_id: GuildId, channel_id: ChannelId, percent: u16) {
        let audio = self.audio.lock().await;
        if let Some(call) = audio.get(&(guild_id, channel_id)) {
            let _ = call
                .handle
                .send(AudioCommand::SetOutputVolume(f32::from(percent) / 100.0));
        }
    }

    /// Set one remote author's playback volume (0-200%) on a running call.
    async fn set_user_volume(
        &self,
        guild_id: GuildId,
        channel_id: ChannelId,
        author: AuthorId,
        percent: u16,
    ) {
        let audio = self.audio.lock().await;
        if let Some(call) = audio.get(&(guild_id, channel_id)) {
            let _ = call.handle.send(AudioCommand::SetUserVolume {
                author,
                volume: f32::from(percent) / 100.0,
            });
        }
    }

    /// Start or stop the desktop-monitor mix for a running call.
    async fn set_screen_audio(&self, guild_id: GuildId, channel_id: ChannelId, enabled: bool) {
        let audio = self.audio.lock().await;
        if let Some(call) = audio.get(&(guild_id, channel_id)) {
            let _ = call.handle.send(AudioCommand::SetScreenAudio(enabled));
        }
    }

    /// Turn the microphone loopback test on or off for a running call.
    async fn set_mic_test(&self, guild_id: GuildId, channel_id: ChannelId, enabled: bool) {
        let audio = self.audio.lock().await;
        if let Some(call) = audio.get(&(guild_id, channel_id)) {
            let _ = call.handle.send(AudioCommand::SetMicTest(enabled));
        }
    }

    /// The persisted voice-input settings.
    fn voice_input_settings(&self) -> ovvc_ipc::VoiceInputSettings {
        self.voice_input
            .lock()
            .expect("voice input mutex poisoned")
            .clone()
    }

    /// Store the voice-input settings and apply them to every running call.
    ///
    /// The setting is process-wide local state, so a write reaches each local
    /// call rather than one channel. The file is written before the live
    /// command so a restart keeps what the user just chose.
    async fn set_voice_input(
        &self,
        settings: &ovvc_ipc::VoiceInputSettings,
    ) -> Result<(), IpcError> {
        crate::voice_input::save(&self.data_dir, settings)
            .map_err(|error| IpcError::internal(format!("save voice input: {error}")))?;
        *self.voice_input.lock().expect("voice input mutex poisoned") = settings.clone();
        let command = AudioCommand::SetInput {
            mode: audio_input_mode(settings.mode),
            sensitivity: settings.sensitivity_percent,
            noise_gate: settings.noise_gate,
            agc: settings.agc,
            echo_cancellation: settings.echo_cancellation,
            priority_speaker: settings.priority_speaker,
        };
        let audio = self.audio.lock().await;
        for call in audio.values() {
            let _ = call.handle.send(command.clone());
        }
        Ok(())
    }

    /// Whether the stored service for this call is the one that emitted an
    /// event. A stale event from a stopped thread must be ignored, or a late
    /// `Stopped` could retire the replacement service started by a rejoin.
    async fn audio_generation_matches(
        &self,
        guild_id: GuildId,
        channel_id: ChannelId,
        generation: u64,
    ) -> bool {
        self.audio
            .lock()
            .await
            .get(&(guild_id, channel_id))
            .is_some_and(|call| call.generation == generation)
    }

    /// Remove the call's service if it is still `generation`, returning
    /// whether it was removed.
    async fn remove_audio_if_generation(
        &self,
        guild_id: GuildId,
        channel_id: ChannelId,
        generation: u64,
    ) -> bool {
        let mut audio = self.audio.lock().await;
        if audio
            .get(&(guild_id, channel_id))
            .is_some_and(|call| call.generation == generation)
        {
            audio.remove(&(guild_id, channel_id));
            true
        } else {
            false
        }
    }

    /// Handle one event from a call's audio service.
    pub async fn handle_audio_event(&self, envelope: AudioEventEnvelope) {
        let AudioEventEnvelope {
            guild_id,
            channel_id,
            generation,
            event,
        } = envelope;
        match event {
            AudioEvent::Media(packet) => {
                if self
                    .audio_generation_matches(guild_id, channel_id, generation)
                    .await
                    && let Some(call) = self.call_snapshot(guild_id, channel_id).await
                {
                    self.route_media(
                        guild_id,
                        channel_id,
                        packet,
                        MediaDirection::Outgoing,
                        &call,
                    )
                    .await;
                }
            }
            AudioEvent::Speaking(speaking) => {
                if self
                    .audio_generation_matches(guild_id, channel_id, generation)
                    .await
                {
                    self.apply_local_speaking(guild_id, channel_id, speaking)
                        .await;
                }
            }
            AudioEvent::Stats(stats) => {
                self.apply_audio_stats(guild_id, channel_id, generation, stats)
                    .await;
            }
            AudioEvent::Error(message) => {
                // An error does not always end the service: a refused device
                // switch keeps the running engine and emits this event. The
                // service follows a fatal error with `Stopped`, which is what
                // retires the call, so a bad picker choice cannot kill a live
                // call.
                if self
                    .audio_generation_matches(guild_id, channel_id, generation)
                    .await
                {
                    self.report(
                        ErrorClass::Operational,
                        Some(guild_id),
                        "audio service",
                        message,
                    );
                }
            }
            AudioEvent::Stopped => {
                self.remove_audio_if_generation(guild_id, channel_id, generation)
                    .await;
            }
        }
    }

    /// Send one captured packet to the other members of the call, sealed for
    /// each target author.
    ///
    /// The control hub is the source of truth for the roster, so a call that
    /// has ended, or a snapshot that does not name any other member, simply
    /// drops the packet rather than dialling a stale peer. The packet's
    /// payload is replaced with the per-author ciphertext before it is sent;
    /// a target without an installed key is skipped and counted, never sent
    /// plaintext.
    async fn forward_media(
        &self,
        guild_id: GuildId,
        channel_id: ChannelId,
        packet: ovvc_media::MediaPacket,
        call: &VoiceSnapshot,
        exclude: Option<AuthorId>,
    ) {
        let local_author = self.client.author_id();
        // A leaf sends its uplink only to the hub; the hub sends its own
        // voice to every leaf; a mesh sends to every other member. It is the
        // same topology rule the media peer set uses. The hub excludes the
        // author when it forwards that author's video.
        let authors: Vec<AuthorId> = media_peers(call, local_author)
            .into_iter()
            .filter(|author| Some(*author) != exclude)
            .collect();
        if authors.is_empty() {
            return;
        }
        let Some(keyring) = self.call_keyring(guild_id, channel_id).await else {
            self.record_crypto_errors(guild_id, channel_id, authors.len() as u64)
                .await;
            return;
        };
        let mut sealed = Vec::with_capacity(authors.len());
        let mut failed = 0u64;
        match keyring.read() {
            Ok(keys) => {
                for author in &authors {
                    // A peer whose key is installed but not yet confirmed is
                    // mid-handshake, which is normal after a join or restart.
                    // Skip it for this frame instead of counting a crypto
                    // error that the next confirmed frame does not have.
                    if !keys.is_confirmed(*author) {
                        continue;
                    }
                    match keys.encrypt_for(*author, &packet.payload) {
                        Ok(ciphertext) => sealed.push((*author, ciphertext)),
                        Err(_) => failed += 1,
                    }
                }
            }
            Err(_) => failed = authors.len() as u64,
        }
        if failed > 0 {
            self.record_crypto_errors(guild_id, channel_id, failed)
                .await;
        }
        for (author, ciphertext) in sealed {
            let encrypted = match ovvc_media::MediaPacket::new(
                packet.kind,
                packet.call_id,
                packet.author,
                packet.seq,
                packet.timestamp_ms,
                ciphertext,
            ) {
                Ok(encrypted) => encrypted,
                Err(_) => {
                    self.record_crypto_errors(guild_id, channel_id, 1).await;
                    continue;
                }
            };
            // A frame that cannot be sent is superseded by the next one, so
            // the error is counted for the capacity sample rather than raised
            // as a per-packet frontend event.
            self.media_bytes_sent
                .fetch_add(encrypted.payload.len() as u64, Ordering::Relaxed);
            if self
                .client
                .send_media(guild_id, channel_id, encrypted, &[author])
                .is_err()
            {
                self.media_failures.record();
            }
        }
    }

    /// Publish the local speaking indicator when the detector changes.
    ///
    /// Only a change is signed and broadcast, so a steady microphone does not
    /// flood the control session with identical frames.
    async fn apply_local_speaking(&self, guild_id: GuildId, channel_id: ChannelId, speaking: bool) {
        let local_author = self.client.author_id();
        let members = self.members(guild_id);
        let outcome = {
            let mut hub = self.control.lock().await;
            let snapshot = hub.voice_snapshot(guild_id, channel_id, &members, now_ms());
            let Some(mut state) = voice_call(&snapshot, channel_id).and_then(|call| {
                call.members
                    .iter()
                    .find(|member| member.author == local_author)
                    .map(|member| member.state)
            }) else {
                return;
            };
            if state.speaking == speaking {
                return;
            }
            state.speaking = speaking;
            hub.set_voice_state(guild_id, channel_id, &members, state, now_ms())
        };
        match outcome {
            Ok(outcome) => self.broadcast_outcome(outcome).await,
            Err(error) => self.report(
                ErrorClass::Operational,
                Some(guild_id),
                "voice state",
                format!("could not publish the speaking state: {error}"),
            ),
        }
    }

    /// Store and publish one stats sample from a call's audio service.
    async fn apply_audio_stats(
        &self,
        guild_id: GuildId,
        channel_id: ChannelId,
        generation: u64,
        stats: AudioStats,
    ) {
        // The engine keeps a decoder per author it has ever heard, so its own
        // `peers` counter cannot fall when a member leaves. Cap it by the live
        // call roster, which keeps the value meaning "mixed streams" while
        // letting it drop as members leave. One snapshot serves the peer count
        // and the sealed state below, so a sample cannot mix two rosters.
        let local_author = self.client.author_id();
        let call = self.call_snapshot(guild_id, channel_id).await;
        let roster_peers = call.as_ref().map_or(0, |call| {
            call.members
                .iter()
                .filter(|member| member.author != local_author)
                .count()
        });
        // On a hub-role call the mixer, not the mesh engine, decodes each
        // leaf. The engine's `peers` counter is therefore zero on the hub, but
        // the frontend and the verification harness need the number of leaf
        // streams the hub is actually decoding, which is the mixer's non-local
        // source count.
        let mixer_peers = {
            let mixers = self.hub_mixers();
            mixers.get(&(guild_id, channel_id)).map(|state| {
                state
                    .mixer
                    .sources()
                    .filter(|author| *author != local_author)
                    .count()
            })
        };
        // A leaf reports its current media peers, not every author its engine
        // ever decoded. A member that was a direct pair before the third
        // member joined leaves a decoder behind, and the engine's historical
        // counter would then claim two downlinks where the star has one.
        let peers = match mixer_peers {
            Some(count) => count,
            None => match call.as_ref() {
                Some(call) if local_is_hub(call, local_author) => 0,
                Some(call) => media_peers(call, local_author).len(),
                None => stats.peers.min(roster_peers),
            },
        };
        let (transport, rtt_ms, packets_lost, relayed) =
            self.rtc_metrics(guild_id, channel_id).await;
        let (e2ee, epoch, e2ee_errors) =
            self.e2ee_metrics(guild_id, channel_id, call.as_ref()).await;
        let quality = stats.quality.clone();
        let profile = stats.profile;
        let key_confirmed = if let Some(call) = call.as_ref() {
            let media = media_peers(call, local_author);
            if let Some(keyring) = self.call_keyring(guild_id, channel_id).await {
                match keyring.read() {
                    Ok(keys) => {
                        media.is_empty() || media.iter().all(|peer| keys.is_confirmed(*peer))
                    }
                    Err(_) => false,
                }
            } else {
                false
            }
        } else {
            false
        };
        let stats = VoiceAudioStats {
            backend: stats.backend,
            captured: stats.captured,
            packets: stats.packets,
            played: stats.played,
            concealed: stats.concealed,
            lost: stats.lost,
            decode_errors: stats.decode_errors,
            peers,
            xruns: stats.xruns,
            latency_ms: stats.latency_ms,
            peak: stats.peak,
            rms: stats.rms,
            transport,
            rtt_ms,
            packets_lost,
            relayed,
            e2ee,
            epoch,
            e2ee_errors,
            profile: stats.profile,
            allowed_profiles: stats.allowed_profiles,
            downlink_profile: stats.downlink_profile,
            media_key_schedule: ovvc_media::MediaKeySchedule::XWingV2,
            key_confirmed,
        };
        {
            let mut audio = self.audio.lock().await;
            let Some(call) = audio.get_mut(&(guild_id, channel_id)) else {
                return;
            };
            if call.generation != generation {
                // A stopped service's last sample must not overwrite the
                // counters of the service that replaced it.
                return;
            }
            call.last_stats = Some(stats.clone());
            call.quality = quality;
            call.profile = profile;
        }
        self.emit(DaemonEvent::VoiceAudio {
            guild_id,
            channel_id,
            stats,
        });
    }

    /// The call members this daemon currently has a usable transport peer for,
    /// or `None` when the transport has not produced a peer snapshot yet.
    ///
    /// A dead hub stays in the 20-second voice roster after it disappears, so
    /// the roster alone is not a liveness signal. Sealed-state reporting and
    /// the hub's listener set use this to avoid treating a dead member as a
    /// peer that should still have a key.
    async fn live_media_authors(&self, guild_id: GuildId) -> Option<HashSet<AuthorId>> {
        if self.rtc_enabled() {
            let rtc = self.rtc.lock().await;
            let mut live = HashSet::new();
            for ((call_guild, _), call) in rtc.iter() {
                if *call_guild != guild_id {
                    continue;
                }
                for peer in &call.last_stats.peers {
                    if peer.state == "connected" {
                        live.insert(peer.author);
                    }
                }
            }
            return (!live.is_empty()).then_some(live);
        }
        let members = self.client.list_members(guild_id).ok()?;
        let state = self.client.connection_state(guild_id);
        let live: HashSet<AuthorId> = state
            .peers
            .iter()
            .filter_map(|peer| author_for_peer(&peer.to_string(), &members))
            .collect();
        (!live.is_empty()).then_some(live)
    }

    /// The live voice call for one channel, if the local session has it.
    async fn call_snapshot(
        &self,
        guild_id: GuildId,
        channel_id: ChannelId,
    ) -> Option<VoiceSnapshot> {
        let members = self.members(guild_id);
        let snapshot = {
            let mut hub = self.control.lock().await;
            hub.voice_snapshot(guild_id, channel_id, &members, now_ms())
        };
        voice_call(&snapshot, channel_id)
    }

    /// The profiles the local call may choose between right now.
    async fn call_allowed_profiles(&self, guild_id: GuildId, channel_id: ChannelId) -> ProfileSet {
        let ceiling =
            VoiceProfile::from_name(&self.config.audio.profile).unwrap_or(VoiceProfile::Standard);
        match self.call_snapshot(guild_id, channel_id).await {
            Some(call) => {
                allowed_profiles(call.members.iter().map(|member| member.profiles), ceiling)
            }
            None => allowed_profiles([ProfileSet::OPUS], ceiling),
        }
    }

    /// Accept a media frame from the network and hand it to the local engine.
    async fn handle_incoming_media(
        &self,
        guild_id: GuildId,
        channel_id: ChannelId,
        packet: ovvc_media::MediaPacket,
        from: &str,
    ) {
        // With WebRTC selected the libp2p audio path is closed: an incoming
        // audio frame could only be a stale sender. Video uses the libp2p path
        // even when audio uses WebRTC, because the RTC transport is audio-only
        // in this phase.
        if self.rtc_enabled() && packet.kind == MediaKind::Audio {
            return;
        }
        let members = self.client.list_members(guild_id).unwrap_or_default();
        let Some(author) = author_for_peer(from, &members) else {
            return;
        };
        // The transport proves who sent the frame; the packet's own author
        // field is not trusted unless the two agree.
        if author != packet.author {
            return;
        }
        // One snapshot serves both the membership test and the topology test,
        // so a roster change between them cannot let a frame through one and
        // reject it against the other.
        let authors: Vec<AuthorId> = members.iter().map(|member| member.author).collect();
        let snapshot = {
            let mut hub = self.control.lock().await;
            hub.voice_snapshot(guild_id, channel_id, &authors, now_ms())
        };
        let Some(call) = voice_call(&snapshot, channel_id) else {
            return;
        };
        // A guild member outside the call cannot inject audio into it.
        if !call.members.iter().any(|member| member.author == author) {
            return;
        }
        let local_author = self.client.author_id();
        // A star member exchanges media only with its topology neighbour. A
        // leaf that receives a direct leaf-to-leaf frame rejects it before any
        // key or decode work, which is the media-plane half of "no leaf to
        // leaf media".
        if !media_peers(&call, local_author).contains(&author) {
            // A direct leaf-to-leaf frame in a star is a protocol violation.
            // It is dropped before decrypt; it is not a hub health sample.
            return;
        }
        // The payload is ciphertext on the wire. A missing key, wrong epoch,
        // replay or bad tag drops the frame and is counted; it never reaches
        // the decoder as plaintext.
        let Some(packet) = self
            .decrypt_media(guild_id, channel_id, &packet, author)
            .await
        else {
            return;
        };
        self.media_bytes_received
            .fetch_add(packet.payload.len() as u64, Ordering::Relaxed);
        self.route_media(
            guild_id,
            channel_id,
            packet,
            MediaDirection::IncomingLibp2p,
            &call,
        )
        .await;
    }

    // --- star hub media ---------------------------------------------------

    fn hub_mixers(&self) -> std::sync::MutexGuard<'_, HashMap<(GuildId, ChannelId), HubCallState>> {
        self.hub_mix
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Keep the hub mixer's listeners and sources equal to the current call.
    ///
    /// A listener is a leaf that receives a per-listener mix; a source is any
    /// member whose frames feed the mix, including the hub's own microphone.
    /// The mixer is removed when this daemon stops being the hub, which also
    /// stops the local playback path from mixing stale sources.
    fn reconcile_hub_mixer(&self, guild_id: GuildId, call: &VoiceSnapshot, local: AuthorId) {
        let key = (guild_id, call.channel_id);
        let serving = local_is_hub(call, local);
        // Record the transition out of the hub role for the election cooldown.
        {
            let mut duty = self
                .hub_duty
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if serving {
                duty.serving = true;
                duty.stopped_at_ms = None;
            } else if duty.serving {
                duty.serving = false;
                duty.stopped_at_ms = Some(now_ms());
            }
        }
        if !serving {
            self.hub_mixers().remove(&key);
            return;
        }
        let members: HashSet<AuthorId> = call.members.iter().map(|member| member.author).collect();
        let listeners = media_peers(call, local);
        let ceiling =
            VoiceProfile::from_name(&self.config.audio.profile).unwrap_or(VoiceProfile::Standard);
        let allowed = match require_profiles(allowed_profiles(
            call.members.iter().map(|member| member.profiles),
            ceiling,
        )) {
            Ok(allowed) => allowed,
            Err(message) => {
                self.report(ErrorClass::User, Some(guild_id), "voice profile", message);
                self.hub_mixers().remove(&key);
                return;
            }
        };
        let mut mixers = self.hub_mixers();
        if let std::collections::hash_map::Entry::Vacant(entry) = mixers.entry(key) {
            let config = match engine_config(&self.config, allowed, self.effective_audio_profile())
            {
                Ok(config) => config,
                Err(message) => {
                    self.log_only(
                        ErrorClass::Operational,
                        Some(guild_id),
                        "hub mixer",
                        message,
                    );
                    return;
                }
            };
            let mixer = match HubMixer::new(local, &config) {
                Ok(mixer) => mixer,
                Err(error) => {
                    self.log_only(
                        ErrorClass::Operational,
                        Some(guild_id),
                        "hub mixer",
                        format!("could not build the hub mixer: {error}"),
                    );
                    return;
                }
            };
            entry.insert(HubCallState {
                mixer,
                seq: HashMap::new(),
                refused: HashSet::new(),
            });
        }
        let Some(state) = mixers.get_mut(&key) else {
            return;
        };
        if let Err(error) = state.mixer.set_allowed_profiles(allowed, ceiling, now_ms()) {
            self.log_only(
                ErrorClass::Operational,
                Some(guild_id),
                "hub mixer",
                format!("could not apply the profile set: {error}"),
            );
        }
        for listener in &listeners {
            match state.mixer.add_listener(*listener) {
                Ok(ListenerOutcome::Added) | Ok(ListenerOutcome::AlreadyPresent) => {
                    state.refused.remove(listener);
                }
                Ok(ListenerOutcome::AtCapacity) => {
                    if state.refused.insert(*listener) {
                        self.log_only(
                            ErrorClass::Operational,
                            Some(guild_id),
                            "hub mixer",
                            format!(
                                "listener {} was refused: the call already has {} listeners",
                                listener.short(),
                                ovvc_media::pipeline::MAX_SOURCES
                            ),
                        );
                    }
                }
                Err(error) => {
                    self.log_only(
                        ErrorClass::Operational,
                        Some(guild_id),
                        "hub mixer",
                        format!("could not add listener {}: {error}", listener.short()),
                    );
                }
            }
        }
        let registered: Vec<AuthorId> = state.mixer.listeners().collect();
        for listener in registered {
            if !listeners.contains(&listener) {
                state.mixer.remove_listener(listener);
                state.seq.remove(&listener);
                state.refused.remove(&listener);
            }
        }
        let sources: Vec<AuthorId> = state.mixer.sources().collect();
        for source in sources {
            if source != local && !members.contains(&source) {
                state.mixer.remove_source(source);
            }
        }
    }

    /// Feed one decrypted packet into the local hub mixer.
    fn hub_receive(
        &self,
        guild_id: GuildId,
        channel_id: ChannelId,
        packet: &ovvc_media::MediaPacket,
    ) {
        let mut mixers = self.hub_mixers();
        let Some(state) = mixers.get_mut(&(guild_id, channel_id)) else {
            return;
        };
        // A rejected frame is a per-frame condition (an oversized payload or
        // a call above the mixer's source limit), not a health sample. The
        // mixer's own counter records it.
        let _ = state
            .mixer
            .receive(packet.author, packet.seq, packet.payload.clone());
    }

    /// Pump every hub mixer once per frame period.
    ///
    /// This is the hub's media clock: one tick decodes each source once, mixes
    /// the hub's local playback from the leaves, and produces one encoded
    /// frame per listener. It is called by the media ticker in `main.rs`, not
    /// by the control tick, because the output cadence is the Opus frame
    /// period rather than one second.
    pub async fn media_tick(&self) {
        let keys: Vec<(GuildId, ChannelId)> = self.hub_mixers().keys().copied().collect();
        for (guild_id, channel_id) in keys {
            self.pump_hub_call(guild_id, channel_id).await;
        }
    }

    async fn pump_hub_call(&self, guild_id: GuildId, channel_id: ChannelId) {
        let local = self.client.author_id();
        let members = self.members(guild_id);
        let snapshot = {
            let mut hub = self.control.lock().await;
            hub.voice_snapshot(guild_id, channel_id, &members, now_ms())
        };
        let Some(call) = voice_call(&snapshot, channel_id) else {
            self.hub_mixers().remove(&(guild_id, channel_id));
            return;
        };
        if !local_is_hub(&call, local) {
            self.hub_mixers().remove(&(guild_id, channel_id));
            return;
        }
        self.reconcile_hub_mixer(guild_id, &call, local);
        let now = now_ms();
        let (playback, outputs) = {
            let mut mixers = self.hub_mixers();
            let Some(state) = mixers.get_mut(&(guild_id, channel_id)) else {
                return;
            };
            let frame = match state.mixer.pump() {
                Ok(Some(frame)) => frame,
                Ok(None) => return,
                Err(error) => {
                    self.media_failures.record();
                    self.log_only(
                        ErrorClass::Operational,
                        Some(guild_id),
                        "hub mixer",
                        format!("mixer pump failed: {error}"),
                    );
                    return;
                }
            };
            let mut outputs = Vec::with_capacity(frame.listener_frames.len());
            for ListenerFrame {
                listener, payload, ..
            } in frame.listener_frames
            {
                let seq = state.seq.entry(listener).or_insert(0);
                let packet = match ovvc_media::MediaPacket::new(
                    ovvc_media::MediaKind::Audio,
                    CallId::for_channel(channel_id),
                    local,
                    *seq,
                    now,
                    payload,
                ) {
                    Ok(packet) => packet,
                    Err(_) => {
                        self.media_failures.record();
                        continue;
                    }
                };
                *seq = seq.wrapping_add(1);
                outputs.push((listener, packet));
            }
            (frame.local_playback, outputs)
        };

        if let Some(samples) = playback {
            let audio = self.audio.lock().await;
            if let Some(call) = audio.get(&(guild_id, channel_id))
                && !matches!(
                    call.handle.send(AudioCommand::Playback(samples)),
                    Ok(SendOutcome::Delivered)
                )
            {
                // A full or closed queue loses the hub's local playback for
                // this tick; count it like any other media drop.
                self.media_failures.record();
            }
        }

        for (listener, packet) in outputs {
            if self.udp_enabled() {
                self.send_udp_audio_to(guild_id, channel_id, &packet, listener)
                    .await;
            } else if self.rtc_enabled() {
                self.send_rtc_media_to(guild_id, channel_id, &packet, listener)
                    .await;
            } else {
                self.send_sealed_media_to(guild_id, channel_id, &packet, listener)
                    .await;
            }
        }
    }

    /// Send one encoded audio packet to every current UDP media peer.
    async fn send_udp_audio(
        &self,
        guild_id: GuildId,
        channel_id: ChannelId,
        call: &VoiceSnapshot,
        packet: &ovvc_media::MediaPacket,
    ) {
        let local = self.client.author_id();
        let allowed: HashSet<AuthorId> = media_peers(call, local).into_iter().collect();
        let handles: Vec<ovvc_rtc::udp_media::UdpMediaHandle> = {
            let udp = self.udp.lock().await;
            udp.get(&(guild_id, channel_id))
                .map(|udp_call| {
                    udp_call
                        .peers
                        .iter()
                        .filter(|(author, peer)| allowed.contains(author) && peer.handle.is_some())
                        .filter_map(|(_, peer)| peer.handle.clone())
                        .collect()
                })
                .unwrap_or_default()
        };
        let timestamp_48k = packet.timestamp_ms.saturating_mul(48) as u32;
        for handle in handles {
            let _ = handle.try_send_audio(timestamp_48k, packet.payload.clone());
        }
    }

    /// Send one encoded audio packet to one UDP media peer.
    async fn send_udp_audio_to(
        &self,
        guild_id: GuildId,
        channel_id: ChannelId,
        packet: &ovvc_media::MediaPacket,
        target: AuthorId,
    ) {
        let handle = {
            let udp = self.udp.lock().await;
            udp.get(&(guild_id, channel_id))
                .and_then(|call| call.peers.get(&target))
                .and_then(|peer| peer.handle.clone())
        };
        if let Some(handle) = handle {
            let timestamp_48k = packet.timestamp_ms.saturating_mul(48) as u32;
            let _ = handle.try_send_audio(timestamp_48k, packet.payload.clone());
        }
    }

    /// Send one encoded packet to `target` over the libp2p path, sealing it
    /// with that target's pairwise key.
    async fn send_sealed_media_to(
        &self,
        guild_id: GuildId,
        channel_id: ChannelId,
        packet: &ovvc_media::MediaPacket,
        target: AuthorId,
    ) {
        let Some(keyring) = self.call_keyring(guild_id, channel_id).await else {
            self.record_crypto_errors(guild_id, channel_id, 1).await;
            return;
        };
        let sealed = match keyring.read() {
            Ok(keys) => {
                // Waiting for the peer's confirmation is normal; skip this
                // frame silently rather than counting a crypto error.
                if !keys.is_confirmed(target) {
                    return;
                }
                keys.encrypt_for(target, &packet.payload)
            }
            Err(_) => Err(CryptoError::NoPeerKey),
        };
        let ciphertext = match sealed {
            Ok(ciphertext) => ciphertext,
            Err(_) => {
                self.record_crypto_errors(guild_id, channel_id, 1).await;
                return;
            }
        };
        let encrypted = match ovvc_media::MediaPacket::new(
            packet.kind,
            packet.call_id,
            packet.author,
            packet.seq,
            packet.timestamp_ms,
            ciphertext,
        ) {
            Ok(encrypted) => encrypted,
            Err(_) => {
                self.record_crypto_errors(guild_id, channel_id, 1).await;
                return;
            }
        };
        self.media_bytes_sent
            .fetch_add(encrypted.payload.len() as u64, Ordering::Relaxed);
        if self
            .client
            .send_media(guild_id, channel_id, encrypted, &[target])
            .is_err()
        {
            self.media_failures.record();
        }
    }

    /// Send one encoded packet to `target` over WebRTC. The manager seals it
    /// for the target, so the payload passed here is still plaintext Opus.
    async fn send_rtc_media_to(
        &self,
        guild_id: GuildId,
        channel_id: ChannelId,
        packet: &ovvc_media::MediaPacket,
        target: AuthorId,
    ) {
        let confirmed = self
            .confirmed_rtc_targets(guild_id, channel_id, [target])
            .await;
        let rtc = self.rtc.lock().await;
        let Some(call) = rtc.get(&(guild_id, channel_id)) else {
            return;
        };
        let targets = match confirmed {
            Some(targets) => targets,
            // No readable keyring: let the transport report the failure.
            None => vec![target],
        };
        if targets.is_empty() {
            return;
        }
        if call.manager.send_audio_to(packet, &targets).await.is_err() {
            self.media_failures.record();
        }
    }

    /// Read the real capacity sample the election will advertise.
    ///
    /// WebRTC exposes RTP byte counters and RTT, so the transport fields come
    /// from the last peer snapshot. The libp2p path has no such counters, so
    /// the daemon's own payload counters stand in; CPU, memory, active calls,
    /// uptime and failures are the same on both.
    async fn sample_capacity(&self) -> Priority {
        let (rtt_ms, packets_lost, bytes_sent, bytes_received) = if self.rtc_enabled() {
            let rtc = self.rtc.lock().await;
            let mut rtt = 0u32;
            let mut lost = 0i64;
            let mut sent = 0u64;
            let mut received = 0u64;
            for call in rtc.values() {
                for peer in &call.last_stats.peers {
                    rtt = rtt.max(peer.rtt_ms);
                    lost = lost.saturating_add(peer.packets_lost);
                    sent = sent.saturating_add(peer.bytes_sent);
                    received = received.saturating_add(peer.bytes_received);
                }
            }
            (rtt, lost, sent, received)
        } else {
            (
                0,
                0,
                self.media_bytes_sent.load(Ordering::Relaxed),
                self.media_bytes_received.load(Ordering::Relaxed),
            )
        };
        let active_calls = self.audio.lock().await.len().min(u8::MAX as usize) as u8;
        let (member_count, connected) = self.media_reachability().await;
        let hub_cooldown_ms = {
            let duty = self
                .hub_duty
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            match duty.stopped_at_ms {
                Some(at) => HUB_COOLDOWN_MS
                    .saturating_sub(now_ms().saturating_sub(at))
                    .min(u64::from(u32::MAX)) as u32,
                None => 0,
            }
        };
        let input = SampleInput {
            transport: TransportSample {
                rtt_ms,
                packets_lost,
                bytes_sent,
                bytes_received,
            },
            active_calls,
            failures: self.media_failures.total(),
            uptime_secs: now_unix().saturating_sub(self.started_at),
            member_count,
            connected,
            hub_cooldown_ms,
        };
        let mut sampler = self
            .capacity
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        sampler.sample(now_ms(), input)
    }

    /// Media peers this daemon knows about and whether any transport peer is
    /// live at all.
    ///
    /// The set is the topology's direct peers, not every call member: a star
    /// leaf is intentionally not connected to the other leaves, so counting
    /// them would mark every leaf unreachable.
    async fn media_reachability(&self) -> (u8, bool) {
        let mut keys: HashSet<(GuildId, ChannelId)> =
            self.audio.lock().await.keys().copied().collect();
        keys.extend(self.rtc.lock().await.keys().copied());
        keys.extend(self.crypto.lock().await.keys().copied());
        let local = self.client.author_id();
        let mut peers: HashSet<AuthorId> = HashSet::new();
        let mut guilds: HashSet<GuildId> = HashSet::new();
        for (guild_id, channel_id) in keys {
            if let Some(call) = self.call_snapshot(guild_id, channel_id).await {
                guilds.insert(guild_id);
                peers.extend(media_peers(&call, local));
            }
        }
        let mut connected = false;
        for guild_id in guilds {
            if let Some(authors) = self.live_media_authors(guild_id).await
                && !authors.is_empty()
            {
                connected = true;
            }
        }
        (peers.len().min(u8::MAX as usize) as u8, connected)
    }

    // --- request dispatch ------------------------------------------------

    /// Resolve a message body through the plugin command hook.
    ///
    /// A body that does not start with `/`, or a daemon with no plugin
    /// directory configured, is returned unchanged as [`CommandAction::Pass`],
    /// so a stock daemon behaves exactly as before. When the runtime is active
    /// and the body is a slash command, a plugin may ask for a reaction; the
    /// result is [`CommandAction::React`]. There is no variant that carries a
    /// message body, so this path cannot post text.
    ///
    /// The blocking host call runs on `spawn_blocking`, so a sleeping plugin
    /// cannot park a tokio worker. A timeout disables the plugin and the
    /// command falls through to "unknown command".
    async fn resolve_plugin_command(
        &self,
        guild_id: GuildId,
        channel_id: ChannelId,
        body: &str,
    ) -> Result<CommandAction, IpcError> {
        if !self.plugins.is_active() {
            return Ok(CommandAction::Pass(body.to_string()));
        }
        let Some(command) = parse_slash(body) else {
            return Ok(CommandAction::Pass(body.to_string()));
        };
        let request = CommandRequest {
            author: self.client.author_id().to_string(),
            channel: channel_id.to_string(),
            name: command.name.clone(),
            args: command.args,
        };
        let outcome = self.plugins.command(request).await;
        if let Some(reaction) = outcome.reaction {
            return Ok(CommandAction::React(reaction));
        }
        if let Some(reason) = outcome.reason {
            self.log_only(
                ErrorClass::Operational,
                Some(guild_id),
                "plugin command",
                reason,
            );
        }
        Err(IpcError::invalid(format!(
            "unknown command: /{}",
            command.name
        )))
    }

    pub async fn dispatch(&self, op: Op) -> Result<Reply, IpcError> {
        match op {
            Op::Identity => Ok(self.identity_reply()),
            Op::Status => Ok(Reply::Status(self.status())),
            Op::ListGuilds => Ok(Reply::Guilds(self.client.list_guilds().map_err(to_ipc)?)),
            Op::GetGuild { guild_id } => Ok(Reply::Guild(
                self.client.get_guild(guild_id).map_err(to_ipc)?,
            )),
            Op::CreateGuild { name } => Ok(Reply::GuildCreated(
                self.client.create_guild(&name).map_err(to_ipc)?,
            )),
            Op::ListChannels { guild_id } => Ok(Reply::Channels(
                self.client.list_channels(guild_id).map_err(to_ipc)?,
            )),
            Op::CreateChannel { guild_id, name } => Ok(Reply::Channel(
                self.client
                    .create_channel(guild_id, &name)
                    .map_err(to_ipc)?,
            )),
            Op::CreateChannelIn {
                guild_id,
                name,
                kind,
                parent,
            } => Ok(Reply::Channel(
                self.client
                    .create_channel_in(guild_id, &name, kind, parent)
                    .map_err(to_ipc)?,
            )),
            Op::CreateCategory { guild_id, name } => Ok(Reply::Category(
                self.client
                    .create_category(guild_id, &name)
                    .map_err(to_ipc)?,
            )),
            Op::RenameChannel {
                guild_id,
                channel_id,
                name,
            } => {
                self.client
                    .rename_channel(guild_id, channel_id, &name)
                    .map_err(to_ipc)?;
                Ok(Reply::Unit)
            }
            Op::MoveChannel {
                guild_id,
                channel_id,
                parent,
            } => {
                self.client
                    .move_channel(guild_id, channel_id, parent)
                    .map_err(to_ipc)?;
                Ok(Reply::Unit)
            }
            Op::ChannelTree { guild_id } => Ok(Reply::ChannelTree(ChannelTreeDto {
                categories: self.client.list_categories(guild_id).map_err(to_ipc)?,
                channels: self.client.list_channel_views(guild_id).map_err(to_ipc)?,
            })),
            Op::NotificationSettings => {
                Ok(Reply::NotificationSettings(self.notification_settings()))
            }
            Op::SetDesktopNotifications { enabled } => {
                self.update_notification_settings(|settings| settings.desktop = enabled)?;
                Ok(Reply::Unit)
            }
            Op::SetDoNotDisturb { enabled } => {
                self.update_notification_settings(|settings| settings.dnd = enabled)?;
                Ok(Reply::Unit)
            }
            Op::SetQuietHours { quiet_hours } => {
                self.update_notification_settings(|settings| settings.quiet_hours = quiet_hours)?;
                Ok(Reply::Unit)
            }
            Op::SetChannelMuted { channel_id, muted } => {
                self.update_notification_settings(|settings| {
                    toggle_id(&mut settings.muted_channels, channel_id, muted);
                })?;
                Ok(Reply::Unit)
            }
            Op::SetGuildMuted { guild_id, muted } => {
                self.update_notification_settings(|settings| {
                    toggle_id(&mut settings.muted_guilds, guild_id, muted);
                })?;
                Ok(Reply::Unit)
            }
            Op::ListMembers { guild_id } => Ok(Reply::Members(
                self.client.list_members(guild_id).map_err(to_ipc)?,
            )),
            Op::SetDisplayName {
                guild_id,
                display_name,
            } => {
                self.client
                    .set_display_name(guild_id, &display_name)
                    .map_err(to_ipc)?;
                Ok(Reply::Unit)
            }
            Op::SetProfile {
                guild_id,
                about,
                pronouns,
                links,
                avatar,
            } => Ok(Reply::Event(
                self.client
                    .set_profile(guild_id, &about, &pronouns, &links, avatar)
                    .map_err(to_ipc)?,
            )),
            Op::GetMember { guild_id, author } => Ok(Reply::Member(
                self.client
                    .member_profile(guild_id, author)
                    .map_err(to_ipc)?,
            )),
            Op::OpenDirectMessage { context, peer } => {
                self.dm_privacy_check(Some(context), peer)?;
                let guild = self
                    .client
                    .open_direct_message(context, peer)
                    .await
                    .map_err(to_ipc)?;
                // The client started the DM node with the addresses it knew
                // in the context guild. Remember the guild as online so a
                // daemon restart resumes it on the default bind; mDNS and the
                // guild's DHT record are how it finds the peer again.
                let guild_id = guild.id;
                self.network
                    .lock()
                    .expect("network state mutex poisoned")
                    .entry(guild_id);
                self.mark_session_online(guild_id);
                self.remember_online(SavedNetwork::new(
                    guild_id,
                    true,
                    &NetworkOptionsDto::default(),
                ));
                Ok(Reply::GuildCreated(guild))
            }
            Op::ListDirectMessages => Ok(Reply::DirectMessages(
                self.client.list_direct_messages().map_err(to_ipc)?,
            )),
            Op::DeleteGuild { guild_id } => {
                self.stop_guild_calls(guild_id).await;
                let result = self.client.delete_guild(guild_id);
                // Cleanup is unconditional: a store failure after the log was
                // removed must not leave a live node or saved online intent.
                self.network
                    .lock()
                    .expect("network state mutex poisoned")
                    .remove(guild_id);
                self.forget_guild(guild_id);
                self.mark_session_offline(guild_id);
                result.map_err(to_ipc)?;
                Ok(Reply::Unit)
            }
            Op::LeaveGuild { guild_id } => {
                self.stop_guild_calls(guild_id).await;
                self.client.leave_guild(guild_id).map_err(to_ipc)?;
                self.client.disconnect(guild_id);
                self.network
                    .lock()
                    .expect("network state mutex poisoned")
                    .remove(guild_id);
                // A guild that was left must not be dialled again on the next
                // start just because it was online when the person left it,
                // nor by a resume that is still running right now.
                self.forget_guild(guild_id);
                self.mark_session_offline(guild_id);
                Ok(Reply::Unit)
            }
            Op::AdoptRoster { guild_id } => {
                // The store enforces founder-only and idempotency, so its
                // error is the useful one: "only the founder ... may adopt" or
                // "commune ... not found". Mapping it through `to_ipc` keeps
                // both the text and the taxonomy class.
                let event = self.client.adopt_roster(guild_id).map_err(to_ipc)?;
                Ok(Reply::OptionalEvent(event))
            }
            Op::EventsAfter {
                guild_id,
                cursor,
                limit,
            } => Ok(Reply::HistoryPage(
                self.client
                    .events_since(guild_id, cursor, limit.min(MAX_PAGE))
                    .map_err(to_ipc)?,
            )),
            Op::ChannelEventsAfter {
                guild_id,
                channel_id,
                cursor,
                limit,
            } => Ok(Reply::HistoryPage(
                self.client
                    .channel_events_after(guild_id, channel_id, cursor, limit.min(MAX_PAGE))
                    .map_err(to_ipc)?,
            )),
            Op::ReadCursor {
                guild_id,
                channel_id,
            } => {
                let author = self.client.author_id();
                Ok(Reply::ReadCursor {
                    cursor: self
                        .client
                        .read_cursor(guild_id, channel_id, author)
                        .map_err(to_ipc)?,
                })
            }
            Op::Permissions {
                guild_id,
                channel_id,
            } => Ok(Reply::Permissions {
                bits: self
                    .client
                    .permissions(guild_id, channel_id)
                    .map_err(to_ipc)?,
            }),
            Op::CreateThread {
                guild_id,
                name,
                parent_message,
            } => Ok(Reply::Channel(
                self.client
                    .create_thread(guild_id, &name, parent_message)
                    .map_err(to_ipc)?,
            )),
            Op::ListThreads {
                guild_id,
                parent_channel,
                parent_message,
            } => Ok(Reply::Threads(
                self.client
                    .list_threads(guild_id, parent_channel, parent_message)
                    .map_err(to_ipc)?,
            )),
            Op::RoleWrite { guild_id, write } => {
                // The client/store path signs as the local identity and runs
                // the ordinary local gate, so a refusal is the gate's classed
                // error and nothing is partially applied. A clear answers
                // `Unit`; every other variant returns the event it wrote.
                let clears = matches!(&write, ovvc_ipc::RoleWrite::OverrideClear { .. });
                let event = self.client.role_write(guild_id, write).map_err(to_ipc)?;
                match (clears, event) {
                    (false, Some(event)) => Ok(Reply::Event(event)),
                    _ => Ok(Reply::Unit),
                }
            }
            Op::Moderation { guild_id, action } => Ok(Reply::Event(
                self.client.moderation(guild_id, action).map_err(to_ipc)?,
            )),
            Op::ModerationState { guild_id } => Ok(Reply::ModerationState(
                self.client.moderation_state(guild_id).map_err(to_ipc)?,
            )),
            Op::EmojiWrite { guild_id, write } => Ok(Reply::Event(
                self.client.emoji_write(guild_id, write).map_err(to_ipc)?,
            )),
            Op::EmojiList { guild_id } => Ok(Reply::Emojis(
                self.client.list_emojis(guild_id).map_err(to_ipc)?,
            )),
            Op::GetVideoOptions => Ok(Reply::VideoOptions(self.video_options())),
            Op::SetVideoOptions { options } => self
                .set_video_options(options)
                .await
                .map(Reply::VideoOptions)
                .map_err(IpcError::invalid),
            Op::GetVideoStatus {
                guild_id,
                channel_id,
            } => Ok(Reply::VideoStatus(
                self.video_status
                    .lock()
                    .expect("video status mutex poisoned")
                    .get(&(guild_id, channel_id))
                    .cloned(),
            )),
            Op::ListFriends => Ok(Reply::Friends(self.friend_entries())),
            Op::GetSocialSettings => Ok(Reply::SocialSettings(self.social_settings())),
            Op::SetSocialSettings { settings } => {
                self.set_social_settings(settings)?;
                Ok(Reply::SocialSettings(self.social_settings()))
            }
            Op::SendFriendRequest { guild_id, peer } => {
                let event = self
                    .client
                    .send_friend_request(guild_id, peer)
                    .map_err(to_ipc)?;
                self.emit_friends_if_changed(self.apply_social_event(&event));
                Ok(Reply::Event(event))
            }
            Op::RespondFriendRequest {
                guild_id,
                peer,
                accepted,
            } => {
                let event = self
                    .client
                    .respond_friend_request(guild_id, peer, accepted)
                    .map_err(to_ipc)?;
                self.emit_friends_if_changed(self.apply_social_event(&event));
                Ok(Reply::Event(event))
            }
            Op::BlockPeer { peer } => {
                self.set_peer_blocked(peer, true)?;
                Ok(Reply::Friends(self.friend_entries()))
            }
            Op::UnblockPeer { peer } => {
                self.set_peer_blocked(peer, false)?;
                Ok(Reply::Friends(self.friend_entries()))
            }
            Op::History {
                guild_id,
                channel_id,
                limit,
            } => Ok(Reply::Events(
                self.client
                    .history(guild_id, channel_id, limit.min(MAX_PAGE))
                    .map_err(to_ipc)?,
            )),
            Op::HistoryBefore {
                guild_id,
                channel_id,
                cursor,
                limit,
            } => Ok(Reply::HistoryPage(
                self.client
                    .history_before(guild_id, channel_id, cursor, limit.min(MAX_PAGE))
                    .map_err(to_ipc)?,
            )),
            Op::GetEvent { guild_id, event_id } => Ok(Reply::OptionalEvent(
                self.client.get_event(guild_id, event_id).map_err(to_ipc)?,
            )),
            Op::PostMessage {
                guild_id,
                channel_id,
                body,
            } => {
                // A slash command is resolved by the plugin hook. A plugin can
                // only ask for a reaction, and a plain post has no message to
                // react to, so an active plugin command here is an error. It
                // never posts text on a plugin's behalf.
                match self
                    .resolve_plugin_command(guild_id, channel_id, &body)
                    .await?
                {
                    CommandAction::Pass(body) => Ok(Reply::Event(
                        self.client
                            .post_message(guild_id, channel_id, &body)
                            .map_err(to_ipc)?,
                    )),
                    CommandAction::React(_) => Err(IpcError::invalid(
                        "plugin commands can only react; reply to a message to let one react",
                    )),
                }
            }
            Op::PostMessageFull {
                guild_id,
                channel_id,
                body,
                reply_to,
                mentions,
            } => match self
                .resolve_plugin_command(guild_id, channel_id, &body)
                .await?
            {
                CommandAction::Pass(body) => Ok(Reply::Event(
                    self.client
                        .post_message_full(guild_id, channel_id, &body, reply_to, &mentions)
                        .map_err(to_ipc)?,
                )),
                CommandAction::React(emoji) => {
                    let target = reply_to.ok_or_else(|| {
                        IpcError::invalid(
                            "plugin commands can only react; reply to a message to let one react",
                        )
                    })?;
                    // The existing reaction path signs as the local identity,
                    // which is the invoking user, and applies its own checks.
                    Ok(Reply::Event(
                        self.client
                            .add_reaction(guild_id, target, &emoji)
                            .map_err(to_ipc)?,
                    ))
                }
            },
            Op::PostMessageRich {
                guild_id,
                channel_id,
                body,
                reply_to,
                mentions,
                attachments,
            } => match self
                .resolve_plugin_command(guild_id, channel_id, &body)
                .await?
            {
                CommandAction::Pass(body) => Ok(Reply::Event(
                    self.client
                        .post_message_rich(
                            guild_id,
                            channel_id,
                            &body,
                            reply_to,
                            &mentions,
                            &attachments,
                        )
                        .map_err(to_ipc)?,
                )),
                CommandAction::React(emoji) => {
                    let target = reply_to.ok_or_else(|| {
                        IpcError::invalid(
                            "plugin commands can only react; reply to a message to let one react",
                        )
                    })?;
                    Ok(Reply::Event(
                        self.client
                            .add_reaction(guild_id, target, &emoji)
                            .map_err(to_ipc)?,
                    ))
                }
            },
            Op::PutBlob { bytes } => {
                Ok(Reply::BlobId(self.client.put_blob(&bytes).map_err(to_ipc)?))
            }
            Op::GetBlob { hash } => Ok(Reply::Blob(self.client.get_blob(hash).map_err(to_ipc)?)),
            Op::HasBlob { hash } => Ok(Reply::Bool(self.client.has_blob(hash).map_err(to_ipc)?)),
            Op::FetchBlob { guild_id, hash } => Ok(Reply::Blob(Some(
                self.client
                    .fetch_blob(guild_id, hash)
                    .await
                    .map_err(to_ipc)?,
            ))),
            Op::EditMessage {
                guild_id,
                target,
                body,
            } => Ok(Reply::Event(
                self.client
                    .edit_message(guild_id, target, &body)
                    .map_err(to_ipc)?,
            )),
            Op::DeleteMessage { guild_id, target } => Ok(Reply::Event(
                self.client
                    .delete_message(guild_id, target)
                    .map_err(to_ipc)?,
            )),
            Op::AddReaction {
                guild_id,
                target,
                emoji,
            } => Ok(Reply::Event(
                self.client
                    .add_reaction(guild_id, target, &emoji)
                    .map_err(to_ipc)?,
            )),
            Op::RemoveReaction {
                guild_id,
                target,
                emoji,
            } => Ok(Reply::Event(
                self.client
                    .remove_reaction(guild_id, target, &emoji)
                    .map_err(to_ipc)?,
            )),
            Op::MarkRead {
                guild_id,
                channel_id,
                event_id,
            } => Ok(Reply::Event(
                self.client
                    .mark_read(guild_id, channel_id, event_id)
                    .map_err(to_ipc)?,
            )),
            Op::UnreadCounts { guild_id } => Ok(Reply::Unread(
                self.client.unread_counts(guild_id).map_err(to_ipc)?,
            )),
            Op::Search {
                guild_id,
                query,
                limit,
            } => Ok(Reply::Search(
                self.client
                    .search(guild_id, &query, limit)
                    .map_err(to_ipc)?
                    .into_iter()
                    .filter_map(|hit| search_hit(guild_id, hit))
                    .collect(),
            )),
            Op::CreateInvite {
                guild_id,
                peers,
                expires_in_secs,
            } => {
                // An invite with no address cannot be dialled by anyone, so
                // minting one only hands the user a dead code. Refuse here as
                // well as in the GUI, because the CLI talks to this op too.
                let dialable: Vec<String> = peers
                    .into_iter()
                    .filter(|address| {
                        !address.contains("/ip4/0.0.0.0/") && !address.contains("/ip6/::/")
                    })
                    .collect();
                if dialable.is_empty() {
                    return Err(IpcError::invalid(
                        "an invite needs at least one dialable address; go online first",
                    ));
                }
                Ok(Reply::Invite(
                    self.client
                        .create_invite(guild_id, dialable, expires_in_secs)
                        .map_err(to_ipc)?,
                ))
            }
            Op::JoinGuild { invite, options } => {
                let invite = Invite::decode(&invite).map_err(IpcError::from)?;
                // The invite's addresses are appended to `options` by the
                // client for this call only; save the union so a restart can
                // dial the inviter again without a fresh code.
                let mut intent = SavedNetwork::new(invite.body.guild_id, true, &options);
                for address in &invite.body.addresses {
                    if !intent.dial.contains(address) {
                        intent.dial.push(address.clone());
                    }
                }
                let listen = options.listen.clone();
                let options = network_options(options)?;
                let guild = self
                    .client
                    .join_guild(&invite, options)
                    .await
                    .map_err(to_ipc)?;
                let guild_id = guild.id;
                self.warn_if_firewall_blocks(Some(guild_id), &listen);
                self.network
                    .lock()
                    .expect("network state mutex poisoned")
                    .entry(guild_id);
                self.mark_session_online(guild_id);
                self.remember_online(intent);
                Ok(Reply::Guild(Some(guild)))
            }
            Op::Connect { guild_id, options } => {
                let intent = SavedNetwork::new(guild_id, true, &options);
                let listen = options.listen.clone();
                let options = network_options(options)?;
                self.client
                    .connect(guild_id, options)
                    .await
                    .map_err(to_ipc)?;
                self.warn_if_firewall_blocks(Some(guild_id), &listen);
                self.network
                    .lock()
                    .expect("network state mutex poisoned")
                    .entry(guild_id);
                self.mark_session_online(guild_id);
                self.remember_online(intent);
                Ok(Reply::Unit)
            }
            Op::Disconnect { guild_id } => {
                self.stop_guild_calls(guild_id).await;
                self.client.disconnect(guild_id);
                self.network
                    .lock()
                    .expect("network state mutex poisoned")
                    .remove(guild_id);
                // The saved intent stays (the next start rejoins), but resume
                // must not put this guild back up during this session.
                self.mark_session_offline(guild_id);
                Ok(Reply::Unit)
            }
            Op::ConnectionState { guild_id } => {
                Ok(Reply::Connection(self.connection_state(guild_id)))
            }
            Op::Lookup { guild_id, author } => {
                self.client.lookup(guild_id, author).map_err(to_ipc)?;
                Ok(Reply::Unit)
            }
            Op::SetTyping {
                guild_id,
                channel_id,
                typing,
            } => {
                let members = self.members(guild_id);
                let outcome = {
                    let mut hub = self.control.lock().await;
                    hub.set_typing(
                        guild_id,
                        SessionId::for_guild(guild_id),
                        &members,
                        channel_id,
                        typing,
                        now_ms(),
                    )
                    .map_err(control_error)?
                };
                self.broadcast_outcome(outcome).await;
                Ok(Reply::Unit)
            }
            Op::SetPresence { guild_id, status } => {
                let members = self.members(guild_id);
                let outcome = {
                    let mut hub = self.control.lock().await;
                    hub.set_presence(
                        guild_id,
                        SessionId::for_guild(guild_id),
                        &members,
                        status,
                        now_ms(),
                    )
                    .map_err(control_error)?
                };
                self.broadcast_outcome(outcome).await;
                Ok(Reply::Unit)
            }
            Op::ControlSnapshot {
                guild_id,
                session_id,
            } => {
                let members = self.members(guild_id);
                let mut hub = self.control.lock().await;
                Ok(Reply::Control(hub.snapshot(
                    guild_id,
                    session_id,
                    &members,
                    now_ms(),
                )))
            }
            Op::ControlJoin {
                guild_id,
                session_id,
                display_name,
            } => {
                let members = self.members(guild_id);
                let outcome = {
                    let mut hub = self.control.lock().await;
                    hub.join(guild_id, session_id, &members, &display_name, now_ms())
                        .map_err(control_error)?
                };
                let snapshot = outcome.snapshot.clone();
                self.broadcast_outcome(outcome).await;
                Ok(Reply::Control(snapshot))
            }
            Op::ControlLeave {
                guild_id,
                session_id,
            } => {
                let members = self.members(guild_id);
                let outcome = {
                    let mut hub = self.control.lock().await;
                    hub.leave(guild_id, session_id, &members, now_ms())
                        .map_err(control_error)?
                };
                let snapshot = outcome.snapshot.clone();
                self.broadcast_outcome(outcome).await;
                Ok(Reply::Control(snapshot))
            }
            Op::VoiceJoin {
                guild_id,
                channel_id,
                muted,
                deafened,
                push_to_talk,
            } => self
                .join_voice_call(guild_id, channel_id, muted, deafened, push_to_talk)
                .await
                .map(Reply::Voice),
            Op::StartDmCall { guild_id } => {
                if let Some(peer) = self.client.direct_peer(guild_id).map_err(to_ipc)? {
                    self.dm_privacy_check(None, peer)?;
                }
                let channel_id = self.ensure_dm_call_channel(guild_id)?;
                let snapshot = self
                    .join_voice_call(guild_id, channel_id, false, false, false)
                    .await?
                    .ok_or_else(|| {
                        IpcError::unsupported("the direct call produced no snapshot".to_string())
                    })?;
                Ok(Reply::DmCall {
                    channel_id,
                    snapshot,
                })
            }
            Op::VoiceLeave {
                guild_id,
                channel_id,
            } => {
                if !self.is_voice_channel(guild_id, channel_id)? {
                    return Err(IpcError::invalid("not a voice channel"));
                }
                let members = self.members(guild_id);
                let outcome = {
                    let mut hub = self.control.lock().await;
                    hub.voice_leave(guild_id, channel_id, &members, now_ms())
                        .map_err(control_error)?
                };
                let snapshot = voice_call(&outcome.snapshot, channel_id);
                self.broadcast_outcome(outcome).await;
                self.stop_call(guild_id, channel_id).await;
                Ok(Reply::Voice(snapshot))
            }
            Op::SetVoiceState {
                guild_id,
                channel_id,
                muted,
                deafened,
                push_to_talk,
                speaking,
                video,
                screen_share,
            } => {
                if !self.is_voice_channel(guild_id, channel_id)? {
                    return Err(IpcError::invalid("not a voice channel"));
                }
                let members = self.members(guild_id);
                let state = ovvc_control::VoiceMemberState {
                    muted,
                    deafened,
                    push_to_talk,
                    speaking,
                    video,
                    screen_share,
                };
                let outcome = {
                    let mut hub = self.control.lock().await;
                    hub.set_voice_state(guild_id, channel_id, &members, state, now_ms())
                        .map_err(control_error)?
                };
                let snapshot = voice_call(&outcome.snapshot, channel_id);
                self.broadcast_outcome(outcome).await;
                self.set_audio_state(guild_id, channel_id, muted, deafened, push_to_talk)
                    .await;
                Ok(Reply::Voice(snapshot))
            }
            Op::SetPushToTalkHeld {
                guild_id,
                channel_id,
                held,
            } => {
                if !self.is_voice_channel(guild_id, channel_id)? {
                    return Err(IpcError::invalid("not a voice channel"));
                }
                self.set_push_to_talk_held(guild_id, channel_id, held).await;
                Ok(Reply::Unit)
            }
            Op::SetPushToMuteHeld {
                guild_id,
                channel_id,
                held,
            } => {
                if !self.is_voice_channel(guild_id, channel_id)? {
                    return Err(IpcError::invalid("not a voice channel"));
                }
                self.set_push_to_mute_held(guild_id, channel_id, held).await;
                Ok(Reply::Unit)
            }
            Op::SetOutputVolume {
                guild_id,
                channel_id,
                volume_percent,
            } => {
                if volume_percent > 200 {
                    return Err(IpcError::invalid("output volume must be 0-200%"));
                }
                if !self.is_voice_channel(guild_id, channel_id)? {
                    return Err(IpcError::invalid("not a voice channel"));
                }
                self.set_output_volume(guild_id, channel_id, volume_percent)
                    .await;
                Ok(Reply::Unit)
            }
            Op::SetUserVolume {
                guild_id,
                channel_id,
                author,
                volume_percent,
            } => {
                if volume_percent > 200 {
                    return Err(IpcError::invalid("user volume must be 0-200%"));
                }
                if !self.is_voice_channel(guild_id, channel_id)? {
                    return Err(IpcError::invalid("not a voice channel"));
                }
                self.set_user_volume(guild_id, channel_id, author, volume_percent)
                    .await;
                Ok(Reply::Unit)
            }
            Op::SetMicTest {
                guild_id,
                channel_id,
                enabled,
            } => {
                if !self.is_voice_channel(guild_id, channel_id)? {
                    return Err(IpcError::invalid("not a voice channel"));
                }
                self.set_mic_test(guild_id, channel_id, enabled).await;
                Ok(Reply::Unit)
            }
            Op::GetVoiceInput => Ok(Reply::VoiceInput(self.voice_input_settings())),
            Op::SetVoiceInput { settings } => {
                settings.validate().map_err(IpcError::invalid)?;
                self.set_voice_input(&settings).await?;
                Ok(Reply::VoiceInput(settings))
            }
            Op::VoiceSnapshot {
                guild_id,
                channel_id,
            } => {
                // A text channel never carries a call; report that rather than
                // creating a session for it.
                if !self.is_voice_channel(guild_id, channel_id).unwrap_or(false) {
                    return Ok(Reply::Voice(None));
                }
                let members = self.members(guild_id);
                let snapshot = {
                    let mut hub = self.control.lock().await;
                    hub.voice_snapshot(guild_id, channel_id, &members, now_ms())
                };
                Ok(Reply::Voice(voice_call(&snapshot, channel_id)))
            }
            Op::VoiceAudio {
                guild_id,
                channel_id,
            } => {
                let stats = self
                    .audio
                    .lock()
                    .await
                    .get(&(guild_id, channel_id))
                    .and_then(|call| call.last_stats.clone());
                Ok(Reply::VoiceAudio(stats))
            }
            Op::StartVideo {
                guild_id,
                channel_id,
                source,
            } => {
                if !self.is_voice_channel(guild_id, channel_id)? {
                    return Err(IpcError::invalid("not a voice channel"));
                }
                self.start_video(guild_id, channel_id, source)
                    .await
                    .map_err(IpcError::unsupported)?;
                Ok(Reply::Unit)
            }
            Op::StopVideo {
                guild_id,
                channel_id,
            } => {
                if !self.is_voice_channel(guild_id, channel_id)? {
                    return Err(IpcError::invalid("not a voice channel"));
                }
                self.stop_video(guild_id, channel_id).await;
                Ok(Reply::Unit)
            }
            Op::ShutdownDaemon => Ok(Reply::Unit),
            Op::SetLowBandwidth { enabled } => {
                self.set_low_bandwidth(enabled).await?;
                Ok(Reply::Unit)
            }
            Op::Capabilities => Ok(Reply::Capabilities(self.capabilities())),
            Op::ListAudioDevices => Ok(self.audio_devices_reply()),
            Op::SetAudioDevices {
                capture_device,
                playback_device,
            } => {
                if let Err(message) = audio_devices::validate(&capture_device, &playback_device) {
                    self.report(ErrorClass::User, None, "audio devices", message.clone());
                    return Err(IpcError::invalid(message));
                }
                let selected = AudioDevices {
                    capture: capture_device,
                    playback: playback_device,
                };
                // Persist first: a choice that cannot survive a restart must
                // not be applied to the running calls.
                if let Err(error) = audio_devices::save(&self.data_dir, &selected) {
                    let message = format!("could not save the audio devices: {error}");
                    self.report(ErrorClass::User, None, "audio devices", message.clone());
                    return Err(IpcError::invalid(message));
                }
                *self
                    .audio_devices
                    .lock()
                    .expect("audio devices mutex poisoned") = selected.clone();
                // Every live call gets the new devices. A service that has
                // already exited is ignored; its call is being torn down.
                let audio = self.audio.lock().await;
                for call in audio.values() {
                    let _ = call.handle.send(AudioCommand::SetDevices {
                        capture_device: selected.capture.clone(),
                        playback_device: selected.playback.clone(),
                    });
                }
                drop(audio);
                Ok(self.audio_devices_reply())
            }
            Op::Policy { guild_id } => {
                // A stale or invented guild id must be distinguishable from a
                // guild that is present and using the default policy.
                if self.client.get_guild(guild_id).map_err(to_ipc)?.is_none() {
                    return Err(IpcError::not_found(format!("commune {guild_id}")));
                }
                Ok(Reply::Policy(self.policy_view()))
            }
        }
    }

    /// The guild policy read model for one guild.
    ///
    /// Signed policy events do not exist yet, so the guild half is the shipped
    /// `standard()` preset, documented here as the default until they land.
    /// The client floor and the effective policy are real: they come from this
    /// daemon's configuration and the same `with_client_floor` the rest of the
    /// code uses. This only reports values, it does not enforce them.
    fn policy_view(&self) -> PolicyView {
        // Signed policy events are Phase 5. Until they land, the configured
        // media policy stands in for the commune's, so the read model and the
        // control hub derive the same call scope and hub choice.
        let mut guild = GuildPolicy::standard();
        guild.media = self.config.policy.media.clone();
        let client_floor = self.config.policy.client_floor;
        let effective = guild.with_client_floor(&client_floor);
        let raised_by_client = raised_axes(&guild, &effective);
        PolicyView {
            guild,
            client_floor,
            effective,
            raised_by_client,
        }
    }

    fn identity_reply(&self) -> Reply {
        let peer_id = self
            .client
            .list_guilds()
            .unwrap_or_default()
            .into_iter()
            .find_map(|guild| self.client.peer_id(guild.id))
            .map(|peer| peer.to_string());
        Reply::Identity {
            author_id: self.client.author_id(),
            public_key_hex: self.client.identity().public_key_hex(),
            peer_id,
        }
    }

    /// The membership model this daemon actually enforces, for a frontend or a bug report.
    ///
    /// `roster-v3` means every local commune has a roster marker (an adopted
    /// roster or a proof-backed join), so imported content and requests are
    /// checked against the roster. `legacy` means at least one commune has no
    /// marker and still accepts the old, unauthenticated model; saying so is
    /// more useful than implying enforcement that is not there.
    fn membership_auth_model(&self) -> &'static str {
        let storage = self.client.storage();
        let store = storage
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let Ok(guilds) = store.list_guilds() else {
            return "legacy";
        };
        if guilds.is_empty()
            || !guilds
                .iter()
                .all(|guild| store.roster_established(guild.id).unwrap_or(false))
        {
            return "legacy";
        }
        "roster-v3"
    }

    /// What this build actually compiled and selected.
    ///
    /// `auto` is reported as `auto` on a build that can try PipeWire, because
    /// it silently falls back to the null backend when the device or server
    /// cannot open. The per-call stats name the backend that actually started,
    /// and [`resolved_backend`](ovvc_audio::resolved_backend) only names
    /// `null` when the build has no live backend to try. Video reports the
    /// capture path as available and names the camera feature separately.
    /// The voice profile the audio engine should run.
    ///
    /// The low-bandwidth profile caps at `voice-low` whether it came from the
    /// configuration or the runtime toggle.
    fn effective_audio_profile(&self) -> &str {
        if self.low_bandwidth.load(Ordering::Acquire) {
            "voice-low"
        } else {
            &self.config.audio.profile
        }
    }

    /// Apply or clear the low-bandwidth profile at runtime.
    ///
    /// Transport coalescing/compression takes effect for the next guild
    /// connect (or, for a node already running, its next start). Media caps are
    /// applied to live sessions immediately. Event signatures are not touched:
    /// the Ed25519-only choice is a startup configuration option.
    async fn set_low_bandwidth(&self, enabled: bool) -> std::result::Result<(), IpcError> {
        self.low_bandwidth.store(enabled, Ordering::Release);
        self.client.set_low_bandwidth(if enabled {
            Some(self.config.low_bandwidth_transport().unwrap_or_default())
        } else {
            None
        });
        let (media, limits) = if enabled {
            (
                ovvc_core::MediaPolicy::low_bandwidth(),
                MediaLimits::low_bandwidth(),
            )
        } else {
            (self.config.effective_media_policy(), MediaLimits::default())
        };
        self.control
            .lock()
            .await
            .set_media_policy(media, limits, ovvc_control::now_ms());
        if enabled {
            self.report(
                ErrorClass::Operational,
                None,
                "low bandwidth",
                "low-bandwidth mode on: voice capped at voice-low, video and screen sharing \
                 disabled, ephemeral sends coalesced and sync responses compressed"
                    .to_string(),
            );
        }
        Ok(())
    }

    pub fn capabilities(&self) -> DaemonCapabilities {
        let requested = BackendKind::parse(&self.config.audio.backend).unwrap_or_default();
        let mut features = Vec::new();
        if cfg!(feature = "notify") {
            features.push("notify".to_string());
        }
        if cfg!(feature = "tray") {
            features.push("tray".to_string());
        }
        if ovvc_audio::pipewire_compiled() {
            features.push("live-audio".to_string());
        }
        features.push("video".to_string());
        if cfg!(feature = "v4l2") {
            features.push("camera".to_string());
        }
        features.push("e2ee".to_string());
        // Event signatures report the shape this daemon actually writes. The
        // low-bandwidth profile's Ed25519 choice is visible here as
        // `signatures: ed25519`, so a frontend can say the PQ claim is gone.
        features.push(format!(
            "signatures: {}",
            self.client.identity().event_signatures().report_name()
        ));
        if self.low_bandwidth.load(Ordering::Acquire) {
            features.push("low-bandwidth".to_string());
        }
        features.push(format!("membership-auth: {}", self.membership_auth_model()));
        let firewall_port =
            ovvc_net::firewall::concrete_tcp_ports(&self.config.daemon.network.listen)
                .first()
                .copied()
                .unwrap_or(ovvc_net::firewall::DEFAULT_PORT);
        let firewall =
            ovvc_net::firewall::check_in(&self.firewall_root, firewall_port).summary_line();
        DaemonCapabilities {
            audio_backends_compiled: ovvc_audio::compiled_backends()
                .into_iter()
                .map(|name| name.to_string())
                .collect(),
            audio_backend_selected: ovvc_audio::resolved_backend(requested).to_string(),
            audio_codecs: vec!["opus".to_string()],
            media_transports_compiled: vec![
                "webrtc".to_string(),
                "udp".to_string(),
                "libp2p".to_string(),
            ],
            media_transport_selected: self.config.media.transport.clone(),
            features,
            firewall,
            video_descriptor_only: false,
        }
    }

    /// The protocol capability names this daemon serves, for `Welcome`.
    ///
    /// Computing the list here keeps the handshake tied to the daemon that is
    /// actually running rather than to a bare constant copied into `main`.
    pub fn capability_names(&self) -> Vec<String> {
        DAEMON_CAPABILITIES
            .iter()
            .filter(|name| **name != ovvc_ipc::CAP_SCREEN_AUDIO || screen_audio_supported())
            .map(|name| (*name).to_string())
            .collect()
    }

    /// The device list and the current runtime selection, shared by
    /// `ListAudioDevices` and the setter's refreshed reply.
    ///
    /// A machine where the device backend cannot enumerate still has the
    /// current names to show, so an enumeration failure is reported as a
    /// diagnostic and the list is left empty rather than failing the request.
    fn audio_devices_reply(&self) -> Reply {
        let (capture_device, playback_device) = {
            let devices = self
                .audio_devices
                .lock()
                .expect("audio devices mutex poisoned");
            (devices.capture.clone(), devices.playback.clone())
        };
        let devices = match ovvc_audio::list_devices() {
            Ok(devices) => devices.into_iter().map(audio_device_dto).collect(),
            Err(error) => {
                self.report(
                    ErrorClass::Operational,
                    None,
                    "audio devices",
                    format!("could not list audio devices: {error}"),
                );
                Vec::new()
            }
        };
        Reply::AudioDevices {
            devices,
            capture_device,
            playback_device,
        }
    }

    fn status(&self) -> DaemonStatusDto {
        let connected_guilds = self
            .client
            .list_guilds()
            .unwrap_or_default()
            .into_iter()
            .filter(|guild| self.client.is_connected(guild.id))
            .map(|guild| guild.id)
            .collect();
        DaemonStatusDto {
            version: env!("CARGO_PKG_VERSION").to_string(),
            pid: std::process::id(),
            data_dir: self.data_dir.display().to_string(),
            socket: self.endpoint.socket_label(),
            started_at: self.started_at,
            uptime_secs: now_unix().saturating_sub(self.started_at),
            author_id: self.client.author_id(),
            connected_guilds,
            log_path: self.log_path(),
        }
    }

    /// Connected peers across every guild, for the tray status line.
    #[cfg(all(feature = "tray", unix))]
    pub fn peer_count(&self) -> usize {
        self.client
            .list_guilds()
            .unwrap_or_default()
            .into_iter()
            .map(|guild| self.client.connection_state(guild.id).peers.len())
            .sum()
    }

    fn members(&self, guild_id: GuildId) -> Vec<AuthorId> {
        self.client
            .list_members(guild_id)
            .unwrap_or_default()
            .into_iter()
            .map(|member| member.author)
            .collect()
    }

    /// Whether `channel_id` is a voice channel in this guild. Voice ops refuse
    /// a text channel rather than creating a control session that can never
    /// carry audio.
    /// Find or create the one-to-one call channel in a direct-message guild.
    ///
    /// Direct guilds start with only a text channel, so the first call creates
    /// a `call` voice channel on the shared log. Later calls on either side
    /// find the same one, which is what makes both peers join one session.
    fn ensure_dm_call_channel(&self, guild_id: GuildId) -> Result<ChannelId, IpcError> {
        let views = self.client.list_channel_views(guild_id).map_err(to_ipc)?;
        if let Some(view) = views
            .iter()
            .filter(|view| view.kind == ChannelKind::Voice && view.name == "call")
            // Two peers can press call at the same time and create a channel
            // each. Picking the lowest id is the same choice on both sides, so
            // once the logs converge later joins use one channel instead of
            // splitting by list order.
            .min_by_key(|view| view.id)
        {
            return Ok(view.id);
        }
        Ok(self
            .client
            .create_channel_in(guild_id, "call", ChannelKind::Voice, None)
            .map_err(to_ipc)?
            .id)
    }

    /// Join one voice channel and start its media resources.
    ///
    /// Shared by [`Op::VoiceJoin`] and [`Op::StartDmCall`], so a direct call
    /// takes exactly the same control, keyring, election and audio path as a
    /// commune call.
    async fn join_voice_call(
        &self,
        guild_id: GuildId,
        channel_id: ChannelId,
        muted: bool,
        deafened: bool,
        push_to_talk: bool,
    ) -> Result<Option<VoiceSnapshot>, IpcError> {
        if !self.is_voice_channel(guild_id, channel_id)? {
            return Err(IpcError::invalid("not a voice channel"));
        }
        let members = self.members(guild_id);
        let local = self.client.author_id();
        let (outcome, added) = {
            let mut hub = self.control.lock().await;
            // Only undo the control join below when this request actually
            // added the local member. A concurrent join that lost the
            // start_audio race must not tear down the call the winning request
            // just reported as joined.
            let added = voice_call(
                &hub.voice_snapshot(guild_id, channel_id, &members, now_ms()),
                channel_id,
            )
            .map(|call| !call.members.iter().any(|member| member.author == local))
            .unwrap_or(true);
            let outcome = hub
                .voice_join(
                    guild_id,
                    channel_id,
                    &members,
                    muted,
                    deafened,
                    push_to_talk,
                    now_ms(),
                )
                .map_err(control_error)?;
            (outcome, added)
        };
        let snapshot = voice_call(&outcome.snapshot, channel_id);
        self.broadcast_outcome(outcome).await;
        // Create the call's keyring, publish its first epoch and start every
        // per-call resource before any media can flow. The join forces a
        // rotation, so the first published epoch is tied to the roster the join
        // produced. A failure means the call would have no audio, so undo the
        // control membership and return the reason rather than leaving a silent
        // call behind.
        if let Err(error) = self
            .start_call(guild_id, channel_id, muted, deafened, push_to_talk)
            .await
        {
            if added {
                let members = self.members(guild_id);
                let rolled_back = {
                    let mut hub = self.control.lock().await;
                    hub.voice_leave(guild_id, channel_id, &members, now_ms())
                };
                if let Ok(outcome) = rolled_back {
                    self.broadcast_outcome(outcome).await;
                }
            }
            return Err(IpcError::unsupported(format!(
                "the call would have no audio and was not joined: {error}"
            )));
        }
        self.start_udp_call(guild_id, channel_id).await;
        Ok(snapshot)
    }

    fn is_voice_channel(&self, guild_id: GuildId, channel_id: ChannelId) -> Result<bool, IpcError> {
        Ok(self
            .client
            .list_channel_views(guild_id)
            .map_err(to_ipc)?
            .into_iter()
            .any(|view| view.id == channel_id && view.kind == ChannelKind::Voice))
    }

    /// True when `session_id` is derived from a real voice channel in this
    /// guild.
    ///
    /// Coordinator frames carry no channel id, so the only way to validate
    /// their session is to recompute it for every voice channel.
    fn is_known_voice_session(&self, guild_id: GuildId, session_id: SessionId) -> bool {
        self.client
            .list_channel_views(guild_id)
            .map(|views| {
                views.iter().any(|view| {
                    view.kind == ChannelKind::Voice
                        && SessionId::for_voice_channel(guild_id, view.id) == session_id
                })
            })
            .unwrap_or(false)
    }

    pub fn connection_state(&self, guild_id: GuildId) -> ConnectionStateDto {
        let members = self.client.list_members(guild_id).unwrap_or_default();
        // Read the node's own snapshot rather than the daemon's event-fed
        // copy. The event stream is best effort: a PeerConnected that lands
        // before the pump subscribes, or a burst that overflows the broadcast
        // channel, used to leave this reply saying 0 peers beside a perfectly
        // healthy connection for the rest of the daemon's life.
        let live = self.client.connection_state(guild_id);
        let peers = live
            .peers
            .into_iter()
            .map(|peer| {
                let peer = peer.to_string();
                PeerSnapshot {
                    author: author_for_peer(&peer, &members),
                    peer,
                    connected: true,
                    addresses: Vec::new(),
                }
            })
            .collect();
        ConnectionStateDto {
            guild_id,
            connected: live.connected,
            peer_id: live.peer_id.map(|peer| peer.to_string()),
            listen_addresses: live
                .listen_addresses
                .into_iter()
                .map(|address| address.to_string())
                .collect(),
            external_addresses: live
                .external_addresses
                .into_iter()
                .map(|address| address.to_string())
                .collect(),
            peers,
            nat: live.nat.map(nat_profile_dto),
        }
    }

    // --- network event fanout -------------------------------------------

    pub async fn handle_client_event(&self, event: ClientEvent) {
        match event {
            ClientEvent::Listening { guild_id, address } => {
                let address = address.to_string();
                self.network
                    .lock()
                    .expect("network state mutex poisoned")
                    .add_listen(guild_id, address.clone());
                self.emit(DaemonEvent::Listening { guild_id, address });
            }
            ClientEvent::ExternalAddr { guild_id, address } => {
                let address = address.to_string();
                self.network
                    .lock()
                    .expect("network state mutex poisoned")
                    .add_external(guild_id, address.clone());
                self.emit(DaemonEvent::ExternalAddr { guild_id, address });
            }
            ClientEvent::ExternalAddrRemoved { guild_id, address } => {
                let address = address.to_string();
                self.network
                    .lock()
                    .expect("network state mutex poisoned")
                    .remove_external(guild_id, &address);
                self.emit(DaemonEvent::ExternalAddrRemoved { guild_id, address });
            }
            ClientEvent::PeerConnected { guild_id, peer } => {
                let peer = peer.to_string();
                let author = author_for_peer(
                    &peer,
                    &self.client.list_members(guild_id).unwrap_or_default(),
                );
                self.network
                    .lock()
                    .expect("network state mutex poisoned")
                    .add_peer(guild_id, peer.clone());
                self.emit(DaemonEvent::PeerConnected {
                    guild_id,
                    peer,
                    author,
                });
            }
            ClientEvent::PeerDisconnected { guild_id, peer } => {
                let peer = peer.to_string();
                let author = author_for_peer(
                    &peer,
                    &self.client.list_members(guild_id).unwrap_or_default(),
                );
                self.network
                    .lock()
                    .expect("network state mutex poisoned")
                    .remove_peer(guild_id, &peer);
                self.emit(DaemonEvent::PeerDisconnected {
                    guild_id,
                    peer,
                    author,
                });
            }
            ClientEvent::HolePunch {
                guild_id,
                peer,
                success,
            } => self.emit(DaemonEvent::HolePunch {
                guild_id,
                peer: peer.to_string(),
                success,
            }),
            ClientEvent::Synced { guild_id, peer } => self.emit(DaemonEvent::Synced {
                guild_id,
                peer: peer.to_string(),
            }),
            ClientEvent::Event { guild_id, event } => {
                // The client has already created the DM guild and started its
                // node. Record the guild as online here so a daemon restart
                // resumes it even though the person never opened it from this
                // frontend, and the status bar can show it.
                if let EventKind::DirectMessageOpened { dm, .. } = &event.body.kind {
                    self.network
                        .lock()
                        .expect("network state mutex poisoned")
                        .entry(*dm);
                    self.mark_session_online(*dm);
                    self.remember_online(SavedNetwork::new(
                        *dm,
                        true,
                        &NetworkOptionsDto::default(),
                    ));
                }
                let local = event.body.author == self.client.author_id();
                let friend_changed = matches!(
                    &event.body.kind,
                    EventKind::FriendRequested { .. } | EventKind::FriendResponded { .. }
                ) && self.apply_social_event(&event);
                self.emit(DaemonEvent::Event {
                    guild_id,
                    event: event.clone(),
                    local,
                });
                self.emit_friends_if_changed(friend_changed);
                self.maybe_notify(guild_id, &event).await;
            }
            ClientEvent::Control { guild_id, frame } => {
                self.apply_remote_control(guild_id, frame).await;
            }
            ClientEvent::Media {
                guild_id,
                channel_id,
                packet,
                from,
            } => {
                self.handle_incoming_media(guild_id, channel_id, packet, &from)
                    .await;
            }
            ClientEvent::LookingUp { .. } | ClientEvent::PeerFound { .. } => {}
            ClientEvent::LookupFailed {
                guild_id,
                author,
                reason,
            } => self.report(
                ErrorClass::Operational,
                Some(guild_id),
                "peer lookup",
                format!("could not find {author}: {reason}"),
            ),
            ClientEvent::Error { guild_id, message } => {
                // `ovvc-net` reports these as untyped strings, so this is the
                // one boundary where the class is inferred from the text.
                // Everything that knows its cause sets it at the emission site.
                let class = classify_client_message(&message);
                self.report(class, guild_id, "network", message);
            }
            ClientEvent::Diagnostic(diagnostic) => self.report_diagnostic(diagnostic),
            // `ClientEvent` is non-exhaustive; a newer client event that this
            // daemon does not understand is ignored rather than fatal.
            _ => {}
        }
    }

    /// Broadcast a notification when a newly imported message mentions the
    /// local author or replies to one of their messages.
    async fn maybe_notify(&self, guild_id: GuildId, event: &ovvc_core::SignedEvent) {
        let local_author = self.client.author_id();
        if event.body.author == local_author {
            return;
        }
        // An inbound DM that the local consent policy hides must not raise an
        // alert either. Outbound conversations are always the local opener's
        // and stay visible.
        if let Some(peer) = self.client.direct_peer(guild_id).ok().flatten() {
            let inbound = self
                .client
                .get_guild(guild_id)
                .ok()
                .flatten()
                .is_some_and(|guild| guild.founder != local_author);
            if inbound && !self.client.direct_allowed(peer) {
                return;
            }
        }
        // An inbound direct conversation that this identity has not consented
        // to is invisible: no badge, no popup. The client also refuses to join
        // its node; this covers a DM node that was already running when the
        // setting was turned off.
        if let Some(peer) = self.client.direct_peer(guild_id).ok().flatten() {
            let inbound = self
                .client
                .get_guild(guild_id)
                .ok()
                .flatten()
                .is_some_and(|guild| guild.founder != local_author);
            if inbound && !self.client.direct_allowed(peer) {
                return;
            }
        }
        let Some(body) = event.body.kind.message_body() else {
            return;
        };
        let Some(channel_id) = event.body.channel_id else {
            return;
        };
        let Ok(event_id) = event.id() else {
            return;
        };

        // A muted channel, a muted guild, do-not-disturb or quiet hours all
        // stop here: no frontend learns about it, so the in-app badge and the
        // desktop popup stay silent together. A plugin rule can neither
        // override nor be consulted before this, which is the spec's rule.
        if settings::suppresses(
            &self.notification_settings(),
            guild_id,
            channel_id,
            now_unix(),
        ) {
            return;
        }

        // Only touch the roster when the text could actually name someone.
        let roster = if has_mention_syntax(body) {
            self.client.list_members(guild_id).unwrap_or_default()
        } else {
            Vec::new()
        };
        let local_display_name = roster
            .iter()
            .find(|member| member.author == local_author)
            .map(|member| member.display_name.clone())
            .unwrap_or_default();
        let reply_author = event.body.kind.reply_to().and_then(|target| {
            self.client
                .get_event(guild_id, target)
                .ok()
                .flatten()
                .map(|target| target.body.author)
        });

        let reason = notification_reason(
            event,
            local_author,
            &local_display_name,
            &roster,
            reply_author,
        );

        // Ask the notification rules. The plugin receives metadata only: the
        // author, channel and mention ids, never the message body. The reply
        // is a bool; it can suppress or allow the decision the daemon already
        // made, and it can never alter the event. `true` cannot invent a reason
        // the frontend does not have, so it only preserves the built-in one.
        let plugin_event = format!(
            "message from {} in channel {}",
            event.body.author, channel_id
        );
        let mentions: Vec<String> = event
            .body
            .kind
            .mentions()
            .iter()
            .map(ToString::to_string)
            .collect();
        let plugin_decision = self
            .plugins
            .notification_decision(&plugin_event, &channel_id.to_string(), &mentions)
            .await;
        let reason = match plugin_decision {
            Some(false) => return,
            Some(true) | None => reason,
        };
        let Some(reason) = reason else {
            return;
        };

        let first_time = self
            .notifications
            .lock()
            .expect("notification filter mutex poisoned")
            .first_time(event_id);
        if !first_time {
            return;
        }

        self.emit(DaemonEvent::Notification {
            guild_id,
            channel_id,
            event_id,
            author: event.body.author,
            body: body.to_string(),
            reason,
        });
    }

    /// Find the local channel whose derived voice session is `session_id`.
    ///
    /// A coordinator frame such as `Heartbeat` carries no channel id, but it
    /// travels on the session derived from one. Every live local call (audio,
    /// RTC or crypto) names a candidate channel, so one of them hashes to this
    /// session when the local author is in the call.
    async fn local_voice_channel_for_session(
        &self,
        guild_id: GuildId,
        session_id: SessionId,
    ) -> Option<ChannelId> {
        let mut keys: Vec<(GuildId, ChannelId)> =
            self.crypto.lock().await.keys().copied().collect();
        keys.extend(self.audio.lock().await.keys().copied());
        keys.extend(self.rtc.lock().await.keys().copied());
        keys.into_iter()
            .filter(|(call_guild, _)| *call_guild == guild_id)
            .find(|(call_guild, channel_id)| {
                SessionId::for_voice_channel(*call_guild, *channel_id) == session_id
            })
            .map(|(_, channel_id)| channel_id)
    }

    /// Record that a call was resynced, returning false while the per-call
    /// cooldown is still running.
    ///
    /// The decision and the timestamp live together so two frames cannot both
    /// pass the check between a read and a write.
    fn resync_slot(&self, guild_id: GuildId, channel_id: ChannelId, now: u64) -> bool {
        let key = (guild_id, channel_id);
        let mut last = self
            .voice_resync_at
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(at) = last.get(&key)
            && now.saturating_sub(*at) < VOICE_RESYNC_COOLDOWN_MS
        {
            return false;
        }
        last.insert(key, now);
        true
    }

    /// Decide whether a received frame shows that this daemon's call roster
    /// has diverged from the sender's.
    ///
    /// This is the late-joiner signature: the local author is in the call but
    /// the frame's author is not, even though the author is sending call
    /// traffic on the call's session. A `VoiceJoin` is repaired by announcing
    /// ourselves, because the sender has just told us who they are; every
    /// other call frame is repaired by asking the call to announce, because
    /// the sender has membership information we are missing.
    ///
    /// Only a verified frame from a guild member may trigger a repair. The
    /// session checks membership after the resync decision, so without this
    /// check a removed member or a leaked invite could name itself and force
    /// an announce and key republish for every frame it sends.
    async fn voice_resync_due(
        &self,
        guild_id: GuildId,
        members: &[AuthorId],
        frame: &ControlFrame,
    ) -> Option<VoiceResyncDue> {
        if !members.contains(&frame.from) || frame.verify().is_err() {
            return None;
        }
        if matches!(
            &frame.kind,
            ControlKind::VoiceLeave { .. } | ControlKind::VoiceSyncRequest { .. }
        ) {
            return None;
        }
        let channel_id = match frame.kind.voice_channel() {
            Some(channel_id) => channel_id,
            None if frame.session_id != SessionId::for_guild(guild_id) => {
                self.local_voice_channel_for_session(guild_id, frame.session_id)
                    .await?
            }
            None => return None,
        };
        let snapshot = {
            let mut hub = self.control.lock().await;
            hub.voice_snapshot(guild_id, channel_id, members, now_ms())
        };
        let call = voice_call(&snapshot, channel_id)?;
        let local = self.client.author_id();
        let local_in_call = call.members.iter().any(|member| member.author == local);
        let sender_in_call = call
            .members
            .iter()
            .any(|member| member.author == frame.from);
        if !local_in_call {
            return None;
        }
        // A `VoiceJoin` is answered with our own membership even when we still
        // hold the sender in a stale roster. A daemon that restarts keeps the
        // same author, so the peer that never left still "has" it; treating
        // that as converged is what left the restarted side in a one-member
        // call. Every other frame is answered only when it proves the sender
        // is in a call we are missing.
        let action = if matches!(&frame.kind, ControlKind::VoiceJoin { .. }) {
            VoiceResync::Announce
        } else {
            if sender_in_call {
                return None;
            }
            VoiceResync::Request
        };
        Some(VoiceResyncDue {
            channel_id,
            action,
            allowed: self.resync_slot(guild_id, channel_id, now_ms()),
        })
    }

    /// Announce the local membership of a call and republish its current key.
    ///
    /// The key is published at once rather than waiting for the periodic
    /// republish, so the other side can install it in the same exchange that
    /// taught it this daemon is in the call.
    async fn announce_call_membership(&self, guild_id: GuildId, channel_id: ChannelId) {
        let members = self.members(guild_id);
        let local = self.client.author_id();
        let outcome = {
            let mut hub = self.control.lock().await;
            hub.reannounce_voice_join(guild_id, channel_id, &members, now_ms())
        };
        let state = match outcome {
            Ok(Some(outcome)) => {
                // The join frame carries no speaking flag, and a speaking
                // transition is edge-triggered. A peer that joined after we
                // started talking would never learn that we already are,
                // because the detector has no new edge to publish. Send the
                // current full state in the same exchange as the join.
                let state = voice_call(&outcome.snapshot, channel_id).and_then(|call| {
                    call.members
                        .iter()
                        .find(|member| member.author == local)
                        .map(|member| member.state)
                });
                self.broadcast_outcome(outcome).await;
                state
            }
            Ok(None) => return,
            Err(error) => {
                self.report(
                    ErrorClass::Operational,
                    Some(guild_id),
                    "voice resync",
                    format!("could not re-announce the call membership: {error}"),
                );
                return;
            }
        };
        if let Some(state) = state {
            let outcome = {
                let mut hub = self.control.lock().await;
                hub.set_voice_state(guild_id, channel_id, &members, state, now_ms())
            };
            match outcome {
                Ok(outcome) => self.broadcast_outcome(outcome).await,
                Err(error) => self.log_only(
                    ErrorClass::Operational,
                    Some(guild_id),
                    "voice resync",
                    format!("could not republish the local call state: {error}"),
                ),
            }
        }
        if let Some(keyring) = self.call_keyring(guild_id, channel_id).await {
            let members = self.members(guild_id);
            self.publish_call_key(guild_id, channel_id, &members, keyring)
                .await;
        }
    }

    /// Ask the members of a live call to re-announce themselves.
    async fn request_voice_resync(&self, guild_id: GuildId, channel_id: ChannelId) {
        let members = self.members(guild_id);
        let outcome = {
            let mut hub = self.control.lock().await;
            hub.voice_sync_request(guild_id, channel_id, &members, now_ms())
        };
        match outcome {
            Ok(outcome) => self.broadcast_outcome(outcome).await,
            Err(error) => self.report(
                ErrorClass::Operational,
                Some(guild_id),
                "voice resync",
                format!("could not request a call resync: {error}"),
            ),
        }
    }

    async fn apply_remote_control(&self, guild_id: GuildId, frame: ControlFrame) {
        // Voice frames must name an existing voice channel in this guild and
        // travel on that channel's derived session. The session layer also
        // binds the two, but rejecting here avoids creating a session for a
        // channel id that does not exist.
        if let Some(channel_id) = frame.kind.voice_channel() {
            if SessionId::for_voice_channel(guild_id, channel_id) != frame.session_id {
                self.report(
                    ErrorClass::Security,
                    Some(guild_id),
                    "voice control",
                    "rejected voice control frame on the wrong session",
                );
                return;
            }
            if !self.is_voice_channel(guild_id, channel_id).unwrap_or(false) {
                self.report(
                    ErrorClass::Security,
                    Some(guild_id),
                    "voice control",
                    "rejected voice control frame for a non-voice channel",
                );
                return;
            }
        } else if frame.session_id != SessionId::for_guild(guild_id)
            && !self.is_known_voice_session(guild_id, frame.session_id)
        {
            // Coordinator frames such as `Heartbeat` carry no channel id, but
            // they still travel on a session derived from a real voice
            // channel. Anything else is a peer-chosen id: rejecting it here
            // stops `hub.on_remote` from inserting an empty session that
            // membership will then refuse, forever.
            self.report(
                ErrorClass::Security,
                Some(guild_id),
                "control session",
                format!(
                    "rejected control frame on unknown session {}",
                    frame.session_id
                ),
            );
            return;
        }
        let members = self.members(guild_id);
        // A late guild joiner and the members already in the call hold two
        // different rosters. The next frame from either side exposes the
        // divergence, and this is where the repair is decided. It must be
        // computed before the frame is applied, because applying a
        // `VoiceJoin` is exactly what heals one side.
        let resync = self.voice_resync_due(guild_id, &members, &frame).await;
        let outcome = {
            let mut hub = self.control.lock().await;
            hub.on_remote(&frame, &members, now_ms())
        };
        match outcome {
            Ok(outcome) => {
                self.broadcast_outcome(outcome).await;
                // The hub verified the frame, so an RTC signal is authentic
                // and may be handed to the media transport. A media key is
                // installed before the roster reconcile so the new epoch is
                // usable as soon as the peer connection is dialled.
                if matches!(&frame.kind, ControlKind::VoiceKey { .. }) {
                    self.handle_remote_voice_key(guild_id, &frame).await;
                }
                if matches!(&frame.kind, ControlKind::VoiceKeyCiphertext { .. }) {
                    self.handle_remote_voice_key_ciphertext(guild_id, &frame)
                        .await;
                }
                if matches!(&frame.kind, ControlKind::VoiceKeyConfirm { .. }) {
                    self.handle_remote_voice_key_confirm(guild_id, &frame).await;
                }
                if let ControlKind::VoiceQuality {
                    channel_id,
                    reports,
                    ..
                } = &frame.kind
                {
                    self.handle_voice_quality(guild_id, *channel_id, frame.from, reports, now_ms())
                        .await;
                }
                if frame.kind.rtc_target().is_some() {
                    self.handle_rtc_control(guild_id, &frame).await;
                }
                if frame.kind.nat_target().is_some() {
                    self.handle_nat_control(guild_id, &frame).await;
                }
                if frame.kind.rtc_target().is_none()
                    && matches!(
                        frame.kind,
                        ControlKind::VoiceJoin { .. } | ControlKind::VoiceLeave { .. }
                    )
                    && let Some(channel_id) = frame.kind.voice_channel()
                {
                    // Only a join or leave changes the peer set; heartbeats and
                    // state updates arrive every second and need no redial.
                    self.reconcile_rtc(guild_id, channel_id).await;
                }
                // Candidate frames can race a peer's VoiceJoin, so retry the
                // exchange on the call's one-second traffic until the actor
                // exists. `ensure_udp_peer` stops resending once it does.
                if self.udp_enabled()
                    && matches!(
                        frame.kind,
                        ControlKind::VoiceJoin { .. }
                            | ControlKind::VoiceLeave { .. }
                            | ControlKind::VoiceHeartbeat { .. }
                            | ControlKind::VoiceState { .. }
                    )
                    && let Some(channel_id) = frame.kind.voice_channel()
                {
                    self.start_udp_call(guild_id, channel_id).await;
                }
                if let Some(due) = resync
                    && due.allowed
                {
                    match due.action {
                        VoiceResync::Announce => {
                            self.announce_call_membership(guild_id, due.channel_id)
                                .await;
                        }
                        VoiceResync::Request => {
                            self.request_voice_resync(guild_id, due.channel_id).await;
                        }
                    }
                }
                // A sync request is already the repair. Answer it by
                // re-announcing, which is a no-op outside the call. The
                // session accepts a sync request from a guild member outside
                // the call on purpose, so the same membership check and
                // cooldown as the automatic repair apply here.
                if let ControlKind::VoiceSyncRequest { channel_id } = &frame.kind
                    && members.contains(&frame.from)
                    && frame.verify().is_ok()
                    && self.resync_slot(guild_id, *channel_id, now_ms())
                {
                    self.announce_call_membership(guild_id, *channel_id).await;
                }
            }
            Err(error) => {
                // A frame rejected because the local call has not caught up
                // with its author is the divergence itself, not a protocol
                // error. Answering with a resync is the repair; surfacing an
                // error here would hide it under a rejected-frame message.
                // Only an authenticated divergence is a repair: a non-member
                // (`NotAMember`) must never be able to provoke an announce.
                if matches!(&error, ovvc_control::ControlError::Invalid(_))
                    && let Some(due) = resync
                {
                    if due.allowed {
                        match due.action {
                            VoiceResync::Announce => {
                                self.announce_call_membership(guild_id, due.channel_id)
                                    .await;
                            }
                            VoiceResync::Request => {
                                self.request_voice_resync(guild_id, due.channel_id).await;
                            }
                        }
                    }
                } else if is_stale_voice_control(&error, &frame, &members) {
                    // A restart or a transient stale call view can make a
                    // genuine guild member look outside the call. This is
                    // convergence noise, not a rejected frame a person should
                    // see. Log it for diagnosis and let the next join or
                    // roster exchange heal the state. A non-member never
                    // reaches here because the session returns NotAMember
                    // first.
                    self.log_only(
                        ErrorClass::Operational,
                        Some(guild_id),
                        "control frame",
                        format!("ignored stale voice control frame: {error}"),
                    );
                } else {
                    let class = classify_control_error(&error);
                    self.report(
                        class,
                        Some(guild_id),
                        "control frame",
                        format!("rejected control frame: {error}"),
                    );
                }
            }
        }
    }

    /// Renew every lease this daemon owes, and broadcast the frames.
    ///
    /// This runs on its own timer at the election's heartbeat interval, not
    /// on the one-second control tick. The lease is only a few heartbeats
    /// long, and a busy second on the tick (capacity sampling, expiry,
    /// audio reconcile) used to consume most of that margin; a single delayed
    /// tick could then let a healthy master's lease lapse and rotate the
    /// coordinator for no reason. At the advertised interval the margin is
    /// the full lease, so ordinary load cannot churn the election.
    pub async fn heartbeat_control(&self) {
        let now = now_ms();
        // Sample before the heartbeat so the frame carries the current real
        // capacity rather than the last sample or the constant placeholder.
        let priority = self.sample_capacity().await;
        let profiles: HashMap<(GuildId, ChannelId), VoiceProfile> = {
            let audio = self.audio.lock().await;
            audio
                .iter()
                .map(|(key, call)| (*key, call.profile))
                .collect()
        };
        let mut hub = self.control.lock().await;
        hub.set_local_priority(priority);
        // Renew the local heartbeats first: the lease and the member
        // last-seen stamps must be current before the expiry pass considers
        // dropping anything. A call with no user input then stays up
        // indefinitely.
        match hub.heartbeat(now, &profiles) {
            Ok(outgoing) => {
                for frame in outgoing {
                    if let Err(error) = self.client.broadcast_control(&frame) {
                        self.log_only(
                            ErrorClass::Operational,
                            Some(frame.guild_id),
                            "control heartbeat",
                            format!("could not send control heartbeat: {error}"),
                        );
                    }
                }
            }
            Err(error) => {
                self.report(
                    ErrorClass::Operational,
                    None,
                    "control heartbeat",
                    format!("could not sign control heartbeat: {error}"),
                );
            }
        }
    }

    /// The cadence the election expects heartbeats at.
    pub async fn heartbeat_interval(&self) -> std::time::Duration {
        self.control.lock().await.heartbeat_interval()
    }

    /// Broadcast each live call's newest quality sample every two seconds.
    pub async fn voice_quality_control(&self) {
        let now = now_ms();
        let keys: Vec<(GuildId, ChannelId)> = self.audio.lock().await.keys().copied().collect();
        for key in keys {
            let reports = {
                let mut audio = self.audio.lock().await;
                let Some(call) = audio.get_mut(&key) else {
                    continue;
                };
                if call.quality.is_empty() || now.saturating_sub(call.last_quality_sent_ms) < 2_000
                {
                    continue;
                }
                call.last_quality_sent_ms = now;
                call.quality.clone()
            };
            // A star hub's own engine hears no leaf packets, because the
            // mixer decodes them. Use the mixer's window in that case.
            let reports = if reports.is_empty() {
                self.hub_mixers()
                    .get(&key)
                    .map(|state| state.mixer.quality_reports())
                    .unwrap_or_default()
            } else {
                reports
            };
            if reports.is_empty() {
                continue;
            }
            let members = self.members(key.0);
            let frame = {
                let mut hub = self.control.lock().await;
                match hub.voice_quality(key.0, key.1, &members, reports) {
                    Ok(frame) => frame,
                    Err(error) => {
                        self.report(
                            ErrorClass::Operational,
                            Some(key.0),
                            "voice quality",
                            format!("could not sign a quality report: {error}"),
                        );
                        continue;
                    }
                }
            };
            if let Some(frame) = frame
                && let Err(error) = self.client.broadcast_control(&frame)
            {
                self.log_only(
                    ErrorClass::Operational,
                    Some(key.0),
                    "voice quality",
                    format!("could not send a quality report: {error}"),
                );
            }
        }
    }

    /// Apply one verified quality report to the engine or the hub mixer.
    async fn handle_voice_quality(
        &self,
        guild_id: GuildId,
        channel_id: ChannelId,
        reporter: AuthorId,
        reports: &[PeerQuality],
        now: u64,
    ) {
        let local = self.client.author_id();
        let reports = local_quality_reports(local, reports);
        if reports.is_empty() {
            return;
        }
        let Some(call) = self.call_snapshot(guild_id, channel_id).await else {
            return;
        };
        // The control session deliberately keeps `VoiceQuality` state-free, so
        // this is the only gate. A guild member outside the call must not be
        // able to drive another call's encoder, and a report naming a sender
        // outside the call is equally meaningless.
        if !call.members.iter().any(|member| member.author == reporter) {
            return;
        }
        if local_is_hub(&call, local) {
            let mut mixers = self.hub_mixers();
            let Some(state) = mixers.get_mut(&(guild_id, channel_id)) else {
                return;
            };
            for report in &reports {
                if let Err(error) = state.mixer.observe_listener_quality(reporter, report, now) {
                    self.log_only(
                        ErrorClass::Operational,
                        Some(guild_id),
                        "hub mixer",
                        format!("could not apply a quality report: {error}"),
                    );
                }
            }
        } else {
            let mut audio = self.audio.lock().await;
            let Some(call) = audio.get_mut(&(guild_id, channel_id)) else {
                return;
            };
            if let Err(error) = call.handle.send(AudioCommand::Quality {
                reports,
                now_ms: now,
            }) {
                self.log_only(
                    ErrorClass::Operational,
                    Some(guild_id),
                    "audio service",
                    format!("could not deliver a quality report: {error}"),
                );
            }
        }
    }

    pub async fn expire_control(&self) {
        let now = now_ms();
        {
            let mut hub = self.control.lock().await;
            for event in hub.expire(now) {
                self.emit(event);
            }
        }
        // A member lease can expire while the daemon still has an audio
        // service running for that call. The snapshot, not the engine, decides
        // whether this identity is still a member.
        self.reconcile_audio(now).await;
    }

    /// Stop transports whose call no longer contains the local author.
    async fn reconcile_audio(&self, now: u64) {
        // The RTC manager exists even when the audio service failed to start,
        // so its calls must be reconciled from both maps. Iterating only
        // `self.audio` left a manager and its sockets alive until shutdown.
        let mut keys: HashSet<(GuildId, ChannelId)> =
            self.audio.lock().await.keys().copied().collect();
        keys.extend(self.rtc.lock().await.keys().copied());
        // A keyring can outlive both transports if the audio service failed to
        // start, so it is a third source of calls that need reconciling.
        keys.extend(self.crypto.lock().await.keys().copied());
        let local_author = self.client.author_id();
        for (guild_id, channel_id) in keys {
            let members = self.members(guild_id);
            let snapshot = {
                let mut hub = self.control.lock().await;
                hub.voice_snapshot(guild_id, channel_id, &members, now)
            };
            let call = voice_call(&snapshot, channel_id);
            let still_in_call = call.as_ref().is_some_and(|call| {
                call.members
                    .iter()
                    .any(|member| member.author == local_author)
            });
            if !still_in_call {
                self.stop_call(guild_id, channel_id).await;
            } else {
                // A member lease that expired changes the call's peer set even
                // though no control frame was produced.
                self.reconcile_rtc(guild_id, channel_id).await;
                if let Some(call) = call {
                    let ceiling = VoiceProfile::from_name(&self.config.audio.profile)
                        .unwrap_or(VoiceProfile::Standard);
                    let allowed = match require_profiles(allowed_profiles(
                        call.members.iter().map(|member| member.profiles),
                        ceiling,
                    )) {
                        Ok(allowed) => allowed,
                        Err(message) => {
                            self.report(ErrorClass::User, Some(guild_id), "voice profile", message);
                            self.stop_audio(guild_id, channel_id).await;
                            continue;
                        }
                    };
                    let mut audio = self.audio.lock().await;
                    if let Some(state) = audio.get_mut(&(guild_id, channel_id))
                        && allowed != state.allowed
                    {
                        state.allowed = allowed;
                        let _ = state.handle.send(AudioCommand::SetProfiles {
                            allowed,
                            ceiling,
                            now_ms: now,
                        });
                    }
                }
            }
        }
    }

    async fn broadcast_outcome(&self, outcome: HubOutcome) {
        for event in outcome.events {
            // A peer that just joined cannot decode video until a keyframe
            // arrives. Ask the local capture services for one now instead of
            // waiting up to a whole interval.
            if let DaemonEvent::Voice {
                guild_id,
                channel_id,
                change,
                ..
            } = &event
                && matches!(change, VoiceChange::Joined(_))
            {
                self.request_video_keyframe(*guild_id, *channel_id).await;
            }
            self.emit(event);
        }
        for frame in outcome.outgoing {
            let result = match frame
                .kind
                .rtc_target()
                .or_else(|| frame.kind.nat_target())
                .or_else(|| frame.kind.voice_key_target())
            {
                // Addressed media frames carry private addresses or one peer's
                // key material, so they never go to the whole guild.
                Some((_, to)) => self.client.send_control_to(frame.guild_id, to, &frame),
                None => self.client.broadcast_control(&frame),
            };
            if let Err(error) = result {
                self.log_only(
                    ErrorClass::Operational,
                    Some(frame.guild_id),
                    "control send",
                    format!("could not send control frame: {error}"),
                );
            }
        }
    }

    /// Ask every local video service on this call to key its next frame.
    async fn request_video_keyframe(&self, guild_id: GuildId, channel_id: ChannelId) {
        let video = self.video.lock().await;
        if let Some(call) = video.get(&(guild_id, channel_id)) {
            call.handle.request_keyframe();
        }
    }
}

fn voice_call(
    snapshot: &ovvc_control::ControlSnapshot,
    channel_id: ChannelId,
) -> Option<ovvc_control::VoiceSnapshot> {
    snapshot
        .voice
        .iter()
        .find(|call| call.channel_id == channel_id)
        .cloned()
}

/// The members this author exchanges media with directly.
///
/// A mesh (and the two-member direct pair, which is a mesh) talks to every
/// other member. A flat star talks only along its parent and child edges, so a
/// leaf sees the hub and the hub sees every leaf, never a leaf-to-leaf pair.
fn media_peers(call: &VoiceSnapshot, local: AuthorId) -> Vec<AuthorId> {
    let members: Vec<AuthorId> = call.members.iter().map(|member| member.author).collect();
    match &call.topology {
        CallTopology::Mesh => members
            .into_iter()
            .filter(|author| *author != local)
            .collect(),
        CallTopology::Star { .. } => call.topology.neighbours(local),
    }
}

/// Whether this author is the media hub of a star call.
fn local_is_hub(call: &VoiceSnapshot, local: AuthorId) -> bool {
    call.topology.is_star() && call.hub == Some(local)
}

/// How long a candidate is retried while the peer has no media actor.
const CANDIDATE_RETRY: std::time::Duration = std::time::Duration::from_secs(10);

/// Whether this daemon should resend its candidate for one peer.
fn candidate_retry_due(has_handle: bool, elapsed: std::time::Duration) -> bool {
    !has_handle && elapsed < CANDIDATE_RETRY
}

/// Whether a rejected voice frame is a stale local call view rather than a
/// frame a person should see as an error.
///
/// A daemon that has just restarted can be missing the local call or session
/// while the other side is still sending coordinator, key or RTC frames for
/// it. The session reports those as `Invalid("... outside the call")`, but
/// the sender is an authenticated guild member and the next join or roster
/// exchange repairs the view. Keep the exact messages narrow: a non-member is
/// `NotAMember`, and a malformed frame, wrong session or bad signature must
/// still reach the normal error path.
fn is_stale_voice_control(
    error: &ovvc_control::ControlError,
    frame: &ControlFrame,
    members: &[AuthorId],
) -> bool {
    if !members.contains(&frame.from) || frame.verify().is_err() {
        return false;
    }
    matches!(
        error,
        ovvc_control::ControlError::OutsideCall(_) | ovvc_control::ControlError::RtcOutsideCall
    )
}

fn search_hit(guild_id: GuildId, hit: CoreSearchHit) -> Option<ovvc_ipc::SearchHit> {
    let channel_id = hit.event.body.channel_id?;
    Some(ovvc_ipc::SearchHit {
        guild_id,
        channel_id,
        event: hit.event,
        body: hit.body,
    })
}

/// Write the intent file, logging rather than failing the request: a full disk
/// must not turn a working [ go online ] into an error the person cannot fix.
fn persist_network_intent(data_dir: &std::path::Path, saved: &[SavedNetwork]) {
    if let Err(error) = network_state::save_all(data_dir, saved) {
        eprintln!("ovvc-daemon: could not record the peer-network intent: {error}");
    }
}

fn network_options(options: NetworkOptionsDto) -> Result<NetworkOptions, IpcError> {
    let mut parsed = NetworkOptions {
        relay: None,
        upnp: options.upnp,
        natpmp: options.natpmp,
        stun_servers: options.stun_servers,
        ..NetworkOptions::default()
    };
    for address in options.listen {
        parsed.listen.push(address.parse().map_err(|error| {
            IpcError::invalid(format!("invalid listen address {address}: {error}"))
        })?);
    }
    for address in options.dial {
        parsed.dial.push(address.parse().map_err(|error| {
            IpcError::invalid(format!("invalid dial address {address}: {error}"))
        })?);
    }
    if let Some(relay) = options.relay {
        parsed.relay = Some(relay.parse().map_err(|error| {
            IpcError::invalid(format!("invalid relay address {relay}: {error}"))
        })?);
    }
    Ok(parsed)
}

fn author_for_peer(peer: &str, members: &[ovvc_core::MemberInfo]) -> Option<AuthorId> {
    members
        .iter()
        .find(|member| {
            ovvc_client::peer_id_for_author(member.author)
                .map(|candidate| candidate.to_string() == peer)
                .unwrap_or(false)
        })
        .map(|member| member.author)
}

/// Axis names the client floor raised, in a stable display order.
///
/// `with_client_floor` can only raise an axis, so comparing the effective
/// policy against the guild policy is enough to name what changed. The order
/// is fixed so a frontend can render the list without sorting it.
fn raised_axes(guild: &GuildPolicy, effective: &GuildPolicy) -> Vec<String> {
    let mut raised = Vec::new();
    let axes: [(&str, bool); 7] = [
        ("discovery", guild.discovery != effective.discovery),
        ("transport", guild.transport != effective.transport),
        ("padding", guild.padding != effective.padding),
        (
            "author_identity",
            guild.author_identity != effective.author_identity,
        ),
        ("timestamps", guild.timestamps != effective.timestamps),
        (
            "hardware_keys",
            guild.hardware_keys != effective.hardware_keys,
        ),
        ("plugins", guild.plugins != effective.plugins),
    ];
    for (name, differs) in axes {
        if differs {
            raised.push(name.to_string());
        }
    }
    raised
}

fn to_ipc(error: ClientError) -> IpcError {
    match error {
        ClientError::Core(core) => IpcError::from(core),
        ClientError::Network(error) => IpcError::network(error.to_string()),
        ClientError::NotConnected(guild_id) => {
            IpcError::not_connected(format!("commune {guild_id} is not connected"))
        }
        ClientError::Timeout(duration) => {
            IpcError::timeout(format!("timed out after {duration:?}"))
        }
    }
}

fn control_error(error: ovvc_control::ControlError) -> IpcError {
    IpcError::invalid(error.to_string())
}

/// The taxonomy class for a rejected control frame.
///
/// Signature, replay, membership, session and freshness failures are protocol
/// security rejections. A rate limit and a media-state refusal are operational
/// conditions the control plane is expected to hit. A malformed authenticated
/// frame is a security rejection rather than a bug, because the local software
/// did not fail; the peer sent something the protocol forbids.
fn classify_control_error(error: &ovvc_control::ControlError) -> ErrorClass {
    use ovvc_control::ControlError;
    match error {
        ControlError::InvalidSignature
        | ControlError::Replay
        | ControlError::NotAMember
        | ControlError::WrongSession
        | ControlError::Stale
        | ControlError::TooLarge(_)
        | ControlError::UnsupportedVersion(_)
        | ControlError::Postcard(_)
        | ControlError::OutsideCall(_)
        | ControlError::RtcOutsideCall
        | ControlError::Invalid(_) => ErrorClass::Security,
        ControlError::RateLimited | ControlError::Media(_) => ErrorClass::Operational,
        ControlError::Core(error) => ErrorClass::from_core_error(error),
    }
}

/// Classify one of `ovvc-net`'s untyped error strings.
///
/// The network layer reports transport failures and rejected events through the
/// same `ClientEvent::Error` string. That is the only boundary where this code
/// inspects message text: every daemon emission site that knows its cause sets
/// the class explicitly, and `ovvc-control` uses typed errors.
fn classify_client_message(message: &str) -> ErrorClass {
    let lower = message.to_ascii_lowercase();
    if lower.contains("signature")
        || lower.contains("replay")
        || lower.contains("not a member")
        || lower.contains("rejected event")
        || lower.contains("unauthor")
        || lower.contains("invalid frame")
    {
        ErrorClass::Security
    } else if lower.contains("not found") || lower.contains("invalid input") {
        ErrorClass::User
    } else {
        ErrorClass::Operational
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ovvc_core::Storage;
    use tokio::sync::watch;

    #[test]
    fn a_configured_listen_address_is_used_for_online_guilds() {
        let mut config = ovvc_config::Config::default();
        config.daemon.network.listen = vec!["/ip4/192.0.2.10/tcp/41000".to_string()];
        config.daemon.network.upnp = true;
        let options = online_network_options(&config);
        assert_eq!(
            options.listen,
            vec!["/ip4/192.0.2.10/tcp/41000".to_string()]
        );
        assert!(options.upnp);

        let default = online_network_options(&ovvc_config::Config::default());
        assert_eq!(default.listen, vec!["/ip4/0.0.0.0/tcp/0".to_string()]);
    }

    fn test_daemon(dir: &std::path::Path) -> Daemon {
        test_daemon_with_config(dir, ovvc_config::Config::default())
    }

    fn test_daemon_with_config(dir: &std::path::Path, config: ovvc_config::Config) -> Daemon {
        let client = Arc::new(Client::open_local(dir).expect("in-process client"));
        let (shutdown, _) = watch::channel(false);
        Daemon::new(
            client,
            Arc::new(config),
            dir.to_path_buf(),
            Endpoint::Unix(dir.join("daemon.sock")),
            shutdown,
            None,
        )
    }

    /// A daemon for another identity on an already-open shared store, so a
    /// test can read with one member's permission bits after another writes.
    fn test_daemon_for(
        identity: ovvc_core::Identity,
        storage: ovvc_client::SharedStorage,
        dir: &std::path::Path,
    ) -> Daemon {
        let client = Arc::new(
            Client::with_storage(identity, storage).expect("in-process client on shared store"),
        );
        let (shutdown, _) = watch::channel(false);
        Daemon::new(
            client,
            Arc::new(ovvc_config::Config::default()),
            dir.to_path_buf(),
            Endpoint::Unix(dir.join("daemon.sock")),
            shutdown,
            None,
        )
    }

    #[test]
    fn a_bug_diagnostic_is_logged_and_names_the_log() {
        let dir = tempfile::tempdir().expect("temp dir");
        let daemon = test_daemon(dir.path());
        let mut events = daemon.subscribe();

        daemon.report(
            ErrorClass::Bug,
            None,
            "test",
            "an impossible state was reached",
        );

        match events.try_recv().expect("diagnostic event") {
            DaemonEvent::Diagnostic(diagnostic) => {
                assert_eq!(diagnostic.class, ErrorClass::Bug);
                assert_eq!(
                    diagnostic.log_path.as_deref(),
                    Some(daemon.log_path().as_str())
                );
                assert!(diagnostic.report_hint.is_some());
                assert_eq!(diagnostic.context.as_deref(), Some("test"));
            }
            other => panic!("expected a diagnostic, got {other:?}"),
        }

        let log = std::fs::read_to_string(daemon.log_path()).expect("daemon log");
        assert!(log.contains("class=bug"), "{log}");
        assert!(log.contains("context=\"test\""), "{log}");
        assert!(
            log.contains("message=\"an impossible state was reached\""),
            "{log}"
        );
    }

    #[test]
    fn control_and_network_failures_are_classified_without_the_ui_string_matching() {
        use ovvc_control::ControlError;

        let table = [
            (ControlError::InvalidSignature, ErrorClass::Security),
            (ControlError::Replay, ErrorClass::Security),
            (ControlError::NotAMember, ErrorClass::Security),
            (ControlError::WrongSession, ErrorClass::Security),
            (ControlError::Stale, ErrorClass::Security),
            (ControlError::RateLimited, ErrorClass::Operational),
            (
                ControlError::Invalid("bad shape".to_string()),
                ErrorClass::Security,
            ),
            (
                ControlError::Core(ovvc_core::CoreError::InvalidInput("bad".to_string())),
                ErrorClass::User,
            ),
        ];
        for (error, expected) in table {
            assert_eq!(classify_control_error(&error), expected, "{error}");
        }

        let messages = [
            (
                "rejected event from peer: invalid signature",
                ErrorClass::Security,
            ),
            ("replayed control frame from peer", ErrorClass::Security),
            (
                "sending to a peer that is not a member",
                ErrorClass::Security,
            ),
            ("guild not found", ErrorClass::User),
            ("connection timed out", ErrorClass::Operational),
            (
                "could not dial /ip4/127.0.0.1/tcp/9",
                ErrorClass::Operational,
            ),
        ];
        for (message, expected) in messages {
            assert_eq!(classify_client_message(message), expected, "{message}");
        }
    }

    fn voice_call(daemon: &Daemon) -> (GuildId, ChannelId) {
        let guild = daemon.client.create_guild("audio-test").expect("guild");
        let channel = daemon
            .client
            .create_channel_in(guild.id, "standup", ChannelKind::Voice, None)
            .expect("voice channel");
        (guild.id, channel.id)
    }

    async fn start(daemon: &Daemon) -> (GuildId, ChannelId, u64) {
        let (guild_id, channel_id) = voice_call(daemon);
        daemon
            .start_audio(guild_id, channel_id, false, false, false)
            .await
            .expect("the audio service starts");
        let generation = daemon
            .audio
            .lock()
            .await
            .get(&(guild_id, channel_id))
            .expect("the audio service was not stored")
            .generation;
        (guild_id, channel_id, generation)
    }

    #[tokio::test]
    async fn rtc_teardown_does_not_depend_on_an_audio_service() {
        let dir = tempfile::tempdir().expect("temp dir");
        let daemon = test_daemon(dir.path());
        let (guild_id, channel_id) = voice_call(&daemon);

        // A call whose audio service failed to start still has an RTC manager.
        let (tx, _rx) = mpsc::channel(8);
        let manager = RtcManager::new(
            daemon.client.author_id(),
            CallId::for_channel(channel_id),
            ovvc_rtc::RtcConfig::default(),
            Arc::new(RwLock::new(MediaKeyring::generate(
                daemon.client.author_id(),
                CallId::for_channel(channel_id),
            ))),
            tx,
        )
        .expect("RTC manager");
        daemon.rtc.lock().await.insert(
            (guild_id, channel_id),
            RtcCall {
                manager,
                generation: 1,
                last_stats: RtcStats::default(),
            },
        );
        assert!(
            daemon.audio.lock().await.is_empty(),
            "the premise is a call with no audio service"
        );

        // The local author is not in the call snapshot, so the transport must
        // be closed even though it is absent from the audio map.
        daemon.reconcile_audio(now_ms()).await;
        assert!(
            daemon.rtc.lock().await.is_empty(),
            "the RTC manager outlived the local member's call"
        );
    }

    #[tokio::test]
    async fn a_stale_stopped_event_does_not_remove_a_replacement_service() {
        let dir = tempfile::tempdir().expect("temp dir");
        let daemon = test_daemon(dir.path());
        let (guild_id, channel_id, generation) = start(&daemon).await;

        // A late Stopped from a service that has already been replaced must
        // leave the live entry alone.
        daemon
            .handle_audio_event(AudioEventEnvelope {
                guild_id,
                channel_id,
                generation: generation.wrapping_add(1),
                event: AudioEvent::Stopped,
            })
            .await;
        assert!(
            daemon
                .audio
                .lock()
                .await
                .contains_key(&(guild_id, channel_id)),
            "a stale Stopped retired the live service"
        );

        daemon
            .handle_audio_event(AudioEventEnvelope {
                guild_id,
                channel_id,
                generation,
                event: AudioEvent::Stopped,
            })
            .await;
        assert!(
            !daemon
                .audio
                .lock()
                .await
                .contains_key(&(guild_id, channel_id)),
            "the matching Stopped did not retire the service"
        );
    }

    #[tokio::test]
    async fn an_error_reports_without_retiring_a_service_that_keeps_running() {
        let dir = tempfile::tempdir().expect("temp dir");
        let daemon = test_daemon(dir.path());
        let (guild_id, channel_id, generation) = start(&daemon).await;
        let mut events = daemon.subscribe();

        // A refused device switch emits Error but the service keeps running.
        daemon
            .handle_audio_event(AudioEventEnvelope {
                guild_id,
                channel_id,
                generation,
                event: AudioEvent::Error("could not switch devices".to_string()),
            })
            .await;

        assert!(
            daemon
                .audio
                .lock()
                .await
                .contains_key(&(guild_id, channel_id)),
            "an error retired a service that is still running"
        );
        match events.try_recv().expect("diagnostic event") {
            DaemonEvent::Diagnostic(diagnostic) => {
                assert!(diagnostic.message.contains("could not switch devices"))
            }
            other => panic!("expected an audio diagnostic, got {other:?}"),
        }

        // A fatal error is followed by Stopped, and that retires the service.
        daemon
            .handle_audio_event(AudioEventEnvelope {
                guild_id,
                channel_id,
                generation,
                event: AudioEvent::Stopped,
            })
            .await;
        assert!(
            !daemon
                .audio
                .lock()
                .await
                .contains_key(&(guild_id, channel_id)),
            "the matching Stopped did not retire the service"
        );
    }

    #[tokio::test]
    async fn setting_audio_devices_updates_the_reply_and_the_file() {
        let dir = tempfile::tempdir().expect("temp dir");
        let daemon = test_daemon(dir.path());

        let reply = daemon
            .dispatch(Op::SetAudioDevices {
                capture_device: "plughw:1,0".to_string(),
                playback_device: "plughw:0,0".to_string(),
            })
            .await
            .expect("the device choice is accepted");
        match reply {
            Reply::AudioDevices {
                capture_device,
                playback_device,
                ..
            } => {
                assert_eq!(capture_device, "plughw:1,0");
                assert_eq!(playback_device, "plughw:0,0");
            }
            other => panic!("unexpected audio device reply: {other:?}"),
        }
        assert_eq!(
            audio_devices::load(dir.path()),
            AudioDevices {
                capture: "plughw:1,0".to_string(),
                playback: "plughw:0,0".to_string(),
            }
        );

        // Release the store lock before pretending to restart: the daemon
        // owns the only client handle, so dropping it closes redb.
        drop(daemon);
        // A restart reads the same file, so the choice outlives the process.
        let restarted = test_daemon(dir.path());
        match restarted
            .dispatch(Op::ListAudioDevices)
            .await
            .expect("list")
        {
            Reply::AudioDevices {
                capture_device,
                playback_device,
                ..
            } => {
                assert_eq!(capture_device, "plughw:1,0");
                assert_eq!(playback_device, "plughw:0,0");
            }
            other => panic!("unexpected audio device reply: {other:?}"),
        }
    }

    #[tokio::test]
    async fn an_invalid_audio_device_choice_is_refused_and_not_saved() {
        let dir = tempfile::tempdir().expect("temp dir");
        let daemon = test_daemon(dir.path());
        let before = audio_devices::load(dir.path());

        let error = daemon
            .dispatch(Op::SetAudioDevices {
                capture_device: String::new(),
                playback_device: "default".to_string(),
            })
            .await
            .expect_err("an empty device name is invalid");
        assert!(matches!(error.kind, ovvc_ipc::ErrorKind::InvalidInput));
        assert_eq!(
            audio_devices::load(dir.path()),
            before,
            "a refused choice was written to the file"
        );
    }

    #[tokio::test]
    async fn video_options_are_seeded_from_config_and_edit_through_dispatch() {
        let dir = tempfile::tempdir().expect("temp dir");
        let mut config = ovvc_config::Config::default();
        config.video.camera_index = 2;
        config.video.screen_width = 1280;
        config.video.screen_height = 720;
        config.video.screen_fps = 30;
        config.video.screen_cursor = false;
        config.video.screen_quality = 28;
        let daemon = test_daemon_with_config(dir.path(), config);

        let expected = VideoOptions {
            camera_index: 2,
            camera_width: 640,
            camera_height: 480,
            camera_fps: 30,
            hardware_accel: true,
            bitrate_kbps: 0,
            screen_audio: false,
            screen_width: 1280,
            screen_height: 720,
            screen_fps: 30,
            screen_cursor: false,
            screen_quality: 28,
        };
        match daemon
            .dispatch(Op::GetVideoOptions)
            .await
            .expect("read the options")
        {
            Reply::VideoOptions(options) => assert_eq!(options, expected),
            other => panic!("unexpected video options reply: {other:?}"),
        }

        let changed = VideoOptions {
            camera_index: 1,
            camera_width: 1280,
            camera_height: 720,
            camera_fps: 60,
            hardware_accel: false,
            bitrate_kbps: 1500,
            screen_audio: true,
            screen_width: 960,
            screen_height: 540,
            screen_fps: 24,
            screen_cursor: true,
            screen_quality: 40,
        };
        match daemon
            .dispatch(Op::SetVideoOptions {
                options: changed.clone(),
            })
            .await
            .expect("the options are accepted")
        {
            Reply::VideoOptions(options) => assert_eq!(options, changed),
            other => panic!("unexpected video options reply: {other:?}"),
        }
        match daemon
            .dispatch(Op::GetVideoOptions)
            .await
            .expect("read the updated options")
        {
            Reply::VideoOptions(options) => assert_eq!(options, changed),
            other => panic!("unexpected video options reply: {other:?}"),
        }
        assert_eq!(
            crate::video_options::load(dir.path()),
            Some(changed),
            "the runtime options were not persisted"
        );

        match daemon
            .dispatch(Op::GetVideoStatus {
                guild_id: GuildId([2u8; 32]),
                channel_id: ChannelId([3u8; 16]),
            })
            .await
            .expect("read the capture status")
        {
            Reply::VideoStatus(status) => assert_eq!(status, None),
            other => panic!("unexpected video status reply: {other:?}"),
        }
    }

    #[tokio::test]
    async fn an_invalid_video_options_write_is_refused_and_keeps_the_previous_settings() {
        let dir = tempfile::tempdir().expect("temp dir");
        let daemon = test_daemon(dir.path());
        let before = daemon.video_options();

        let mut invalid = before.clone();
        invalid.screen_width = 1279;
        let error = daemon
            .dispatch(Op::SetVideoOptions { options: invalid })
            .await
            .expect_err("an odd width is invalid");
        assert!(matches!(error.kind, ovvc_ipc::ErrorKind::InvalidInput));
        assert_eq!(
            daemon.video_options(),
            before,
            "a refused write changed the live options"
        );
    }

    #[test]
    fn a_capture_restart_is_scoped_to_its_own_source() {
        let base = VideoOptions::default();

        let mut camera = base.clone();
        camera.camera_width = 1280;
        camera.camera_height = 720;
        camera.camera_fps = 60;
        assert!(video_options_affect_source(
            VideoSourceKind::Camera,
            &base,
            &camera
        ));
        assert!(!video_options_affect_source(
            VideoSourceKind::Screen,
            &base,
            &camera
        ));

        let mut screen = base.clone();
        screen.screen_fps = 30;
        assert!(video_options_affect_source(
            VideoSourceKind::Screen,
            &base,
            &screen
        ));
        assert!(!video_options_affect_source(
            VideoSourceKind::Camera,
            &base,
            &screen
        ));

        let mut encoder = base.clone();
        encoder.hardware_accel = !base.hardware_accel;
        assert!(video_options_affect_source(
            VideoSourceKind::Camera,
            &base,
            &encoder
        ));
        assert!(video_options_affect_source(
            VideoSourceKind::Screen,
            &base,
            &encoder
        ));

        let mut audio = base.clone();
        audio.screen_audio = true;
        assert!(video_options_affect_source(
            VideoSourceKind::Screen,
            &base,
            &audio
        ));
        assert!(!video_options_affect_source(
            VideoSourceKind::Camera,
            &base,
            &audio
        ));
    }

    #[test]
    fn video_service_config_maps_the_configured_options() {
        let options = VideoOptions {
            camera_index: 3,
            camera_width: 1280,
            camera_height: 720,
            camera_fps: 24,
            hardware_accel: false,
            bitrate_kbps: 2500,
            screen_audio: true,
            screen_width: 1600,
            screen_height: 900,
            screen_fps: 25,
            screen_cursor: false,
            screen_quality: 31,
        };
        let guild_id = GuildId([1u8; 32]);
        let channel_id = ChannelId([9u8; 16]);

        let screen =
            video_service_config(guild_id, channel_id, VideoSourceKind::Screen, 7, &options);
        assert_eq!(screen.guild_id, guild_id);
        assert_eq!(screen.channel_id, channel_id);
        assert_eq!(screen.generation, 7);
        assert_eq!(screen.screen.width, 1600);
        assert_eq!(screen.screen.height, 900);
        assert_eq!(screen.screen.frame_rate_num, 25);
        assert_eq!(screen.screen.frame_rate_den, 1);
        assert!(!screen.screen.cursor);
        assert_eq!(screen.camera_index, 3);
        assert_eq!(screen.camera.width, 1280);
        assert_eq!(screen.camera.height, 720);
        assert_eq!(screen.camera.frame_rate, 24);
        assert_eq!(screen.encoder.crf, 31);
        assert_eq!(screen.encoder.bitrate_kbps, 2500);
        assert_eq!(screen.encoder.codec, "libvpx-vp9");
        assert!(screen.encoder.extra_args.is_empty());
        assert_eq!(screen.keyframe_interval, 25);
        assert_eq!(screen.encoder.keyframe_interval, 25);

        let camera =
            video_service_config(guild_id, channel_id, VideoSourceKind::Camera, 8, &options);
        assert_eq!(camera.camera_index, 3);
        assert_eq!(camera.camera.width, 1280);
        assert_eq!(camera.camera.height, 720);
        assert_eq!(camera.camera.frame_rate, 24);
        assert_eq!(camera.encoder.crf, 31);
        assert_eq!(camera.keyframe_interval, 60);
        assert_eq!(camera.encoder.keyframe_interval, 60);
    }

    #[tokio::test]
    async fn a_stale_stats_event_does_not_overwrite_the_new_service() {
        let dir = tempfile::tempdir().expect("temp dir");
        let daemon = test_daemon(dir.path());
        let (guild_id, channel_id, generation) = start(&daemon).await;

        let stats = |captured: u64| AudioStats {
            backend: "null".to_string(),
            captured,
            packets: captured,
            played: 0,
            concealed: 0,
            lost: 0,
            decode_errors: 0,
            peers: 0,
            xruns: 0,
            latency_ms: 20,
            peak: 0,
            rms: 0.0,
            profile: ovvc_media::VoiceProfile::Standard,
            allowed_profiles: ovvc_media::ProfileSet::OPUS,
            downlink_profile: None,
            quality: Vec::new(),
        };
        daemon
            .handle_audio_event(AudioEventEnvelope {
                guild_id,
                channel_id,
                generation,
                event: AudioEvent::Stats(stats(10)),
            })
            .await;
        daemon
            .handle_audio_event(AudioEventEnvelope {
                guild_id,
                channel_id,
                generation: generation.wrapping_add(1),
                event: AudioEvent::Stats(stats(99)),
            })
            .await;

        let stored = daemon
            .audio
            .lock()
            .await
            .get(&(guild_id, channel_id))
            .and_then(|call| call.last_stats.clone())
            .expect("stats");
        assert_eq!(
            stored.captured, 10,
            "a stale stats event replaced the live counters"
        );
    }

    #[tokio::test]
    async fn plaintext_replayed_and_keyless_media_are_dropped_and_counted() {
        let dir = tempfile::tempdir().expect("temp dir");
        let daemon = test_daemon(dir.path());
        let (guild_id, channel_id) = voice_call(&daemon);
        let local = daemon.client.author_id();
        let peer = AuthorId([9; 32]);
        let call_id = CallId::for_channel(channel_id);

        // Two keyrings for the same call, each with the other's key and a
        // confirmed hybrid handshake.
        let mut peer_keys = MediaKeyring::generate(peer, call_id);
        let mut local_keys = MediaKeyring::generate(local, call_id);
        let epoch = local_keys.epoch();
        establish_keyrings(&mut local_keys, &mut peer_keys, local, peer, epoch);
        daemon.crypto.lock().await.insert(
            (guild_id, channel_id),
            CallCrypto {
                keyring: Arc::new(RwLock::new(local_keys)),
                roster: [local, peer].into_iter().collect(),
                hub: None,
                installed: HashMap::from([(peer, (epoch, peer_keys.encapsulation_key().to_vec()))]),
                published: None,
                aligned: true,
                advances_since_rotation: 0,
                errors: 0,
            },
        );

        let ciphertext = peer_keys
            .encrypt_for(local, b"opus frame")
            .expect("peer encrypts");
        let wire = ovvc_media::MediaPacket::new(
            ovvc_media::MediaKind::Audio,
            call_id,
            peer,
            1,
            0,
            ciphertext,
        )
        .expect("wire packet");
        let decoded = daemon
            .decrypt_media(guild_id, channel_id, &wire, peer)
            .await
            .expect("authenticated ciphertext decrypts");
        assert_eq!(decoded.payload, b"opus frame");
        assert_eq!(decoded.author, peer);

        // The same counter again is a replay and must not play twice.
        assert!(
            daemon
                .decrypt_media(guild_id, channel_id, &wire, peer)
                .await
                .is_none(),
            "a replayed frame reached the decoder"
        );

        // A plaintext payload is not a valid sealed frame.
        let plaintext = ovvc_media::MediaPacket::new(
            ovvc_media::MediaKind::Audio,
            call_id,
            peer,
            2,
            0,
            b"plaintext".to_vec(),
        )
        .expect("plaintext packet");
        assert!(
            daemon
                .decrypt_media(guild_id, channel_id, &plaintext, peer)
                .await
                .is_none(),
            "a plaintext packet reached the decoder"
        );

        // A peer with no installed key cannot have its frame decrypted.
        if let Some(keyring) = daemon.call_keyring(guild_id, channel_id).await {
            keyring.write().expect("keyring").remove_peer(peer);
        }
        let ciphertext = peer_keys
            .encrypt_for(local, b"another frame")
            .expect("peer encrypts");
        let keyless = ovvc_media::MediaPacket::new(
            ovvc_media::MediaKind::Audio,
            call_id,
            peer,
            3,
            0,
            ciphertext,
        )
        .expect("keyless packet");
        assert!(
            daemon
                .decrypt_media(guild_id, channel_id, &keyless, peer)
                .await
                .is_none(),
            "a packet without a peer key reached the decoder"
        );

        let errors = daemon
            .crypto
            .lock()
            .await
            .get(&(guild_id, channel_id))
            .expect("crypto entry")
            .errors;
        assert_eq!(errors, 3, "each dropped frame must be counted once");
    }

    /// Give two keyrings a confirmed hybrid handshake at `epoch`.
    fn establish_keyrings(
        a: &mut MediaKeyring,
        b: &mut MediaKeyring,
        a_author: AuthorId,
        b_author: AuthorId,
        epoch: u32,
    ) {
        let a_key = a.encapsulation_key().to_vec();
        let b_key = b.encapsulation_key().to_vec();
        a.install_peer_key(b_author, epoch, &b_key)
            .expect("a peer key");
        b.install_peer_key(a_author, epoch, &a_key)
            .expect("b peer key");
        let ciphertext = a.encapsulate_for(b_author, epoch).expect("a encapsulates");
        let b_tag = b
            .install_ciphertext(a_author, epoch, &ciphertext)
            .expect("b decapsulates");
        let a_tag = a.confirmation_tag(b_author, epoch).expect("a tag");
        b.verify_confirmation(a_author, epoch, a_tag)
            .expect("b confirms");
        a.verify_confirmation(b_author, epoch, b_tag)
            .expect("a confirms");
    }

    async fn next_voice_key(
        events: &mut broadcast::Receiver<DaemonEvent>,
        guild_id: GuildId,
        channel_id: ChannelId,
    ) -> (u32, Vec<u8>) {
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            loop {
                match events.recv().await.expect("event channel open") {
                    DaemonEvent::Control {
                        guild_id: event_guild,
                        frame,
                        ..
                    } if event_guild == guild_id => {
                        if let ControlKind::VoiceKey {
                            channel_id: event_channel,
                            epoch,
                            encapsulation_key,
                        } = &frame.kind
                            && *event_channel == channel_id
                        {
                            return (*epoch, encapsulation_key.clone());
                        }
                    }
                    _ => {}
                }
            }
        })
        .await
        .expect("a VoiceKey frame")
    }

    #[tokio::test]
    async fn a_lost_voice_key_is_republished_on_the_next_reconcile() {
        let dir = tempfile::tempdir().expect("temp dir");
        let daemon = test_daemon(dir.path());
        let (guild_id, channel_id) = voice_call(&daemon);
        let members = daemon.members(guild_id);
        daemon
            .control
            .lock()
            .await
            .voice_join(
                guild_id,
                channel_id,
                &members,
                false,
                false,
                false,
                now_ms(),
            )
            .expect("local join");
        let mut events = daemon.events.subscribe();

        daemon
            .refresh_call_keys(guild_id, channel_id, true)
            .await
            .expect("the join key is published");
        let first = next_voice_key(&mut events, guild_id, channel_id).await;

        // The first frame was never confirmed: either the hub rejected the
        // publish or the network dropped it. The reconcile tick must send the
        // same epoch key again even though the roster has not changed.
        daemon
            .crypto
            .lock()
            .await
            .get_mut(&(guild_id, channel_id))
            .expect("crypto entry")
            .published = None;
        daemon
            .refresh_call_keys(guild_id, channel_id, false)
            .await
            .expect("the retry key is published");
        let second = next_voice_key(&mut events, guild_id, channel_id).await;

        assert_eq!(
            first, second,
            "the retry must republish the current epoch, not a different key"
        );

        // The republished frame is usable: a peer that missed the first one can
        // install the same epoch key and decrypt media from this daemon.
        let (epoch, daemon_public) = second;
        let local = daemon.client.author_id();
        let peer = AuthorId([0x42; 32]);
        let call_id = CallId::for_channel(channel_id);
        let mut peer_keys = MediaKeyring::generate(peer, call_id);
        peer_keys
            .adopt_hub(None, epoch)
            .expect("peer aligns to the epoch");
        peer_keys
            .install_peer_key(local, epoch, &daemon_public)
            .expect("peer installs the republished key");
        {
            let crypto = daemon.crypto.lock().await;
            let keyring = Arc::clone(
                &crypto
                    .get(&(guild_id, channel_id))
                    .expect("crypto entry")
                    .keyring,
            );
            let mut daemon_keys = keyring.write().expect("keyring");
            daemon_keys
                .install_peer_key(peer, epoch, peer_keys.encapsulation_key())
                .expect("daemon installs the peer key");
            let ciphertext = peer_keys
                .encapsulate_for(local, epoch)
                .expect("peer encapsulates");
            let daemon_tag = daemon_keys
                .install_ciphertext(peer, epoch, &ciphertext)
                .expect("daemon decapsulates");
            let peer_tag = peer_keys.confirmation_tag(local, epoch).expect("peer tag");
            daemon_keys
                .verify_confirmation(peer, epoch, peer_tag)
                .expect("daemon confirms");
            peer_keys
                .verify_confirmation(local, epoch, daemon_tag)
                .expect("peer confirms");
        }
        let frame = daemon
            .call_keyring(guild_id, channel_id)
            .await
            .expect("keyring")
            .read()
            .expect("keyring")
            .encrypt_for(peer, b"opus frame")
            .expect("daemon encrypts for the peer");
        assert_eq!(
            peer_keys
                .decrypt_from(local, &frame)
                .expect("peer decrypts"),
            b"opus frame"
        );
    }

    #[test]
    fn an_aligned_keyring_takes_a_bounded_number_of_remote_advances() {
        // A fresh keyring adopts the call's observed epoch even from far away,
        // which is what lets a joiner reach a call that has rotated for a long
        // time.
        assert_eq!(
            plan_epoch_update(2, 101, false, 0),
            EpochUpdate::Advance(101)
        );
        // Once aligned, a normal one-step advance is still accepted, and it
        // may repeat until the per-rotation budget is spent so members that
        // rotated independently can meet at the highest epoch.
        assert_eq!(
            plan_epoch_update(101, 102, true, 0),
            EpochUpdate::Advance(102)
        );
        assert_eq!(
            plan_epoch_update(102, 103, true, 1),
            EpochUpdate::Advance(103)
        );
        assert_eq!(
            plan_epoch_update(103, 104, true, MAX_EPOCH_ADVANCES_PER_ROTATION - 1),
            EpochUpdate::Advance(104)
        );
        // The budget is exhausted: a member cannot spin the rotation forever.
        assert_eq!(
            plan_epoch_update(104, 105, true, MAX_EPOCH_ADVANCES_PER_ROTATION),
            EpochUpdate::Ignore
        );
        // A jump beyond the cap is refused once aligned.
        assert_eq!(
            plan_epoch_update(101, 102 + MAX_KEY_EPOCH_ADVANCE, true, 0),
            EpochUpdate::Ignore
        );
        // A stale epoch is always ignored.
        assert_eq!(plan_epoch_update(101, 100, true, 0), EpochUpdate::Ignore);
    }

    #[test]
    fn a_publish_is_due_when_unconfirmed_changed_or_after_the_interval() {
        let key = vec![3u8; 32];
        assert!(key_publication_due(None, 4, &key, 10));
        assert!(!key_publication_due(
            Some((4, key.clone(), 10)),
            4,
            &key,
            10
        ));
        assert!(key_publication_due(
            Some((4, key.clone(), 10)),
            4,
            &key,
            10 + KEY_REPUBLISH_INTERVAL_MS
        ));
        assert!(key_publication_due(Some((3, key.clone(), 10)), 4, &key, 10));
        assert!(key_publication_due(
            Some((4, vec![9u8; 32], 10)),
            4,
            &key,
            10
        ));
    }

    #[tokio::test]
    async fn a_keyless_libp2p_peer_is_not_reported_as_e2ee() {
        let dir = tempfile::tempdir().expect("temp dir");
        let mut config = ovvc_config::Config::default();
        config.media.transport = "libp2p".to_string();
        let daemon = test_daemon_with_config(dir.path(), config);
        let (guild_id, channel_id) = voice_call(&daemon);
        let local = daemon.client.author_id();
        let peer = AuthorId([7; 32]);
        let call_id = CallId::for_channel(channel_id);
        let local_keys = MediaKeyring::generate(local, call_id);
        let epoch = local_keys.epoch();
        daemon.crypto.lock().await.insert(
            (guild_id, channel_id),
            CallCrypto {
                keyring: Arc::new(RwLock::new(local_keys)),
                roster: [local, peer].into_iter().collect(),
                hub: None,
                installed: HashMap::new(),
                published: None,
                aligned: true,
                advances_since_rotation: 0,
                errors: 0,
            },
        );

        let (e2ee, reported_epoch, _) = daemon.e2ee_metrics(guild_id, channel_id, None).await;
        assert_eq!(reported_epoch, epoch);
        assert!(
            !e2ee,
            "a peer with no key must not be reported as an encrypted call"
        );

        // Once the peer's authenticated key is installed, the call is sealed.
        let peer_keys = MediaKeyring::generate(peer, call_id);
        {
            let mut crypto = daemon.crypto.lock().await;
            let entry = crypto
                .get_mut(&(guild_id, channel_id))
                .expect("crypto entry");
            entry
                .keyring
                .write()
                .expect("keyring")
                .install_peer_key(peer, epoch, peer_keys.encapsulation_key())
                .expect("peer key");
        }
        let (e2ee, _, _) = daemon.e2ee_metrics(guild_id, channel_id, None).await;
        assert!(e2ee, "a keyed peer pair must report E2EE");
    }

    #[tokio::test]
    async fn a_non_member_frame_cannot_trigger_a_voice_resync() {
        let dir = tempfile::tempdir().expect("temp dir");
        let daemon = test_daemon(dir.path());
        let (guild_id, channel_id) = voice_call(&daemon);
        let members = daemon.members(guild_id);

        // Put the local author in the call, so the only thing that can stop a
        // resync is the sender not being on the guild roster.
        {
            let mut hub = daemon.control.lock().await;
            hub.voice_join(
                guild_id,
                channel_id,
                &members,
                false,
                false,
                false,
                now_ms(),
            )
            .expect("local join");
        }

        let stranger = ovvc_core::Identity::from_seed([44u8; 32]);
        let frame = ControlFrame::sign(
            &stranger,
            guild_id,
            SessionId::for_voice_channel(guild_id, channel_id),
            0,
            ControlKind::VoiceHeartbeat {
                channel_id,
                profile: ovvc_media::VoiceProfile::Standard,
            },
            1,
        )
        .expect("sign a stranger frame");
        assert!(
            !members.contains(&stranger.author_id()),
            "the premise is a sender outside the guild roster"
        );
        assert!(
            daemon
                .voice_resync_due(guild_id, &members, &frame)
                .await
                .is_none(),
            "a non-member provoked an announce and key republish"
        );
    }

    #[tokio::test]
    async fn a_burst_of_diverging_frames_produces_one_resync() {
        let dir = tempfile::tempdir().expect("temp dir");
        let daemon = test_daemon(dir.path());
        let (guild_id, channel_id) = voice_call(&daemon);
        let local = daemon.client.author_id();
        let peer = ovvc_core::Identity::from_seed([45u8; 32]);
        let peer_author = peer.author_id();
        let members = vec![local, peer_author];

        {
            let mut hub = daemon.control.lock().await;
            hub.voice_join(
                guild_id,
                channel_id,
                &members,
                false,
                false,
                false,
                now_ms(),
            )
            .expect("local join");
        }

        // A guild member outside the local call is the late-joiner signature.
        let frame = ControlFrame::sign(
            &peer,
            guild_id,
            SessionId::for_voice_channel(guild_id, channel_id),
            0,
            ControlKind::VoiceHeartbeat {
                channel_id,
                profile: ovvc_media::VoiceProfile::Standard,
            },
            1,
        )
        .expect("sign a late-joiner frame");

        let first = daemon
            .voice_resync_due(guild_id, &members, &frame)
            .await
            .expect("the divergence was not detected");
        assert!(first.allowed, "the first divergence should repair");
        let second = daemon
            .voice_resync_due(guild_id, &members, &frame)
            .await
            .expect("a rate-limited divergence should still be recognised");
        assert!(
            !second.allowed,
            "a burst of diverging frames produced a second resync"
        );
        assert_eq!(second.channel_id, channel_id);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn concurrent_voice_joins_spawn_one_audio_service() {
        let dir = tempfile::tempdir().expect("temp dir");
        let daemon = Arc::new(test_daemon(dir.path()));
        let (guild_id, channel_id) = voice_call(&daemon);

        let mut tasks = Vec::new();
        for _ in 0..8 {
            let daemon = daemon.clone();
            tasks.push(tokio::spawn(async move {
                daemon
                    .start_audio(guild_id, channel_id, false, false, false)
                    .await
            }));
        }
        for task in tasks {
            assert!(
                task.await.expect("join task").is_ok(),
                "a concurrent join was told the audio service failed"
            );
        }
        assert_eq!(
            daemon.audio.lock().await.len(),
            1,
            "a concurrent join spawned a second audio service"
        );
    }

    /// Wait for a stats sample from the service that reports `want`.
    async fn wait_stats_profile(
        events: &mut broadcast::Receiver<AudioEventEnvelope>,
        guild_id: GuildId,
        channel_id: ChannelId,
        want: VoiceProfile,
        budget: std::time::Duration,
    ) -> Option<VoiceProfile> {
        let deadline = tokio::time::Instant::now() + budget;
        loop {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                return None;
            }
            match tokio::time::timeout(remaining, events.recv()).await {
                Ok(Ok(envelope))
                    if envelope.guild_id == guild_id && envelope.channel_id == channel_id =>
                {
                    if let AudioEvent::Stats(stats) = envelope.event
                        && stats.profile == want
                    {
                        return Some(stats.profile);
                    }
                }
                Ok(Ok(_)) | Ok(Err(broadcast::error::RecvError::Lagged(_))) => {}
                Ok(Err(_)) | Err(_) => return None,
            }
        }
    }

    /// Every stats profile the service reports during `budget`.
    async fn stats_profiles_for(
        events: &mut broadcast::Receiver<AudioEventEnvelope>,
        guild_id: GuildId,
        channel_id: ChannelId,
        budget: std::time::Duration,
    ) -> Vec<VoiceProfile> {
        let deadline = tokio::time::Instant::now() + budget;
        let mut seen = Vec::new();
        loop {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                return seen;
            }
            match tokio::time::timeout(remaining, events.recv()).await {
                Ok(Ok(envelope))
                    if envelope.guild_id == guild_id && envelope.channel_id == channel_id =>
                {
                    if let AudioEvent::Stats(stats) = envelope.event {
                        seen.push(stats.profile);
                    }
                }
                Ok(Ok(_)) | Ok(Err(broadcast::error::RecvError::Lagged(_))) => {}
                Ok(Err(_)) | Err(_) => return seen,
            }
        }
    }

    async fn join_test_call(daemon: &Daemon) -> (GuildId, ChannelId, AuthorId) {
        let (guild_id, channel_id) = voice_call(daemon);
        let local = daemon.client.author_id();
        daemon
            .dispatch(Op::VoiceJoin {
                guild_id,
                channel_id,
                muted: false,
                deafened: false,
                push_to_talk: false,
            })
            .await
            .expect("voice join");
        (guild_id, channel_id, local)
    }

    fn low_loss_report(sender: AuthorId) -> PeerQuality {
        PeerQuality {
            sender,
            loss_permille: 80,
            received: 9,
            expected: 10,
        }
    }

    /// A ceiling that leaves no encodable tier must refuse the audio service,
    /// not fall back to a profile the roster no longer allows.
    #[tokio::test]
    async fn a_call_with_no_common_profile_is_refused() {
        let dir = tempfile::tempdir().expect("temp dir");
        let mut config = ovvc_config::Config::default();
        config.audio.profile = "voice-minimal".to_string();
        let daemon = test_daemon_with_config(dir.path(), config);
        let (guild_id, channel_id) = voice_call(&daemon);

        let error = daemon
            .start_audio(guild_id, channel_id, false, false, false)
            .await
            .expect_err("an empty allowed set must not start audio");
        assert!(error.contains("Codec 2"), "{error}");
        assert!(
            daemon.audio.lock().await.is_empty(),
            "an empty allowed set must not leave an encoder running"
        );
        assert!(require_profiles(ProfileSet::OPUS).is_ok());
        assert!(require_profiles(ProfileSet::NONE).is_err());
    }

    /// A quality report from a call member moves the local encoder; one from a
    /// guild member outside the call is ignored. This is a single-process
    /// daemon test that calls the verified handler directly.
    #[tokio::test]
    async fn a_calls_quality_report_moves_the_encoder_and_a_stranger_does_not() {
        let dir = tempfile::tempdir().expect("temp dir");
        let daemon = test_daemon(dir.path());
        let (guild_id, channel_id, local) = join_test_call(&daemon).await;
        let mut events = daemon.subscribe_audio();
        let report = low_loss_report(local);

        // A guild member that never joined the call must not move it. Watch
        // more than one stats cadence, so a missing guard would show up as a
        // Low sample here.
        let stranger = AuthorId([9; 32]);
        daemon
            .handle_voice_quality(guild_id, channel_id, stranger, &[report], 0)
            .await;
        daemon
            .handle_voice_quality(guild_id, channel_id, stranger, &[report], 4_000)
            .await;
        let stranger_profiles = stats_profiles_for(
            &mut events,
            guild_id,
            channel_id,
            std::time::Duration::from_millis(1_500),
        )
        .await;
        assert!(
            !stranger_profiles.is_empty(),
            "the audio service must keep sampling"
        );
        assert!(
            stranger_profiles
                .iter()
                .all(|profile| *profile == VoiceProfile::Standard),
            "a non-member report must not move the encoder: {stranger_profiles:?}"
        );

        // A call member with sustained high loss moves Standard to Low.
        daemon
            .handle_voice_quality(guild_id, channel_id, local, &[report], 0)
            .await;
        daemon
            .handle_voice_quality(guild_id, channel_id, local, &[report], 4_000)
            .await;
        assert_eq!(
            wait_stats_profile(
                &mut events,
                guild_id,
                channel_id,
                VoiceProfile::Low,
                std::time::Duration::from_secs(5),
            )
            .await,
            Some(VoiceProfile::Low),
            "a member's sustained high loss must move the encoder"
        );
    }

    /// A signed `VoiceQuality` frame from the local call member passes
    /// signature verification and the control session, then moves the
    /// encoder. This is a single-process daemon test, not a two-process run.
    #[tokio::test]
    async fn a_signed_quality_frame_moves_the_encoder() {
        let dir = tempfile::tempdir().expect("temp dir");
        let daemon = test_daemon(dir.path());
        let (guild_id, channel_id, local) = join_test_call(&daemon).await;
        let mut events = daemon.subscribe_audio();
        let identity = daemon.client.identity().clone();
        let session = SessionId::for_voice_channel(guild_id, channel_id);
        let report = low_loss_report(local);

        let quality = ControlKind::VoiceQuality {
            channel_id,
            window_ms: 2_000,
            reports: vec![report],
        };
        let first = ControlFrame::sign(&identity, guild_id, session, 1, quality.clone(), 900_001)
            .expect("sign the first quality frame");
        // The handler stamps its own arrival time, so the two observations
        // must straddle the three second down hold in real time.
        daemon.apply_remote_control(guild_id, first).await;
        tokio::time::sleep(std::time::Duration::from_millis(3_200)).await;
        let second = ControlFrame::sign(&identity, guild_id, session, 1, quality, 900_002)
            .expect("sign the second quality frame");
        daemon.apply_remote_control(guild_id, second).await;

        assert_eq!(
            wait_stats_profile(
                &mut events,
                guild_id,
                channel_id,
                VoiceProfile::Low,
                std::time::Duration::from_secs(5),
            )
            .await,
            Some(VoiceProfile::Low),
            "a verified quality frame must move the encoder"
        );
    }

    #[tokio::test]
    async fn a_join_whose_audio_pipeline_cannot_load_is_rolled_back() {
        let dir = tempfile::tempdir().expect("temp dir");
        let mut config = ovvc_config::Config::default();
        config.audio.pipeline = Some(dir.path().join("missing-pipeline.toml"));
        let daemon = test_daemon_with_config(dir.path(), config);
        let (guild_id, channel_id) = voice_call(&daemon);
        let local = daemon.client.author_id();

        let result = daemon
            .dispatch(Op::VoiceJoin {
                guild_id,
                channel_id,
                muted: false,
                deafened: false,
                push_to_talk: false,
            })
            .await;
        assert!(
            result.is_err(),
            "a VoiceJoin with an unreadable pipeline must reply with an error"
        );
        assert!(daemon.audio.lock().await.is_empty(), "audio map not empty");
        assert!(daemon.rtc.lock().await.is_empty(), "rtc map not empty");
        assert!(
            daemon.crypto.lock().await.is_empty(),
            "crypto map not empty"
        );

        let snapshot = match daemon
            .dispatch(Op::VoiceSnapshot {
                guild_id,
                channel_id,
            })
            .await
            .expect("voice snapshot")
        {
            Reply::Voice(snapshot) => snapshot,
            other => panic!("unexpected snapshot reply: {other:?}"),
        };
        assert!(
            snapshot
                .map(|snapshot| { !snapshot.members.iter().any(|member| member.author == local) })
                .unwrap_or(true),
            "the local member survived a failed audio start"
        );
    }

    #[test]
    fn only_verified_members_with_a_stale_call_view_are_ignored() {
        let guild_id = GuildId([7u8; 32]);
        let channel_id = ChannelId([9u8; 16]);
        let session_id = SessionId::for_voice_channel(guild_id, channel_id);
        let local = ovvc_core::Identity::from_seed([70u8; 32]);
        let peer = ovvc_core::Identity::from_seed([71u8; 32]);
        let stranger = ovvc_core::Identity::from_seed([72u8; 32]);
        let members = vec![local.author_id(), peer.author_id()];
        let frame = ControlFrame::sign(
            &peer,
            guild_id,
            session_id,
            0,
            ControlKind::VoiceHeartbeat {
                channel_id,
                profile: ovvc_media::VoiceProfile::Standard,
            },
            1,
        )
        .expect("sign a member frame");
        let stale = ovvc_control::ControlError::OutsideCall("voice coordinator frame");
        let key = ovvc_control::ControlError::OutsideCall("voice key");
        let rtc = ovvc_control::ControlError::RtcOutsideCall;
        for error in [&stale, &key, &rtc] {
            assert!(
                is_stale_voice_control(error, &frame, &members),
                "a verified member's stale call frame must be convergence noise: {error}"
            );
        }

        let malformed = ovvc_control::ControlError::Invalid(
            "rtc target must be another guild member".to_string(),
        );
        assert!(
            !is_stale_voice_control(&malformed, &frame, &members),
            "an unrelated Invalid frame must stay an error"
        );
        assert!(
            !is_stale_voice_control(&ovvc_control::ControlError::NotAMember, &frame, &members),
            "a non-member rejection must stay security"
        );

        let stranger_frame = ControlFrame::sign(
            &stranger,
            guild_id,
            session_id,
            0,
            ControlKind::VoiceHeartbeat {
                channel_id,
                profile: ovvc_media::VoiceProfile::Standard,
            },
            2,
        )
        .expect("sign a stranger frame");
        assert!(
            !is_stale_voice_control(&stale, &stranger_frame, &members),
            "a sender outside the guild roster must not be ignored"
        );

        let mut forged = frame.clone();
        forged.signature[0] ^= 0xff;
        assert!(
            !is_stale_voice_control(&stale, &forged, &members),
            "a forged frame must not be treated as convergence"
        );
    }

    fn author(index: u8) -> AuthorId {
        AuthorId([index; 32])
    }

    fn call_with_topology(
        channel_id: ChannelId,
        members: &[AuthorId],
        topology: CallTopology,
        hub: Option<AuthorId>,
    ) -> VoiceSnapshot {
        VoiceSnapshot {
            channel_id,
            call_id: CallId::for_channel(channel_id),
            members: members
                .iter()
                .map(|author| ovvc_media::VoiceMember {
                    author: *author,
                    joined_at_ms: 0,
                    last_seen_ms: 0,
                    state: ovvc_media::VoiceMemberState {
                        muted: false,
                        deafened: false,
                        push_to_talk: false,
                        speaking: false,
                        video: false,
                        screen_share: false,
                    },
                    profiles: ovvc_media::ProfileSet::OPUS,
                })
                .collect(),
            topology,
            hub,
            scope: ovvc_core::CallScope::Star,
            hub_policy: ovvc_core::HubPolicy::elected(),
            key_epoch: 1,
            codec: None,
            started_at_ms: 0,
            updated_at_ms: 0,
            master: hub,
            backup: None,
            term: 1,
        }
    }

    #[test]
    fn a_star_leaf_addresses_media_only_to_the_hub() {
        let (leaf_a, hub, leaf_b) = (author(1), author(2), author(3));
        let members = [leaf_a, hub, leaf_b];
        let topology = ovvc_media::topology_for(&members, ovvc_core::CallScope::Star, Some(hub));
        let call = call_with_topology(ChannelId([7; 16]), &members, topology, Some(hub));

        assert_eq!(media_peers(&call, leaf_a), vec![hub]);
        assert_eq!(media_peers(&call, leaf_b), vec![hub]);
        let hub_peers = media_peers(&call, hub);
        assert_eq!(hub_peers.len(), 2, "the hub talks to every leaf");
        assert!(hub_peers.contains(&leaf_a) && hub_peers.contains(&leaf_b));
        assert!(
            !media_peers(&call, leaf_a).contains(&leaf_b),
            "a leaf must never open a leaf-to-leaf media peer"
        );
        assert!(local_is_hub(&call, hub));
        assert!(!local_is_hub(&call, leaf_a));
    }

    #[test]
    fn a_mesh_and_a_direct_pair_still_address_every_other_member() {
        let (a, b, c) = (author(1), author(2), author(3));
        let members = [a, b, c];
        let mesh = call_with_topology(
            ChannelId([8; 16]),
            &members,
            ovvc_media::topology_for(&members, ovvc_core::CallScope::Mesh, Some(c)),
            None,
        );
        assert_eq!(media_peers(&mesh, a), vec![b, c]);
        assert_eq!(media_peers(&mesh, b), vec![a, c]);

        let pair = [a, b];
        let direct = call_with_topology(
            ChannelId([9; 16]),
            &pair,
            ovvc_media::topology_for(&pair, ovvc_core::CallScope::Star, Some(a)),
            None,
        );
        assert_eq!(media_peers(&direct, a), vec![b]);
        assert_eq!(media_peers(&direct, b), vec![a]);
        assert!(!local_is_hub(&direct, a), "a direct pair is not a star");
    }

    #[tokio::test]
    async fn a_udp_actor_is_removed_when_it_leaves_the_media_peers() {
        let dir = tempfile::tempdir().expect("temp dir");
        let mut config = ovvc_config::Config::default();
        config.media.transport = "udp".to_string();
        let daemon = test_daemon_with_config(dir.path(), config);
        let guild_id = GuildId([4; 32]);
        let channel_id = ChannelId([10; 16]);
        let (keep, stale) = (author(1), author(2));
        let socket = Arc::new(
            tokio::net::UdpSocket::bind("127.0.0.1:0")
                .await
                .expect("socket"),
        );
        let peer = |ssrc| UdpPeer {
            socket: Arc::clone(&socket),
            endpoint: String::new(),
            remote: None,
            handle: None,
            ssrc,
            predicted: Vec::new(),
        };
        daemon.udp.lock().await.insert(
            (guild_id, channel_id),
            UdpCall {
                peers: HashMap::from([(keep, peer(1)), (stale, peer(2))]),
                started_at: std::time::Instant::now(),
            },
        );

        let allowed: HashSet<AuthorId> = [keep].into_iter().collect();
        daemon.reconcile_udp(guild_id, channel_id, &allowed).await;

        let udp = daemon.udp.lock().await;
        let peers = &udp
            .get(&(guild_id, channel_id))
            .expect("the call remains")
            .peers;
        assert!(peers.contains_key(&keep));
        assert!(
            !peers.contains_key(&stale),
            "a peer outside the current topology must be closed"
        );
    }

    #[test]
    fn a_candidate_is_not_resent_once_the_peer_actor_exists() {
        use std::time::Duration;
        assert!(candidate_retry_due(false, Duration::ZERO));
        assert!(candidate_retry_due(
            false,
            CANDIDATE_RETRY - Duration::from_millis(1)
        ));
        assert!(!candidate_retry_due(false, CANDIDATE_RETRY));
        assert!(!candidate_retry_due(true, Duration::ZERO));
    }

    #[test]
    fn only_the_hub_builds_a_mixer_and_it_names_the_other_leaves() {
        let dir = tempfile::tempdir().expect("temp dir");
        let daemon = test_daemon(dir.path());
        let guild_id = GuildId([4; 32]);
        let channel_id = ChannelId([10; 16]);
        let (leaf_a, hub, leaf_b) = (author(1), author(2), author(3));
        let members = [leaf_a, hub, leaf_b];
        let topology = ovvc_media::topology_for(&members, ovvc_core::CallScope::Star, Some(hub));
        let call = call_with_topology(channel_id, &members, topology, Some(hub));

        daemon.reconcile_hub_mixer(guild_id, &call, leaf_a);
        assert!(
            daemon.hub_mixers().is_empty(),
            "a leaf must not build a hub mixer"
        );

        daemon.reconcile_hub_mixer(guild_id, &call, hub);
        {
            let mut mixers = daemon.hub_mixers();
            let state = mixers
                .get_mut(&(guild_id, channel_id))
                .expect("the hub builds a mixer");
            let listeners: Vec<AuthorId> = state.mixer.listeners().collect();
            assert_eq!(
                listeners,
                vec![leaf_a, leaf_b],
                "every other member is a listener"
            );
            assert!(
                !listeners.contains(&hub),
                "the hub never sends a mix to itself"
            );
        }

        // A leaf leaves: its listener and source must disappear without a
        // rebuild of the remaining call.
        let remaining = [hub, leaf_b];
        let shrunk = call_with_topology(
            channel_id,
            &remaining,
            CallTopology::Star {
                hub,
                leaves: vec![leaf_b],
            },
            Some(hub),
        );
        daemon.reconcile_hub_mixer(guild_id, &shrunk, hub);
        let mut mixers = daemon.hub_mixers();
        let state = mixers.get_mut(&(guild_id, channel_id)).expect("mixer");
        assert_eq!(state.mixer.listeners().collect::<Vec<_>>(), vec![leaf_b]);
    }

    #[tokio::test]
    async fn a_hub_change_rotates_the_epoch_and_clears_the_old_hub_key() {
        let dir = tempfile::tempdir().expect("temp dir");
        let daemon = test_daemon(dir.path());
        let (guild_id, channel_id) = voice_call(&daemon);
        let local = daemon.client.author_id();
        let old_hub = author(2);
        let new_hub = author(3);
        let roster = [local, old_hub];

        let (keyring, _) = daemon
            .sync_call_crypto(guild_id, channel_id, &roster, Some(old_hub), 0, true)
            .await
            .expect("first keyring");
        let epoch_before = keyring.read().expect("keyring").epoch();
        let old_hub_keys = MediaKeyring::generate(old_hub, CallId::for_channel(channel_id));
        keyring
            .write()
            .expect("keyring")
            .install_peer_key(old_hub, epoch_before, old_hub_keys.encapsulation_key())
            .expect("the old hub's key installs");

        // The control plane has moved the call to a new hub and announced the
        // epoch the call has already reached. The keyring must advance past
        // it, not publish a stale lower epoch.
        let (keyring, changed) = daemon
            .sync_call_crypto(
                guild_id,
                channel_id,
                &roster,
                Some(new_hub),
                epoch_before,
                false,
            )
            .await
            .expect("the rotated keyring");
        assert!(changed, "a hub change must force a rotation");
        let keys = keyring.read().expect("keyring");
        assert!(
            keys.epoch() > epoch_before,
            "the new epoch must exceed the announced one: {} <= {}",
            keys.epoch(),
            epoch_before
        );
        assert_eq!(
            keys.peer_epoch(old_hub),
            None,
            "the old hub's pairwise cipher must not survive the takeover"
        );
        drop(keys);

        let new_hub_keys = MediaKeyring::generate(new_hub, CallId::for_channel(channel_id));
        let new_epoch = keyring.read().expect("keyring").epoch();
        keyring
            .write()
            .expect("keyring")
            .install_peer_key(new_hub, new_epoch, new_hub_keys.encapsulation_key())
            .expect("the new hub's key installs at the new epoch");
    }

    #[test]
    fn local_quality_reports_drop_foreign_senders() {
        let local = AuthorId([1; 32]);
        let reports = vec![
            PeerQuality {
                sender: local,
                loss_permille: 40,
                received: 48,
                expected: 50,
            },
            PeerQuality {
                sender: AuthorId([9; 32]),
                loss_permille: 80,
                received: 9,
                expected: 10,
            },
        ];
        let kept = local_quality_reports(local, &reports);
        assert_eq!(kept.len(), 1);
        assert_eq!(kept[0].sender, local);
    }

    #[test]
    fn the_allowed_set_is_the_roster_intersection_with_the_ceiling() {
        let allowed = allowed_profiles(
            [ProfileSet::ALL, ProfileSet::from(VoiceProfile::Low)],
            VoiceProfile::Standard,
        );
        assert_eq!(allowed, ProfileSet::from(VoiceProfile::Low));
    }

    #[test]
    fn a_low_ceiling_removes_standard_from_the_allowed_set() {
        let allowed = allowed_profiles([ProfileSet::ALL], VoiceProfile::Low);
        assert!(!allowed.contains(VoiceProfile::Standard));
        assert!(allowed.contains(VoiceProfile::Low));
    }

    #[test]
    fn a_minimal_only_roster_has_no_allowed_profile() {
        let allowed = allowed_profiles(
            [ProfileSet::from(VoiceProfile::Minimal)],
            VoiceProfile::Standard,
        );
        assert_eq!(allowed, ProfileSet::NONE);
    }

    fn signed_content(
        identity: &ovvc_core::Identity,
        guild_id: GuildId,
        channel_id: ChannelId,
        seq: u64,
        lamport: u64,
        prev: Option<ovvc_core::EventId>,
        body: &str,
    ) -> ovvc_core::SignedEvent {
        identity
            .sign_body(ovvc_core::EventBody {
                version: ovvc_core::EVENT_VERSION,
                guild_id,
                channel_id: Some(channel_id),
                author: identity.author_id(),
                seq,
                lamport,
                timestamp: ovvc_core::now_unix(),
                prev,
                kind: EventKind::Message {
                    body: body.to_string(),
                },
            })
            .expect("sign content event")
    }

    #[test]
    fn the_capability_report_names_hybrid_event_signatures() {
        let dir = tempfile::tempdir().expect("temp dir");
        let daemon = test_daemon(dir.path());
        assert!(
            daemon
                .capabilities()
                .features
                .iter()
                .any(|feature| feature == "signatures: hybrid-v1"),
            "the report must name the event signature format"
        );
    }

    #[test]
    fn the_capability_report_names_ed25519_under_the_low_bandwidth_profile() {
        let dir = tempfile::tempdir().expect("temp dir");
        let identity = ovvc_core::Identity::from_seed([33u8; 32])
            .with_event_signatures(ovvc_core::EventSignaturePolicy::Ed25519);
        let client = Arc::new(
            Client::open(ovvc_client::ClientConfig {
                identity,
                storage: ovvc_client::StorageConfig::Directory(dir.path().to_path_buf()),
            })
            .expect("in-process client"),
        );
        let (shutdown, _) = watch::channel(false);
        let mut config = ovvc_config::Config::default();
        config.low_bandwidth.enabled = true;
        config.low_bandwidth.signatures = ovvc_core::EventSignaturePolicy::Ed25519;
        let daemon = Daemon::new(
            client,
            Arc::new(config),
            dir.path().to_path_buf(),
            Endpoint::Unix(dir.path().join("daemon.sock")),
            shutdown,
            None,
        );
        let features = daemon.capabilities().features;
        assert!(
            features
                .iter()
                .any(|feature| feature == "signatures: ed25519"),
            "{features:?}"
        );
        assert!(
            features.iter().any(|feature| feature == "low-bandwidth"),
            "{features:?}"
        );
    }

    #[test]
    fn a_blocked_firewall_warns_once_and_does_not_stop_the_daemon() {
        let dir = tempfile::tempdir().expect("temp dir");
        let root = tempfile::tempdir().expect("fixture root");
        std::fs::create_dir_all(root.path().join("etc/ufw")).expect("ufw dir");
        std::fs::write(root.path().join("etc/ufw/ufw.conf"), "ENABLED=yes\n").expect("ufw.conf");
        std::fs::write(
            root.path().join("etc/ufw/user.rules"),
            "-A ufw-user-input -p tcp --dport 22 -j ACCEPT\n",
        )
        .expect("user.rules");

        let mut daemon = test_daemon(dir.path());
        daemon.firewall_root = root.path().to_path_buf();
        let mut events = daemon.subscribe();
        let listen = vec!["/ip4/0.0.0.0/tcp/41000".to_string()];

        // The repair tick calls this on every retry; only one line may land.
        daemon.warn_if_firewall_blocks(None, &listen);
        daemon.warn_if_firewall_blocks(None, &listen);

        let mut warnings = Vec::new();
        while let Ok(event) = events.try_recv() {
            if let DaemonEvent::Diagnostic(diagnostic) = event {
                warnings.push(diagnostic.message);
            }
        }
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(warnings[0].contains("41000"), "{warnings:?}");
        assert!(
            warnings[0].contains("sudo ufw allow 41000/tcp"),
            "{warnings:?}"
        );

        // The daemon still answers after the warning, so startup was not
        // blocked and the process is not in a failed state.
        let firewall = daemon.capabilities().firewall;
        assert!(
            firewall.contains("ufw active, port 41000 blocked"),
            "{firewall}"
        );
    }

    #[test]
    fn an_unreadable_firewall_warns_once_as_unknown() {
        let dir = tempfile::tempdir().expect("temp dir");
        let root = tempfile::tempdir().expect("fixture root");
        std::fs::create_dir_all(root.path().join("etc/ufw")).expect("ufw dir");
        std::fs::write(root.path().join("etc/ufw/ufw.conf"), "ENABLED=yes\n").expect("ufw.conf");

        let mut daemon = test_daemon(dir.path());
        daemon.firewall_root = root.path().to_path_buf();
        let mut events = daemon.subscribe();
        let listen = vec!["/ip4/0.0.0.0/tcp/41000".to_string()];

        daemon.warn_if_firewall_blocks(None, &listen);
        daemon.warn_if_firewall_blocks(None, &listen);

        let mut warnings = Vec::new();
        while let Ok(event) = events.try_recv() {
            if let DaemonEvent::Diagnostic(diagnostic) = event {
                warnings.push(diagnostic.message);
            }
        }
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(warnings[0].contains("need root"), "{warnings:?}");
    }

    fn membership_feature(daemon: &Daemon) -> String {
        daemon
            .capabilities()
            .features
            .into_iter()
            .find(|feature| feature.starts_with("membership-auth: "))
            .expect("the capability report names the membership model")
    }

    #[tokio::test]
    async fn adopt_roster_writes_a_marker_and_is_idempotent() {
        let dir = tempfile::tempdir().expect("temp dir");
        let daemon = test_daemon(dir.path());

        let Reply::GuildCreated(guild) = daemon
            .dispatch(Op::CreateGuild {
                name: "legacy".to_string(),
            })
            .await
            .expect("create guild")
        else {
            panic!("expected a created guild");
        };
        assert_eq!(membership_feature(&daemon), "membership-auth: legacy");

        let Reply::OptionalEvent(Some(marker)) = daemon
            .dispatch(Op::AdoptRoster { guild_id: guild.id })
            .await
            .expect("adopt roster")
        else {
            panic!("the first adoption must write a marker");
        };
        assert_eq!(marker.body.author, daemon.client.author_id());

        {
            let storage = daemon.client.storage();
            let store = storage.lock().expect("store lock");
            let adoption = store
                .roster_adoption(guild.id)
                .expect("read adoption")
                .expect("the marker is recorded");
            assert_eq!(adoption.event_id, marker.id().expect("marker id"));
        }
        assert_eq!(membership_feature(&daemon), "membership-auth: roster-v3");

        // The same call against the same roster appends nothing.
        let Reply::OptionalEvent(None) = daemon
            .dispatch(Op::AdoptRoster { guild_id: guild.id })
            .await
            .expect("adopt roster again")
        else {
            panic!("the second adoption must be idempotent");
        };
        assert_eq!(membership_feature(&daemon), "membership-auth: roster-v3");
    }

    #[tokio::test]
    async fn adopt_roster_refuses_a_non_founder() {
        let dir = tempfile::tempdir().expect("temp dir");
        let alice = ovvc_core::Identity::from_seed([51u8; 32]);
        let mut store = ovvc_client::Store::open(dir.path()).expect("store");
        let created = store
            .create_guild("founder-only", &alice)
            .expect("create guild");

        // Bob shares the same store but is not the founder.
        let bob = ovvc_core::Identity::from_seed([52u8; 32]);
        let client = Arc::new(
            Client::with_storage(bob, ovvc_client::shared_storage(store))
                .expect("in-process client"),
        );
        let (shutdown, _) = watch::channel(false);
        let daemon = Daemon::new(
            client,
            Arc::new(ovvc_config::Config::default()),
            dir.path().to_path_buf(),
            Endpoint::Unix(dir.path().join("daemon.sock")),
            shutdown,
            None,
        );

        let error = daemon
            .dispatch(Op::AdoptRoster {
                guild_id: created.guild.id,
            })
            .await
            .expect_err("a non-founder must be refused");
        assert_eq!(error.kind, ovvc_ipc::ErrorKind::InvalidInput);
        assert!(
            error.message.contains("only the founder"),
            "unexpected error: {}",
            error.message
        );
        assert!(
            error.message.contains(&created.guild.id.to_string()),
            "the error must name the commune: {}",
            error.message
        );
    }

    #[tokio::test]
    async fn adoption_turns_legacy_acceptance_into_roster_enforcement() {
        let dir = tempfile::tempdir().expect("temp dir");
        let daemon = test_daemon(dir.path());
        let Reply::GuildCreated(guild) = daemon
            .dispatch(Op::CreateGuild {
                name: "admission".to_string(),
            })
            .await
            .expect("create guild")
        else {
            panic!("expected a created guild");
        };
        let channel = daemon
            .client
            .default_channel(guild.id)
            .expect("default channel");
        let storage = daemon.client.storage();

        // Legacy mode accepts a content event from a stranger.
        let stranger = ovvc_core::Identity::from_seed([61u8; 32]);
        let lamport = {
            let store = storage.lock().expect("store lock");
            store.guild_lamport(guild.id).expect("lamport") + 1
        };
        let accepted = signed_content(
            &stranger,
            guild.id,
            channel.id,
            0,
            lamport,
            None,
            "legacy peer",
        );
        let first_id = accepted.id().expect("event id");
        assert!(
            storage
                .lock()
                .expect("store lock")
                .import_event(accepted)
                .expect("legacy mode accepts a non-member")
        );

        // Adopt through the daemon handler, then the same author is refused.
        let Reply::OptionalEvent(Some(_)) = daemon
            .dispatch(Op::AdoptRoster { guild_id: guild.id })
            .await
            .expect("adopt roster")
        else {
            panic!("adoption must write a marker");
        };
        let lamport = {
            let store = storage.lock().expect("store lock");
            store.guild_lamport(guild.id).expect("lamport") + 1
        };
        let blocked = signed_content(
            &stranger,
            guild.id,
            channel.id,
            1,
            lamport,
            Some(first_id),
            "after adoption",
        );
        let error = storage
            .lock()
            .expect("store lock")
            .import_event(blocked)
            .expect_err("a non-member must be refused after adoption")
            .to_string();
        assert!(
            error.contains("author not on the roster"),
            "unexpected error: {error}"
        );
    }

    /// Sign an arbitrary event kind for a test store.
    fn signed_kind(
        identity: &ovvc_core::Identity,
        guild_id: GuildId,
        channel_id: Option<ChannelId>,
        seq: u64,
        lamport: u64,
        prev: Option<ovvc_core::EventId>,
        kind: EventKind,
    ) -> ovvc_core::SignedEvent {
        identity
            .sign_body(ovvc_core::EventBody {
                version: ovvc_core::EVENT_VERSION,
                guild_id,
                channel_id,
                author: identity.author_id(),
                seq,
                lamport,
                timestamp: ovvc_core::now_unix(),
                prev,
                kind,
            })
            .expect("sign event")
    }

    /// Append an event kind to `store` on `identity`'s author chain.
    fn append_signed(
        store: &mut dyn Storage,
        identity: &ovvc_core::Identity,
        guild_id: GuildId,
        channel_id: Option<ChannelId>,
        kind: EventKind,
    ) -> ovvc_core::SignedEvent {
        let last = last_author_event(store, guild_id, identity.author_id());
        let lamport = store.guild_lamport(guild_id).expect("guild lamport") + 1;
        let (seq, prev) = match last {
            Some(event) => (
                event.body.seq + 1,
                Some(event.id().expect("previous event id")),
            ),
            None => (0, None),
        };
        let event = signed_kind(identity, guild_id, channel_id, seq, lamport, prev, kind);
        assert!(
            store.import_event(event.clone()).expect("import event"),
            "the test event must be new"
        );
        event
    }

    /// The last event `author` wrote, needed to continue a signed chain.
    fn last_author_event(
        store: &dyn Storage,
        guild_id: GuildId,
        author: AuthorId,
    ) -> Option<ovvc_core::SignedEvent> {
        let mut from = ovvc_core::SyncCursor::start();
        let mut last = None;
        loop {
            let page = store
                .events_after(guild_id, from, 500, usize::MAX)
                .expect("forward page");
            if page.events.is_empty() {
                break;
            }
            for event in &page.events {
                if event.body.author == author {
                    last = Some(event.clone());
                }
            }
            from = ovvc_core::SyncCursor::after(page.events.last().expect("non-empty"))
                .expect("cursor after the page");
            if !page.more {
                break;
            }
        }
        last
    }

    #[tokio::test]
    async fn forward_history_and_the_read_cursor_come_back_from_the_daemon() {
        let dir = tempfile::tempdir().expect("temp dir");
        let daemon = test_daemon(dir.path());
        let Reply::GuildCreated(guild) = daemon
            .dispatch(Op::CreateGuild {
                name: "forward".to_string(),
            })
            .await
            .expect("create guild")
        else {
            panic!("expected a created guild");
        };
        let channel = daemon
            .client
            .default_channel(guild.id)
            .expect("default channel");
        for body in ["first", "second", "third"] {
            daemon
                .client
                .post_message(guild.id, channel.id, body)
                .expect("post message");
        }

        let Reply::Events(backwards) = daemon
            .dispatch(Op::History {
                guild_id: guild.id,
                channel_id: channel.id,
                limit: 50,
            })
            .await
            .expect("newest-first history")
        else {
            panic!("expected events");
        };
        let Reply::HistoryPage(forward_channel) = daemon
            .dispatch(Op::ChannelEventsAfter {
                guild_id: guild.id,
                channel_id: channel.id,
                cursor: None,
                limit: 50,
            })
            .await
            .expect("channel forward page")
        else {
            panic!("expected a history page");
        };
        let forward_ids: Vec<_> = forward_channel
            .events
            .iter()
            .map(|event| event.id().expect("event id"))
            .collect();
        let backward_ids: Vec<_> = backwards
            .iter()
            .map(|event| event.id().expect("event id"))
            .collect();
        assert_eq!(
            forward_ids, backward_ids,
            "the daemon's stored history and a forward page carry the same events in the same order"
        );
        assert!(!forward_channel.more);

        let Reply::HistoryPage(forward_guild) = daemon
            .dispatch(Op::EventsAfter {
                guild_id: guild.id,
                cursor: None,
                limit: 100,
            })
            .await
            .expect("guild forward page")
        else {
            panic!("expected a history page");
        };
        assert!(forward_guild.events.len() >= forward_channel.events.len());
        assert!(!forward_guild.more);

        // Nothing marked yet: the watermark is the start of the log.
        let Reply::ReadCursor { cursor } = daemon
            .dispatch(Op::ReadCursor {
                guild_id: guild.id,
                channel_id: channel.id,
            })
            .await
            .expect("read cursor")
        else {
            panic!("expected a read cursor");
        };
        assert_eq!(cursor, ovvc_core::SyncCursor::start());

        let third = forward_channel.events.last().expect("the newest event");
        let third_id = third.id().expect("event id");
        daemon
            .client
            .mark_read(guild.id, channel.id, third_id)
            .expect("mark read");

        let Reply::ReadCursor { cursor } = daemon
            .dispatch(Op::ReadCursor {
                guild_id: guild.id,
                channel_id: channel.id,
            })
            .await
            .expect("read cursor")
        else {
            panic!("expected a read cursor");
        };
        assert_eq!(
            cursor.event_id,
            Some(third_id),
            "the stored watermark names the marked event"
        );
        assert!(cursor.lamport > 0);
    }

    #[tokio::test]
    async fn role_writes_persist_and_are_visible_to_a_member() {
        let dir = tempfile::tempdir().expect("temp dir");
        let alice = ovvc_core::Identity::from_seed([81u8; 32]);
        let bob = ovvc_core::Identity::from_seed([82u8; 32]);
        let mut store = ovvc_client::Store::open(dir.path()).expect("store");
        let created = store
            .create_guild("role-writes", &alice)
            .expect("create guild");
        let guild = created.guild.id;
        let general = created.general.id;
        let everyone = ovvc_core::everyone_role_id(guild);
        store
            .append_member_joined(guild, "bob", &bob)
            .expect("bob joins")
            .expect("a new member");
        let storage = ovvc_client::shared_storage(store);

        let founder_daemon = test_daemon_for(alice, storage.clone(), dir.path());
        let member_daemon = test_daemon_for(bob.clone(), storage, dir.path());

        // Create.
        let Reply::Event(created_event) = founder_daemon
            .dispatch(Op::RoleWrite {
                guild_id: guild,
                write: ovvc_core::RoleWrite::Create {
                    name: "Moderate".to_string(),
                    colour: 0x0011_2233,
                    position: 3,
                    permissions: ovvc_core::Permission::MANAGE_MESSAGES,
                },
            })
            .await
            .expect("create role")
        else {
            panic!("expected the created event");
        };
        let role_id = match &created_event.body.kind {
            EventKind::RoleCreated { role_id, .. } => *role_id,
            other => panic!("expected RoleCreated, got {other:?}"),
        };
        assert_eq!(created_event.body.author, founder_daemon.client.author_id());
        assert_ne!(role_id, everyone, "the daemon never allocates @everyone");

        // Update.
        let Reply::Event(updated) = founder_daemon
            .dispatch(Op::RoleWrite {
                guild_id: guild,
                write: ovvc_core::RoleWrite::Update {
                    role_id,
                    name: "Moderators".to_string(),
                    colour: 0,
                    position: 4,
                    permissions: ovvc_core::Permission::MANAGE_MESSAGES,
                },
            })
            .await
            .expect("update role")
        else {
            panic!("expected the updated event");
        };
        assert!(matches!(updated.body.kind, EventKind::RoleUpdated { .. }));

        // Assign. The member's own daemon can read the effective bit.
        let Reply::Event(assigned) = founder_daemon
            .dispatch(Op::RoleWrite {
                guild_id: guild,
                write: ovvc_core::RoleWrite::Assign {
                    role_id,
                    target: bob.author_id(),
                },
            })
            .await
            .expect("assign role")
        else {
            panic!("expected the assignment event");
        };
        assert!(matches!(assigned.body.kind, EventKind::RoleAssigned { .. }));
        let Reply::Permissions { bits } = member_daemon
            .dispatch(Op::Permissions {
                guild_id: guild,
                channel_id: general,
            })
            .await
            .expect("member permissions")
        else {
            panic!("expected permissions");
        };
        assert_ne!(
            bits & ovvc_core::Permission::MANAGE_MESSAGES,
            0,
            "the assigned role grants its bit"
        );

        // Revoke removes it from the member's effective permissions.
        let Reply::Event(revoked) = founder_daemon
            .dispatch(Op::RoleWrite {
                guild_id: guild,
                write: ovvc_core::RoleWrite::Revoke {
                    role_id,
                    target: bob.author_id(),
                },
            })
            .await
            .expect("revoke role")
        else {
            panic!("expected the revoke event");
        };
        assert!(matches!(revoked.body.kind, EventKind::RoleRevoked { .. }));
        let Reply::Permissions { bits } = member_daemon
            .dispatch(Op::Permissions {
                guild_id: guild,
                channel_id: general,
            })
            .await
            .expect("member permissions")
        else {
            panic!("expected permissions");
        };
        assert_eq!(bits & ovvc_core::Permission::MANAGE_MESSAGES, 0);

        // Assign again, then set and clear an override.
        founder_daemon
            .dispatch(Op::RoleWrite {
                guild_id: guild,
                write: ovvc_core::RoleWrite::Assign {
                    role_id,
                    target: bob.author_id(),
                },
            })
            .await
            .expect("assign again");
        let Reply::Event(override_set) = founder_daemon
            .dispatch(Op::RoleWrite {
                guild_id: guild,
                write: ovvc_core::RoleWrite::OverrideSet {
                    role_id,
                    target_channel: general,
                    allow: 0,
                    deny: ovvc_core::Permission::MANAGE_MESSAGES,
                },
            })
            .await
            .expect("set override")
        else {
            panic!("expected the override event");
        };
        assert!(matches!(
            override_set.body.kind,
            EventKind::ChannelOverrideSet { .. }
        ));
        let Reply::Permissions { bits } = member_daemon
            .dispatch(Op::Permissions {
                guild_id: guild,
                channel_id: general,
            })
            .await
            .expect("member permissions")
        else {
            panic!("expected permissions");
        };
        assert_eq!(
            bits & ovvc_core::Permission::MANAGE_MESSAGES,
            0,
            "the channel deny wins"
        );

        // A clear answers `Unit` but still writes the event, which the
        // subscriber stream and the event page both see.
        assert!(matches!(
            founder_daemon
                .dispatch(Op::RoleWrite {
                    guild_id: guild,
                    write: ovvc_core::RoleWrite::OverrideClear {
                        role_id,
                        target_channel: general,
                    },
                })
                .await
                .expect("clear override"),
            Reply::Unit
        ));
        let Reply::Permissions { bits } = member_daemon
            .dispatch(Op::Permissions {
                guild_id: guild,
                channel_id: general,
            })
            .await
            .expect("member permissions")
        else {
            panic!("expected permissions");
        };
        assert_ne!(
            bits & ovvc_core::Permission::MANAGE_MESSAGES,
            0,
            "clearing the deny restores the role's bit"
        );

        // Delete tombstones the definition; the still-assigned role is inert.
        let Reply::Event(deleted) = founder_daemon
            .dispatch(Op::RoleWrite {
                guild_id: guild,
                write: ovvc_core::RoleWrite::Delete { role_id },
            })
            .await
            .expect("delete role")
        else {
            panic!("expected the delete event");
        };
        assert!(matches!(deleted.body.kind, EventKind::RoleDeleted { .. }));
        let Reply::Permissions { bits } = member_daemon
            .dispatch(Op::Permissions {
                guild_id: guild,
                channel_id: general,
            })
            .await
            .expect("member permissions")
        else {
            panic!("expected permissions");
        };
        assert_eq!(bits & ovvc_core::Permission::MANAGE_MESSAGES, 0);

        // The whole write history is readable as ordinary events.
        let Reply::HistoryPage(page) = member_daemon
            .dispatch(Op::EventsAfter {
                guild_id: guild,
                cursor: None,
                limit: 100,
            })
            .await
            .expect("read the log")
        else {
            panic!("expected a history page");
        };
        let kinds = page
            .events
            .iter()
            .map(|event| format!("{:?}", event.body.kind))
            .collect::<Vec<_>>();
        for expected in [
            "RoleCreated",
            "RoleUpdated",
            "RoleAssigned",
            "RoleRevoked",
            "ChannelOverrideSet",
            "ChannelOverrideCleared",
            "RoleDeleted",
        ] {
            assert!(
                kinds.iter().any(|kind| kind.starts_with(expected)),
                "the log is missing {expected}: {kinds:?}"
            );
        }
    }

    #[tokio::test]
    async fn a_member_with_manage_roles_cannot_escalate() {
        let dir = tempfile::tempdir().expect("temp dir");
        let alice = ovvc_core::Identity::from_seed([83u8; 32]);
        let bob = ovvc_core::Identity::from_seed([84u8; 32]);
        let mut store = ovvc_client::Store::open(dir.path()).expect("store");
        let created = store
            .create_guild("escalation", &alice)
            .expect("create guild");
        let guild = created.guild.id;
        store
            .append_member_joined(guild, "bob", &bob)
            .expect("bob joins")
            .expect("a new member");
        let everyone = ovvc_core::everyone_role_id(guild);

        // The founder gives Bob a manager role at position 10. It holds
        // MANAGE_ROLES but not BAN_MEMBERS, which is the bit Bob tries to mint.
        let manager = store
            .append_role_write(
                guild,
                ovvc_core::RoleWrite::Create {
                    name: "Manager".to_string(),
                    colour: 0,
                    position: 10,
                    permissions: ovvc_core::Permission::MANAGE_ROLES
                        | ovvc_core::Permission::VIEW_CHANNEL
                        | ovvc_core::Permission::SEND_MESSAGES,
                },
                &alice,
            )
            .expect("create manager role");
        let manager_id = match &manager.body.kind {
            EventKind::RoleCreated { role_id, .. } => *role_id,
            other => panic!("expected RoleCreated, got {other:?}"),
        };
        store
            .append_role_write(
                guild,
                ovvc_core::RoleWrite::Assign {
                    role_id: manager_id,
                    target: bob.author_id(),
                },
                &alice,
            )
            .expect("assign manager role");

        let storage = ovvc_client::shared_storage(store);
        let member_daemon = test_daemon_for(bob, storage.clone(), dir.path());

        let refused = |error: ovvc_ipc::IpcError| {
            assert_eq!(error.kind, ovvc_ipc::ErrorKind::InvalidInput);
            assert!(
                error.message.contains("permission denied: manage roles"),
                "unexpected error: {}",
                error.message
            );
        };

        // Above Bob's rank.
        refused(
            member_daemon
                .dispatch(Op::RoleWrite {
                    guild_id: guild,
                    write: ovvc_core::RoleWrite::Create {
                        name: "Above".to_string(),
                        colour: 0,
                        position: 11,
                        permissions: ovvc_core::Permission::VIEW_CHANNEL,
                    },
                })
                .await
                .expect_err("a role above the actor is refused"),
        );

        // A bit Bob does not hold.
        refused(
            member_daemon
                .dispatch(Op::RoleWrite {
                    guild_id: guild,
                    write: ovvc_core::RoleWrite::Create {
                        name: "Banner".to_string(),
                        colour: 0,
                        position: 9,
                        permissions: ovvc_core::Permission::BAN_MEMBERS,
                    },
                })
                .await
                .expect_err("a bit the actor lacks is refused"),
        );

        // `@everyone` is founder-only.
        refused(
            member_daemon
                .dispatch(Op::RoleWrite {
                    guild_id: guild,
                    write: ovvc_core::RoleWrite::Update {
                        role_id: everyone,
                        name: "@everyone".to_string(),
                        colour: 0,
                        position: 0,
                        permissions: ovvc_core::DEFAULT_EVERYONE
                            & !ovvc_core::Permission::SEND_MESSAGES,
                    },
                })
                .await
                .expect_err("a non-founder cannot edit @everyone"),
        );

        // A legitimate below-rank, subset write still succeeds.
        assert!(matches!(
            member_daemon
                .dispatch(Op::RoleWrite {
                    guild_id: guild,
                    write: ovvc_core::RoleWrite::Create {
                        name: "Helper".to_string(),
                        colour: 0,
                        position: 9,
                        permissions: ovvc_core::Permission::VIEW_CHANNEL,
                    },
                })
                .await
                .expect("a below-rank subset role is allowed"),
            Reply::Event(_)
        ));

        // The founder may edit `@everyone`.
        assert!(matches!(
            test_daemon_for(alice, storage, dir.path())
                .dispatch(Op::RoleWrite {
                    guild_id: guild,
                    write: ovvc_core::RoleWrite::Update {
                        role_id: everyone,
                        name: "@everyone".to_string(),
                        colour: 0,
                        position: 0,
                        permissions: ovvc_core::DEFAULT_EVERYONE
                            & !ovvc_core::Permission::MANAGE_CHANNELS,
                    },
                })
                .await
                .expect("the founder edits @everyone"),
            Reply::Event(_)
        ));
    }

    #[tokio::test]
    async fn moderation_ops_dispatch_every_action_and_report_state() {
        let dir = tempfile::tempdir().expect("temp dir");
        let alice = ovvc_core::Identity::from_seed([87u8; 32]);
        let bob = ovvc_core::Identity::from_seed([88u8; 32]);
        let carol = ovvc_core::Identity::from_seed([89u8; 32]);
        let dave = ovvc_core::Identity::from_seed([90u8; 32]);
        let mut store = ovvc_client::Store::open(dir.path()).expect("store");
        let created = store
            .create_guild("moderation-ops", &alice)
            .expect("create guild");
        let guild = created.guild.id;
        let general = created.general.id;
        store
            .append_member_joined(guild, "bob", &bob)
            .expect("bob joins");
        store
            .append_member_joined(guild, "carol", &carol)
            .expect("carol joins");
        store
            .append_member_joined(guild, "dave", &dave)
            .expect("dave joins");
        let storage = ovvc_client::shared_storage(store);

        let founder_daemon = test_daemon_for(alice.clone(), storage.clone(), dir.path());
        let moderator_daemon = test_daemon_for(bob.clone(), storage.clone(), dir.path());
        let carol_daemon = test_daemon_for(carol.clone(), storage.clone(), dir.path());
        let dave_daemon = test_daemon_for(dave.clone(), storage, dir.path());

        let Reply::Event(role_event) = founder_daemon
            .dispatch(Op::RoleWrite {
                guild_id: guild,
                write: ovvc_core::RoleWrite::Create {
                    name: "Moderator".to_string(),
                    colour: 0,
                    position: 5,
                    permissions: ovvc_core::Permission::KICK_MEMBERS
                        | ovvc_core::Permission::BAN_MEMBERS
                        | ovvc_core::Permission::MANAGE_MESSAGES,
                },
            })
            .await
            .expect("create moderator role")
        else {
            panic!("expected the created role event");
        };
        let EventKind::RoleCreated { role_id, .. } = role_event.body.kind else {
            panic!("expected RoleCreated");
        };
        founder_daemon
            .dispatch(Op::RoleWrite {
                guild_id: guild,
                write: ovvc_core::RoleWrite::Assign {
                    role_id,
                    target: bob.author_id(),
                },
            })
            .await
            .expect("assign moderator role");

        // The founder is protected from every moderation action.
        let error = moderator_daemon
            .dispatch(Op::Moderation {
                guild_id: guild,
                action: ovvc_core::ModerationAction::Kick {
                    target: alice.author_id(),
                    reason: "not allowed".to_string(),
                },
            })
            .await
            .expect_err("the founder cannot be kicked");
        assert!(
            error.message.contains("permission denied: kick members"),
            "unexpected error: {}",
            error.message
        );

        // Kick, ban, timeout and purge each return the event they wrote.
        let Reply::Event(timeout) = moderator_daemon
            .dispatch(Op::Moderation {
                guild_id: guild,
                action: ovvc_core::ModerationAction::Timeout {
                    target: carol.author_id(),
                    until: ovvc_core::now_unix() + 60,
                    reason: "slow down".to_string(),
                },
            })
            .await
            .expect("timeout carol")
        else {
            panic!("expected the timed-out event");
        };
        assert!(matches!(
            timeout.body.kind,
            EventKind::MemberTimedOut { .. }
        ));

        let Reply::ModerationState(state) = carol_daemon
            .dispatch(Op::ModerationState { guild_id: guild })
            .await
            .expect("carol's moderation state")
        else {
            panic!("expected moderation state");
        };
        assert!(state.timeout.is_some());
        assert!(state.ban.is_none());

        let Reply::Event(kick) = moderator_daemon
            .dispatch(Op::Moderation {
                guild_id: guild,
                action: ovvc_core::ModerationAction::Kick {
                    target: carol.author_id(),
                    reason: "spam".to_string(),
                },
            })
            .await
            .expect("kick carol")
        else {
            panic!("expected the kicked event");
        };
        assert!(matches!(kick.body.kind, EventKind::MemberKicked { .. }));

        let Reply::Event(ban) = moderator_daemon
            .dispatch(Op::Moderation {
                guild_id: guild,
                action: ovvc_core::ModerationAction::Ban {
                    target: dave.author_id(),
                    until: None,
                    reason: "raid".to_string(),
                },
            })
            .await
            .expect("ban dave")
        else {
            panic!("expected the banned event");
        };
        assert!(matches!(ban.body.kind, EventKind::MemberBanned { .. }));

        let Reply::ModerationState(state) = dave_daemon
            .dispatch(Op::ModerationState { guild_id: guild })
            .await
            .expect("dave's moderation state")
        else {
            panic!("expected moderation state");
        };
        assert!(
            state.ban.is_some(),
            "an indefinite ban is reported to its target"
        );

        let message = founder_daemon
            .client
            .post_message(guild, general, "off topic")
            .expect("founder posts a target message");
        let Reply::Event(purge) = moderator_daemon
            .dispatch(Op::Moderation {
                guild_id: guild,
                action: ovvc_core::ModerationAction::Purge {
                    target: message.id().expect("message id"),
                    reason: "off topic".to_string(),
                },
            })
            .await
            .expect("purge the message")
        else {
            panic!("expected the purged event");
        };
        assert!(matches!(purge.body.kind, EventKind::MessagePurged { .. }));
    }

    #[tokio::test]
    async fn a_non_member_role_write_is_refused_and_writes_nothing() {
        let dir = tempfile::tempdir().expect("temp dir");
        let alice = ovvc_core::Identity::from_seed([85u8; 32]);
        let charlie = ovvc_core::Identity::from_seed([86u8; 32]);
        let mut store = ovvc_client::Store::open(dir.path()).expect("store");
        let created = store
            .create_guild("membership", &alice)
            .expect("create guild");
        let guild = created.guild.id;
        let storage = ovvc_client::shared_storage(store);

        let founder_daemon = test_daemon_for(alice, storage.clone(), dir.path());
        // Adoption makes the membership gate authoritative for this guild.
        founder_daemon
            .dispatch(Op::AdoptRoster { guild_id: guild })
            .await
            .expect("adopt roster");
        let before = {
            let guard = storage.lock().expect("store lock");
            guard
                .events_after(guild, ovvc_core::SyncCursor::start(), 1000, usize::MAX)
                .expect("events")
                .events
                .len()
        };

        let stranger_daemon = test_daemon_for(charlie, storage.clone(), dir.path());
        let error = stranger_daemon
            .dispatch(Op::RoleWrite {
                guild_id: guild,
                write: ovvc_core::RoleWrite::Create {
                    name: "Takeover".to_string(),
                    colour: 0,
                    position: 1,
                    permissions: 0,
                },
            })
            .await
            .expect_err("a non-member is refused");
        assert_eq!(error.kind, ovvc_ipc::ErrorKind::InvalidInput);
        assert!(
            error.message.contains("author not on the roster"),
            "unexpected error: {}",
            error.message
        );

        let after = {
            let guard = storage.lock().expect("store lock");
            guard
                .events_after(guild, ovvc_core::SyncCursor::start(), 1000, usize::MAX)
                .expect("events")
                .events
                .len()
        };
        assert_eq!(before, after, "a refused write appends no event");
    }

    #[tokio::test]
    async fn permissions_for_the_founder_are_the_full_set() {
        let dir = tempfile::tempdir().expect("temp dir");
        let daemon = test_daemon(dir.path());
        let Reply::GuildCreated(guild) = daemon
            .dispatch(Op::CreateGuild {
                name: "founder-permissions".to_string(),
            })
            .await
            .expect("create guild")
        else {
            panic!("expected a created guild");
        };
        let channel = daemon
            .client
            .default_channel(guild.id)
            .expect("default channel");

        let Reply::Permissions { bits } = daemon
            .dispatch(Op::Permissions {
                guild_id: guild.id,
                channel_id: channel.id,
            })
            .await
            .expect("permissions")
        else {
            panic!("expected permissions");
        };
        assert_eq!(bits, u64::MAX, "the founder floor is every bit");
    }

    #[tokio::test]
    async fn permissions_for_a_limited_member_reflect_the_removed_bit_without_leaking() {
        let dir = tempfile::tempdir().expect("temp dir");
        let alice = ovvc_core::Identity::from_seed([71u8; 32]);
        let mut store = ovvc_client::Store::open(dir.path()).expect("store");
        let created = store
            .create_guild("limited-permissions", &alice)
            .expect("create guild");
        let guild = created.guild.id;
        let general = created.general.id;
        let hidden = store
            .create_channel(guild, "hidden", &alice)
            .expect("create hidden channel");
        let everyone = ovvc_core::everyone_role_id(guild);

        // @everyone keeps VIEW_CHANNEL but loses SEND_MESSAGES in `general`,
        // and loses VIEW_CHANNEL in `hidden`.
        append_signed(
            &mut store,
            &alice,
            guild,
            None,
            EventKind::ChannelOverrideSet {
                role_id: everyone,
                target: general,
                allow: 0,
                deny: ovvc_core::Permission::SEND_MESSAGES,
            },
        );
        append_signed(
            &mut store,
            &alice,
            guild,
            None,
            EventKind::ChannelOverrideSet {
                role_id: everyone,
                target: hidden.id,
                allow: 0,
                deny: ovvc_core::Permission::VIEW_CHANNEL,
            },
        );

        // Bob shares the store but is not the founder, so the role gate has to
        // evaluate the overrides instead of returning the founder floor.
        let bob = ovvc_core::Identity::from_seed([72u8; 32]);
        let client = Arc::new(
            Client::with_storage(bob, ovvc_client::shared_storage(store))
                .expect("in-process client"),
        );
        let (shutdown, _) = watch::channel(false);
        let daemon = Daemon::new(
            client,
            Arc::new(ovvc_config::Config::default()),
            dir.path().to_path_buf(),
            Endpoint::Unix(dir.path().join("daemon.sock")),
            shutdown,
            None,
        );

        let Reply::Permissions { bits } = daemon
            .dispatch(Op::Permissions {
                guild_id: guild,
                channel_id: general,
            })
            .await
            .expect("general permissions")
        else {
            panic!("expected permissions");
        };
        assert_eq!(
            bits & ovvc_core::Permission::SEND_MESSAGES,
            0,
            "the channel override removes the send bit"
        );
        assert_ne!(
            bits & ovvc_core::Permission::VIEW_CHANNEL,
            0,
            "the same channel stays visible"
        );

        let Reply::Permissions { bits: hidden_bits } = daemon
            .dispatch(Op::Permissions {
                guild_id: guild,
                channel_id: hidden.id,
            })
            .await
            .expect("hidden permissions")
        else {
            panic!("expected permissions");
        };
        assert_eq!(
            hidden_bits & ovvc_core::Permission::VIEW_CHANNEL,
            0,
            "a channel the author cannot see still answers, without the view bit"
        );

        // The reply is Bob's own bits. Alice, the founder, answers `u64::MAX`
        // in the same channel, so a reply that matched her would be a leak.
        let founder_bits = {
            let storage = daemon.client.storage();
            let store = storage.lock().expect("store lock");
            store
                .permissions_at(guild, alice.author_id(), Some(hidden.id))
                .expect("founder permissions")
        };
        assert_eq!(founder_bits, u64::MAX);
        assert_ne!(
            hidden_bits, founder_bits,
            "the handler must not answer with another member's bits"
        );
    }

    /// Direct messages are outbound-open by default; the privacy setting is
    /// inbound consent, and a local block still refuses the open.
    #[tokio::test]
    async fn deleting_a_commune_removes_it_from_this_device() {
        let dir = tempfile::tempdir().expect("temp dir");
        let daemon = test_daemon(dir.path());
        let guild = daemon.client.create_guild("delete me").expect("guild");
        daemon
            .dispatch(Op::DeleteGuild { guild_id: guild.id })
            .await
            .expect("delete commune");
        assert!(daemon.client.list_guilds().unwrap().is_empty());
        assert!(daemon.client.get_guild(guild.id).unwrap().is_none());
    }

    #[tokio::test]
    async fn social_dm_privacy_refuses_non_friends_and_blocked_peers() {
        let dir = tempfile::tempdir().expect("temp dir");
        let daemon = test_daemon(dir.path());
        let alice = daemon.client.identity().clone();
        let bob = ovvc_core::Identity::from_seed([221u8; 32]);
        let guild = daemon.client.create_guild("privacy").expect("guild");
        let channel = daemon
            .client
            .default_channel(guild.id)
            .expect("default channel");
        {
            let storage = daemon.client.storage();
            let mut store = storage.lock().expect("store lock");
            store
                .append_member_joined(guild.id, "bob", &bob)
                .expect("bob joins")
                .expect("a new member");
        }
        daemon
            .dm_privacy_check(Some(guild.id), bob.author_id())
            .expect("a non-friend may open an outbound direct message");
        daemon
            .dispatch(Op::SetSocialSettings {
                settings: SocialSettings {
                    allow_non_friend_dms: false,
                    ..SocialSettings::default()
                },
            })
            .await
            .expect("inbound-only privacy");
        daemon
            .dm_privacy_check(Some(guild.id), bob.author_id())
            .expect("turning inbound consent off does not block outbound messages");

        // Make the two friends in the signed log.
        let request = {
            let storage = daemon.client.storage();
            let mut store = storage.lock().expect("store lock");
            store
                .append_friend_event(
                    guild.id,
                    channel.id,
                    EventKind::FriendRequested {
                        peer: bob.author_id(),
                    },
                    &alice,
                )
                .expect("request")
        };
        let response = {
            let storage = daemon.client.storage();
            let mut store = storage.lock().expect("store lock");
            store
                .append_friend_event(
                    guild.id,
                    channel.id,
                    EventKind::FriendResponded {
                        peer: alice.author_id(),
                        accepted: true,
                    },
                    &bob,
                )
                .expect("response")
        };
        // The daemon's live hook folds them exactly as an event-loop delivery
        // would.
        daemon.apply_social_event(&request);
        daemon.apply_social_event(&response);
        daemon
            .dm_privacy_check(Some(guild.id), bob.author_id())
            .expect("a friend is allowed");

        // A local block wins over the friendship.
        daemon
            .dispatch(Op::BlockPeer {
                peer: bob.author_id(),
            })
            .await
            .expect("block bob");
        let blocked = daemon
            .dm_privacy_check(Some(guild.id), bob.author_id())
            .expect_err("a blocked peer is refused");
        assert!(
            blocked.message.contains("PEER_BLOCKED"),
            "unexpected error: {}",
            blocked.message
        );
        daemon
            .dispatch(Op::UnblockPeer {
                peer: bob.author_id(),
            })
            .await
            .expect("unblock bob");
        daemon
            .dm_privacy_check(Some(guild.id), bob.author_id())
            .expect("the friendship is visible again after unblock");

        // Settings persist through the store handle and are echoed back.
        let settings = SocialSettings {
            allow_non_friend_dms: true,
            requests: ovvc_core::RequestPolicy::FriendsOfFriends,
            presence: ovvc_core::PresencePolicy::Nobody,
        };
        daemon
            .dispatch(Op::SetSocialSettings {
                settings: settings.clone(),
            })
            .await
            .expect("set settings");
        let Reply::SocialSettings(stored) = daemon
            .dispatch(Op::GetSocialSettings)
            .await
            .expect("get settings")
        else {
            panic!("expected social settings");
        };
        assert_eq!(stored, settings);
        assert!(daemon.social_settings().allow_non_friend_dms);
        assert!(
            daemon.data_dir.join("social.json").exists(),
            "social settings persist in the daemon data dir"
        );

        // A `Nobody` policy ignores an incoming request entirely.
        daemon
            .dispatch(Op::SetSocialSettings {
                settings: SocialSettings {
                    requests: ovvc_core::RequestPolicy::Nobody,
                    ..SocialSettings::default()
                },
            })
            .await
            .expect("nobody policy");
        let carol = ovvc_core::Identity::from_seed([222u8; 32]);
        let request = {
            let storage = daemon.client.storage();
            let mut store = storage.lock().expect("store lock");
            store
                .append_member_joined(guild.id, "carol", &carol)
                .expect("carol joins");
            store
                .append_friend_event(
                    guild.id,
                    channel.id,
                    EventKind::FriendRequested {
                        peer: alice.author_id(),
                    },
                    &carol,
                )
                .expect("request")
        };
        assert!(!daemon.apply_social_event(&request));
        assert!(
            daemon
                .friends()
                .iter()
                .all(|entry| entry.author != carol.author_id()),
            "an ignored request leaves no relationship row"
        );
    }
}
