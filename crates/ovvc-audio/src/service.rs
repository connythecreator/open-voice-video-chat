//! A threaded call service around [`AudioEngine`].
//!
//! The engine drives a device backend, and the PipeWire backend is `!Send`,
//! so the service owns both inside one dedicated OS thread. Callers talk to it
//! through an unbounded command channel and receive everything else on a
//! `tokio::sync::broadcast` channel, which means the thread needs no tokio
//! runtime of its own and the frontends can subscribe from async code.
//!
//! The loop runs at half a frame period. Each pass drains pending commands,
//! captures and publishes one packet, mixes and plays whatever the peer
//! jitter buffers have ready, and reports speaking changes. Four times a second
//! it publishes [`AudioStats`]. A [`AudioCommand::Stop`] closes the device, sends
//! [`AudioEvent::Stopped`] and exits; a fatal error sends [`AudioEvent::Error`]
//! and exits after closing the device. A refused [`AudioCommand::SetDevices`]
//! also sends [`AudioEvent::Error`], but keeps the previous device and the
//! service running.

use std::panic::AssertUnwindSafe;
use std::time::{Duration, Instant};

use ovvc_core::{AuthorId, ChannelId, GuildId};
use ovvc_media::call::CallId;
use ovvc_media::packet::MediaPacket;
use ovvc_media::{PeerQuality, ProfileSet, VOICE_SPECTRUM_BANDS, VoiceProfile};
use tokio::sync::broadcast;
use tokio::sync::mpsc;
use tokio::sync::mpsc::error::{TryRecvError, TrySendError};

use crate::backend::{BackendKind, EngineConfig, backend_candidates, build_backend_with_tone};
use crate::engine::AudioEngine;
use crate::error::{AudioError, Result};

/// How often the service publishes [`AudioStats`]. The speaking meter reads
/// the engine's smoothed bands from this sample, so a slower interval would
/// make the indicator trail the voice it describes.
const STATS_INTERVAL: Duration = Duration::from_millis(250);

/// Packets a call will queue before further remote media is dropped.
///
/// Voice loss is already handled by the jitter buffers, so dropping an
/// arriving packet under a flood is preferable to unbounded memory growth.
const MEDIA_QUEUE_CAPACITY: usize = 64;

/// How many queued media packets one service tick may hand to the engine.
///
/// The control queue is drained first and in full, so `Stop` and `SetState`
/// cannot be starved by a media flood.
const MAX_MEDIA_PER_TICK: usize = 8;

/// Everything one call needs to start its service thread.
#[derive(Clone)]
pub struct AudioCallConfig {
    /// Guild the call belongs to.
    pub guild_id: GuildId,
    /// Channel the call belongs to.
    pub channel_id: ChannelId,
    /// The negotiated call identity.
    pub call_id: CallId,
    /// The local author stamped on outgoing packets.
    pub local_author: AuthorId,
    /// Codec, jitter and pipeline settings.
    pub engine: EngineConfig,
    /// Which device backend to open.
    pub backend: BackendKind,
    /// A synthetic tone for the null backend, in hertz. `None` is a silent
    /// null device. This is a fixture setting supplied by the caller, not a
    /// process-global hook, so the library never reads the environment.
    pub test_tone_hz: Option<f32>,
    /// Initial mute gate, applied before the first capture frame so a member
    /// joining muted cannot transmit for a tick while `SetState` is in flight.
    pub muted: bool,
    /// Initial deafen gate, applied before the first playback frame.
    pub deafened: bool,
    /// Initial push-to-talk gate. The key starts unheld.
    pub push_to_talk: bool,
    /// Initial master output gain, applied before the first playback frame.
    /// It is `0.0..=2.0`; the engine clamps anything else.
    pub output_volume: f32,
    /// How the microphone decides whether a captured frame is sent.
    pub input_mode: crate::InputMode,
    /// Voice-activity sensitivity, `0..=100`.
    pub input_sensitivity: u8,
    /// Zero frames quieter than the voice-activity threshold.
    pub noise_gate: bool,
    /// Bring quiet frames up toward the automatic gain target.
    pub agc: bool,
    /// Subtract the speaker echo from the microphone before encoding.
    pub echo_cancellation: bool,
    /// Lower remote playback while the local detector hears voice.
    pub priority_speaker: bool,
    /// Where the service publishes media, speaking, stats and lifecycle
    /// events.
    pub events: broadcast::Sender<AudioEventEnvelope>,
    /// Identifies this service instance, so a late event from a stopped
    /// service cannot be mistaken for the one that replaced it.
    pub generation: u64,
}

impl std::fmt::Debug for AudioCallConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AudioCallConfig")
            .field("guild_id", &self.guild_id)
            .field("channel_id", &self.channel_id)
            .field("call_id", &self.call_id.to_hex())
            .field("local_author", &self.local_author)
            .field("engine", &self.engine)
            .field("backend", &self.backend)
            .field("test_tone_hz", &self.test_tone_hz)
            .field("muted", &self.muted)
            .field("deafened", &self.deafened)
            .field("push_to_talk", &self.push_to_talk)
            .field("output_volume", &self.output_volume)
            .field("input_mode", &self.input_mode)
            .field("input_sensitivity", &self.input_sensitivity)
            .field("noise_gate", &self.noise_gate)
            .field("agc", &self.agc)
            .field("echo_cancellation", &self.echo_cancellation)
            .field("priority_speaker", &self.priority_speaker)
            .field("generation", &self.generation)
            .finish_non_exhaustive()
    }
}

