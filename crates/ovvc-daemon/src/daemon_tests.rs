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

    let screen = video_service_config(guild_id, channel_id, VideoSourceKind::Screen, 7, &options);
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

    let camera = video_service_config(guild_id, channel_id, VideoSourceKind::Camera, 8, &options);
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
        bands: [0.0; ovvc_media::VOICE_SPECTRUM_BANDS],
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

    let malformed =
        ovvc_control::ControlError::Invalid("rtc target must be another guild member".to_string());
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
        Client::with_storage(bob, ovvc_client::shared_storage(store)).expect("in-process client"),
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
        Client::with_storage(bob, ovvc_client::shared_storage(store)).expect("in-process client"),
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

fn auto_camera(rung: usize, now: Instant) -> AutoCamera {
    AutoCamera {
        rung,
        last_step: now - Duration::from_secs(10),
        good_since: None,
    }
}

#[test]
fn the_auto_camera_steps_down_when_the_rate_drops() {
    let now = Instant::now();
    let mut state = auto_camera(2, now);
    assert_eq!(camera_decision(&mut state, 10.0, 20, now), Some(3));
    assert_eq!(state.rung, 3);
}

#[test]
fn the_auto_camera_steps_down_when_the_encoder_is_slow() {
    let now = Instant::now();
    let mut state = auto_camera(1, now);
    assert_eq!(camera_decision(&mut state, 30.0, 140, now), Some(2));
}

#[test]
fn the_auto_camera_climbs_only_after_a_steady_spell() {
    let now = Instant::now();
    let mut state = auto_camera(2, now);
    assert_eq!(camera_decision(&mut state, 30.0, 20, now), None);
    assert_eq!(
        camera_decision(&mut state, 30.0, 20, now + Duration::from_secs(7)),
        Some(1)
    );
    assert_eq!(state.rung, 1);
}

#[test]
fn the_auto_camera_never_steps_below_the_smallest_rung() {
    let now = Instant::now();
    let mut state = auto_camera(CAMERA_LADDER.len() - 1, now);
    assert_eq!(camera_decision(&mut state, 5.0, 200, now), None);
    assert_eq!(state.rung, CAMERA_LADDER.len() - 1);
}

#[test]
fn the_auto_camera_waits_out_the_cooldown_after_a_step() {
    let now = Instant::now();
    let mut state = auto_camera(1, now);
    assert_eq!(camera_decision(&mut state, 5.0, 200, now), Some(2));
    assert_eq!(camera_decision(&mut state, 5.0, 200, now), None);
    assert_eq!(
        camera_decision(&mut state, 5.0, 200, now + Duration::from_secs(3)),
        Some(3)
    );
}
