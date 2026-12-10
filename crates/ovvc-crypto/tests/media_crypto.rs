//! End-to-end behaviour of the hybrid pairwise media key schedule and cipher.

use ovvc_core::{AuthorId, CallId};
use ovvc_crypto::{
    CIPHERTEXT_BYTES, CryptoError, HEADER_BYTES, MAX_CIPHERTEXT_BYTES, MAX_PLAINTEXT_BYTES,
    MediaCipher, MediaKeypair, MediaKeyring, PairwiseKeys, ReplayWindow, TAG_BYTES,
    WIRE_OVERHEAD_BYTES, derive_pairwise, encapsulate_to,
};

fn author(seed: u8) -> AuthorId {
    AuthorId([seed; 32])
}

fn call(seed: u8) -> CallId {
    CallId([seed; 16])
}

struct Material {
    a: MediaKeypair,
    b: MediaKeypair,
    ciphertext: Vec<u8>,
    shared_a: [u8; 32],
    shared_b: [u8; 32],
}

fn material() -> Material {
    let a = MediaKeypair::generate();
    let b = MediaKeypair::generate();
    let (ciphertext, shared_a) = encapsulate_to(b.encapsulation_key()).expect("encapsulate");
    let shared_b = b.decapsulate(&ciphertext).expect("decapsulate");
    Material {
        a,
        b,
        ciphertext,
        shared_a,
        shared_b,
    }
}

fn derive_a(m: &Material, call_seed: u8, epoch: u32) -> (PairwiseKeys, [u8; 32]) {
    derive_pairwise(
        author(1),
        author(2),
        m.a.encapsulation_key(),
        m.b.encapsulation_key(),
        &m.shared_a,
        &m.ciphertext,
        call(call_seed),
        epoch,
    )
    .expect("a keys")
}

fn derive_b(m: &Material, call_seed: u8, epoch: u32) -> (PairwiseKeys, [u8; 32]) {
    derive_pairwise(
        author(2),
        author(1),
        m.b.encapsulation_key(),
        m.a.encapsulation_key(),
        &m.shared_b,
        &m.ciphertext,
        call(call_seed),
        epoch,
    )
    .expect("b keys")
}

/// Two ciphers that share a call id, epoch and hybrid secret.
fn matching_ciphers(call_seed: u8, epoch: u32) -> (MediaCipher, MediaCipher) {
    let m = material();
    let (a_keys, a_transcript) = derive_a(&m, call_seed, epoch);
    let (b_keys, b_transcript) = derive_b(&m, call_seed, epoch);
    assert_eq!(a_transcript, b_transcript);
    (
        MediaCipher::new(a_keys, epoch),
        MediaCipher::new(b_keys, epoch),
    )
}

fn establish_at(a: &mut MediaKeyring, b: &mut MediaKeyring, epoch: u32) {
    let a_key = a.encapsulation_key().to_vec();
    let b_key = b.encapsulation_key().to_vec();
    a.install_peer_key(author(2), epoch, &b_key)
        .expect("a peer key");
    b.install_peer_key(author(1), epoch, &a_key)
        .expect("b peer key");
    let ciphertext = a.encapsulate_for(author(2), epoch).expect("encapsulate");
    let b_tag = b
        .install_ciphertext(author(1), epoch, &ciphertext)
        .expect("decapsulate");
    let a_tag = a.confirmation_tag(author(2), epoch).expect("a tag");
    b.verify_confirmation(author(1), epoch, a_tag)
        .expect("b verifies");
    a.verify_confirmation(author(2), epoch, b_tag)
        .expect("a verifies");
}

fn established_pair() -> (MediaKeyring, MediaKeyring) {
    let mut a = MediaKeyring::generate(author(1), call(1));
    let mut b = MediaKeyring::generate(author(2), call(1));
    establish_at(&mut a, &mut b, 1);
    (a, b)
}

