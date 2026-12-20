//! In-process str0m transport tests.
//!
//! The test harness plays the daemon's signalling router: every
//! [`RtcEvent::Signal`] emitted by one manager is handed to the other.

use std::sync::{Arc, RwLock};
use std::time::Duration;

use ovvc_core::{AuthorId, CallId, ChannelId};
use ovvc_crypto::{CryptoError, MediaKeyring};
use ovvc_media::packet::{MediaKind, MediaPacket};
use ovvc_rtc::{RtcConfig, RtcEvent, RtcManager, RtcSignal, WireFingerprint};
use tokio::sync::mpsc;

fn author(byte: u8) -> AuthorId {
    AuthorId([byte; 32])
}

fn test_config() -> RtcConfig {
    RtcConfig {
        allow_loopback_candidates: true,
        ..RtcConfig::default()
    }
}

fn manager(
    author: AuthorId,
    call_id: CallId,
    config: RtcConfig,
    tx: mpsc::Sender<RtcEvent>,
) -> RtcManager {
    let keys = Arc::new(RwLock::new(MediaKeyring::generate(author, call_id)));
    RtcManager::new(author, call_id, config, keys, tx).expect("manager")
}

/// Install both encapsulation keys but stop before the confirmation handshake.
///
/// This is the state right after a join or restart: a key exists for the peer
/// but `MediaKeyring::is_confirmed` is still false, so media must wait.
fn install_unconfirmed_keys(
    a_keys: &Arc<RwLock<MediaKeyring>>,
    b_keys: &Arc<RwLock<MediaKeyring>>,
    a_id: AuthorId,
    b_id: AuthorId,
) {
    let mut a = a_keys.write().expect("a keyring");
    let mut b = b_keys.write().expect("b keyring");
    let a_key = a.encapsulation_key().to_vec();
    let b_key = b.encapsulation_key().to_vec();
    let epoch = a.epoch();
    a.install_peer_key(b_id, epoch, &b_key)
        .expect("install b in a");
    b.install_peer_key(a_id, epoch, &a_key)
        .expect("install a in b");
}

fn install_matching_keys(
    a_keys: &Arc<RwLock<MediaKeyring>>,
    b_keys: &Arc<RwLock<MediaKeyring>>,
    a_id: AuthorId,
    b_id: AuthorId,
) {
    let mut a = a_keys.write().expect("a keyring");
    let mut b = b_keys.write().expect("b keyring");
    let a_key = a.encapsulation_key().to_vec();
    let b_key = b.encapsulation_key().to_vec();
    let epoch = a.epoch();
    a.install_peer_key(b_id, epoch, &b_key)
        .expect("install b in a");
    b.install_peer_key(a_id, epoch, &a_key)
        .expect("install a in b");
    let ciphertext = a.encapsulate_for(b_id, epoch).expect("a encapsulates");
    let b_tag = b
        .install_ciphertext(a_id, epoch, &ciphertext)
        .expect("b decapsulates");
    let a_tag = a.confirmation_tag(b_id, epoch).expect("a tag");
    b.verify_confirmation(a_id, epoch, a_tag)
        .expect("b confirms");
    a.verify_confirmation(b_id, epoch, b_tag)
        .expect("a confirms");
}

async fn route_signals(to: &mut RtcManager, from: AuthorId, rx: &mut mpsc::Receiver<RtcEvent>) {
    while let Ok(event) = rx.try_recv() {
        match event {
            RtcEvent::Signal { signal, .. } => {
                to.on_signal(from, signal).await.expect("signal applies");
            }
            RtcEvent::Error(message) => panic!("manager error: {message}"),
            _ => {}
        }
    }
}

