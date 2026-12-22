//! The voice engine: capture, Opus, jitter buffering and playback.
//!
//! [`AudioEngine`] joins the transport-free pieces from `ovvc-media` to one
//! [`AudioBackend`]. The harness owns the encoder and packet sequence, the
//! engine's jitter buffer owns received packets, and the codec decodes them on
//! the way to the speaker. Mute, deafen and push-to-talk are applied on the
//! respective sides rather than by tearing anything down, so a toggle costs no
//! audio state.
//!
//! [`pump_capture`] and [`pump_playback`] are one-frame steps with no timing
//! loop of their own; a backend or a test drives them. [`run_for`] is the
//! deterministic loop the CI probe and the tests use.
//!
//! [`pump_capture`]: AudioEngine::pump_capture
//! [`pump_playback`]: AudioEngine::pump_playback
//! [`run_for`]: AudioEngine::run_for

use std::collections::BTreeMap;

use std::collections::VecDeque;

use ovvc_core::AuthorId;
use ovvc_core::MAX_MEDIA_PLAINTEXT_BYTES;
use ovvc_media::MediaError;
use ovvc_media::VOICE_SPECTRUM_BANDS;
use ovvc_media::call::CallId;
use ovvc_media::jitter::{JitterBuffer, JitterStats};
use ovvc_media::level::{SpeakingDetector, frame_rms_db};
use ovvc_media::packet::{MediaKind, MediaPacket};
use ovvc_media::pipeline::MAX_SOURCES;
use ovvc_media::quality::{PeerQuality, ProfileController, ProfilePolicy, ReceiveQualitySet};
use ovvc_media::{ProfileSet, VoiceProfile, profile_from_toc};

use crate::backend::{AudioBackend, BackendStats, EngineConfig, pipeline_gain};
use crate::codec::{OpusCodec, OpusDecoder};
use crate::error::{AudioError, Result};
use crate::spectrum::SpectrumAnalyzer;

/// The author [`AudioEngine::run_for`] uses for its simulated remote peer.
const SIMULATED_PEER: AuthorId = AuthorId([0x77; 32]);

/// The longest playback delay a caller may request, in frames at 20 ms.
/// The video encoder's measured latency is far below a second.
const MAX_PLAYBACK_DELAY_FRAMES: usize = 50;

/// The quietest voice-activity threshold, in dBFS, at sensitivity 0.
const SENSITIVITY_MIN_DB: f32 = -60.0;
/// The loudest voice-activity threshold, in dBFS, at sensitivity 100.
const SENSITIVITY_MAX_DB: f32 = -20.0;
/// The hysteresis between opening and closing the voice-activity gate.
const SENSITIVITY_HYSTERESIS_DB: f32 = 10.0;
/// The automatic gain controller's target level, in dBFS.
const AGC_TARGET_DB: f32 = -20.0;
/// The gain the automatic gain controller applies before its target settles.
const AGC_MIN_GAIN: f32 = 0.25;
/// The most the automatic gain controller will amplify a quiet frame.
const AGC_MAX_GAIN: f32 = 4.0;

/// How the microphone decides whether a captured frame is sent.
///
/// This is local device state: it is never published to the call roster, and
/// the roster keeps its existing `push_to_talk` flag for the two modes that
/// have one.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum InputMode {
    /// Send every frame while unmuted.
    #[default]
    OpenMic,
    /// Send only while the push-to-talk key is held.
    PushToTalk,
    /// Send only while the speaking detector says the frame is voice.
    VoiceActivity,
}

impl InputMode {
    /// Every mode in settings order.
    pub const ALL: [InputMode; 3] = [
        InputMode::OpenMic,
        InputMode::PushToTalk,
        InputMode::VoiceActivity,
    ];

    /// The stable lowercase name used by the settings store and the UI.
    pub const fn name(self) -> &'static str {
        match self {
            InputMode::OpenMic => "open",
            InputMode::PushToTalk => "push-to-talk",
            InputMode::VoiceActivity => "voice-activity",
        }
    }

    /// Map the stable name back to a mode.
    pub fn parse(text: &str) -> Option<Self> {
        match text.trim().to_ascii_lowercase().as_str() {
            "open" | "open-mic" | "open-microphone" => Some(InputMode::OpenMic),
            "push-to-talk" | "ptt" => Some(InputMode::PushToTalk),
            "voice-activity" | "vad" => Some(InputMode::VoiceActivity),
            _ => None,
        }
    }
}

/// The voice-activity threshold for a `0..=100` sensitivity.
///
/// Higher sensitivity means a quieter frame opens the gate, so 100 is the
/// quietest threshold (-60 dBFS) and 0 is the loudest (-20 dBFS). A percent
/// above 100 is clamped, because the UI cannot ask for more.
pub fn sensitivity_db(percent: u8) -> f32 {
    let percent = percent.min(100);
    SENSITIVITY_MAX_DB - (SENSITIVITY_MAX_DB - SENSITIVITY_MIN_DB) * f32::from(percent) / 100.0
}

/// Counters for one [`AudioEngine::run_for`] pass.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct EngineStats {
    /// Frames read from the backend.
    pub captured: u64,
    /// Encoded packets produced by [`AudioEngine::pump_capture`].
    pub packets: u64,
    /// Frames written to the backend.
    pub played: u64,
    /// Frames the jitter buffers concealed.
    pub concealed: u64,
    /// Packets the jitter buffers considered lost.
    pub lost: u64,
    /// Peer payloads the decoder rejected. Each was played as a concealed
    /// frame rather than aborting the audio pass.
    pub decode_errors: u64,
    /// Incoming packets dropped before the jitter buffer because they named a
    /// different call, were not audio, or exceeded the media payload limit.
    /// Bad input is normal on a shared transport, not a reason to stop.
    pub bad_packets: u64,
    /// Remote peer streams the engine is mixing, capped at
    /// [`MAX_SOURCES`].
    pub peers: usize,
    /// Frames produced by the mixer and written to the backend.
    pub mixed_frames: u64,
    /// Largest absolute decoded sample seen.
    pub peak: i16,
    /// Root-mean-square level of every decoded sample seen.
    pub rms: f32,
    /// Log-spaced bands of the local microphone in `0.0..=1.0`, lowest
    /// frequency first, smoothed in the engine.
    pub bands: [f32; VOICE_SPECTRUM_BANDS],
    /// Device underruns or overruns reported by the backend.
    pub backend_xruns: u64,
    /// The profile the microphone encoder currently targets.
    pub profile: VoiceProfile,
    /// The profiles this call may choose between.
    pub allowed_profiles: ProfileSet,
    /// The lowest profile decoded on any peer stream since the previous
    /// periodic sample.
    pub downlink_profile: Option<VoiceProfile>,
    /// The receive-quality sample for every sender this engine hears.
    pub quality: Vec<PeerQuality>,
}

/// One remote peer's decode path.
struct PeerStream {
    decoder: OpusDecoder,
    jitter: JitterBuffer,
    last_profile: Option<VoiceProfile>,
}

/// The Opus voice path for one call.
///
/// The capture side owns one encoder. The playback side owns one decoder and
/// jitter buffer per remote author, so two peers heard at once are mixed
/// rather than overwriting each other.
pub struct AudioEngine {
    config: EngineConfig,
    encoder: OpusCodec,
    peers: BTreeMap<AuthorId, PeerStream>,
    /// Playback gain per remote author, `0.0..=2.0`. A missing author plays at
    /// unity. It is applied to that peer's frames before they are summed, so
    /// turning one member down leaves everyone else untouched.
    user_volumes: BTreeMap<AuthorId, f32>,
    backend: Box<dyn AudioBackend>,
    call_id: CallId,
    author: AuthorId,
    seq: u16,
    packets: u64,
    mixed_frames: u64,
    /// Frames written by [`AudioEngine::play_local_mix`], the star-hub local
    /// playback path. Counted as played so the frontend's counters stay
    /// truthful when the hub mixer owns playback.
    local_mix_frames: u64,
    muted: bool,
    deafened: bool,
    /// Master output gain in `0.0..=2.0`, on top of the playback pipeline
    /// gain. It scales every mixed frame, local or remote, so one slider is
    /// the speaker volume for the whole call.
    output_volume: f32,
    /// Play the microphone straight back to the speaker instead of sending
    /// it. The network path is silent and remote playback is suppressed while
    /// it is on, so the user hears only their own mic.
    mic_test: bool,
    push_to_talk: bool,
    push_to_talk_held: bool,
    /// A local key that silences the microphone while it is held. It never
    /// changes the published mute flag.
    push_to_mute_held: bool,
    /// How the microphone decides whether a frame is sent.
    input_mode: InputMode,
    /// Voice-activity sensitivity, `0..=100`, applied to the detector.
    input_sensitivity: u8,
    /// Zero frames quieter than the voice-activity threshold.
    noise_gate: bool,
    /// Bring quiet frames up toward [`AGC_TARGET_DB`].
    agc: bool,
    /// The smoothed gain the automatic gain controller last applied.
    agc_gain: f32,
    /// Subtract the speaker echo from the microphone before encoding.
    echo_cancellation: bool,
    /// The adaptive filter behind that subtraction.
    aec: crate::aec::EchoCanceller,
    /// Desktop audio mixed into the outgoing stream while screen sharing.
    screen_audio: Option<crate::screen_audio::ScreenAudio>,
    /// Lower every remote member while the local detector hears voice.
    priority_speaker: bool,
    /// The smoothed ducking gain that implements it.
    duck_gain: f32,
    /// Reused capture-processing buffer, so a toggle allocates once, not per
    /// frame.
    processed_frame: Vec<i16>,
    speaking: bool,
    detector: SpeakingDetector,
    /// The local microphone's spectrum, updated once per captured frame.
    spectrum: SpectrumAnalyzer,
    timestamps: u64,
    decode_errors: u64,
    bad_packets: u64,
    controller: ProfileController,
    profile: VoiceProfile,
    quality: ReceiveQualitySet,
    /// Frames of playback delay, so audio can be held back to match the
    /// video encoder's latency.
    playback_delay_frames: usize,
    /// Decoded frames waiting out that delay, oldest first.
    delay_queue: VecDeque<Vec<i16>>,
}