#[test]
fn pairwise_directions_match_and_are_distinct() {
    let (a_cipher, b_cipher) = matching_ciphers(7, 1);

    let to_b = a_cipher.encrypt(b"hello from a").unwrap();
    assert_eq!(b_cipher.decrypt(&to_b).unwrap(), b"hello from a");

    let to_a = b_cipher.encrypt(b"hello from b").unwrap();
    assert_eq!(a_cipher.decrypt(&to_a).unwrap(), b"hello from b");

    // A's receive key is not its send key, so it cannot open its own frame.
    let own = a_cipher.encrypt(b"self").unwrap();
    assert!(matches!(a_cipher.decrypt(&own), Err(CryptoError::Decrypt)));
}

#[test]
fn different_call_epoch_or_author_pair_gives_a_different_key() {
    let m = material();
    let plaintext = b"binding";

    let sender_keys = derive_a(&m, 8, 1).0;
    let sender = MediaCipher::new(sender_keys, 1);

    // Different call id.
    let receiver = MediaCipher::new(derive_b(&m, 9, 1).0, 1);
    let frame = sender.encrypt(plaintext).unwrap();
    assert!(matches!(
        receiver.decrypt(&frame),
        Err(CryptoError::Decrypt)
    ));

    // Different epoch in the KDF, with the cipher still claiming epoch one so
    // only the key differs.
    let receiver = MediaCipher::new(derive_b(&m, 8, 2).0, 1);
    let frame = sender.encrypt(plaintext).unwrap();
    assert!(matches!(
        receiver.decrypt(&frame),
        Err(CryptoError::Decrypt)
    ));

    // Different author pair.
    let (receiver_keys, _) = derive_pairwise(
        author(3),
        author(1),
        m.b.encapsulation_key(),
        m.a.encapsulation_key(),
        &m.shared_b,
        &m.ciphertext,
        call(8),
        1,
    )
    .expect("receiver keys");
    let receiver = MediaCipher::new(receiver_keys, 1);
    let frame = sender.encrypt(plaintext).unwrap();
    assert!(matches!(
        receiver.decrypt(&frame),
        Err(CryptoError::Decrypt)
    ));
}

#[test]
fn author_order_controls_direction_assignment() {
    let m = material();
    let sender_keys = derive_a(&m, 15, 1).0;
    let sender = MediaCipher::new(sender_keys, 1);
    // B passes the pair in A's author order, so send and receive are assigned
    // to the wrong directions on B.
    let (receiver_keys, _) = derive_pairwise(
        author(1),
        author(2),
        m.b.encapsulation_key(),
        m.a.encapsulation_key(),
        &m.shared_b,
        &m.ciphertext,
        call(15),
        1,
    )
    .expect("wrong order");
    let receiver = MediaCipher::new(receiver_keys, 1);

    let frame = sender.encrypt(b"order").unwrap();
    assert!(matches!(
        receiver.decrypt(&frame),
        Err(CryptoError::Decrypt)
    ));
}

#[test]
fn wire_header_is_twelve_bytes_and_ciphertext_differs() {
    let (sender, receiver) = matching_ciphers(9, 1);
    let plaintext = b"header check";
    let frame = sender.encrypt(plaintext).unwrap();

    assert_eq!(&frame[..4], &1u32.to_be_bytes());
    assert_eq!(&frame[4..HEADER_BYTES], &1u64.to_be_bytes());
    assert_eq!(frame.len(), HEADER_BYTES + plaintext.len() + TAG_BYTES);
    let body = &frame[HEADER_BYTES..frame.len() - TAG_BYTES];
    assert_ne!(body, plaintext.as_slice());

    let second = sender.encrypt(plaintext).unwrap();
    assert_eq!(&second[4..HEADER_BYTES], &2u64.to_be_bytes());
    assert_ne!(body, &second[HEADER_BYTES..second.len() - TAG_BYTES]);

    assert_eq!(receiver.decrypt(&frame).unwrap(), plaintext);
    assert_eq!(receiver.decrypt(&second).unwrap(), plaintext);
}