/// A service event tagged with the call it came from.
#[derive(Debug, Clone, PartialEq)]
pub struct AudioEventEnvelope {
    /// Guild the event belongs to.
    pub guild_id: GuildId,
    /// Channel the event belongs to.
    pub channel_id: ChannelId,
    /// The service instance that produced the event.
    pub generation: u64,
    /// The event itself.
    pub event: AudioEvent,
}

/// Commands accepted by a running service.
#[derive(Debug, Clone, PartialEq)]
pub enum AudioCommand {
    /// A packet received from a remote peer.
    ///
    /// [`AudioHandle::send`] moves this to the bounded media queue rather than
    /// the control queue, so a media flood cannot starve `Stop` or `SetState`.
    Media(MediaPacket),
    /// Replace the mute, deafen and push-to-talk gates.
    SetState {
        /// Stop sending microphone audio.
        muted: bool,
        /// Stop playing remote audio and discard buffered audio.
        deafened: bool,
        /// Only send while the push-to-talk key is held.
        push_to_talk: bool,
    },
    /// Feed receiver quality reports about this sender.
    Quality {
        /// The samples about the local sender.
        reports: Vec<PeerQuality>,
        /// Receipt time, in milliseconds.
        now_ms: u64,
    },
    /// Replace the allowed profile set and ceiling.
    SetProfiles {
        /// Profiles the roster and this build allow.
        allowed: ProfileSet,
        /// The best profile this call may use.
        ceiling: VoiceProfile,
        /// Receipt time, in milliseconds.
        now_ms: u64,
    },
    /// Tell the engine whether the push-to-talk key is currently held.
    ///
    /// This is local device state and is never published as a roster flag.
    PushToTalkHeld(bool),
    /// Hold the microphone silent while a local key is down. This is device
    /// state, not the published mute flag.
    PushToMuteHeld(bool),
    /// Reopen the capture and playback streams on different devices without
    /// ending the service. The new engine is built before the old one is shut
    /// down, and a failed open leaves the current devices running.
    SetDevices {
        capture_device: String,
        playback_device: String,
    },
    /// Write one already-mixed PCM frame to the playback device.
    ///
    /// A star hub owns its local mix in [`HubMixer`](crate::HubMixer) and
    /// sends the result here, because the device backend lives in this thread.
    /// The mesh engine never receives this command, so the two playback paths
    /// cannot write at the same time. Deafen is still applied by the engine.
    Playback(Vec<i16>),
    /// Hold playback back by `millis` so audio trails the video encoder's
    /// latency instead of running ahead of the picture.
    SetPlaybackDelay { millis: u64 },
    /// Set the master output gain, clamped by the engine to `0.0..=2.0`.
    ///
    /// This is the speaker volume for the whole call, on top of the playback
    /// pipeline gain.
    SetOutputVolume(f32),
    /// Set one remote author's playback gain, clamped to `0.0..=2.0`. It scales
    /// only that author's frames before the mix.
    SetUserVolume { author: AuthorId, volume: f32 },
    /// Turn the microphone loopback test on or off. The network path stays
    /// silent and remote playback is suppressed while it is on.
    SetMicTest(bool),
    /// Replace the input mode and capture processing in one write.
    ///
    /// Sensitivity is `0..=100`; the engine clamps it. The noise gate and the
    /// automatic gain controller change the captured signal, and the input
    /// mode decides whether that signal is sent at all.
    SetInput {
        mode: crate::InputMode,
        sensitivity: u8,
        noise_gate: bool,
        agc: bool,
        echo_cancellation: bool,
        priority_speaker: bool,
    },
    /// Mix the desktop monitor into the outgoing stream while screen sharing.
    SetScreenAudio(bool),
    /// Close the device and end the service thread.
    Stop,
}

/// Events published by a running service.
#[derive(Debug, Clone, PartialEq)]
pub enum AudioEvent {
    /// An encoded local packet for the transport to broadcast.
    Media(MediaPacket),
    /// The speaking detector changed state.
    Speaking(bool),
    /// Counters sampled four times a second.
    Stats(AudioStats),
    /// The service stopped because of this error.
    Error(String),
    /// The service closed the device and exited.
    Stopped,
}