impl AudioEngine {
    /// Build the codec and per-peer playback state for one call, and start
    /// `backend`.
    ///
    /// `call_id` and `author` are the negotiated identity of this engine.
    /// Outgoing packets are stamped with them, [`receive`] rejects packets for
    /// any other call or media kind, and the map of peer streams is keyed by
    /// the author of each incoming packet.
    ///
    /// [`receive`]: AudioEngine::receive
    pub fn new(
        call_id: CallId,
        author: AuthorId,
        config: EngineConfig,
        backend: Box<dyn AudioBackend>,
    ) -> Result<Self> {
        config.validate()?;

        let allowed = config.allowed_profiles.intersection(ProfileSet::OPUS);
        let controller =
            ProfileController::new(allowed, config.profile_ceiling, ProfilePolicy::default(), 0)
                .map_err(|error| AudioError::Config(error.to_string()))?;
        let profile = controller.current();
        let encoder = OpusCodec::new(config.sample_rate, config.frame_ms, profile)?;
        let frame_samples = config.sample_rate as usize * usize::from(config.frame_ms) / 1_000;
        let spectrum = SpectrumAnalyzer::new(
            config.sample_rate,
            usize::from(config.channels),
            frame_samples,
        );

        let mut backend = backend;
        backend.start(&config)?;

        Ok(Self {
            encoder,
            peers: BTreeMap::new(),
            user_volumes: BTreeMap::new(),
            backend,
            call_id,
            author,
            seq: 0,
            packets: 0,
            mixed_frames: 0,
            local_mix_frames: 0,
            config,
            muted: false,
            deafened: false,
            output_volume: 1.0,
            mic_test: false,
            push_to_talk: false,
            push_to_talk_held: false,
            push_to_mute_held: false,
            input_mode: InputMode::OpenMic,
            input_sensitivity: 50,
            noise_gate: false,
            agc: false,
            agc_gain: 1.0,
            echo_cancellation: false,
            aec: crate::aec::EchoCanceller::new(),
            screen_audio: None,
            priority_speaker: false,
            duck_gain: 1.0,
            processed_frame: Vec::new(),
            speaking: false,
            detector: SpeakingDetector::new(),
            spectrum,
            timestamps: 0,
            decode_errors: 0,
            bad_packets: 0,
            controller,
            profile,
            quality: ReceiveQualitySet::default(),
            playback_delay_frames: 0,
            delay_queue: VecDeque::new(),
        })
    }

    /// The active configuration.
    pub fn config(&self) -> &EngineConfig {
        &self.config
    }

    /// The profile the microphone encoder currently targets.
    pub fn profile(&self) -> VoiceProfile {
        self.profile
    }

    /// Feed the reports about this sender and apply any profile change.
    pub fn observe_quality(
        &mut self,
        reports: &[PeerQuality],
        now_ms: u64,
    ) -> Result<VoiceProfile> {
        let profile = self.controller.observe(reports, now_ms);
        self.apply_profile(profile)?;
        Ok(profile)
    }

    /// Replace the allowed set and ceiling, clamping the current profile.
    pub fn set_profiles(
        &mut self,
        allowed: ProfileSet,
        ceiling: VoiceProfile,
        now_ms: u64,
    ) -> Result<()> {
        self.controller
            .set_allowed(allowed.intersection(ProfileSet::OPUS), ceiling, now_ms)
            .map_err(|error| AudioError::Config(error.to_string()))?;
        let profile = self.controller.current();
        self.apply_profile(profile)?;
        Ok(())
    }

    /// The receive-quality sample for every sender this engine hears.
    pub fn quality_reports(&self) -> Vec<PeerQuality> {
        self.quality.reports()
    }

    /// Apply a voice profile to the microphone encoder.
    ///
    /// The controller only selects the Opus tiers this build encodes, so this
    /// must not fail in a working build. A failure is returned rather than
    /// swallowed, because keeping the old encoder while the controller has
    /// moved on would report a profile the call is not sending.
    fn apply_profile(&mut self, profile: VoiceProfile) -> Result<()> {
        if profile != self.profile {
            self.encoder.set_profile(profile)?;
            self.profile = profile;
        }
        Ok(())
    }

    fn downlink_profile(&self) -> Option<VoiceProfile> {
        self.peers
            .values()
            .filter_map(|peer| peer.last_profile)
            .min()
    }

    /// Take the downlink profile for one periodic sample and clear it.
    ///
    /// Each peer records the profile of its last decoded packet. Clearing
    /// after the sample makes the next report cover only the decodes since
    /// this one, so a sender that dropped to low once does not keep reporting
    /// low after it has risen again.
    fn take_downlink_profile(&mut self) -> Option<VoiceProfile> {
        let profile = self.downlink_profile();
        for peer in self.peers.values_mut() {
            peer.last_profile = None;
        }
        profile
    }

    /// Hold playback back by `millis` so audio and video stay in step.
    ///
    /// The video encoder reports its own latency; delaying the decoded mix by
    /// the same amount keeps the call from sounding ahead of the picture. The
    /// delay is expressed in whole audio frames and capped at one second.
    pub fn set_playback_delay(&mut self, millis: u64) {
        let frame_ms = u64::from(self.config.frame_ms.max(1));
        let frames = ((millis / frame_ms) as usize).min(MAX_PLAYBACK_DELAY_FRAMES);
        self.playback_delay_frames = frames;
        // A shorter delay must take effect now; dropping the oldest frames is
        // better than playing a burst of stale audio later.
        while self.delay_queue.len() > frames {
            self.delay_queue.pop_front();
        }
    }

    /// Write one mixed frame through the delay line.
    ///
    /// While the line is filling, silence is written so the device keeps its
    /// pace. Once it holds the requested delay, each call writes the oldest
    /// held frame, so playback trails the mix by exactly that amount.
    fn write_delayed(&mut self, samples: &[i16]) -> Result<()> {
        if self.playback_delay_frames == 0 {
            self.aec.push_reference(samples);
            return self.backend.write_playback(samples);
        }
        self.delay_queue.push_back(samples.to_vec());
        if self.delay_queue.len() > self.playback_delay_frames {
            let frame = self
                .delay_queue
                .pop_front()
                .expect("a queue longer than the delay is not empty");
            // The canceller follows what the speaker actually renders, so it
            // is fed here rather than at the mixer.
            self.aec.push_reference(&frame);
            self.backend.write_playback(&frame)
        } else {
            let silence = vec![0i16; samples.len()];
            self.aec.push_reference(&silence);
            self.backend.write_playback(&silence)
        }
    }

    /// Stop sending microphone audio.
    ///
    /// Pauses backend capture so a device cannot keep buffering microphone
    /// audio that would be sent on unmute, and resumes with a flush on unmute.
    /// [`pump_capture`](AudioEngine::pump_capture) still reads and discards
    /// while muted, so a backend without a pause hook cannot accumulate
    /// audio either.
    pub fn set_muted(&mut self, muted: bool) -> Result<()> {
        if self.muted != muted {
            // A muted microphone still needs the capture device while desktop
            // audio is attached, because the monitor is read on the same tick.
            self.backend
                .set_capture_active(!muted || self.screen_audio.is_some())?;
            self.muted = muted;
            if muted {
                // Muted frames are read and discarded before the detector, so
                // nothing would ever clear a speaking flag set just before the
                // mute. Clear it here so the service publishes the change.
                self.detector = SpeakingDetector::new();
                self.speaking = false;
            }
        }
        Ok(())
    }

    /// Stop playing remote audio.
    ///
    /// Buffered and decoder state is dropped, and packets that arrive while
    /// deafened are discarded, so undeafening does not replay the deafened
    /// period from a stale jitter buffer.
    pub fn set_deafened(&mut self, deafened: bool) -> Result<()> {
        if self.deafened != deafened {
            for peer in self.peers.values_mut() {
                // Clear buffered audio and playout state, but keep the
                // cumulative counters: `played`, `lost` and `concealed` are
                // documented as since the call started.
                peer.jitter.clear();
                peer.decoder.reset()?;
                peer.last_profile = None;
            }
            if deafened {
                self.quality.reset();
            }
            self.deafened = deafened;
        }
        Ok(())
    }

    /// Only send while the push-to-talk key is held.
    ///
    /// Set this once for the call; [`set_push_to_talk_held`] follows the key.
    /// Turning the gate off also releases the key, so re-enabling it cannot
    /// inherit a stale hold from before.
    ///
    /// [`set_push_to_talk_held`]: AudioEngine::set_push_to_talk_held
    pub fn set_push_to_talk(&mut self, push_to_talk: bool) {
        self.push_to_talk = push_to_talk;
        if !push_to_talk {
            self.push_to_talk_held = false;
        }
    }