#[test]
fn malformed_and_wrong_key_frames_are_rejected() {
    let (sender, receiver) = matching_ciphers(10, 1);

    // Tampered tag.
    let mut frame = sender.encrypt(b"tamper").unwrap();
    let last = frame.len() - 1;
    frame[last] ^= 1;
    assert!(matches!(
        receiver.decrypt(&frame),
        Err(CryptoError::Decrypt)
    ));

    // Truncated below the minimum, then by a single byte.
    let frame = sender.encrypt(b"truncate").unwrap();
    assert!(matches!(
        receiver.decrypt(&frame[..HEADER_BYTES + TAG_BYTES - 1]),
        Err(CryptoError::Decrypt)
    ));
    assert!(matches!(
        receiver.decrypt(&frame[..frame.len() - 1]),
        Err(CryptoError::Decrypt)
    ));

    // Wrong epoch.
    let (other_keys, _) = derive_a(&material(), 10, 2);
    let other_epoch = MediaCipher::new(other_keys, 2);
    let frame = sender.encrypt(b"epoch").unwrap();
    assert!(matches!(
        other_epoch.decrypt(&frame),
        Err(CryptoError::WrongEpoch)
    ));

    // Wrong key at the same epoch.
    let m = material();
    let (wrong_keys, _) = derive_pairwise(
        author(1),
        author(2),
        m.a.encapsulation_key(),
        m.b.encapsulation_key(),
        &[0x55; 32],
        &m.ciphertext,
        call(10),
        1,
    )
    .expect("wrong keys");
    let wrong = MediaCipher::new(wrong_keys, 1);
    let frame = sender.encrypt(b"wrong key").unwrap();
    assert!(matches!(wrong.decrypt(&frame), Err(CryptoError::Decrypt)));
}

#[test]
fn replay_and_out_of_order_counters() {
    let (sender, receiver) = matching_ciphers(4, 1);
    let first = sender.encrypt(b"one").unwrap();
    let second = sender.encrypt(b"two").unwrap();
    let third = sender.encrypt(b"three").unwrap();

    assert_eq!(receiver.decrypt(&third).unwrap(), b"three");
    assert_eq!(receiver.decrypt(&first).unwrap(), b"one");
    assert_eq!(receiver.decrypt(&second).unwrap(), b"two");
    assert!(matches!(
        receiver.decrypt(&second),
        Err(CryptoError::Replay)
    ));
    assert!(matches!(receiver.decrypt(&first), Err(CryptoError::Replay)));

    let (sender, receiver) = matching_ciphers(5, 1);
    let frames: Vec<Vec<u8>> = (0..70u8)
        .map(|value| sender.encrypt(&[value]).unwrap())
        .collect();
    for (index, frame) in frames.iter().enumerate() {
        if index == 4 {
            continue;
        }
        assert!(receiver.decrypt(frame).is_ok(), "frame {}", index + 1);
    }
    assert!(matches!(
        receiver.decrypt(&frames[4]),
        Err(CryptoError::Replay)
    ));
}

#[test]
fn counter_zero_is_rejected() {
    let (sender, receiver) = matching_ciphers(6, 1);
    let mut frame = sender.encrypt(b"zero").unwrap();
    frame[4..HEADER_BYTES].copy_from_slice(&0u64.to_be_bytes());
    assert!(matches!(
        receiver.decrypt(&frame),
        Err(CryptoError::Decrypt)
    ));
}

#[test]
fn replay_window_width_and_reset() {
    let mut window = ReplayWindow::new();
    assert!(!window.accept(0));
    assert!(window.accept(1));
    assert!(window.accept(3));
    assert!(window.accept(2));
    assert!(!window.accept(2));
    assert!(!window.accept(1));

    let mut window = ReplayWindow::new();
    assert!(window.accept(100));
    assert!(window.accept(37));
    assert!(!window.accept(36));
    assert!(!window.accept(37));
    assert!(window.accept(101));

    window.reset();
    assert!(window.accept(1));
    assert!(!window.accept(1));
}

