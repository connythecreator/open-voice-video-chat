//! Transport-free voice media for ovvc.
//!
//! This crate owns the parts of a voice call that are independent of the
//! network and the audio device:
//!
//! * [`codec`] — voice profiles and deterministic codec negotiation;
//! * [`call`] — the call membership state machine, mesh/flat-star topology
//!   and per-call codec, expiry and coordinator state;
//! * [`packet`] — the bounded, big-endian media packet;
//! * [`jitter`] — sequence extension, reordering and concealment;
//! * [`level`] — frame RMS and hysteresis-based speaking detection;
//! * [`loopback`] — a null-backend synthetic source, null sink and harness
//!   that drive encode, packet, jitter and decode without a sound card;
//! * [`pipeline`] — the declarative capture and playback gain graph;
//! * [`courier`] — the store-and-forward envelope, duty-cycle pacer and
//!   acknowledgement bookkeeping for packet radios;
//! * [`bandwidth`] — the nominal wire cost of each low-bandwidth profile;
//! * [`emulator`] — a seeded store-and-forward link for convergence runs.
//!
//! A later Opus/cpal stage drives these types but none of them require either.
//! The courier path is deliberately not a `Transport`: LoRa and BLE are packet
//! radios with duty cycles, not streams, and nothing here is wired to the
//! network yet.

pub mod bandwidth;
pub mod call;
pub mod codec;
pub mod courier;
pub mod emulator;
pub mod error;
pub mod jitter;
pub mod level;
pub mod loopback;
pub mod packet;
pub mod pipeline;
pub mod quality;
pub mod rtp;
pub mod video;

pub use bandwidth::{BandwidthProfile, ByteBudget, ProfileSpec};
pub use call::{
    CallId, CallTopology, MESH_LIMIT, MediaKeySchedule, VOICE_MEMBER_TIMEOUT_MS, VoiceAction,
    VoiceAudioStats, VoiceCall, VoiceChange, VoiceMember, VoiceMemberState, VoicePlane,
    VoiceSnapshot, VoiceUpdate, topology_for, topology_for_with_limit,
};
pub use codec::{
    MediaLimits, NegotiatedCodec, ProfileSet, SUPPORTED_FRAME_MS, VoiceProfile, common_profiles,
    negotiate, negotiate_with_limits, profile_from_toc,
};
pub use courier::{
    AcceptOutcome, BundleId, COURIER_VERSION, CourierBundle, CourierError, CourierFragment,
    CourierOutbox, CourierPacer, CourierPayload, CourierReassembler, CourierReceiver,
    DEFAULT_FRAGMENT_BYTES, DutyCycle, ExpiredBundle, MAX_BUNDLE_BYTES, MAX_FRAGMENT_BYTES,
    MAX_FRAGMENTS, MAX_PAYLOAD_BYTES, MAX_PAYLOADS, PayloadId, crc32,
};
pub use emulator::{CourierLink, LinkConfig, LinkStats};
pub use error::{MediaError, Result};
pub use jitter::{
    DEFAULT_DEPTH, JitterBuffer, JitterStats, MAX_BUFFERED, MediaFrame, PushOutcome,
    extend_sequence,
};
pub use level::{
    SPEAKING_HOLD_FRAMES, SPEAKING_OFF_DB, SPEAKING_ON_DB, SpeakingDetector, frame_rms_db,
};
pub use loopback::{
    AudioSink, AudioSource, FrameCodec, LoopbackHarness, LoopbackStats, NullSink, PcmCodec,
    SyntheticSource,
};
pub use packet::{MAX_MEDIA_PAYLOAD, MEDIA_VERSION, MediaKind, MediaPacket};
pub use pipeline::{
    AudioNode, AudioNodeKind, AudioPipeline, MAX_ID_LEN, MAX_INPUTS, MAX_NODES, MAX_SOURCES,
    PipelineError, PipelineRole,
};
pub use quality::{
    MAX_QUALITY_SEQUENCES, PeerQuality, PeerQualityReport, ProfileController, ProfilePolicy,
    QUALITY_WINDOW_SEQUENCES, ReceiveQuality, ReceiveQualitySet,
};
pub use video::{
    DEFAULT_MAX_PARTIAL_FRAMES, DEFAULT_PARTIAL_TIMEOUT, MAX_VIDEO_FRAGMENT_BYTES,
    MAX_VIDEO_FRAME_BYTES, VIDEO_FRAGMENT_HEADER_LEN, VIDEO_FRAGMENT_VERSION, VideoReassembler,
    VideoUnit, fragment_video,
};