    /// Tell the engine whether the push-to-talk key is currently held.
    ///
    /// While push-to-talk is enabled, frames are sent for as long as the key
    /// is held, including a quiet first syllable the speaking detector has not
    /// recognised yet. The detector still drives [`speaking`] for the UI.
    ///
    /// [`speaking`]: AudioEngine::speaking
    pub fn set_push_to_talk_held(&mut self, held: bool) {
        self.push_to_talk_held = held;
    }

    /// Silence the microphone while a local key is held.
    ///
    /// This is a device gate, not the published mute flag: the roster never
    /// sees it, and releasing the key restores whatever input mode was active.
    pub fn set_push_to_mute_held(&mut self, held: bool) {
        self.push_to_mute_held = held;
    }

    /// Whether the push-to-mute key is currently held.
    pub const fn push_to_mute_held(&self) -> bool {
        self.push_to_mute_held
    }

    /// How the microphone decides whether a captured frame is sent.
    ///
    /// The published `push_to_talk` flag still wins while it is set, so a
    /// frontend that only knows the older two-state control keeps working.
    pub fn set_input_mode(&mut self, mode: InputMode) {
        self.input_mode = mode;
    }

    /// The selected input mode, ignoring the older push-to-talk flag.
    pub const fn input_mode(&self) -> InputMode {
        self.input_mode
    }

    /// Set the voice-activity sensitivity, `0..=100`.
    ///
    /// The detector's opening threshold moves with it and its closing
    /// threshold stays [`SENSITIVITY_HYSTERESIS_DB`] below, so the bars do not
    /// flicker at the edge of the gate.
    pub fn set_input_sensitivity(&mut self, percent: u8) {
        self.input_sensitivity = percent.min(100);
        let on = sensitivity_db(self.input_sensitivity);
        self.detector = SpeakingDetector::with_thresholds(on, on - SENSITIVITY_HYSTERESIS_DB);
    }

    /// The voice-activity sensitivity, `0..=100`.
    pub const fn input_sensitivity(&self) -> u8 {
        self.input_sensitivity
    }

    /// Zero captured frames that fall below the voice-activity threshold.
    pub fn set_noise_gate(&mut self, enabled: bool) {
        self.noise_gate = enabled;
    }

    /// Whether the noise gate zeroes quiet capture frames.
    pub const fn noise_gate(&self) -> bool {
        self.noise_gate
    }

    /// Bring quiet captured frames up toward [`AGC_TARGET_DB`].
    pub fn set_agc(&mut self, enabled: bool) {
        self.agc = enabled;
        if !enabled {
            self.agc_gain = 1.0;
        }
    }

    /// Whether the automatic gain controller is on.
    pub const fn agc(&self) -> bool {
        self.agc
    }

    /// Subtract the speaker echo from the microphone before encoding.
    ///
    /// Enabling the canceller resets its learned path, so a filter trained on
    /// an earlier speaker or room cannot subtract the wrong signal.
    pub fn set_echo_cancellation(&mut self, enabled: bool) {
        self.echo_cancellation = enabled;
        if enabled {
            self.aec.reset();
        }
    }

    /// Whether the echo canceller is on.
    pub const fn echo_cancellation(&self) -> bool {
        self.echo_cancellation
    }

    /// Start or stop mixing the desktop monitor into the outgoing stream.
    ///
    /// Opening the monitor can fail on a machine with no PulseAudio/PipeWire
    /// monitor, so the caller reports the error and leaves the call running.
    pub fn set_screen_audio(&mut self, enabled: bool) -> Result<()> {
        if enabled {
            if self.screen_audio.is_none() {
                self.screen_audio = Some(crate::screen_audio::ScreenAudio::open()?);
            }
            // While muted the device was paused; resume it for the monitor.
            if self.muted {
                self.backend.set_capture_active(true)?;
            }
        } else {
            self.screen_audio = None;
            // Disabling the share while muted returns to a paused device.
            if self.muted {
                self.backend.set_capture_active(false)?;
            }
        }
        Ok(())
    }

    /// Whether a desktop-audio capture is attached.
    pub const fn screen_audio(&self) -> bool {
        self.screen_audio.is_some()
    }

    /// Lower every remote member while the local detector hears voice.
    pub fn set_priority_speaker(&mut self, enabled: bool) {
        self.priority_speaker = enabled;
        if !enabled {
            self.duck_gain = 1.0;
        }
    }

    /// Whether priority speaker is on.
    pub const fn priority_speaker(&self) -> bool {
        self.priority_speaker
    }

    /// Duck the remote mix while the local talker is speaking.
    fn duck_remote(&mut self, samples: &mut [i16]) {
        let target = if self.priority_speaker && self.speaking {
            0.35
        } else {
            1.0
        };
        // A short release keeps the room from pumping between words.
        self.duck_gain += (target - self.duck_gain) * 0.2;
        if (self.duck_gain - 1.0).abs() > f32::EPSILON {
            for sample in samples.iter_mut() {
                let scaled = (f32::from(*sample) * self.duck_gain).round();
                *sample = scaled.clamp(f32::from(i16::MIN), f32::from(i16::MAX)) as i16;
            }
        }
    }

    /// Apply every input setting at once, as one settings-pane write does.
    pub fn set_input(
        &mut self,
        mode: InputMode,
        sensitivity: u8,
        noise_gate: bool,
        agc: bool,
        echo_cancellation: bool,
    ) {
        self.set_input_mode(mode);
        self.set_input_sensitivity(sensitivity);
        self.set_noise_gate(noise_gate);
        self.set_agc(agc);
        self.set_echo_cancellation(echo_cancellation);
    }

    /// The gate the current mode and older push-to-talk flag describe.
    const fn effective_input_mode(&self) -> InputMode {
        if self.push_to_talk {
            InputMode::PushToTalk
        } else {
            self.input_mode
        }
    }

    /// Set the master output gain for this call, clamped to `0.0..=2.0`.
    ///
    /// It multiplies the playback pipeline gain on every mixed frame, local
    /// and remote. `0.0` silences playback without deafening, and `2.0` is the
    /// loudest the mixer allows before the `i16` clamp.
    pub fn set_output_volume(&mut self, volume: f32) {
        self.output_volume = volume.clamp(0.0, 2.0);
    }

    /// The current master output gain.
    pub fn output_volume(&self) -> f32 {
        self.output_volume
    }

    /// Set one remote author's playback gain, clamped to `0.0..=2.0`.
    ///
    /// The gain is applied to that author's decoded frames before the mix, so
    /// a change affects one member and leaves the rest of the call alone.
    /// Unity is dropped from the map so an untouched author costs nothing.
    pub fn set_user_volume(&mut self, author: AuthorId, volume: f32) {
        let volume = volume.clamp(0.0, 2.0);
        if (volume - 1.0).abs() < f32::EPSILON {
            self.user_volumes.remove(&author);
        } else {
            self.user_volumes.insert(author, volume);
        }
    }

    /// One author's playback gain, unity when it was never set.
    pub fn user_volume(&self, author: AuthorId) -> f32 {
        self.user_volumes.get(&author).copied().unwrap_or(1.0)
    }

    /// Turn the microphone loopback test on or off.
    ///
    /// While on, [`pump_capture`] reads the microphone and writes it to the
    /// speaker instead of encoding it, and [`pump_playback`] returns nothing so
    /// remote audio does not mix into the test. The network path stays silent.
    ///
    /// [`pump_capture`]: AudioEngine::pump_capture
    /// [`pump_playback`]: AudioEngine::pump_playback
    pub fn set_mic_test(&mut self, enabled: bool) {
        self.mic_test = enabled;
    }

    /// Whether the microphone loopback test is on.
    pub fn mic_test(&self) -> bool {
        self.mic_test
    }

    /// Whether the detector currently considers the microphone active.
    pub fn speaking(&self) -> bool {
        self.speaking
    }

    /// Apply the noise gate, automatic gain and capture pipeline gain.
    ///
    /// The gate zeroes a frame quieter than the voice-activity threshold, the
    /// controller smooths one gain toward [`AGC_TARGET_DB`], and the
    /// pipeline's `Gain` node is applied last. `out` is cleared and reused, so
    /// the steady state allocates nothing.
    fn process_capture(&mut self, frame: &[i16], gain: f32, out: &mut Vec<i16>) {
        out.clear();
        out.extend_from_slice(frame);

        if self.noise_gate && frame_rms_db(frame) < sensitivity_db(self.input_sensitivity) {
            out.fill(0);
            return;
        }

        if self.agc {
            let rms = frame_rms_db(frame);
            if rms > -90.0 {
                let desired = 10f32
                    .powf((AGC_TARGET_DB - rms) / 20.0)
                    .clamp(AGC_MIN_GAIN, AGC_MAX_GAIN);
                // A short attack keeps a sudden word from clipping while the
                // gain is still low; the release is slow enough to avoid
                // pumping between syllables.
                let rate = if desired < self.agc_gain { 0.5 } else { 0.1 };
                self.agc_gain += (desired - self.agc_gain) * rate;
                self.agc_gain = self.agc_gain.clamp(AGC_MIN_GAIN, AGC_MAX_GAIN);
                for sample in out.iter_mut() {
                    let scaled = (f32::from(*sample) * self.agc_gain).round();
                    *sample = scaled.clamp(f32::from(i16::MIN), f32::from(i16::MAX)) as i16;
                }
            }
        }

        if (gain - 1.0).abs() > f32::EPSILON {
            for sample in out.iter_mut() {
                let scaled = (f32::from(*sample) * gain).round();
                *sample = scaled.clamp(f32::from(i16::MIN), f32::from(i16::MAX)) as i16;
            }
        }
    }