#[test]
fn plaintext_bound_and_overhead_are_exposed() {
    let (sender, receiver) = matching_ciphers(11, 1);
    let max = vec![0xA5u8; MAX_PLAINTEXT_BYTES];
    let frame = sender.encrypt(&max).unwrap();
    assert_eq!(frame.len(), MAX_CIPHERTEXT_BYTES);
    assert_eq!(frame.len(), MAX_PLAINTEXT_BYTES + WIRE_OVERHEAD_BYTES);
    assert_eq!(receiver.decrypt(&frame).unwrap(), max);

    let too_big = vec![0u8; MAX_PLAINTEXT_BYTES + 1];
    assert!(matches!(
        sender.encrypt(&too_big),
        Err(CryptoError::PlaintextTooLarge)
    ));

    let mut oversized = frame.clone();
    oversized.push(0);
    assert!(matches!(
        receiver.decrypt(&oversized),
        Err(CryptoError::PlaintextTooLarge)
    ));
}

#[test]
fn install_requires_the_local_epoch() {
    let a = author(1);
    let b = author(2);
    let mut keyring = MediaKeyring::generate(a, call(12));
    let peer = MediaKeypair::generate();

    assert_eq!(keyring.epoch(), 1);
    assert!(matches!(
        keyring.install_peer_key(b, 2, peer.encapsulation_key()),
        Err(CryptoError::WrongEpoch)
    ));
    assert!(matches!(
        keyring.install_peer_key(b, 0, peer.encapsulation_key()),
        Err(CryptoError::WrongEpoch)
    ));

    keyring
        .install_peer_key(b, 1, peer.encapsulation_key())
        .unwrap();
    assert!(keyring.has_peer(b));
    assert_eq!(keyring.peer_epoch(b), Some(1));

    // An author is not its own peer.
    let local_key = keyring.encapsulation_key().to_vec();
    assert!(matches!(
        keyring.install_peer_key(a, 1, &local_key),
        Err(CryptoError::InvalidKey)
    ));
    // A wrong-size key is refused.
    assert!(matches!(
        keyring.install_peer_key(b, 1, &[0u8; 16]),
        Err(CryptoError::InvalidKey)
    ));
}

#[test]
fn keyring_round_trip_rotate_and_clear() {
    let a = author(1);
    let b = author(2);
    let (mut alice, mut bob) = established_pair();

    let frame = alice.encrypt_for(b, b"hello bob").unwrap();
    assert_eq!(bob.decrypt_from(a, &frame).unwrap(), b"hello bob");
    let reply = bob.encrypt_for(a, b"hello alice").unwrap();
    assert_eq!(alice.decrypt_from(b, &reply).unwrap(), b"hello alice");

    let unknown = author(9);
    assert!(matches!(
        alice.encrypt_for(unknown, b"x"),
        Err(CryptoError::NoPeerKey)
    ));
    assert!(matches!(
        alice.decrypt_from(unknown, b"x"),
        Err(CryptoError::NoPeerKey)
    ));

    let old_frame = alice.encrypt_for(b, b"before rotate").unwrap();
    let old_peer_key = bob.encapsulation_key().to_vec();

    assert_eq!(alice.adopt_hub(None, 2).unwrap(), 2);
    assert_eq!(alice.epoch(), 2);
    assert!(!alice.has_peer(b));
    assert_eq!(alice.peer_epoch(b), None);
    assert!(matches!(
        alice.install_peer_key(b, 1, &old_peer_key),
        Err(CryptoError::WrongEpoch)
    ));

    assert_eq!(bob.adopt_hub(None, 2).unwrap(), 2);
    establish_at(&mut alice, &mut bob, 2);
    let new_frame = alice.encrypt_for(b, b"after rotate").unwrap();
    assert_eq!(bob.decrypt_from(a, &new_frame).unwrap(), b"after rotate");

    // The old epoch frame cannot be opened by the new cipher.
    assert!(matches!(
        bob.decrypt_from(a, &old_frame),
        Err(CryptoError::WrongEpoch)
    ));

    alice.clear();
    assert_eq!(alice.epoch(), 1);
    assert!(!alice.has_peer(b));
    assert_eq!(alice.peer_epoch(b), None);
}