/// A short snapshot of the call.
#[derive(Debug, Clone, PartialEq)]
pub struct AudioStats {
    /// The backend that was actually opened: `"pipewire"`, `"null"` or
    /// another implementation's name.
    pub backend: String,
    /// Frames read from the device since the service started.
    pub captured: u64,
    /// Packets encoded since the service started.
    pub packets: u64,
    /// Frames written to the device since the service started.
    pub played: u64,
    /// Frames the peer jitter buffers concealed.
    pub concealed: u64,
    /// Packets the peer jitter buffers considered lost.
    pub lost: u64,
    /// Peer payloads the decoders rejected.
    pub decode_errors: u64,
    /// Remote peer streams currently mixed.
    pub peers: usize,
    /// Backend underruns or overruns.
    pub xruns: u64,
    /// Estimated output latency in milliseconds.
    pub latency_ms: u64,
    /// Largest absolute mixed sample since the previous stats event.
    pub peak: i16,
    /// Root-mean-square level of the mixed samples since the previous stats
    /// event.
    pub rms: f32,
    /// Log-spaced levels of the local microphone, lowest frequency first.
    pub bands: [f32; VOICE_SPECTRUM_BANDS],
    /// The profile the microphone encoder currently targets.
    pub profile: VoiceProfile,
    /// The profiles this call may choose between.
    pub allowed_profiles: ProfileSet,
    /// The lowest profile decoded on any peer stream since the previous
    /// sample.
    pub downlink_profile: Option<VoiceProfile>,
    /// The receive-quality sample for every sender this engine hears.
    pub quality: Vec<PeerQuality>,
}

/// Commands the service thread handles on its unbounded control queue.
///
/// Media is excluded by construction: [`AudioHandle::send`] moves it to the
/// bounded media queue, so the control loop never has a media arm that cannot
/// be reached.
enum ServiceCommand {
    SetState {
        muted: bool,
        deafened: bool,
        push_to_talk: bool,
    },
    PushToTalkHeld(bool),
    PushToMuteHeld(bool),
    Quality {
        reports: Vec<PeerQuality>,
        now_ms: u64,
    },
    SetProfiles {
        allowed: ProfileSet,
        ceiling: VoiceProfile,
        now_ms: u64,
    },
    SetDevices {
        capture_device: String,
        playback_device: String,
    },
    Playback(Vec<i16>),
    SetPlaybackDelay(u64),
    SetOutputVolume(f32),
    SetUserVolume {
        author: AuthorId,
        volume: f32,
    },
    SetMicTest(bool),
    SetInput {
        mode: crate::InputMode,
        sensitivity: u8,
        noise_gate: bool,
        agc: bool,
        echo_cancellation: bool,
        priority_speaker: bool,
    },
    SetScreenAudio(bool),
    Stop,
}

/// Whether a command reached the service thread.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SendOutcome {
    /// The command was queued.
    Delivered,
    /// The bounded media queue was full, so the packet was dropped. The call
    /// keeps running; the packet is superseded by the next frame.
    Dropped,
}

/// A cloneable command handle to a running service.
#[derive(Debug, Clone)]
pub struct AudioHandle {
    control: mpsc::UnboundedSender<ServiceCommand>,
    media: mpsc::Sender<MediaPacket>,
}

impl AudioHandle {
    /// Send a command to the service thread.
    ///
    /// Media is offered to a bounded queue and dropped when the queue is full,
    /// so one flooding call member cannot grow memory without bound. A full
    /// queue returns [`SendOutcome::Dropped`] so the caller can count the
    /// loss. Lifecycle and state commands go on an unbounded control queue and
    /// cannot be lost behind that media. A closed control queue means the
    /// thread has exited, which lets a caller detect a stopped call rather
    /// than silently dropping commands.
    pub fn send(&self, command: AudioCommand) -> Result<SendOutcome> {
        let command = match command {
            AudioCommand::Media(packet) => {
                return match self.media.try_send(packet) {
                    Ok(()) => Ok(SendOutcome::Delivered),
                    Err(TrySendError::Full(_)) => Ok(SendOutcome::Dropped),
                    Err(TrySendError::Closed(_)) => Err(stopped()),
                };
            }
            AudioCommand::SetState {
                muted,
                deafened,
                push_to_talk,
            } => ServiceCommand::SetState {
                muted,
                deafened,
                push_to_talk,
            },
            AudioCommand::PushToTalkHeld(held) => ServiceCommand::PushToTalkHeld(held),
            AudioCommand::PushToMuteHeld(held) => ServiceCommand::PushToMuteHeld(held),
            AudioCommand::Quality { reports, now_ms } => {
                ServiceCommand::Quality { reports, now_ms }
            }
            AudioCommand::SetProfiles {
                allowed,
                ceiling,
                now_ms,
            } => ServiceCommand::SetProfiles {
                allowed,
                ceiling,
                now_ms,
            },
            AudioCommand::SetDevices {
                capture_device,
                playback_device,
            } => ServiceCommand::SetDevices {
                capture_device,
                playback_device,
            },
            AudioCommand::Playback(samples) => ServiceCommand::Playback(samples),
            AudioCommand::SetPlaybackDelay { millis } => ServiceCommand::SetPlaybackDelay(millis),
            AudioCommand::SetOutputVolume(volume) => ServiceCommand::SetOutputVolume(volume),
            AudioCommand::SetUserVolume { author, volume } => {
                ServiceCommand::SetUserVolume { author, volume }
            }
            AudioCommand::SetMicTest(enabled) => ServiceCommand::SetMicTest(enabled),
            AudioCommand::SetInput {
                mode,
                sensitivity,
                noise_gate,
                agc,
                echo_cancellation,
                priority_speaker,
            } => ServiceCommand::SetInput {
                mode,
                sensitivity,
                noise_gate,
                agc,
                echo_cancellation,
                priority_speaker,
            },
            AudioCommand::SetScreenAudio(enabled) => ServiceCommand::SetScreenAudio(enabled),
            AudioCommand::Stop => ServiceCommand::Stop,
        };
        self.control.send(command).map_err(|_| stopped())?;
        Ok(SendOutcome::Delivered)
    }
}