    /// Read one capture frame and turn it into an encoded packet.
    ///
    /// Returns `None` when the source has no more frames, when the microphone
    /// is muted and no desktop audio is attached, or when the input gate is
    /// closed: push-to-talk without a held key or voice-activity while the
    /// detector is silent. Desktop audio from a screen share bypasses the
    /// microphone gate. The frame is read even when it will not be sent, so a
    /// live capture ring cannot accumulate audio that would be handed to the
    /// encoder after unmuting. The capture pipeline's `Gain` node is applied
    /// before encoding, and the timestamp advances by one frame only when a
    /// packet is actually sent.
    pub fn pump_capture(&mut self) -> Result<Option<MediaPacket>> {
        let Some(mut frame) = self.backend.read_capture()? else {
            return Ok(None);
        };

        // The spectrum follows the microphone even when the input gate is
        // closed, because the speaking flag a frontend draws can lag the gate.
        // A muted microphone is flat, however, so the meter cannot claim the
        // user is being heard.
        if self.muted {
            self.spectrum.decay();
        } else {
            self.spectrum.push_frame(&frame);
        }

        if self.mic_test {
            // Loop the microphone back through the speaker without encoding or
            // sending it. The capture gain (and the master volume) is applied so
            // the test reflects the level the call would carry.
            self.speaking = self.detector.push(&frame);
            let gain = pipeline_gain(&self.config.capture_pipeline) * self.output_volume;
            let scaled;
            let pcm: &[i16] = if (gain - 1.0).abs() > f32::EPSILON {
                scaled = apply_gain(&frame, gain);
                &scaled
            } else {
                &frame
            };
            self.backend.write_playback(pcm)?;
            return Ok(None);
        }

        // Desktop audio is independent of the microphone gate: a muted member
        // can still send the shared screen's sound, and voice-activity must not
        // gate it.
        let screen = self
            .screen_audio
            .as_mut()
            .and_then(|audio| audio.next_frame(frame.len()));

        if self.muted && screen.is_none() {
            // Drain the source but never queue muted audio for encoding.
            return Ok(None);
        }

        let gate_open = if self.muted {
            false
        } else {
            // The canceller follows the full capture stream, not only the
            // frames the gate forwards, so it keeps converging while the user
            // is quiet.
            if self.echo_cancellation {
                self.aec.process(&mut frame);
            }
            self.speaking = self.detector.push(&frame);
            // The detector still ran for the UI; the mode, not the detector
            // alone, decides whether the microphone leaves the machine.
            (match self.effective_input_mode() {
                InputMode::OpenMic => true,
                InputMode::PushToTalk => self.push_to_talk_held,
                InputMode::VoiceActivity => self.speaking,
            }) && !self.push_to_mute_held
        };
        if !gate_open && screen.is_none() {
            return Ok(None);
        }

        let gain = pipeline_gain(&self.config.capture_pipeline);
        let mut processed = std::mem::take(&mut self.processed_frame);
        if gate_open {
            self.process_capture(&frame, gain, &mut processed);
        } else {
            processed.clear();
            processed.resize(frame.len(), 0);
        }
        if let Some(mut screen) = screen {
            if screen.len() != processed.len() {
                screen.resize(processed.len(), 0);
            }
            for (mixed, extra) in processed.iter_mut().zip(screen) {
                let sum = i32::from(*mixed) + i32::from(extra);
                *mixed = sum.clamp(i32::from(i16::MIN), i32::from(i16::MAX)) as i16;
            }
        }
        let encoded = self.encoder.encode(&processed);
        // Put the buffer back even when the encoder rejects a frame, so a
        // transient codec failure does not force an allocation on the next
        // capture step.
        self.processed_frame = processed;
        let payload = encoded?;
        let packet = MediaPacket::new(
            MediaKind::Audio,
            self.call_id,
            self.author,
            self.seq,
            self.timestamps,
            payload,
        )
        .map_err(media_error)?;
        self.seq = self.seq.wrapping_add(1);
        self.timestamps = self
            .timestamps
            .saturating_add(u64::from(self.config.frame_ms));
        self.packets = self.packets.saturating_add(1);
        Ok(Some(packet))
    }

    /// Pop one frame from every peer, decode, mix and play the result.
    ///
    /// Returns `None` while no peer buffer is ready to play or when deafened.
    /// One decoder and jitter buffer per author means two remote peers are
    /// summed rather than replacing each other. A lost frame decodes through
    /// Opus concealment. A peer payload the decoder rejects becomes one frame
    /// of silence only for that peer and is counted in
    /// [`EngineStats::decode_errors`], so one malformed packet cannot tear
    /// down the rest of the call.
    pub fn pump_playback(&mut self) -> Result<Option<Vec<i16>>> {
        if self.deafened || self.mic_test {
            return Ok(None);
        }

        let frame_samples = self.config.frame_samples();
        let mut mix = vec![0i32; frame_samples];
        let mut produced = false;

        for (author, peer) in self.peers.iter_mut() {
            let Some(frame) = peer.jitter.pop() else {
                continue;
            };
            produced = true;
            let volume = self.user_volumes.get(author).copied().unwrap_or(1.0);
            match peer.decoder.decode(&frame.payload) {
                Ok(samples) => {
                    if let Some(toc) = frame.payload.first() {
                        peer.last_profile = Some(profile_from_toc(*toc));
                    }
                    if samples.len() != frame_samples {
                        // OpusDecoder already rejects a wrong length; this is
                        // a defensive check so a future decoder cannot index
                        // past the mix.
                        self.decode_errors = self.decode_errors.saturating_add(1);
                        continue;
                    }
                    for (target, &sample) in mix.iter_mut().zip(samples.iter()) {
                        let scaled = (f32::from(sample) * volume).round() as i32;
                        *target = target.saturating_add(scaled);
                    }
                }
                Err(AudioError::Codec(_)) => {
                    // Play silence for this peer only; the others still mix.
                    self.decode_errors = self.decode_errors.saturating_add(1);
                }
                Err(err) => return Err(err),
            }
        }

        if !produced {
            return Ok(None);
        }

        let gain = pipeline_gain(&self.config.playback_pipeline) * self.output_volume;
        let mut mixed: Vec<i16> = mix
            .into_iter()
            .map(|value| {
                let scaled = (value as f32 * gain).round();
                scaled.clamp(f32::from(i16::MIN), f32::from(i16::MAX)) as i16
            })
            .collect();
        self.duck_remote(&mut mixed);

        self.write_delayed(&mixed)?;
        self.mixed_frames = self.mixed_frames.saturating_add(1);
        Ok(Some(mixed))
    }

    /// Write one already-mixed frame to the playback device.
    ///
    /// This is the star hub's local playback path: [`HubMixer`] produced the
    /// samples, and this engine owns the device. Deafen is applied here so a
    /// deafened hub does not play the leaves it is still mixing for everyone
    /// else. The playback pipeline gain is applied for parity with
    /// [`pump_playback`](Self::pump_playback).
    ///
    /// [`HubMixer`]: crate::HubMixer
    pub fn play_local_mix(&mut self, samples: &[i16]) -> Result<()> {
        if self.deafened || samples.is_empty() {
            return Ok(());
        }
        let gain = pipeline_gain(&self.config.playback_pipeline) * self.output_volume;
        let mut output: Vec<i16> = if (gain - 1.0).abs() < f32::EPSILON {
            samples.to_vec()
        } else {
            samples
                .iter()
                .map(|sample| {
                    let value = (f32::from(*sample) * gain).round();
                    value.clamp(f32::from(i16::MIN), f32::from(i16::MAX)) as i16
                })
                .collect()
        };
        self.duck_remote(&mut output);
        self.write_delayed(&output)?;
        self.local_mix_frames = self.local_mix_frames.saturating_add(1);
        self.mixed_frames = self.mixed_frames.saturating_add(1);
        Ok(())
    }

    /// Put one received packet into its author's jitter buffer.
    ///
    /// A packet for a different call, a non-audio media kind, or a payload
    /// above [`MAX_MEDIA_PLAINTEXT_BYTES`] is dropped and counted in
    /// [`EngineStats::bad_packets`]. That input comes from the network, so it
    /// must not stop the audio service; only a backend or codec failure does.
    /// The first packet from an author creates that peer's decoder and jitter
    /// buffer, up to [`MAX_SOURCES`]; a peer beyond the limit is dropped
    /// without an error, because it is extra traffic, not malformed traffic.
    /// While deafened the packet is discarded, because it would otherwise be
    /// replayed on undeafening.
    pub fn receive(&mut self, packet: &MediaPacket) -> Result<()> {
        if packet.kind != MediaKind::Audio
            || packet.call_id != self.call_id
            || packet.payload.len() > MAX_MEDIA_PLAINTEXT_BYTES
        {
            self.bad_packets = self.bad_packets.saturating_add(1);
            return Ok(());
        }
        if self.deafened {
            return Ok(());
        }

        self.quality.observe(packet.author, packet.seq);

        if !self.peers.contains_key(&packet.author) {
            if self.peers.len() >= MAX_SOURCES {
                return Ok(());
            }
            let decoder = self.encoder.new_decoder()?;
            let jitter = JitterBuffer::new(self.config.jitter_depth);
            self.peers.insert(
                packet.author,
                PeerStream {
                    decoder,
                    jitter,
                    last_profile: None,
                },
            );
        }

        let peer = self
            .peers
            .get_mut(&packet.author)
            .expect("the peer was inserted above");
        match peer.jitter.push(packet.seq, packet.payload.clone()) {
            Ok(_) => Ok(()),
            Err(MediaError::PacketTooLarge(_)) => {
                // The length check above should make this unreachable, but a
                // future jitter limit must not become a fatal service error.
                self.bad_packets = self.bad_packets.saturating_add(1);
                Ok(())
            }
            Err(err) => Err(media_error(err)),
        }
    }