async fn connect_managers(
    low: &mut RtcManager,
    high: &mut RtcManager,
    low_id: AuthorId,
    high_id: AuthorId,
    low_rx: &mut mpsc::Receiver<RtcEvent>,
    high_rx: &mut mpsc::Receiver<RtcEvent>,
) {
    for _ in 0..500 {
        route_signals(high, low_id, low_rx).await;
        route_signals(low, high_id, high_rx).await;

        let low_connected = low
            .stats()
            .await
            .peers
            .iter()
            .any(|peer| peer.author == high_id && peer.state == "connected");
        let high_connected = high
            .stats()
            .await
            .peers
            .iter()
            .any(|peer| peer.author == low_id && peer.state == "connected");
        if low_connected && high_connected {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    panic!(
        "managers did not connect: low={:?} high={:?}",
        low.stats().await,
        high.stats().await
    );
}

async fn route_from_a(
    rx: &mut mpsc::Receiver<RtcEvent>,
    b: &mut RtcManager,
    c: &mut RtcManager,
    a_id: AuthorId,
    b_id: AuthorId,
    c_id: AuthorId,
) {
    while let Ok(event) = rx.try_recv() {
        match event {
            RtcEvent::Signal { to, signal } if to == b_id => {
                b.on_signal(a_id, signal).await.expect("b signal");
            }
            RtcEvent::Signal { to, signal } if to == c_id => {
                c.on_signal(a_id, signal).await.expect("c signal");
            }
            RtcEvent::Error(message) => panic!("a manager error: {message}"),
            _ => {}
        }
    }
}

async fn route_to_a(rx: &mut mpsc::Receiver<RtcEvent>, a: &mut RtcManager, from: AuthorId) {
    while let Ok(event) = rx.try_recv() {
        match event {
            RtcEvent::Signal { signal, .. } => {
                a.on_signal(from, signal).await.expect("a signal");
            }
            RtcEvent::Error(message) => panic!("manager error: {message}"),
            _ => {}
        }
    }
}

async fn wait_for_offer(rx: &mut mpsc::Receiver<RtcEvent>) -> Option<String> {
    for _ in 0..40 {
        match tokio::time::timeout(Duration::from_millis(50), rx.recv()).await {
            Ok(Some(RtcEvent::Signal {
                signal: RtcSignal::Offer { sdp },
                ..
            })) => return Some(sdp),
            Ok(Some(RtcEvent::Error(message))) => panic!("manager error: {message}"),
            Ok(Some(_)) | Ok(None) | Err(_) => continue,
        }
    }
    None
}

async fn wait_for_answer(rx: &mut mpsc::Receiver<RtcEvent>) -> Option<String> {
    for _ in 0..40 {
        match tokio::time::timeout(Duration::from_millis(50), rx.recv()).await {
            Ok(Some(RtcEvent::Signal {
                signal: RtcSignal::Answer { sdp },
                ..
            })) => return Some(sdp),
            Ok(Some(RtcEvent::Error(message))) => panic!("manager error: {message}"),
            Ok(Some(_)) | Ok(None) | Err(_) => continue,
        }
    }
    None
}

#[tokio::test]
async fn two_managers_connect_over_loopback() {
    let low = author(1);
    let high = author(2);
    let call_id = CallId::for_channel(ChannelId([7; 16]));
    let (low_tx, mut low_rx) = mpsc::channel(64);
    let (high_tx, mut high_rx) = mpsc::channel(64);
    let mut low_manager = manager(low, call_id, test_config(), low_tx);
    let mut high_manager = manager(high, call_id, test_config(), high_tx);

    low_manager.ensure_peer(high).await.expect("low ensure");
    high_manager.ensure_peer(low).await.expect("high ensure");
    connect_managers(
        &mut low_manager,
        &mut high_manager,
        low,
        high,
        &mut low_rx,
        &mut high_rx,
    )
    .await;
}

#[tokio::test]
async fn a_lost_offer_is_reoffered_by_the_reconcile_tick() {
    let low = author(1);
    let high = author(2);
    let call_id = CallId::for_channel(ChannelId([7; 16]));
    let mut config = test_config();
    config.negotiation_timeout_ms = 100;
    let (tx, mut rx) = mpsc::channel(64);
    let mut low_manager = manager(low, call_id, config, tx);

    low_manager.ensure_peer(high).await.expect("first ensure");
    assert!(wait_for_offer(&mut rx).await.is_some(), "first offer");

    tokio::time::sleep(Duration::from_millis(150)).await;
    low_manager.ensure_peer(high).await.expect("second ensure");
    assert!(
        wait_for_offer(&mut rx).await.is_some(),
        "the reconcile tick must re-offer a lost offer"
    );
}

#[tokio::test]
async fn a_failed_peer_does_not_break_a_connected_one() {
    let low = author(1);
    let high = author(2);
    let bad = author(3);
    let call_id = CallId::for_channel(ChannelId([7; 16]));
    let (low_tx, mut low_rx) = mpsc::channel(64);
    let (high_tx, mut high_rx) = mpsc::channel(64);
    let mut low_manager = manager(low, call_id, test_config(), low_tx);
    let mut high_manager = manager(high, call_id, test_config(), high_tx);

    low_manager.ensure_peer(high).await.expect("low ensure");
    high_manager.ensure_peer(low).await.expect("high ensure");
    connect_managers(
        &mut low_manager,
        &mut high_manager,
        low,
        high,
        &mut low_rx,
        &mut high_rx,
    )
    .await;

    low_manager.ensure_peer(bad).await.expect("bad peer");
    // This answer cannot be accepted and must not disturb the good peer.
    let rejected = low_manager
        .on_signal(
            bad,
            RtcSignal::Answer {
                sdp: "v=0\r\n".to_string(),
            },
        )
        .await;
    assert!(rejected.is_err(), "the invalid answer must be rejected");
    tokio::time::sleep(Duration::from_millis(50)).await;
    // A reconcile tick reaps a failed handle without touching the others.
    let _ = low_manager.ensure_peer(bad).await;

    let stats = low_manager.stats().await;
    assert!(
        stats
            .peers
            .iter()
            .any(|peer| peer.author == high && peer.state == "connected"),
        "the connected peer must survive the failed one: {stats:?}"
    );
}

#[tokio::test]
async fn close_is_idempotent() {
    let low = author(1);
    let high = author(2);
    let call_id = CallId::for_channel(ChannelId([7; 16]));
    let (tx, _rx) = mpsc::channel(64);
    let mut low_manager = manager(low, call_id, test_config(), tx);

    low_manager.ensure_peer(high).await.expect("peer");
    low_manager.close().await;
    low_manager.close().await;

    assert!(low_manager.stats().await.peers.is_empty());
}

#[tokio::test]
async fn ingest_rtp_payload_delivers_a_valid_frame() {
    let a_id = author(1);
    let b_id = author(2);
    let call_id = CallId::for_channel(ChannelId([8; 16]));
    let a_keys = Arc::new(RwLock::new(MediaKeyring::generate(a_id, call_id)));
    let b_keys = Arc::new(RwLock::new(MediaKeyring::generate(b_id, call_id)));
    install_matching_keys(&a_keys, &b_keys, a_id, b_id);

    let (tx, mut rx) = mpsc::channel(64);
    let mut manager =
        RtcManager::new(b_id, call_id, test_config(), Arc::clone(&b_keys), tx).expect("manager");
    manager.ensure_peer(a_id).await.expect("peer");

    let ciphertext = a_keys
        .read()
        .expect("a keyring")
        .encrypt_for(b_id, b"authentic")
        .expect("encrypt");
    manager
        .ingest_rtp_payload(a_id, 100, 1_000, &ciphertext)
        .expect("ingest");

    let mut media = None;
    while let Ok(event) = rx.try_recv() {
        if let RtcEvent::Media { from, packet } = event {
            assert_eq!(from, a_id);
            media = Some(packet);
            break;
        }
    }
    assert_eq!(media.expect("media event").payload, b"authentic");
}

#[tokio::test]
async fn ingest_rtp_payload_drops_tampered_and_replayed_frames() {
    let a_id = author(1);
    let b_id = author(2);
    let call_id = CallId::for_channel(ChannelId([8; 16]));
    let a_keys = Arc::new(RwLock::new(MediaKeyring::generate(a_id, call_id)));
    let b_keys = Arc::new(RwLock::new(MediaKeyring::generate(b_id, call_id)));
    install_matching_keys(&a_keys, &b_keys, a_id, b_id);

    let (tx, mut rx) = mpsc::channel(64);
    let mut manager =
        RtcManager::new(b_id, call_id, test_config(), Arc::clone(&b_keys), tx).expect("manager");
    manager.ensure_peer(a_id).await.expect("peer");

    let (first, tamper_source) = {
        let keys = a_keys.read().expect("a keyring");
        (
            keys.encrypt_for(b_id, b"authentic").expect("encrypt"),
            keys.encrypt_for(b_id, b"tamper me").expect("encrypt"),
        )
    };

    manager
        .ingest_rtp_payload(a_id, 100, 1_000, &first)
        .expect("ingest");
    manager
        .ingest_rtp_payload(a_id, 100, 1_000, &first)
        .expect("replay");
    let mut tampered = tamper_source;
    let last = tampered.len() - 1;
    tampered[last] ^= 0x01;
    manager
        .ingest_rtp_payload(a_id, 101, 1_020, &tampered)
        .expect("tamper");

    let mut media = 0;
    while let Ok(event) = rx.try_recv() {
        if matches!(event, RtcEvent::Media { .. }) {
            media += 1;
        }
    }
    assert_eq!(media, 1, "only the authentic frame may be emitted");

    let stats = manager.stats().await;
    assert_eq!(stats.decrypt_errors, 2);
    let peer = stats
        .peers
        .iter()
        .find(|peer| peer.author == a_id)
        .expect("peer stats");
    assert_eq!(peer.decrypt_errors, 2);
    assert!(peer.e2ee);
    assert_eq!(peer.key_epoch, Some(1));
}

#[tokio::test]
async fn last_wire_fingerprint_returns_the_ciphertext() {
    let a_id = author(1);
    let b_id = author(2);
    let call_id = CallId::for_channel(ChannelId([8; 16]));
    let a_keys = Arc::new(RwLock::new(MediaKeyring::generate(a_id, call_id)));
    let b_keys = Arc::new(RwLock::new(MediaKeyring::generate(b_id, call_id)));
    install_matching_keys(&a_keys, &b_keys, a_id, b_id);

    let (tx, _rx) = mpsc::channel(64);
    let mut manager =
        RtcManager::new(b_id, call_id, test_config(), Arc::clone(&b_keys), tx).expect("manager");
    manager.ensure_peer(a_id).await.expect("peer");

    let ciphertext = a_keys
        .read()
        .expect("a keyring")
        .encrypt_for(b_id, b"authentic")
        .expect("encrypt");
    manager
        .ingest_rtp_payload(a_id, 100, 1_000, &ciphertext)
        .expect("ingest");

    assert_eq!(
        manager.last_wire_fingerprint(a_id),
        Some(WireFingerprint::of(&ciphertext))
    );
    assert_ne!(
        manager.last_wire_fingerprint(a_id),
        Some(WireFingerprint::of(b"authentic"))
    );
}

async fn wait_for_media(rx: &mut mpsc::Receiver<RtcEvent>) -> Option<Vec<u8>> {
    for _ in 0..100 {
        while let Ok(event) = rx.try_recv() {
            match event {
                RtcEvent::Media { packet, .. } => return Some(packet.payload),
                RtcEvent::Error(message) => panic!("media error: {message}"),
                _ => {}
            }
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    None
}

#[tokio::test]
async fn two_managers_carry_an_opus_payload_over_rtp() {
    let low = author(1);
    let high = author(2);
    let call_id = CallId::for_channel(ChannelId([9; 16]));
    let (low_tx, mut low_rx) = mpsc::channel(64);
    let (high_tx, mut high_rx) = mpsc::channel(64);
    let mut low_manager = manager(low, call_id, test_config(), low_tx);
    let mut high_manager = manager(high, call_id, test_config(), high_tx);
    install_matching_keys(&low_manager.keyring(), &high_manager.keyring(), low, high);

    low_manager.ensure_peer(high).await.expect("low ensure");
    high_manager.ensure_peer(low).await.expect("high ensure");
    connect_managers(
        &mut low_manager,
        &mut high_manager,
        low,
        high,
        &mut low_rx,
        &mut high_rx,
    )
    .await;

    let packet = MediaPacket::new(
        MediaKind::Audio,
        call_id,
        low,
        1,
        1_000,
        b"opus-frame".to_vec(),
    )
    .expect("packet");
    low_manager.send_audio(&packet).await.expect("send");

    assert_eq!(
        wait_for_media(&mut high_rx).await.as_deref(),
        Some(&b"opus-frame"[..])
    );
}

async fn wait_for_video(
    rx: &mut mpsc::Receiver<RtcEvent>,
) -> Option<(ovvc_rtc::video_e2ee::VideoFrameMeta, Vec<u8>)> {
    for _ in 0..100 {
        while let Ok(event) = rx.try_recv() {
            match event {
                RtcEvent::Video { meta, payload, .. } => return Some((meta, payload)),
                RtcEvent::Error(message) => panic!("video error: {message}"),
                _ => {}
            }
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    None
}

#[tokio::test]
async fn two_managers_carry_a_sealed_vp9_frame_over_rtp() {
    let low = author(1);
    let high = author(2);
    let call_id = CallId::for_channel(ChannelId([9; 16]));
    let (low_tx, mut low_rx) = mpsc::channel(64);
    let (high_tx, mut high_rx) = mpsc::channel(64);
    let mut low_manager = manager(low, call_id, test_config(), low_tx);
    let mut high_manager = manager(high, call_id, test_config(), high_tx);
    install_matching_keys(&low_manager.keyring(), &high_manager.keyring(), low, high);

    low_manager.ensure_peer(high).await.expect("low ensure");
    high_manager.ensure_peer(low).await.expect("high ensure");
    connect_managers(
        &mut low_manager,
        &mut high_manager,
        low,
        high,
        &mut low_rx,
        &mut high_rx,
    )
    .await;

    // A minimal real VP9 keyframe. The seal replaces the first byte with a
    // synthetic header and encrypts these bytes and the envelope as they are.
    let access_unit = [0x82u8, 0x49, 0x83, 0x42, 0x01, 0x02, 0x03];
    let meta = ovvc_rtc::video_e2ee::VideoFrameMeta {
        author: low,
        source: ovvc_rtc::video_e2ee::VideoSource::Camera,
        timestamp_ms: 1_000,
        width: 160,
        height: 120,
        keyframe: true,
    };
    low_manager
        .send_video_to(&meta, &access_unit, 90_000, &[high])
        .await
        .expect("send video");

    let (received_meta, payload) = wait_for_video(&mut high_rx).await.expect("frame");
    assert_eq!(received_meta, meta);
    assert_eq!(payload, access_unit);
}

#[tokio::test]
async fn a_peer_without_a_key_receives_no_media_and_the_sender_reports_once() {
    let low = author(1);
    let high = author(2);
    let call_id = CallId::for_channel(ChannelId([9; 16]));
    let (low_tx, mut low_rx) = mpsc::channel(64);
    let (high_tx, mut high_rx) = mpsc::channel(64);
    let mut low_manager = manager(low, call_id, test_config(), low_tx);
    let mut high_manager = manager(high, call_id, test_config(), high_tx);

    low_manager.ensure_peer(high).await.expect("low ensure");
    high_manager.ensure_peer(low).await.expect("high ensure");
    connect_managers(
        &mut low_manager,
        &mut high_manager,
        low,
        high,
        &mut low_rx,
        &mut high_rx,
    )
    .await;

    let packet = MediaPacket::new(MediaKind::Audio, call_id, low, 1, 1_000, b"no-key".to_vec())
        .expect("packet");
    low_manager.send_audio(&packet).await.expect("send");

    let mut errors = 0;
    let mut media = 0;
    for _ in 0..50 {
        while let Ok(event) = low_rx.try_recv() {
            if let RtcEvent::Error(message) = event
                && message.contains("media key")
            {
                errors += 1;
            }
        }
        while let Ok(event) = high_rx.try_recv() {
            if matches!(event, RtcEvent::Media { .. }) {
                media += 1;
            }
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    assert_eq!(errors, 1, "the missing key is reported once");
    assert_eq!(media, 0, "no media is written without a key");
}

#[tokio::test]
async fn rotation_drops_old_epoch_media_and_carries_new_epoch_media() {
    let low = author(1);
    let high = author(2);
    let call_id = CallId::for_channel(ChannelId([9; 16]));
    let (low_tx, mut low_rx) = mpsc::channel(64);
    let (high_tx, mut high_rx) = mpsc::channel(64);
    let mut low_manager = manager(low, call_id, test_config(), low_tx);
    let mut high_manager = manager(high, call_id, test_config(), high_tx);
    install_matching_keys(&low_manager.keyring(), &high_manager.keyring(), low, high);

    low_manager.ensure_peer(high).await.expect("low ensure");
    high_manager.ensure_peer(low).await.expect("high ensure");
    connect_managers(
        &mut low_manager,
        &mut high_manager,
        low,
        high,
        &mut low_rx,
        &mut high_rx,
    )
    .await;

    let old_frame = low_manager
        .keyring()
        .read()
        .expect("low keyring")
        .encrypt_for(high, b"old frame")
        .expect("encrypt old");
    low_manager
        .keyring()
        .write()
        .expect("low keyring")
        .adopt_hub(None, 2)
        .expect("rotate low");
    high_manager
        .keyring()
        .write()
        .expect("high keyring")
        .adopt_hub(None, 2)
        .expect("rotate high");
    install_matching_keys(&low_manager.keyring(), &high_manager.keyring(), low, high);

    high_manager
        .ingest_rtp_payload(low, 200, 2_000, &old_frame)
        .expect("old ingest");
    let mut old_media = 0;
    while let Ok(event) = high_rx.try_recv() {
        if matches!(event, RtcEvent::Media { .. }) {
            old_media += 1;
        }
    }
    assert_eq!(old_media, 0, "old-epoch media must be dropped");
    assert!(
        high_manager.stats().await.decrypt_errors > 0,
        "the old epoch must be counted"
    );

    let packet = MediaPacket::new(
        MediaKind::Audio,
        call_id,
        low,
        2,
        1_100,
        b"new frame".to_vec(),
    )
    .expect("packet");
    low_manager.send_audio(&packet).await.expect("send");
    assert_eq!(
        wait_for_media(&mut high_rx).await.as_deref(),
        Some(&b"new frame"[..])
    );
}

#[tokio::test]
async fn send_audio_to_only_targets_the_listed_peers() {
    let a_id = author(1);
    let b_id = author(2);
    let c_id = author(3);
    let call_id = CallId::for_channel(ChannelId([9; 16]));
    let (a_tx, mut a_rx) = mpsc::channel(64);
    let (b_tx, mut b_rx) = mpsc::channel(64);
    let (c_tx, mut c_rx) = mpsc::channel(64);
    let mut a = manager(a_id, call_id, test_config(), a_tx);
    let mut b = manager(b_id, call_id, test_config(), b_tx);
    let mut c = manager(c_id, call_id, test_config(), c_tx);
    install_matching_keys(&a.keyring(), &b.keyring(), a_id, b_id);
    install_matching_keys(&a.keyring(), &c.keyring(), a_id, c_id);

    a.ensure_peer(b_id).await.expect("a to b");
    a.ensure_peer(c_id).await.expect("a to c");
    b.ensure_peer(a_id).await.expect("b to a");
    c.ensure_peer(a_id).await.expect("c to a");

    for _ in 0..500 {
        route_from_a(&mut a_rx, &mut b, &mut c, a_id, b_id, c_id).await;
        route_to_a(&mut b_rx, &mut a, b_id).await;
        route_to_a(&mut c_rx, &mut a, c_id).await;

        let stats = a.stats().await;
        let b_connected = stats
            .peers
            .iter()
            .any(|peer| peer.author == b_id && peer.state == "connected");
        let c_connected = stats
            .peers
            .iter()
            .any(|peer| peer.author == c_id && peer.state == "connected");
        if b_connected && c_connected {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    let packet = MediaPacket::new(
        MediaKind::Audio,
        call_id,
        a_id,
        1,
        1_000,
        b"targeted".to_vec(),
    )
    .expect("packet");
    a.send_audio_to(&packet, &[b_id])
        .await
        .expect("targeted send");

    assert_eq!(
        wait_for_media(&mut b_rx).await.as_deref(),
        Some(&b"targeted"[..])
    );
    let mut c_media = 0;
    while let Ok(event) = c_rx.try_recv() {
        if matches!(event, RtcEvent::Media { .. }) {
            c_media += 1;
        }
    }
    assert_eq!(c_media, 0, "the unlisted peer must receive nothing");
}

/// A peer with an installed but unconfirmed key is not a failure.
///
/// The post-restart window has this state for a moment: the keyrings have
/// exchanged encapsulation keys but the confirmation tag is still in flight.
/// The send path must drop those frames silently, not report a media-key
/// error, and must resume once the confirmation verifies.
#[tokio::test]
async fn sending_to_an_unconfirmed_peer_is_a_silent_skip() {
    let a_id = author(1);
    let b_id = author(2);
    let call_id = CallId::for_channel(ChannelId([23; 16]));
    let (a_tx, mut a_rx) = mpsc::channel(64);
    let (b_tx, mut b_rx) = mpsc::channel(64);
    let mut a = manager(a_id, call_id, test_config(), a_tx);
    let mut b = manager(b_id, call_id, test_config(), b_tx);
    install_unconfirmed_keys(&a.keyring(), &b.keyring(), a_id, b_id);

    a.ensure_peer(b_id).await.expect("a to b");
    b.ensure_peer(a_id).await.expect("b to a");
    connect_managers(&mut a, &mut b, a_id, b_id, &mut a_rx, &mut b_rx).await;

    let packet = MediaPacket::new(
        MediaKind::Audio,
        call_id,
        a_id,
        1,
        1_000,
        b"before confirmation".to_vec(),
    )
    .expect("packet");
    a.send_audio_to(&packet, &[b_id])
        .await
        .expect("an unconfirmed peer is skipped, not failed");

    // No send-side error may be emitted, and nothing may reach the peer.
    while let Ok(event) = a_rx.try_recv() {
        if let RtcEvent::Error(message) = event {
            panic!("an unconfirmed key was reported as an error: {message}");
        }
    }
    assert!(
        wait_for_media(&mut b_rx).await.is_none(),
        "media must not be sent before the handshake confirms"
    );

    // Complete the confirmation; the next frame crosses.
    install_matching_keys(&a.keyring(), &b.keyring(), a_id, b_id);
    let next = MediaPacket::new(
        MediaKind::Audio,
        call_id,
        a_id,
        2,
        1_100,
        b"after confirmation".to_vec(),
    )
    .expect("packet");
    a.send_audio_to(&next, &[b_id])
        .await
        .expect("a confirmed send");
    assert_eq!(
        wait_for_media(&mut b_rx).await.as_deref(),
        Some(&b"after confirmation"[..])
    );
}

#[tokio::test]
async fn stats_reports_connected_peers_and_bytes() {
    let low = author(1);
    let high = author(2);
    let call_id = CallId::for_channel(ChannelId([10; 16]));
    let (low_tx, mut low_rx) = mpsc::channel(64);
    let (high_tx, mut high_rx) = mpsc::channel(64);
    let mut low_manager = manager(low, call_id, test_config(), low_tx);
    let mut high_manager = manager(high, call_id, test_config(), high_tx);
    install_matching_keys(&low_manager.keyring(), &high_manager.keyring(), low, high);

    low_manager.ensure_peer(high).await.expect("low ensure");
    high_manager.ensure_peer(low).await.expect("high ensure");
    connect_managers(
        &mut low_manager,
        &mut high_manager,
        low,
        high,
        &mut low_rx,
        &mut high_rx,
    )
    .await;

    let packet = MediaPacket::new(
        MediaKind::Audio,
        call_id,
        low,
        1,
        1_000,
        b"stats frame".to_vec(),
    )
    .expect("packet");
    low_manager.send_audio(&packet).await.expect("send");
    assert!(
        wait_for_media(&mut high_rx).await.is_some(),
        "the frame must arrive before stats are checked"
    );

    // The driver emits a stats snapshot once per second.
    tokio::time::sleep(Duration::from_millis(1_300)).await;

    let high_stats = high_manager.stats().await;
    let high_peer = high_stats
        .peers
        .iter()
        .find(|peer| peer.author == low)
        .expect("high peer stats");
    assert_eq!(high_peer.state, "connected");
    assert!(high_peer.bytes_received > 0, "{high_peer:?}");

    let low_stats = low_manager.stats().await;
    let low_peer = low_stats
        .peers
        .iter()
        .find(|peer| peer.author == high)
        .expect("low peer stats");
    assert!(low_peer.bytes_sent > 0, "{low_peer:?}");
}

#[tokio::test]
async fn relayed_is_false_for_host_candidates() {
    let low = author(1);
    let high = author(2);
    let call_id = CallId::for_channel(ChannelId([10; 16]));
    let (low_tx, mut low_rx) = mpsc::channel(64);
    let (high_tx, mut high_rx) = mpsc::channel(64);
    let mut low_manager = manager(low, call_id, test_config(), low_tx);
    let mut high_manager = manager(high, call_id, test_config(), high_tx);
    install_matching_keys(&low_manager.keyring(), &high_manager.keyring(), low, high);

    low_manager.ensure_peer(high).await.expect("low ensure");
    high_manager.ensure_peer(low).await.expect("high ensure");
    connect_managers(
        &mut low_manager,
        &mut high_manager,
        low,
        high,
        &mut low_rx,
        &mut high_rx,
    )
    .await;

    let stats = low_manager.stats().await;
    assert!(stats.peers.iter().all(|peer| !peer.relayed));
}

#[tokio::test]
async fn stats_after_close_is_empty() {
    let low = author(1);
    let high = author(2);
    let call_id = CallId::for_channel(ChannelId([10; 16]));
    let (tx, _rx) = mpsc::channel(64);
    let mut manager = manager(low, call_id, test_config(), tx);

    manager.ensure_peer(high).await.expect("peer");
    manager.close().await;

    assert!(manager.stats().await.peers.is_empty());
}

#[tokio::test]
async fn a_candidate_before_the_description_is_buffered_and_applied() {
    let low = author(1);
    let high = author(2);
    let call_id = CallId::for_channel(ChannelId([7; 16]));
    let (low_tx, mut low_rx) = mpsc::channel(64);
    let (high_tx, mut high_rx) = mpsc::channel(64);
    let mut low_manager = manager(low, call_id, test_config(), low_tx);
    let mut high_manager = manager(high, call_id, test_config(), high_tx);

    low_manager.ensure_peer(high).await.expect("low ensure");

    let mut saw_candidate = false;
    let mut offer = None;
    for _ in 0..40 {
        match tokio::time::timeout(Duration::from_millis(50), low_rx.recv()).await {
            Ok(Some(RtcEvent::Signal {
                signal: signal @ RtcSignal::Candidate { .. },
                ..
            })) => {
                // The high manager has no peer yet, so this must be buffered.
                high_manager
                    .on_signal(low, signal)
                    .await
                    .expect("candidate buffers");
                saw_candidate = true;
            }
            Ok(Some(RtcEvent::Signal {
                signal: signal @ RtcSignal::Offer { .. },
                ..
            })) => {
                offer = Some(signal);
                break;
            }
            Ok(Some(RtcEvent::Error(message))) => panic!("low manager error: {message}"),
            Ok(Some(_)) | Ok(None) | Err(_) => continue,
        }
    }

    assert!(saw_candidate, "expected a candidate before the offer");
    let offer = offer.expect("expected an offer");

    high_manager.ensure_peer(low).await.expect("high ensure");
    high_manager
        .on_signal(low, offer)
        .await
        .expect("offer applies");

    for _ in 0..500 {
        route_signals(&mut low_manager, high, &mut high_rx).await;
        route_signals(&mut high_manager, low, &mut low_rx).await;

        let low_connected = low_manager
            .stats()
            .await
            .peers
            .iter()
            .any(|peer| peer.state == "connected");
        let high_connected = high_manager
            .stats()
            .await
            .peers
            .iter()
            .any(|peer| peer.state == "connected");
        if low_connected && high_connected {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    panic!("the buffered candidate did not lead to a connection");
}

#[tokio::test]
async fn the_lower_author_offers_and_the_higher_waits() {
    let low = author(1);
    let high = author(2);
    let call_id = CallId::for_channel(ChannelId([7; 16]));
    let (low_tx, mut low_rx) = mpsc::channel(64);
    let (high_tx, mut high_rx) = mpsc::channel(64);
    let mut low_manager = manager(low, call_id, test_config(), low_tx);
    let mut high_manager = manager(high, call_id, test_config(), high_tx);

    low_manager.ensure_peer(high).await.expect("low ensure");
    high_manager.ensure_peer(low).await.expect("high ensure");

    let mut offer = None;
    for _ in 0..40 {
        match tokio::time::timeout(Duration::from_millis(50), low_rx.recv()).await {
            Ok(Some(RtcEvent::Signal {
                to,
                signal: RtcSignal::Offer { sdp },
            })) => {
                assert_eq!(to, high);
                assert!(sdp.contains("m=audio"));
                offer = Some(sdp);
                break;
            }
            Ok(Some(RtcEvent::Error(message))) => panic!("low manager error: {message}"),
            Ok(Some(_)) => continue,
            Ok(None) => break,
            Err(_) => continue,
        }
    }
    assert!(offer.is_some(), "the lower author must emit an offer");

    for _ in 0..4 {
        match tokio::time::timeout(Duration::from_millis(50), high_rx.recv()).await {
            Ok(Some(RtcEvent::Signal {
                signal: RtcSignal::Offer { .. },
                ..
            })) => panic!("the higher author must not offer"),
            Ok(Some(RtcEvent::Error(message))) => panic!("high manager error: {message}"),
            Ok(Some(_)) => continue,
            Ok(None) | Err(_) => break,
        }
    }
}

#[tokio::test]
async fn a_duplicate_answer_does_not_fail_a_connected_peer() {
    let low = author(1);
    let high = author(2);
    let call_id = CallId::for_channel(ChannelId([13; 16]));
    let (low_tx, mut low_rx) = mpsc::channel(64);
    let (high_tx, mut high_rx) = mpsc::channel(64);
    let mut low_manager = manager(low, call_id, test_config(), low_tx);
    let mut high_manager = manager(high, call_id, test_config(), high_tx);
    install_matching_keys(&low_manager.keyring(), &high_manager.keyring(), low, high);

    low_manager.ensure_peer(high).await.expect("low ensure");
    high_manager.ensure_peer(low).await.expect("high ensure");

    let mut answer = None;
    let mut connected = false;
    for _ in 0..500 {
        while let Ok(event) = low_rx.try_recv() {
            if let RtcEvent::Signal { signal, .. } = event {
                high_manager
                    .on_signal(low, signal)
                    .await
                    .expect("low signal");
            }
        }
        while let Ok(event) = high_rx.try_recv() {
            if let RtcEvent::Signal { signal, .. } = event {
                if matches!(&signal, RtcSignal::Answer { .. }) {
                    answer = Some(signal.clone());
                }
                low_manager
                    .on_signal(high, signal)
                    .await
                    .expect("high signal");
            }
        }

        let low_connected = low_manager
            .stats()
            .await
            .peers
            .iter()
            .any(|peer| peer.author == high && peer.state == "connected");
        let high_connected = high_manager
            .stats()
            .await
            .peers
            .iter()
            .any(|peer| peer.author == low && peer.state == "connected");
        if low_connected && high_connected {
            connected = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(connected, "managers did not connect");

    let answer = answer.expect("an answer was observed");
    low_manager
        .on_signal(high, answer)
        .await
        .expect("a duplicate answer must be ignored");
    let stats = low_manager.stats().await;
    assert!(
        stats
            .peers
            .iter()
            .any(|peer| peer.author == high && peer.state == "connected"),
        "a duplicate answer must not drop the peer: {stats:?}"
    );
}

#[tokio::test]
async fn an_answerer_rebuilds_on_a_stalled_reoffer() {
    let low = author(1);
    let high = author(2);
    let call_id = CallId::for_channel(ChannelId([13; 16]));
    let mut config = test_config();
    config.negotiation_timeout_ms = 100;
    let (low_tx, mut low_rx) = mpsc::channel(64);
    let (high_tx, mut high_rx) = mpsc::channel(64);
    let mut low_manager = manager(low, call_id, config.clone(), low_tx);
    let mut high_manager = manager(high, call_id, config, high_tx);

    low_manager.ensure_peer(high).await.expect("low ensure");
    let first_offer = wait_for_offer(&mut low_rx).await.expect("first offer");
    high_manager.ensure_peer(low).await.expect("high ensure");
    high_manager
        .on_signal(low, RtcSignal::Offer { sdp: first_offer })
        .await
        .expect("first offer applies");
    assert!(
        wait_for_answer(&mut high_rx).await.is_some(),
        "the first offer must be answered"
    );

    tokio::time::sleep(Duration::from_millis(150)).await;
    low_manager.ensure_peer(high).await.expect("low re-ensure");
    let second_offer = wait_for_offer(&mut low_rx).await.expect("second offer");
    high_manager
        .on_signal(low, RtcSignal::Offer { sdp: second_offer })
        .await
        .expect("stalled re-offer applies");
    assert!(
        wait_for_answer(&mut high_rx).await.is_some(),
        "the rebuilt answerer must answer the re-offer"
    );
}

/// The hybrid handshake gates every transport: once encapsulation keys are
/// exchanged but the confirmation has not verified, neither side can seal or
/// open a frame. Completing the confirmation is what lets a sealed packet
/// cross the two-peer path.
#[tokio::test]
async fn media_crosses_the_two_peer_path_only_after_the_key_is_confirmed() {
    let a_id = author(1);
    let b_id = author(2);
    let call_id = CallId::for_channel(ChannelId([21; 16]));
    let a_keys = Arc::new(RwLock::new(MediaKeyring::generate(a_id, call_id)));
    let b_keys = Arc::new(RwLock::new(MediaKeyring::generate(b_id, call_id)));

    // Exchange encapsulation keys only.
    let (a_key, b_key, epoch) = {
        let a = a_keys.read().expect("a keyring");
        let b = b_keys.read().expect("b keyring");
        (
            a.encapsulation_key().to_vec(),
            b.encapsulation_key().to_vec(),
            a.epoch(),
        )
    };
    a_keys
        .write()
        .expect("a keyring")
        .install_peer_key(b_id, epoch, &b_key)
        .expect("install b in a");
    b_keys
        .write()
        .expect("b keyring")
        .install_peer_key(a_id, epoch, &a_key)
        .expect("install a in b");

    // No confirmation yet: sealing and opening are both refused.
    assert!(matches!(
        a_keys
            .read()
            .expect("a keyring")
            .encrypt_for(b_id, b"early"),
        Err(CryptoError::Unconfirmed)
    ));
    assert!(matches!(
        b_keys
            .read()
            .expect("b keyring")
            .decrypt_from(a_id, &[0u8; 40]),
        Err(CryptoError::Unconfirmed)
    ));

    // Complete the handshake: ciphertext, confirmation tags, then verify.
    let ciphertext = {
        let mut a = a_keys.write().expect("a keyring");
        a.encapsulate_for(b_id, epoch).expect("a encapsulates")
    };
    let (b_tag, a_tag) = {
        let mut b = b_keys.write().expect("b keyring");
        let b_tag = b
            .install_ciphertext(a_id, epoch, &ciphertext)
            .expect("b decapsulates");
        let a_tag = a_keys
            .read()
            .expect("a keyring")
            .confirmation_tag(b_id, epoch)
            .expect("a tag");
        (b_tag, a_tag)
    };
    b_keys
        .write()
        .expect("b keyring")
        .verify_confirmation(a_id, epoch, a_tag)
        .expect("b confirms");
    a_keys
        .write()
        .expect("a keyring")
        .verify_confirmation(b_id, epoch, b_tag)
        .expect("a confirms");

    // A sealed packet now crosses the path and decrypts on the far side.
    let sealed = a_keys
        .read()
        .expect("a keyring")
        .encrypt_for(b_id, b"after confirm")
        .expect("encrypt");
    let (tx, mut rx) = mpsc::channel(64);
    let mut receiver =
        RtcManager::new(b_id, call_id, test_config(), Arc::clone(&b_keys), tx).expect("manager");
    receiver.ensure_peer(a_id).await.expect("peer");
    receiver
        .ingest_rtp_payload(a_id, 7, 1_000, &sealed)
        .expect("ingest");

    let mut media = None;
    while let Ok(event) = rx.try_recv() {
        if let RtcEvent::Media { from, packet } = event {
            assert_eq!(from, a_id);
            media = Some(packet);
            break;
        }
    }
    assert_eq!(media.expect("media event").payload, b"after confirm");
}

/// How long the real str0m peer path adds to a 15 fps video stream.
///
/// This is the transport half of the screen-share latency: seal, write, send,
/// receive and open, with no encoder and no artificial congestion. If the peer
/// transport were adding seconds, this would show it. Ignored because it runs
/// in real time:
///
/// ```text
/// cargo test -p ovvc-rtc --test loopback rtc_video_round_trip_latency -- --ignored --nocapture
/// ```
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "measurement harness; paces frames in real time"]
async fn rtc_video_round_trip_latency() {
    let low = author(1);
    let high = author(2);
    let call_id = CallId::for_channel(ChannelId([31; 16]));
    let (low_tx, mut low_rx) = mpsc::channel(1024);
    let (high_tx, mut high_rx) = mpsc::channel(1024);
    let mut low_manager = manager(low, call_id, test_config(), low_tx);
    let mut high_manager = manager(high, call_id, test_config(), high_tx);
    install_matching_keys(&low_manager.keyring(), &high_manager.keyring(), low, high);

    low_manager.ensure_peer(high).await.expect("low ensure");
    high_manager.ensure_peer(low).await.expect("high ensure");
    connect_managers(
        &mut low_manager,
        &mut high_manager,
        low,
        high,
        &mut low_rx,
        &mut high_rx,
    )
    .await;

    // Record each frame's send instant, then let a receiver task stamp it the
    // moment it arrives, so the interval between sends is not counted.
    let sent: Arc<std::sync::Mutex<std::collections::HashMap<u64, std::time::Instant>>> =
        Arc::new(std::sync::Mutex::new(std::collections::HashMap::new()));
    let latencies: Arc<std::sync::Mutex<Vec<Duration>>> =
        Arc::new(std::sync::Mutex::new(Vec::new()));
    let recv_sent = Arc::clone(&sent);
    let recv_latencies = Arc::clone(&latencies);
    let receiver = tokio::spawn(async move {
        while let Some(event) = high_rx.recv().await {
            if let RtcEvent::Video { meta, .. } = event {
                let started = recv_sent
                    .lock()
                    .expect("sent map")
                    .remove(&meta.timestamp_ms);
                if let Some(started) = started {
                    recv_latencies
                        .lock()
                        .expect("latencies")
                        .push(started.elapsed());
                }
            }
        }
    });

    // A 50 KiB access unit is a typical 1080p VP9 inter-frame at crf 35.
    let payload = vec![0x41u8; 50 * 1024];
    let interval = Duration::from_millis(66);
    for i in 0..45u64 {
        let meta = ovvc_rtc::video_e2ee::VideoFrameMeta {
            author: low,
            source: ovvc_rtc::video_e2ee::VideoSource::Screen,
            timestamp_ms: i * 66,
            width: 1920,
            height: 1080,
            keyframe: i == 0,
        };
        sent.lock()
            .expect("sent map")
            .insert(meta.timestamp_ms, std::time::Instant::now());
        low_manager
            .send_video_to(&meta, &payload, i * 6_000, &[high])
            .await
            .expect("send video");
        tokio::time::sleep(interval).await;
    }
    // Let the last frames arrive.
    let deadline = std::time::Instant::now() + Duration::from_millis(2_000);
    while !sent.lock().expect("sent map").is_empty() && std::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
    receiver.abort();

    let mut latencies = std::mem::take(&mut *latencies.lock().expect("latencies"));
    assert!(
        !latencies.is_empty(),
        "the peer path delivered no video frames"
    );
    latencies.sort();
    let at = |q: f64| {
        let index = ((latencies.len() - 1) as f64 * q).round() as usize;
        latencies[index].as_secs_f64() * 1_000.0
    };
    println!(
        "rtc video round trip over loopback: n={} p50={:.1}ms p95={:.1}ms max={:.1}ms",
        latencies.len(),
        at(0.50),
        at(0.95),
        latencies[latencies.len() - 1].as_secs_f64() * 1_000.0
    );
}