#[test]
fn reinstalling_the_same_peer_key_preserves_the_counter() {
    let (mut alice, bob) = established_pair();
    let bob_key = bob.encapsulation_key().to_vec();

    let first = alice.encrypt_for(author(2), b"first").unwrap();
    assert_eq!(&first[4..HEADER_BYTES], &1u64.to_be_bytes());

    // A repeated authenticated frame for the same key must not rebuild the
    // cipher: doing so would reset the send counter and reuse nonce
    // epoch||1 under the same key.
    alice
        .install_peer_key(author(2), 1, &bob_key)
        .expect("the same key is a no-op");
    let second = alice.encrypt_for(author(2), b"second").unwrap();
    assert_eq!(&second[4..HEADER_BYTES], &2u64.to_be_bytes());

    assert_eq!(bob.decrypt_from(author(1), &first).unwrap(), b"first");
    assert_eq!(bob.decrypt_from(author(1), &second).unwrap(), b"second");
}

#[test]
fn a_different_peer_key_at_the_same_epoch_is_refused() {
    let (mut alice, bob) = established_pair();
    let replacement = MediaKeypair::generate();

    assert!(matches!(
        alice.install_peer_key(author(2), 1, replacement.encapsulation_key()),
        Err(CryptoError::KeyConflict)
    ));

    // The installed and confirmed key still encrypts.
    let frame = alice.encrypt_for(author(2), b"old key").unwrap();
    assert_eq!(bob.decrypt_from(author(1), &frame).unwrap(), b"old key");
}

#[test]
fn a_fresh_keyring_can_align_with_a_long_lived_call_epoch() {
    let a = author(1);
    let b = author(2);
    let call_id = call(17);
    let mut joiner = MediaKeyring::generate(b, call_id);
    let mut existing = MediaKeyring::generate(a, call_id);

    existing.adopt_hub(None, 101).unwrap();
    joiner.adopt_hub(None, 2).unwrap();
    assert_eq!(joiner.epoch(), 2);
    assert_eq!(existing.epoch(), 101);

    joiner.adopt_hub(None, existing.epoch()).unwrap();
    assert_eq!(joiner.epoch(), existing.epoch());
    assert_eq!(
        joiner.adopt_hub(None, existing.epoch()).unwrap(),
        existing.epoch()
    );
    assert!(matches!(
        joiner.adopt_hub(None, 100),
        Err(CryptoError::WrongEpoch)
    ));

    let existing_key = existing.encapsulation_key().to_vec();
    let joiner_key = joiner.encapsulation_key().to_vec();
    joiner
        .install_peer_key(a, existing.epoch(), &existing_key)
        .unwrap();
    existing
        .install_peer_key(b, joiner.epoch(), &joiner_key)
        .unwrap();
    let ciphertext = existing.encapsulate_for(b, existing.epoch()).unwrap();
    let joiner_tag = joiner
        .install_ciphertext(a, existing.epoch(), &ciphertext)
        .unwrap();
    let existing_tag = existing.confirmation_tag(b, existing.epoch()).unwrap();
    joiner
        .verify_confirmation(a, existing.epoch(), existing_tag)
        .unwrap();
    existing
        .verify_confirmation(b, joiner.epoch(), joiner_tag)
        .unwrap();

    let frame = existing.encrypt_for(b, b"aligned").unwrap();
    assert_eq!(joiner.decrypt_from(a, &frame).unwrap(), b"aligned");
}

#[test]
fn remove_peer_forgets_the_handshake() {
    let (mut keyring, _) = established_pair();
    assert!(keyring.has_peer(author(2)));

    keyring.remove_peer(author(2));
    assert!(!keyring.has_peer(author(2)));
    assert_eq!(keyring.peer_epoch(author(2)), None);
    assert!(matches!(
        keyring.encrypt_for(author(2), b"x"),
        Err(CryptoError::NoPeerKey)
    ));
}

#[test]
fn the_encapsulation_and_ciphertext_sizes_are_exposed() {
    let m = material();
    assert_eq!(m.a.encapsulation_key().len(), 1216);
    assert_eq!(m.ciphertext.len(), CIPHERTEXT_BYTES);
    assert_eq!(CIPHERTEXT_BYTES, 1120);
}