fn stopped() -> AudioError {
    AudioError::Backend("the audio service is no longer running".to_string())
}

/// Start a call service on its own OS thread.
///
/// The backend is built and started inside the thread, which is required for
/// the `!Send` PipeWire backend. The returned join handle finishes after the
/// service sends [`AudioEvent::Stopped`] or [`AudioEvent::Error`].
pub fn spawn(config: AudioCallConfig) -> Result<(AudioHandle, std::thread::JoinHandle<()>)> {
    // Validate before spawning so an obviously bad call never starts a thread.
    config.engine.validate()?;

    let (control, control_rx) = mpsc::unbounded_channel();
    let (media, media_rx) = mpsc::channel(MEDIA_QUEUE_CAPACITY);
    let events = config.events.clone();
    let guild_id = config.guild_id;
    let channel_id = config.channel_id;
    let generation = config.generation;
    let join = std::thread::Builder::new()
        .name("ovvc-audio-service".to_string())
        .spawn(move || {
            // A panic must still retire the service: otherwise the daemon
            // keeps a handle to a dead thread and never learns why the call
            // went silent.
            let outcome = std::panic::catch_unwind(AssertUnwindSafe(|| {
                run_service(config, control_rx, media_rx)
            }));
            if outcome.is_err() {
                let _ = events.send(AudioEventEnvelope {
                    guild_id,
                    channel_id,
                    generation,
                    event: AudioEvent::Error("the audio service panicked".to_string()),
                });
                let _ = events.send(AudioEventEnvelope {
                    guild_id,
                    channel_id,
                    generation,
                    event: AudioEvent::Stopped,
                });
            }
        })
        .map_err(AudioError::Io)?;
    Ok((AudioHandle { control, media }, join))
}

fn run_service(
    config: AudioCallConfig,
    commands: mpsc::UnboundedReceiver<ServiceCommand>,
    media: mpsc::Receiver<MediaPacket>,
) {
    let guild_id = config.guild_id;
    let channel_id = config.channel_id;
    let generation = config.generation;
    let events = config.events.clone();

    if let Err(err) = service_loop(config, commands, media) {
        // An error retires the service, so announce the stop as well. A
        // non-fatal error, such as a refused device switch, is sent from
        // inside the loop and does not reach this branch.
        let _ = events.send(AudioEventEnvelope {
            guild_id,
            channel_id,
            generation,
            event: AudioEvent::Error(err.to_string()),
        });
        let _ = events.send(AudioEventEnvelope {
            guild_id,
            channel_id,
            generation,
            event: AudioEvent::Stopped,
        });
    }
}

/// Build a backend and start it exactly once through the engine.
///
/// `auto` tries PipeWire, then ALSA, then null, stopping at the first backend
/// that starts, which is the documented behaviour of [`BackendKind::Auto`]. A
/// codec or configuration failure is never retried on the next backend.
fn open_engine(config: &AudioCallConfig) -> Result<(AudioEngine, &'static str)> {
    let mut last_error = None;
    for kind in backend_candidates(config.backend) {
        let (backend, backend_name) =
            match build_backend_with_tone(kind, &config.engine, config.test_tone_hz) {
                Ok(pair) => pair,
                Err(error) if config.backend == BackendKind::Auto => {
                    last_error = Some(error);
                    continue;
                }
                Err(error) => return Err(error),
            };
        match AudioEngine::new(
            config.call_id,
            config.local_author,
            config.engine.clone(),
            backend,
        ) {
            Ok(engine) => return Ok((engine, backend_name)),
            Err(error @ AudioError::Backend(_)) if config.backend == BackendKind::Auto => {
                last_error = Some(error);
            }
            Err(error) => return Err(error),
        }
    }
    Err(last_error
        .unwrap_or_else(|| AudioError::Backend("no audio backend was available".to_string())))
}

