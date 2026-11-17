//! In-process str0m transport tests.
//!
//! The test harness plays the daemon's signalling router: every
//! [`RtcEvent::Signal`] emitted by one manager is handed to the other.

use std::sync::{Arc, RwLock};
use std::time::Duration;

use ovvc_core::{AuthorId, CallId, ChannelId};
use ovvc_crypto::MediaKeyring;
use ovvc_rtc::{RtcConfig, RtcEvent, RtcManager, RtcSignal};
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