    /// Run `frames` capture steps and simulate one remote peer.
    ///
    /// Each captured packet is fed back through [`receive`] with a different
    /// author, so the capture, per-peer jitter, decode and mix path runs
    /// without the network. The peer jitter buffers are drained at the end so
    /// priming does not hide the last frames. The loop allocates only the
    /// frame and payload buffers the codec and backend already allocate.
    ///
    /// [`receive`]: AudioEngine::receive
    pub fn run_for(&mut self, frames: usize) -> Result<EngineStats> {
        let captured_before = self.backend.stats().capture_frames;
        let jitter_before = self.jitter_totals();
        let decode_errors_before = self.decode_errors;
        let bad_packets_before = self.bad_packets;
        let mixed_before = self.mixed_frames;

        let mut packets = 0u64;
        let mut played = 0u64;
        let mut peak = 0i16;
        let mut sum_squares = 0f64;
        let mut sample_count = 0u64;

        for _ in 0..frames {
            let Some(packet) = self.pump_capture()? else {
                continue;
            };
            packets = packets.saturating_add(1);
            // Re-stamp the packet as a remote peer's so this exercises the
            // real receive path rather than a private shortcut.
            let remote = MediaPacket {
                author: SIMULATED_PEER,
                ..packet
            };
            self.receive(&remote)?;

            if let Some(samples) = self.pump_playback()? {
                played = played.saturating_add(1);
                accumulate(&samples, &mut peak, &mut sum_squares, &mut sample_count);
            }
        }

        while let Some(samples) = self.pump_playback()? {
            played = played.saturating_add(1);
            accumulate(&samples, &mut peak, &mut sum_squares, &mut sample_count);
        }

        let backend = self.backend.stats();
        let jitter = self.jitter_totals();
        Ok(EngineStats {
            captured: backend.capture_frames.saturating_sub(captured_before),
            packets,
            played,
            concealed: jitter.concealed.saturating_sub(jitter_before.concealed),
            lost: jitter.lost.saturating_sub(jitter_before.lost),
            decode_errors: self.decode_errors.saturating_sub(decode_errors_before),
            bad_packets: self.bad_packets.saturating_sub(bad_packets_before),
            peers: self.peers.len(),
            mixed_frames: self.mixed_frames.saturating_sub(mixed_before),
            peak,
            rms: if sample_count == 0 {
                0.0
            } else {
                (sum_squares / sample_count as f64).sqrt() as f32
            },
            bands: self.spectrum.bands(),
            backend_xruns: backend.xruns,
            profile: self.profile,
            allowed_profiles: self.controller.allowed(),
            downlink_profile: self.take_downlink_profile(),
            quality: self.quality.reports(),
        })
    }

    /// The counters accumulated so far, as a current snapshot.
    ///
    /// `downlink_profile` is the lowest profile decoded so far, not only since
    /// the previous sample. Use [`sample_stats`](AudioEngine::sample_stats)
    /// for the periodic report.
    pub fn stats(&self) -> EngineStats {
        self.build_stats(self.downlink_profile())
    }

    /// The counters for one periodic report.
    ///
    /// Clears each peer's last decoded profile after computing it, so the next
    /// report covers only the decodes since this sample.
    pub fn sample_stats(&mut self) -> EngineStats {
        let downlink = self.take_downlink_profile();
        self.build_stats(downlink)
    }

    fn build_stats(&self, downlink_profile: Option<VoiceProfile>) -> EngineStats {
        let backend = self.backend.stats();
        let jitter = self.jitter_totals();
        EngineStats {
            captured: backend.capture_frames,
            packets: self.packets,
            // `played` on a jitter buffer counts only real packets; a
            // concealed frame still reaches the speaker as silence. The star
            // hub's local mix is written through `play_local_mix`, so it is
            // added here or a hub would report a silent device while it is
            // playing the leaf mix.
            played: jitter
                .played
                .saturating_add(jitter.concealed)
                .saturating_add(self.local_mix_frames),
            concealed: jitter.concealed,
            lost: jitter.lost,
            decode_errors: self.decode_errors,
            bad_packets: self.bad_packets,
            peers: self.peers.len(),
            mixed_frames: self.mixed_frames,
            peak: 0,
            rms: 0.0,
            bands: self.spectrum.bands(),
            backend_xruns: backend.xruns,
            profile: self.profile,
            allowed_profiles: self.controller.allowed(),
            downlink_profile,
            quality: self.quality.reports(),
        }
    }

    /// The device counters behind the engine, including latency.
    pub fn backend_stats(&self) -> BackendStats {
        self.backend.stats()
    }

    /// Close the device. Idempotent; the engine must not be used afterwards.
    pub fn shutdown(&mut self) -> Result<()> {
        self.backend.stop()
    }

    /// Sum the jitter counters over every peer stream.
    fn jitter_totals(&self) -> JitterStats {
        let mut total = JitterStats::default();
        for peer in self.peers.values() {
            let stats = peer.jitter.stats();
            total.received = total.received.saturating_add(stats.received);
            total.played = total.played.saturating_add(stats.played);
            total.duplicates = total.duplicates.saturating_add(stats.duplicates);
            total.late = total.late.saturating_add(stats.late);
            total.lost = total.lost.saturating_add(stats.lost);
            total.concealed = total.concealed.saturating_add(stats.concealed);
            total.reordered = total.reordered.saturating_add(stats.reordered);
        }
        total
    }
}

/// Scale interleaved samples by a linear gain, clamping to the `i16` range.
fn apply_gain(samples: &[i16], gain: f32) -> Vec<i16> {
    samples
        .iter()
        .map(|&sample| {
            let scaled = (f32::from(sample) * gain).round();
            scaled.clamp(f32::from(i16::MIN), f32::from(i16::MAX)) as i16
        })
        .collect()
}

fn accumulate(samples: &[i16], peak: &mut i16, sum_squares: &mut f64, count: &mut u64) {
    for &sample in samples {
        *peak = (*peak).max(sample.saturating_abs());
        let value = f64::from(sample);
        *sum_squares += value * value;
        *count = count.saturating_add(1);
    }
}