fn service_loop(
    mut config: AudioCallConfig,
    mut commands: mpsc::UnboundedReceiver<ServiceCommand>,
    mut media: mpsc::Receiver<MediaPacket>,
) -> Result<()> {
    let (mut engine, mut backend_name) = open_engine(&config)?;
    // Apply the join-time gates before the first capture or playback step, so
    // a member who joins muted, deafened or on push-to-talk never sends or
    // plays a frame while the daemon's initial SetState is in flight.
    engine.set_muted(config.muted)?;
    engine.set_deafened(config.deafened)?;
    engine.set_push_to_talk(config.push_to_talk);
    engine.set_output_volume(config.output_volume);
    engine.set_priority_speaker(config.priority_speaker);
    engine.set_input(
        config.input_mode,
        config.input_sensitivity,
        config.noise_gate,
        config.agc,
        config.echo_cancellation,
    );

    let events = config.events.clone();
    let guild_id = config.guild_id;
    let channel_id = config.channel_id;
    let generation = config.generation;
    let envelope = |event: AudioEvent| AudioEventEnvelope {
        guild_id,
        channel_id,
        generation,
        event,
    };

    // Half a frame keeps command latency below one playback step.
    let tick = Duration::from_micros(u64::from(config.engine.frame_ms) * 1_000 / 2)
        .max(Duration::from_millis(1));
    let mut last_speaking = engine.speaking();
    // Publish the first stats immediately so a caller learns the backend name
    // without waiting a second.
    let mut last_stats = Instant::now()
        .checked_sub(STATS_INTERVAL)
        .unwrap_or_else(Instant::now);
    let mut energy = Energy::default();

    let result = drive(
        &mut engine,
        &mut config,
        &mut commands,
        &mut media,
        &events,
        &envelope,
        &mut backend_name,
        tick,
        &mut last_speaking,
        &mut last_stats,
        &mut energy,
    );

    // A Stop inside `drive` already closed the device; stop is idempotent, and
    // this also covers the error path and a dropped command handle.
    let stopped = engine.shutdown();
    result?;
    stopped
}

#[allow(clippy::too_many_arguments)]
fn drive(
    engine: &mut AudioEngine,
    config: &mut AudioCallConfig,
    commands: &mut mpsc::UnboundedReceiver<ServiceCommand>,
    media: &mut mpsc::Receiver<MediaPacket>,
    events: &broadcast::Sender<AudioEventEnvelope>,
    envelope: &impl Fn(AudioEvent) -> AudioEventEnvelope,
    backend_name: &mut &'static str,
    tick: Duration,
    last_speaking: &mut bool,
    last_stats: &mut Instant,
    energy: &mut Energy,
) -> Result<()> {
    // Keep the gates in the service as well as the engine, so a device switch
    // can apply them to the replacement engine before it handles a frame.
    let mut muted = config.muted;
    let mut deafened = config.deafened;
    let mut push_to_talk = config.push_to_talk;
    let mut push_to_talk_held = false;
    let mut push_to_mute_held = false;
    let mut output_volume = config.output_volume;
    let mut input_mode = config.input_mode;
    let mut input_sensitivity = config.input_sensitivity;
    let mut noise_gate = config.noise_gate;
    let mut agc = config.agc;
    let mut echo_cancellation = config.echo_cancellation;
    let mut priority_speaker = config.priority_speaker;
    let mut screen_audio_on = false;
    let mut playback_delay_ms = 0u64;

    loop {
        let mut stop = false;
        loop {
            match commands.try_recv() {
                Ok(ServiceCommand::SetState {
                    muted: next_muted,
                    deafened: next_deafened,
                    push_to_talk: next_push_to_talk,
                }) => {
                    muted = next_muted;
                    deafened = next_deafened;
                    push_to_talk = next_push_to_talk;
                    engine.set_muted(muted)?;
                    engine.set_deafened(deafened)?;
                    engine.set_push_to_talk(push_to_talk);
                }
                Ok(ServiceCommand::PushToTalkHeld(held)) => {
                    push_to_talk_held = held;
                    engine.set_push_to_talk_held(held);
                }
                Ok(ServiceCommand::PushToMuteHeld(held)) => {
                    push_to_mute_held = held;
                    engine.set_push_to_mute_held(held);
                }
                Ok(ServiceCommand::Quality { reports, now_ms }) => {
                    // The controller only picks Opus tiers, so a failure here
                    // is a real encoder fault. Report it instead of silently
                    // keeping the old profile.
                    if let Err(error) = engine.observe_quality(&reports, now_ms) {
                        let _ = events.send(envelope(AudioEvent::Error(error.to_string())));
                    }
                }
                Ok(ServiceCommand::SetProfiles {
                    allowed,
                    ceiling,
                    now_ms,
                }) => {
                    if let Err(error) = engine.set_profiles(allowed, ceiling, now_ms) {
                        // A roster that leaves no common profile must not
                        // stop a live call. Keep the current encoder and tell
                        // the frontend why the set did not apply.
                        let _ = events.send(envelope(AudioEvent::Error(error.to_string())));
                    }
                }
                Ok(ServiceCommand::SetDevices {
                    capture_device,
                    playback_device,
                }) => {
                    if let Err(error) = switch_devices(
                        engine,
                        config,
                        backend_name,
                        capture_device,
                        playback_device,
                        muted,
                        deafened,
                        push_to_talk,
                        push_to_talk_held,
                        push_to_mute_held,
                        output_volume,
                        input_mode,
                        input_sensitivity,
                        noise_gate,
                        agc,
                        echo_cancellation,
                        priority_speaker,
                        screen_audio_on,
                    ) {
                        // A bad picker choice must not kill a live call. The
                        // old engine is still running; tell the frontend why
                        // the choice did not apply.
                        let _ = events.send(envelope(AudioEvent::Error(error)));
                    } else {
                        *last_speaking = engine.speaking();
                        *last_stats = Instant::now()
                            .checked_sub(STATS_INTERVAL)
                            .unwrap_or_else(Instant::now);
                        // A replacement engine starts undelayed; keep the
                        // call's audio/video offset across the switch.
                        engine.set_playback_delay(playback_delay_ms);
                    }
                }
                Ok(ServiceCommand::SetPlaybackDelay(millis)) => {
                    playback_delay_ms = millis;
                    engine.set_playback_delay(millis);
                }
                Ok(ServiceCommand::SetOutputVolume(volume)) => {
                    output_volume = volume.clamp(0.0, 2.0);
                    engine.set_output_volume(output_volume);
                }
                Ok(ServiceCommand::SetUserVolume { author, volume }) => {
                    engine.set_user_volume(author, volume);
                }
                Ok(ServiceCommand::SetMicTest(enabled)) => {
                    engine.set_mic_test(enabled);
                }
                Ok(ServiceCommand::SetInput {
                    mode,
                    sensitivity,
                    noise_gate: next_noise_gate,
                    agc: next_agc,
                    echo_cancellation: next_echo_cancellation,
                    priority_speaker: next_priority_speaker,
                }) => {
                    input_mode = mode;
                    input_sensitivity = sensitivity.min(100);
                    noise_gate = next_noise_gate;
                    agc = next_agc;
                    echo_cancellation = next_echo_cancellation;
                    priority_speaker = next_priority_speaker;
                    engine.set_priority_speaker(priority_speaker);
                    engine.set_input(
                        input_mode,
                        input_sensitivity,
                        noise_gate,
                        agc,
                        echo_cancellation,
                    );
                }
                Ok(ServiceCommand::SetScreenAudio(enabled)) => {
                    if let Err(error) = engine.set_screen_audio(enabled) {
                        screen_audio_on = false;
                        let _ = events.send(envelope(AudioEvent::Error(error.to_string())));
                    } else {
                        screen_audio_on = enabled;
                    }
                }
                Ok(ServiceCommand::Playback(samples)) => {
                    // An empty mix is a valid tick with nothing ready; it must
                    // not be written as a zero-length device frame.
                    if !samples.is_empty() {
                        engine.play_local_mix(&samples)?;
                        energy.accumulate(&samples);
                    }
                }
                Ok(ServiceCommand::Stop) => {
                    stop = true;
                    break;
                }
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    // The handle was dropped; treat it as a stop request.
                    stop = true;
                    break;
                }
            }
        }

        // Drain a bounded slice of remote media, so capture and playback still
        // run under a flood and the queue cannot crowd out the control path.
        for _ in 0..MAX_MEDIA_PER_TICK {
            match media.try_recv() {
                Ok(packet) => engine.receive(&packet)?,
                Err(mpsc::error::TryRecvError::Empty) => break,
                Err(mpsc::error::TryRecvError::Disconnected) => break,
            }
        }

        if stop {
            // Close the device before announcing the stop, as the contract
            // for a clean shutdown.
            engine.shutdown()?;
            let _ = events.send(envelope(AudioEvent::Stopped));
            return Ok(());
        }

        if let Some(packet) = engine.pump_capture()? {
            let _ = events.send(envelope(AudioEvent::Media(packet)));
        }

        if let Some(samples) = engine.pump_playback()? {
            energy.accumulate(&samples);
        }

        let speaking = engine.speaking();
        if speaking != *last_speaking {
            *last_speaking = speaking;
            let _ = events.send(envelope(AudioEvent::Speaking(speaking)));
        }

        if last_stats.elapsed() >= STATS_INTERVAL {
            *last_stats = Instant::now();
            let stats = collect_stats(engine, backend_name, energy);
            let _ = events.send(envelope(AudioEvent::Stats(stats)));
        }

        std::thread::sleep(tick);
    }
}

