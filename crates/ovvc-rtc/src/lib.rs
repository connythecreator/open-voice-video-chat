//! WebRTC audio transport for ovvc calls.
//!
//! The media path carries an Opus payload in an
//! [`ovvc_media::MediaPacket`](ovvc_media::packet::MediaPacket). This crate
//! keeps that payload and the same [`MediaPacket`](ovvc_media::packet::MediaPacket)
//! boundary, but replaces the direct peer-to-peer transport with str0m 0.25
//! and its pure-Rust `rust-crypto` backend: each remote author gets a sans-IO
//! driver task with one UDP socket per local IPv4 address, the payload is
//! written as a 20 ms RTP sample, and the remote media is read back into a
//! `MediaPacket` event for the daemon to route to the audio service.
//!
//! Signalling is deliberately transport-free. [`RtcManager`] emits
//! [`RtcEvent::Signal`] values carrying an SDP or an ICE candidate; the daemon
//! is expected to move them over libp2p request-response. Identity and control
//! stay on libp2p.
//!
//! # Media encryption
//!
//! Every RTP payload is sealed end to end with
//! [`ovvc_crypto::MediaKeyring`] before it is written, and opened again before
//! it becomes a [`RtcEvent::Media`]. A peer with no installed key sends
//! nothing and its received frames are dropped and counted; plaintext is never
//! written or emitted. The manager takes the call's shared keyring in
//! [`RtcManager::new`], so the daemon publishes its epoch key and installs
//! authenticated peer keys through [`RtcManager::keyring`].
//!
//! # Offerer rule
//!
//! The lower [`AuthorId`](ovvc_core::AuthorId) creates the offer. Calling
//! [`RtcManager::ensure_peer`] on the higher side creates the connection but
//! emits nothing until the offer arrives.
//!
//! # Failure isolation
//!
//! A peer whose connection fails, or whose description cannot be applied, is
//! reported as [`RtcEvent::Error`] and removed. Every other peer keeps running;
//! one bad connection never stops the call.
//!
//! # Transport notes
//!
//! * The driver gathers host candidates for each IPv4 interface address.
//!   STUN and TURN are not implemented in this phase, and
//!   `RtcConfig::validate` rejects a non-empty `ice_servers` or `force_relay`
//!   instead of silently falling back to host candidates.
//! * Each peer owns one UDP socket per local address, so `Output::Transmit`
//!   can send from the source address the ICE agent selected. IPv6 candidates
//!   are not gathered in this phase.
//! * The driver records a fingerprint of the last wire payload rather than
//!   copying every frame for diagnostics.
//! * The DTLS certificate is generated in-process with `rcgen` and RustCrypto's
//!   `p256`/`ecdsa`, so neither `aws-lc` nor CMake is required.

mod candidates;
pub mod config;
mod dtls;
pub mod error;
pub mod manager;
mod media;
pub mod nat_punch;
mod peer;
pub mod signal;
pub mod udp_media;
pub mod video_e2ee;

pub use config::{
    ALLOWED_FRAME_MS, MAX_BITRATE_KBPS, MAX_ICE_URL_BYTES, MIN_BITRATE_KBPS, RtcConfig,
};
pub use error::{Result, RtcError};
pub use manager::{RtcEvent, RtcManager, RtcPeerStats, RtcStats, WireFingerprint};
pub use signal::{MAX_CANDIDATE_BYTES, MAX_MID_BYTES, MAX_SDP_BYTES, RtcSignal};