fn media_error(err: MediaError) -> AudioError {
    AudioError::Backend(format!("media: {err}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::NullBackend;
    use ovvc_media::VoiceProfile;
    use ovvc_media::packet::MediaKind;
    use ovvc_media::{PeerQuality, ProfileSet};

    const CALL: CallId = CallId([0x6f; 16]);
    const AUTHOR: AuthorId = AuthorId([0x76; 32]);

    fn config() -> EngineConfig {
        EngineConfig {
            sample_rate: 48_000,
            frame_ms: 20,
            channels: 1,
            profile_ceiling: VoiceProfile::Standard,
            // A depth of one lets each packet play as soon as it arrives, so
            // the counter assertions are about the loop, not priming.
            jitter_depth: 1,
            ..EngineConfig::default()
        }
    }

    fn engine(backend: NullBackend) -> AudioEngine {
        AudioEngine::new(CALL, AUTHOR, config(), Box::new(backend)).expect("engine")
    }

    /// Capture one frame, feed it straight back as if it arrived from a peer,
    /// and return the mixed playback frame at the given master output volume.
    fn play_one_frame(volume: f32) -> Vec<i16> {
        let mut engine = engine(NullBackend::with_tone(config(), 1_000.0));
        engine.set_output_volume(volume);
        let packet = engine.pump_capture().expect("capture").expect("a packet");
        engine.receive(&packet).expect("receive");
        engine.pump_playback().expect("playback").expect("a frame")
    }

    #[test]
    fn output_volume_is_clamped_to_the_mixer_range() {
        let mut engine = engine(NullBackend::with_tone(config(), 1_000.0));
        engine.set_output_volume(5.0);
        assert_eq!(engine.output_volume(), 2.0);
        engine.set_output_volume(-1.0);
        assert_eq!(engine.output_volume(), 0.0);
    }

    #[test]
    fn zero_output_volume_silences_without_deafening() {
        let silent = play_one_frame(0.0);
        assert!(!silent.is_empty(), "silence is still a played frame");
        assert!(silent.iter().all(|&sample| sample == 0));
    }

    #[test]
    fn output_volume_scales_the_mixed_frame() {
        let unity = play_one_frame(1.0);
        let doubled = play_one_frame(2.0);
        assert_eq!(unity.len(), doubled.len());
        for (base, loud) in unity.iter().zip(doubled.iter()) {
            let expected = (i32::from(*base) * 2).clamp(i32::from(i16::MIN), i32::from(i16::MAX));
            assert_eq!(i32::from(*loud), expected);
        }
    }

    /// Capture one frame, feed it back, and play it with a master gain and an
    /// optional gain on the captured author.
    fn play_frame(master: f32, user: Option<f32>) -> Vec<i16> {
        let mut engine = engine(NullBackend::with_tone(config(), 1_000.0));
        engine.set_output_volume(master);
        if let Some(volume) = user {
            engine.set_user_volume(AUTHOR, volume);
        }
        let packet = engine.pump_capture().expect("capture").expect("a packet");
        engine.receive(&packet).expect("receive");
        engine.pump_playback().expect("playback").expect("a frame")
    }

    #[test]
    fn per_user_volume_silences_only_that_author() {
        let other = AuthorId([0x99; 32]);
        let mut engine = engine(NullBackend::with_tone(config(), 1_000.0));
        // A volume for a different author must not touch the playing peer.
        engine.set_user_volume(other, 0.0);
        let packet = engine.pump_capture().expect("capture").expect("a packet");
        engine.receive(&packet).expect("receive");
        let frame = engine.pump_playback().expect("playback").expect("a frame");
        assert!(
            frame.iter().any(|&sample| sample != 0),
            "another author's volume must not silence this peer"
        );
        assert_eq!(engine.user_volume(other), 0.0);
        assert_eq!(engine.user_volume(AUTHOR), 1.0);
    }

    #[test]
    fn per_user_volume_scales_one_author() {
        let unity = play_frame(1.0, Some(1.0));
        let doubled = play_frame(1.0, Some(2.0));
        let silent = play_frame(1.0, Some(0.0));
        assert!(silent.iter().all(|&sample| sample == 0));
        for (base, loud) in unity.iter().zip(doubled.iter()) {
            let expected = (i32::from(*base) * 2).clamp(i32::from(i16::MIN), i32::from(i16::MAX));
            assert_eq!(i32::from(*loud), expected);
        }
    }

    #[test]
    fn per_user_volume_is_clamped_and_unity_is_dropped() {
        let mut engine = engine(NullBackend::with_tone(config(), 1_000.0));
        engine.set_user_volume(AUTHOR, 5.0);
        assert_eq!(engine.user_volume(AUTHOR), 2.0);
        engine.set_user_volume(AUTHOR, 1.0);
        assert_eq!(engine.user_volume(AUTHOR), 1.0);
        engine.set_user_volume(AUTHOR, -3.0);
        assert_eq!(engine.user_volume(AUTHOR), 0.0);
    }

    #[test]
    fn mic_test_loops_the_microphone_and_sends_nothing() {
        let mut engine = engine(NullBackend::with_tone(config(), 1_000.0));
        engine.set_mic_test(true);
        let stats = engine.run_for(10).expect("run");
        assert_eq!(stats.packets, 0, "mic test must not send audio");
        assert_eq!(stats.captured, 10);
        assert_eq!(
            stats.played, 0,
            "remote playback is suppressed during a mic test"
        );
    }

    #[test]
    fn ending_the_mic_test_resumes_sending() {
        let mut engine = engine(NullBackend::with_tone(config(), 1_000.0));
        engine.set_mic_test(true);
        engine.run_for(5).expect("mic test");
        engine.set_mic_test(false);
        assert!(!engine.mic_test());
        let stats = engine.run_for(5).expect("call");
        assert_eq!(stats.packets, 5);
    }

    #[test]
    fn fifty_frames_produce_fifty_packets_and_fifty_played_frames() {
        let mut engine = engine(NullBackend::with_tone(config(), 1_000.0));
        let stats = engine.run_for(50).expect("run");

        assert_eq!(stats.captured, 50);
        assert_eq!(stats.packets, 50);
        assert_eq!(stats.played, 50);
        assert_eq!(stats.concealed, 0);
        assert_eq!(stats.lost, 0);
        assert!(stats.peak > 1_000, "decoded peak {}", stats.peak);
        assert!(stats.rms > 500.0, "decoded rms {}", stats.rms);
    }

    #[test]
    fn muted_still_drains_capture_so_muted_audio_never_queues() {
        let mut engine = engine(NullBackend::with_tone(config(), 1_000.0));
        engine.set_muted(true).expect("mute");
        let stats = engine.run_for(10).expect("run");

        assert_eq!(
            stats.captured, 10,
            "a muted engine must keep draining the capture ring"
        );
        assert_eq!(stats.packets, 0);
        assert_eq!(stats.played, 0);
    }

    #[test]
    fn audio_buffered_while_deafened_is_not_played_after_undeafening() {
        let mut engine = engine(NullBackend::with_tone(config(), 1_000.0));
        for _ in 0..3 {
            let packet = engine.pump_capture().expect("capture").expect("packet");
            engine.receive(&packet).expect("receive");
        }

        engine.set_deafened(true).expect("deafen");
        for _ in 0..3 {
            let packet = engine.pump_capture().expect("capture").expect("packet");
            engine.receive(&packet).expect("receive");
        }
        engine.set_deafened(false).expect("undeafen");

        assert!(
            engine.pump_playback().expect("playback").is_none(),
            "audio captured while deafened must not be played after undeafening"
        );
    }

    #[test]
    fn a_packet_for_another_call_or_media_kind_is_dropped_without_an_error() {
        let mut engine = engine(NullBackend::with_tone(config(), 1_000.0));

        let other_call = MediaPacket::new(
            MediaKind::Audio,
            CallId([0x11; 16]),
            AUTHOR,
            0,
            0,
            vec![1, 2, 3],
        )
        .expect("packet");
        engine
            .receive(&other_call)
            .expect("a foreign call must be dropped, not abort the service");

        let video =
            MediaPacket::new(MediaKind::Video, CALL, AUTHOR, 0, 0, vec![1, 2, 3]).expect("packet");
        engine
            .receive(&video)
            .expect("a non-audio kind must be dropped, not abort the service");

        let oversized = MediaPacket {
            version: ovvc_media::MEDIA_VERSION,
            kind: MediaKind::Audio,
            call_id: CALL,
            author: AUTHOR,
            seq: 0,
            timestamp_ms: 0,
            payload: vec![0u8; MAX_MEDIA_PLAINTEXT_BYTES + 1],
        };
        engine
            .receive(&oversized)
            .expect("an oversized payload must be dropped, not abort the service");

        assert!(
            engine.peers.is_empty(),
            "rejected packets must not create a peer stream"
        );
        assert_eq!(engine.stats().bad_packets, 3);
    }

    #[test]
    fn muting_clears_a_speaking_flag_the_detector_had_already_set() {
        let mut engine = engine(NullBackend::with_tone(config(), 1_000.0));
        engine.pump_capture().expect("capture").expect("packet");
        assert!(engine.speaking(), "the loud tone should have set speaking");

        engine.set_muted(true).expect("mute");
        assert!(
            !engine.speaking(),
            "muting mid-speech must clear the speaking flag"
        );
    }

    #[test]
    fn deafening_preserves_the_cumulative_jitter_counters() {
        let mut engine = engine(NullBackend::with_tone(config(), 1_000.0));
        for _ in 0..3 {
            let packet = engine.pump_capture().expect("capture").expect("packet");
            engine.receive(&packet).expect("receive");
            engine.pump_playback().expect("playback");
        }
        let before = engine.stats();
        assert!(before.played > 0);

        engine.set_deafened(true).expect("deafen");
        let after = engine.stats();
        assert_eq!(
            after.played, before.played,
            "deafening reset the cumulative played counter"
        );
        assert_eq!(after.lost, before.lost);
        assert_eq!(after.concealed, before.concealed);
    }

    #[test]
    fn disabling_push_to_talk_releases_a_stale_hold() {
        let mut engine = engine(NullBackend::with_tone(config(), 1_000.0));
        engine.set_push_to_talk(true);
        engine.set_push_to_talk_held(true);
        engine.set_push_to_talk(false);

        engine.set_push_to_talk(true);
        let packet = engine.pump_capture().expect("capture");
        assert!(
            packet.is_none(),
            "re-enabling push-to-talk inherited the old held key"
        );
    }

    #[test]
    fn a_malformed_payload_is_concealed_instead_of_aborting_playback() {
        let mut engine = engine(NullBackend::with_tone(config(), 1_000.0));
        let packet = MediaPacket::new(MediaKind::Audio, CALL, AUTHOR, 0, 0, vec![0xFF, 0xFF, 0xFF])
            .expect("packet");
        engine.receive(&packet).expect("receive");

        let played = engine
            .pump_playback()
            .expect("a malformed peer payload must not abort playback")
            .expect("a concealed frame");
        assert_eq!(played.len(), 960);
        assert_eq!(engine.stats().decode_errors, 1);
    }

    #[test]
    fn the_engine_writes_every_played_frame_to_the_backend_sink() {
        let mut engine = engine(NullBackend::with_tone(config(), 1_000.0));
        let stats = engine.run_for(20).expect("run");
        let backend = engine.backend.stats();

        assert_eq!(backend.playback_frames, stats.played);
        assert!(backend.playback_frames > 0, "no frame reached the sink");
    }

    #[test]
    fn a_stats_sample_clears_the_downlink_profile() {
        let mut engine = engine(NullBackend::with_tone(config(), 1_000.0));
        let first = engine.run_for(20).expect("run");
        assert_eq!(
            first.downlink_profile,
            Some(VoiceProfile::Standard),
            "the decoded peer profile must be reported"
        );
        let second = engine.run_for(0).expect("run");
        assert_eq!(
            second.downlink_profile, None,
            "a sample with no decode since the previous one must be empty"
        );
        assert_eq!(engine.stats().downlink_profile, None);
    }

    #[test]
    fn push_to_talk_with_the_key_up_sends_nothing_but_drains_capture() {
        let mut engine = engine(NullBackend::with_tone(config(), 1_000.0));
        engine.set_push_to_talk(true);
        let stats = engine.run_for(10).expect("run");

        assert_eq!(stats.captured, 10);
        assert_eq!(stats.packets, 0);
        assert_eq!(stats.played, 0);
    }

    #[test]
    fn push_to_talk_sends_a_loud_frame_while_held() {
        let mut engine = engine(NullBackend::with_tone(config(), 1_000.0));
        engine.set_push_to_talk(true);
        engine.set_push_to_talk_held(true);

        let packet = engine.pump_capture().expect("capture");
        assert!(packet.is_some());
        assert!(engine.speaking());
    }

    #[test]
    fn push_to_talk_sends_a_quiet_frame_while_held() {
        let mut engine = engine(NullBackend::silent(config()));
        engine.set_push_to_talk(true);
        engine.set_push_to_talk_held(true);

        let packet = engine.pump_capture().expect("capture");
        assert!(
            packet.is_some(),
            "a held key must send the quiet first syllable the detector has not recognised"
        );
        assert!(!engine.speaking());
    }

    #[test]
    fn voice_activity_sends_only_when_the_detector_hears_voice() {
        let mut loud = engine(NullBackend::with_tone(config(), 1_000.0));
        loud.set_input_mode(InputMode::VoiceActivity);
        let packet = loud.pump_capture().expect("capture");
        assert!(
            packet.is_some(),
            "a loud frame must open the voice-activity gate"
        );

        let mut quiet = engine(NullBackend::silent(config()));
        quiet.set_input_mode(InputMode::VoiceActivity);
        let packet = quiet.pump_capture().expect("capture");
        assert!(
            packet.is_none(),
            "silence must not open the voice-activity gate"
        );
        assert!(!quiet.speaking());
    }

    #[test]
    fn the_old_push_to_talk_flag_still_wins_over_the_mode() {
        let mut engine = engine(NullBackend::with_tone(config(), 1_000.0));
        engine.set_input_mode(InputMode::VoiceActivity);
        engine.set_push_to_talk(true);
        let packet = engine.pump_capture().expect("capture");
        assert!(
            packet.is_none(),
            "the published push-to-talk flag must close the gate without a held key"
        );

        engine.set_push_to_talk(false);
        let packet = engine.pump_capture().expect("capture");
        assert!(
            packet.is_some(),
            "turning the flag off returns the mode gate"
        );
    }

    #[test]
    fn the_noise_gate_zeroes_a_quiet_frame() {
        let mut engine = engine(NullBackend::silent(config()));
        engine.set_noise_gate(true);
        engine.set_input_sensitivity(0);
        let mut out = Vec::new();
        engine.process_capture(&[100i16; 960], 1.0, &mut out);
        assert!(out.iter().all(|&sample| sample == 0));

        engine.set_noise_gate(false);
        engine.process_capture(&[100i16; 960], 1.0, &mut out);
        assert!(out.iter().any(|&sample| sample != 0));
    }

    #[test]
    fn the_automatic_gain_raises_a_quiet_frame() {
        let mut engine = engine(NullBackend::silent(config()));
        engine.set_agc(true);
        let mut out = Vec::new();
        engine.process_capture(&[300i16; 960], 1.0, &mut out);
        assert!(
            out.iter().all(|&sample| sample > 300),
            "the controller must amplify a frame below its target"
        );
    }

    #[test]
    fn priority_speaker_ducks_remote_playback_while_the_local_talker_speaks() {
        fn last_played(priority: bool) -> Vec<i16> {
            let mut engine = engine(NullBackend::with_tone(config(), 1_000.0));
            engine.set_priority_speaker(priority);
            let mut last = Vec::new();
            for _ in 0..12 {
                // The tone makes the local detector speak, and feeding the
                // packet straight back gives playback one remote frame.
                let packet = engine.pump_capture().expect("capture").expect("packet");
                assert!(engine.speaking());
                engine.receive(&packet).expect("receive");
                if let Some(frame) = engine.pump_playback().expect("playback") {
                    last = frame;
                }
            }
            last
        }

        let normal = last_played(false);
        let ducked = last_played(true);
        assert!(!normal.is_empty() && !ducked.is_empty());
        let peak = |samples: &[i16]| {
            samples
                .iter()
                .map(|sample| i32::from(*sample).abs())
                .max()
                .unwrap_or(0)
        };
        let normal_peak = peak(&normal);
        let ducked_peak = peak(&ducked);
        assert!(
            ducked_peak * 2 < normal_peak,
            "priority speaker did not duck: {ducked_peak} vs {normal_peak}"
        );
    }

    #[test]
    fn screen_audio_sends_while_the_microphone_is_muted() {
        let mut engine = engine(NullBackend::silent(config()));
        engine.screen_audio = Some(crate::screen_audio::ScreenAudio::test_with_samples(
            vec![1200i16; 960],
        ));
        // Set the gate directly: `set_muted` would also pause the null device.
        engine.muted = true;
        let packet = engine
            .pump_capture()
            .expect("capture")
            .expect("screen audio must send while the microphone is muted");
        let mut decoder = crate::codec::OpusDecoder::new(48_000, 20).expect("decoder");
        let pcm = decoder.decode(&packet.payload).expect("decode");
        assert!(
            pcm.iter().any(|sample| *sample != 0),
            "the shared audio reached the encoder as silence"
        );
    }

    #[test]
    fn a_closed_microphone_gate_sends_screen_audio_alone() {
        let mut engine = engine(NullBackend::with_tone(config(), 1_000.0));
        engine.screen_audio = Some(crate::screen_audio::ScreenAudio::test_with_samples(
            vec![900i16; 960],
        ));
        engine.set_push_to_talk(true);
        // The key is up, so the microphone is gated out, but the share is not.
        let packet = engine.pump_capture().expect("capture");
        assert!(
            packet.is_some(),
            "screen audio must not be gated by push-to-talk"
        );
    }

    #[test]
    fn input_modes_round_trip_through_their_stable_names() {
        for mode in InputMode::ALL {
            assert_eq!(InputMode::parse(mode.name()), Some(mode));
        }
        assert_eq!(InputMode::parse("ptt"), Some(InputMode::PushToTalk));
        assert_eq!(InputMode::parse("vad"), Some(InputMode::VoiceActivity));
        assert_eq!(InputMode::parse("shout"), None);
    }

    #[test]
    fn sensitivity_maps_its_ends_to_the_thresholds() {
        assert_eq!(sensitivity_db(100), SENSITIVITY_MIN_DB);
        assert_eq!(sensitivity_db(0), SENSITIVITY_MAX_DB);
        assert_eq!(sensitivity_db(50), -40.0);
        assert_eq!(sensitivity_db(200), SENSITIVITY_MIN_DB);
    }

    #[test]
    fn push_to_mute_silences_without_touching_the_roster_flag() {
        let mut engine = engine(NullBackend::with_tone(config(), 1_000.0));
        engine.set_push_to_mute_held(true);
        assert!(
            engine.pump_capture().expect("capture").is_none(),
            "a held push-to-mute key must close the microphone gate"
        );
        assert!(
            engine.speaking(),
            "the detector still runs while push-to-mute is held"
        );
        assert!(
            !engine.muted,
            "push-to-mute changed the published mute flag"
        );

        engine.set_push_to_mute_held(false);
        assert!(
            engine.pump_capture().expect("capture").is_some(),
            "releasing push-to-mute must restore the input mode"
        );
    }

    #[test]
    fn deafened_produces_no_playback() {
        let mut engine = engine(NullBackend::with_tone(config(), 1_000.0));
        let packet = engine.pump_capture().expect("capture").expect("a packet");
        engine.receive(&packet).expect("receive");

        engine.set_deafened(true).expect("deafen");
        assert!(engine.pump_playback().expect("playback").is_none());

        let stats = engine.run_for(5).expect("run");
        assert_eq!(stats.played, 0);
    }

    #[test]
    fn a_dropped_packet_is_counted_as_concealed() {
        let mut engine = engine(NullBackend::with_tone(config(), 1_000.0));

        let first = engine.pump_capture().expect("first").expect("packet");
        engine.receive(&first).expect("receive first");
        // Encode the second packet but never deliver it.
        let _dropped = engine.pump_capture().expect("dropped").expect("packet");
        let third = engine.pump_capture().expect("third").expect("packet");
        engine.receive(&third).expect("receive third");

        assert!(engine.pump_playback().expect("first play").is_some());
        let concealed = engine
            .pump_playback()
            .expect("concealed play")
            .expect("a frame");
        assert_eq!(concealed.len(), 960);
        // Opus loss concealment extrapolates the previous frame rather than
        // returning digital silence, so only the length is guaranteed here.
        assert!(engine.pump_playback().expect("third play").is_some());

        let stats = engine.stats();
        assert_eq!(stats.concealed, 1);
        assert_eq!(stats.lost, 1);
        assert_eq!(stats.packets, 3);
        assert_eq!(stats.played, 3);
    }

    #[test]
    fn toggles_default_to_off() {
        let engine = engine(NullBackend::new(config()));
        assert!(!engine.speaking());
        assert_eq!(engine.config().frame_samples(), 960);
    }

    fn sine(frame_ms: u16, frequency_hz: f32) -> Vec<i16> {
        let samples = 48 * usize::from(frame_ms);
        (0..samples)
            .map(|index| {
                let seconds = index as f32 / 48_000.0;
                let value = 12_000.0 * (std::f32::consts::TAU * frequency_hz * seconds).sin();
                value.round() as i16
            })
            .collect()
    }

    fn rms(samples: &[i16]) -> f32 {
        if samples.is_empty() {
            return 0.0;
        }
        let sum: f64 = samples
            .iter()
            .map(|&sample| f64::from(sample).powi(2))
            .sum();
        (sum / samples.len() as f64).sqrt() as f32
    }

    fn audio_packet(author: AuthorId, seq: u16, payload: Vec<u8>) -> MediaPacket {
        MediaPacket::new(MediaKind::Audio, CALL, author, seq, u64::from(seq), payload)
            .expect("packet")
    }

    #[test]
    fn two_peer_tones_are_mixed_before_playback() {
        const FRAMES: usize = 20;
        const PEER_A: AuthorId = AuthorId([0x21; 32]);
        const PEER_B: AuthorId = AuthorId([0x22; 32]);

        let mut encoder = OpusCodec::new(48_000, 20, VoiceProfile::Standard).expect("encoder");
        let mut tone_a = Vec::with_capacity(FRAMES);
        let mut tone_b = Vec::with_capacity(FRAMES);
        for _ in 0..FRAMES {
            tone_a.push(encoder.encode(&sine(20, 440.0)).expect("encode a"));
            tone_b.push(encoder.encode(&sine(20, 880.0)).expect("encode b"));
        }

        let mut engine = self::engine(NullBackend::silent(config()));
        for index in 0..FRAMES {
            engine
                .receive(&audio_packet(PEER_A, index as u16, tone_a[index].clone()))
                .expect("receive a");
            engine
                .receive(&audio_packet(PEER_B, index as u16, tone_b[index].clone()))
                .expect("receive b");
        }

        let mut mixed = Vec::with_capacity(FRAMES);
        for _ in 0..FRAMES {
            let frame = engine
                .pump_playback()
                .expect("playback")
                .expect("both peers produced a frame");
            assert_eq!(frame.len(), 960);
            mixed.extend_from_slice(&frame);
        }

        let peak = mixed
            .iter()
            .map(|sample| sample.saturating_abs())
            .max()
            .expect("mixed audio");
        // One 12_000-amplitude tone peaks around 12_000; two summed tones
        // regularly exceed that, and their RMS is higher than either alone.
        assert!(peak > 15_000, "mixed peak {peak} is not two summed tones");
        let mixed_rms = rms(&mixed);
        assert!(
            mixed_rms > 9_000.0,
            "mixed rms {mixed_rms} suggests the peers replaced rather than summed"
        );

        let stats = engine.stats();
        assert_eq!(stats.peers, 2);
        assert_eq!(stats.mixed_frames, FRAMES as u64);
        assert_eq!(stats.played, (FRAMES * 2) as u64);
    }

    #[test]
    fn a_bad_peer_payload_is_concealed_while_the_other_peer_plays() {
        const PEER_A: AuthorId = AuthorId([0x31; 32]);
        const PEER_B: AuthorId = AuthorId([0x32; 32]);

        let mut encoder = OpusCodec::new(48_000, 20, VoiceProfile::Standard).expect("encoder");
        let good = encoder.encode(&sine(20, 1_000.0)).expect("encode");

        let mut engine = self::engine(NullBackend::silent(config()));
        engine
            .receive(&audio_packet(PEER_A, 0, good))
            .expect("receive good peer");
        engine
            .receive(&audio_packet(PEER_B, 0, vec![0xFF, 0xFF, 0xFF]))
            .expect("receive corrupt peer");

        let frame = engine
            .pump_playback()
            .expect("a corrupt peer must not abort the mix")
            .expect("both peers produced a frame");
        assert!(
            frame.iter().any(|&sample| sample != 0),
            "the good peer's audio must survive the corrupt peer's silence"
        );

        let stats = engine.stats();
        assert_eq!(stats.decode_errors, 1);
        assert_eq!(stats.peers, 2);
        assert_eq!(stats.mixed_frames, 1);
    }

    #[test]
    fn peers_beyond_the_source_limit_are_dropped_without_an_error() {
        let mut encoder = OpusCodec::new(48_000, 20, VoiceProfile::Standard).expect("encoder");
        let payload = encoder.encode(&sine(20, 1_000.0)).expect("encode");

        let mut engine = self::engine(NullBackend::silent(config()));
        for index in 0..=MAX_SOURCES {
            let mut author = [0u8; 32];
            author[0] = index as u8;
            let author = AuthorId(author);
            engine
                .receive(&audio_packet(author, 0, payload.clone()))
                .expect("extra peers are dropped, not errors");
        }

        assert_eq!(engine.stats().peers, MAX_SOURCES);
    }

    #[test]
    fn a_requested_playback_delay_holds_frames_before_writing_them() {
        let mut engine = engine(NullBackend::with_tone(config(), 1_000.0));
        engine.set_playback_delay(60); // Three frames at 20 ms.
        assert_eq!(engine.playback_delay_frames, 3);

        let frame = vec![1i16; config().frame_samples()];
        for _ in 0..3 {
            engine.write_delayed(&frame).expect("delayed write");
        }
        assert_eq!(
            engine.delay_queue.len(),
            3,
            "the line fills while silence plays"
        );

        engine.write_delayed(&frame).expect("delayed write");
        assert_eq!(
            engine.delay_queue.len(),
            3,
            "the line stays at the requested depth once full"
        );

        engine.set_playback_delay(20); // One frame.
        assert_eq!(
            engine.delay_queue.len(),
            1,
            "a shorter delay drops the oldest frames"
        );
        engine.set_playback_delay(0);
        assert!(engine.delay_queue.is_empty());
    }

    #[test]
    fn quality_reports_move_the_encoder_and_the_stats() {
        let mut engine = engine(NullBackend::with_tone(config(), 1_000.0));
        assert_eq!(engine.profile(), VoiceProfile::Standard);
        let report = PeerQuality {
            sender: AUTHOR,
            loss_permille: 80,
            received: 9,
            expected: 10,
        };
        assert_eq!(
            engine.observe_quality(&[report], 0).expect("apply"),
            VoiceProfile::Standard
        );
        let profile = engine.observe_quality(&[report], 4_000).expect("apply");
        assert_eq!(profile, VoiceProfile::Low);
        assert_eq!(engine.profile(), VoiceProfile::Low);
        assert_eq!(engine.stats().profile, VoiceProfile::Low);
    }

    #[test]
    fn applying_an_unsupported_profile_is_an_error() {
        let mut engine = engine(NullBackend::silent(config()));
        assert!(
            engine.apply_profile(VoiceProfile::Minimal).is_err(),
            "Codec 2 has no encoder and must not be applied silently"
        );
        assert_eq!(
            engine.profile(),
            VoiceProfile::Standard,
            "the old profile stays until a real profile is applied"
        );
    }

    #[test]
    fn a_narrower_allowed_set_clamps_the_engine() {
        let mut engine = engine(NullBackend::with_tone(config(), 1_000.0));
        engine
            .set_profiles(ProfileSet::from(VoiceProfile::Low), VoiceProfile::Low, 1)
            .unwrap();
        assert_eq!(engine.profile(), VoiceProfile::Low);
    }

    #[test]
    fn the_engine_quality_window_counts_received_audio() {
        const PEER: AuthorId = AuthorId([0x33; 32]);
        let mut engine = engine(NullBackend::with_tone(config(), 1_000.0));
        for seq in 0..10 {
            engine
                .receive(&audio_packet(PEER, seq, vec![0u8; 4]))
                .unwrap();
        }
        let reports = engine.quality_reports();
        assert_eq!(reports.len(), 1);
        assert_eq!(reports[0].received, 10);
        assert_eq!(reports[0].expected, 10);
    }

    #[test]
    fn a_deafened_engine_stops_and_resets_its_quality_window() {
        const PEER: AuthorId = AuthorId([0x33; 32]);
        let mut engine = engine(NullBackend::with_tone(config(), 1_000.0));
        for seq in 0..10 {
            engine
                .receive(&audio_packet(PEER, seq, vec![0u8; 4]))
                .unwrap();
        }
        engine.set_deafened(true).unwrap();
        for seq in 10..20 {
            engine
                .receive(&audio_packet(PEER, seq, vec![0u8; 4]))
                .unwrap();
        }
        assert_eq!(engine.quality_reports().len(), 0);
        engine.set_deafened(false).unwrap();
        engine
            .receive(&audio_packet(PEER, 20, vec![0u8; 4]))
            .unwrap();
        let reports = engine.quality_reports();
        assert_eq!(reports[0].expected, 1);
        assert_eq!(reports[0].loss_permille, 0);
    }

    #[test]
    fn captured_audio_reaches_the_stats_as_spectrum_bands() {
        let mut engine = engine(NullBackend::with_tone(config(), 440.0));
        for _ in 0..8 {
            engine.pump_capture().expect("capture");
        }
        let bands = engine.stats().bands;
        let (loudest, level) = bands
            .iter()
            .enumerate()
            .max_by(|left, right| left.1.total_cmp(right.1))
            .expect("bands");
        assert!(*level > 0.2, "the 440 Hz tone must be visible: {bands:?}");
        assert!(
            (3..=5).contains(&loudest),
            "440 Hz belongs in the low speech bands, got {loudest}: {bands:?}"
        );
    }

    #[test]
    fn a_muted_microphone_flattens_the_bands() {
        let mut engine = engine(NullBackend::with_tone(config(), 440.0));
        for _ in 0..8 {
            engine.pump_capture().expect("capture");
        }
        assert!(engine.stats().bands.iter().any(|level| *level > 0.1));
        engine.set_muted(true).expect("mute");
        for _ in 0..120 {
            engine.pump_capture().expect("capture");
        }
        assert_eq!(engine.stats().bands, [0.0; VOICE_SPECTRUM_BANDS]);
    }
}