/// Reopen both streams on new devices without ending the call.
///
/// The replacement engine is built and its call gates are applied before the
/// old device is closed, so a device that cannot open leaves the current
/// engine running. The configuration only keeps the new names once the switch
/// has succeeded, which matches the service's stats and a later switch.
#[allow(clippy::too_many_arguments)]
fn switch_devices(
    engine: &mut AudioEngine,
    config: &mut AudioCallConfig,
    backend_name: &mut &'static str,
    capture_device: String,
    playback_device: String,
    muted: bool,
    deafened: bool,
    push_to_talk: bool,
    push_to_talk_held: bool,
    push_to_mute_held: bool,
    output_volume: f32,
    input_mode: crate::InputMode,
    input_sensitivity: u8,
    noise_gate: bool,
    agc: bool,
    echo_cancellation: bool,
    priority_speaker: bool,
    screen_audio_on: bool,
) -> std::result::Result<(), String> {
    let previous = (
        config.engine.capture_device.clone(),
        config.engine.playback_device.clone(),
    );
    config.engine.capture_device = capture_device.clone();
    config.engine.playback_device = playback_device.clone();
    let opened = config
        .engine
        .validate()
        .map_err(|error| error.to_string())
        .and_then(|()| open_engine(config).map_err(|error| error.to_string()));
    let (mut next, next_backend) = match opened {
        Ok(pair) => pair,
        Err(error) => {
            config.engine.capture_device = previous.0;
            config.engine.playback_device = previous.1;
            return Err(format!(
                "could not switch to capture device {capture_device:?} and playback device \
                 {playback_device:?}: {error}"
            ));
        }
    };
    // A gate failure on the replacement must also leave the old engine alone.
    if let Err(error) = next
        .set_muted(muted)
        .and_then(|()| next.set_deafened(deafened))
    {
        config.engine.capture_device = previous.0;
        config.engine.playback_device = previous.1;
        return Err(format!(
            "the audio engine for capture device {capture_device:?} and playback device \
             {playback_device:?} could not apply the call gates: {error}"
        ));
    }
    next.set_push_to_talk(push_to_talk);
    next.set_push_to_talk_held(push_to_talk_held);
    next.set_push_to_mute_held(push_to_mute_held);
    next.set_output_volume(output_volume);
    next.set_input(
        input_mode,
        input_sensitivity,
        noise_gate,
        agc,
        echo_cancellation,
    );
    next.set_priority_speaker(priority_speaker);
    if screen_audio_on && let Err(error) = next.set_screen_audio(true) {
        // A monitor that cannot reopen must not fail the device switch; the
        // microphone still works and the next share can try again.
        let _ = error;
    }
    // The new device is open, so the old one can be closed and replaced.
    let _ = engine.shutdown();
    *engine = next;
    *backend_name = next_backend;
    Ok(())
}

fn collect_stats(
    engine: &mut AudioEngine,
    backend_name: &'static str,
    energy: &mut Energy,
) -> AudioStats {
    let stats = engine.sample_stats();
    let backend = engine.backend_stats();
    let (peak, rms) = energy.take();
    AudioStats {
        backend: backend_name.to_string(),
        captured: stats.captured,
        packets: stats.packets,
        played: stats.played,
        concealed: stats.concealed,
        lost: stats.lost,
        decode_errors: stats.decode_errors,
        peers: stats.peers,
        xruns: backend.xruns,
        latency_ms: backend.latency_ms,
        peak,
        rms,
        bands: stats.bands,
        profile: stats.profile,
        allowed_profiles: stats.allowed_profiles,
        downlink_profile: stats.downlink_profile,
        quality: stats.quality,
    }
}

/// Peak and RMS accumulated between stats events.
#[derive(Debug, Default)]
struct Energy {
    peak: i16,
    sum_squares: f64,
    count: u64,
}

impl Energy {
    fn accumulate(&mut self, samples: &[i16]) {
        for &sample in samples {
            self.peak = self.peak.max(sample.saturating_abs());
            let value = f64::from(sample);
            self.sum_squares += value * value;
            self.count = self.count.saturating_add(1);
        }
    }

    fn take(&mut self) -> (i16, f32) {
        let rms = if self.count == 0 {
            0.0
        } else {
            (self.sum_squares / self.count as f64).sqrt() as f32
        };
        let peak = self.peak;
        *self = Self::default();
        (peak, rms)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ovvc_media::packet::MediaKind;

    const GUILD: GuildId = GuildId([0x51; 32]);
    const CHANNEL: ChannelId = ChannelId([0x52; 16]);
    const CALL: CallId = CallId([0x53; 16]);
    const LOCAL: AuthorId = AuthorId([0x54; 32]);
    const REMOTE: AuthorId = AuthorId([0x55; 32]);

    fn config(events: broadcast::Sender<AudioEventEnvelope>) -> AudioCallConfig {
        AudioCallConfig {
            guild_id: GUILD,
            channel_id: CHANNEL,
            call_id: CALL,
            local_author: LOCAL,
            engine: EngineConfig {
                jitter_depth: 1,
                ..EngineConfig::default()
            },
            backend: BackendKind::Null,
            test_tone_hz: None,
            muted: false,
            deafened: false,
            push_to_talk: false,
            output_volume: 1.0,
            input_mode: crate::InputMode::OpenMic,
            input_sensitivity: 50,
            noise_gate: false,
            agc: false,
            echo_cancellation: false,
            priority_speaker: false,
            events,
            generation: 0,
        }
    }

    #[test]
    fn the_service_emits_media_and_stats_and_stops_cleanly() {
        let (events, mut subscriber) = broadcast::channel(64);
        let (handle, join) = spawn(config(events)).expect("spawn service");

        handle
            .send(AudioCommand::Media(
                MediaPacket::new(MediaKind::Audio, CALL, REMOTE, 0, 0, vec![1, 2, 3])
                    .expect("packet"),
            ))
            .expect("send media");

        let deadline = Instant::now() + Duration::from_secs(5);
        let mut saw_media = false;
        let mut saw_stats = false;
        while Instant::now() < deadline && !(saw_media && saw_stats) {
            match subscriber.try_recv() {
                Ok(AudioEventEnvelope { event, .. }) => match event {
                    AudioEvent::Media(_) => saw_media = true,
                    AudioEvent::Stats(stats) => {
                        assert_eq!(stats.backend, "null");
                        saw_stats = true;
                    }
                    AudioEvent::Error(err) => panic!("service error: {err}"),
                    _ => {}
                },
                Err(broadcast::error::TryRecvError::Empty) => {
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(err) => panic!("event channel closed: {err}"),
            }
        }

        assert!(saw_media, "the capture side never emitted a Media event");
        assert!(saw_stats, "the service never emitted Stats");

        handle.send(AudioCommand::Stop).expect("stop");
        join.join().expect("service thread");

        let mut stopped = false;
        while let Ok(AudioEventEnvelope { event, .. }) = subscriber.try_recv() {
            if event == AudioEvent::Stopped {
                stopped = true;
            }
        }
        assert!(stopped, "Stop must publish AudioEvent::Stopped");
    }

    #[test]
    fn a_dropped_handle_stops_the_service() {
        let (events, mut subscriber) = broadcast::channel(64);
        let (handle, join) = spawn(config(events)).expect("spawn service");
        drop(handle);

        join.join().expect("service thread");

        let mut stopped = false;
        while let Ok(AudioEventEnvelope { event, .. }) = subscriber.try_recv() {
            if event == AudioEvent::Stopped {
                stopped = true;
            }
        }
        assert!(stopped, "a dropped handle must stop the service");
    }

    #[test]
    fn bad_network_media_does_not_stop_the_service() {
        let (events, mut subscriber) = broadcast::channel(64);
        let (handle, join) = spawn(config(events)).expect("spawn service");

        // A non-audio kind and an oversized payload are both possible on the
        // wire. They must be dropped, not treated as a service failure.
        handle
            .send(AudioCommand::Media(
                MediaPacket::new(MediaKind::Video, CALL, REMOTE, 0, 0, vec![1, 2, 3])
                    .expect("packet"),
            ))
            .expect("send video");
        handle
            .send(AudioCommand::Media(MediaPacket {
                version: ovvc_media::MEDIA_VERSION,
                kind: MediaKind::Audio,
                call_id: CALL,
                author: REMOTE,
                seq: 0,
                timestamp_ms: 0,
                payload: vec![0u8; ovvc_core::MAX_MEDIA_PLAINTEXT_BYTES + 1],
            }))
            .expect("send oversized");

        // Give the service a few ticks to process them, then stop cleanly.
        std::thread::sleep(Duration::from_millis(100));
        handle.send(AudioCommand::Stop).expect("stop");
        join.join().expect("service thread");

        let mut saw_error = false;
        let mut saw_stats = false;
        while let Ok(AudioEventEnvelope { event, .. }) = subscriber.try_recv() {
            match event {
                AudioEvent::Error(message) => {
                    saw_error = true;
                    eprintln!("unexpected service error: {message}");
                }
                AudioEvent::Stats(_) => saw_stats = true,
                _ => {}
            }
        }
        assert!(!saw_error, "bad media was treated as a fatal service error");
        assert!(saw_stats, "the service stopped instead of publishing stats");
    }

    #[test]
    fn switching_devices_does_not_stop_the_service() {
        let (events, mut subscriber) = broadcast::channel(64);
        let (handle, join) = spawn(config(events)).expect("spawn service");

        // The null backend ignores the names, so this exercises the switch
        // path without hardware. A real backend would reopen its streams.
        handle
            .send(AudioCommand::SetDevices {
                capture_device: "plughw:1,0".to_string(),
                playback_device: "plughw:0,0".to_string(),
            })
            .expect("set devices");

        // Give the service time to handle the command and keep ticking.
        let deadline = Instant::now() + Duration::from_secs(2);
        let mut saw_stats_after_switch = false;
        while Instant::now() < deadline && !saw_stats_after_switch {
            match subscriber.try_recv() {
                Ok(AudioEventEnvelope { event, .. }) => match event {
                    AudioEvent::Stats(_) => saw_stats_after_switch = true,
                    AudioEvent::Stopped => panic!("a device switch stopped the service"),
                    AudioEvent::Error(message) => panic!("a device switch failed: {message}"),
                    _ => {}
                },
                Err(broadcast::error::TryRecvError::Empty) => {
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(error) => panic!("event channel closed: {error}"),
            }
        }
        assert!(
            saw_stats_after_switch,
            "the service stopped publishing stats"
        );

        handle.send(AudioCommand::Stop).expect("stop after switch");
        join.join().expect("service thread");

        let mut stopped = false;
        while let Ok(AudioEventEnvelope { event, .. }) = subscriber.try_recv() {
            if event == AudioEvent::Stopped {
                stopped = true;
            }
        }
        assert!(
            stopped,
            "Stop after a device switch must still stop the service"
        );
    }

    #[test]
    fn events_carry_the_service_generation() {
        let (events, mut subscriber) = broadcast::channel(64);
        let mut config = config(events);
        config.generation = 7;
        let (handle, join) = spawn(config).expect("spawn service");

        let deadline = Instant::now() + Duration::from_secs(5);
        let mut generation = None;
        while Instant::now() < deadline && generation.is_none() {
            match subscriber.try_recv() {
                Ok(envelope) => generation = Some(envelope.generation),
                Err(broadcast::error::TryRecvError::Empty) => {
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(err) => panic!("event channel closed: {err}"),
            }
        }
        handle.send(AudioCommand::Stop).expect("stop");
        join.join().expect("service thread");
        assert_eq!(generation, Some(7), "envelopes lost the service generation");
    }
}
