//! Invite versions: the release-aligned string shape plus the legacy u8 codes.
//!
//! The legacy bodies here are the pre-change wire structs, reproduced from the
//! shipped definitions (v1 without `founder`, v2 with it, v3 adding the
//! admission fields) and signed under their original domains. They are the
//! compatibility contract: a code minted by an older binary has to keep
//! decoding and verifying exactly as it did.

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use serde::Serialize;

use ovvc_core::error::CoreError;
use ovvc_core::model::AdmissionProof;
use ovvc_core::{AuthorId, GuildId, INVITE_VERSION, Identity, Invite, now_unix};

const V1_DOMAIN: &[u8] = b"ovvc/invite/v1\0";
const V2_DOMAIN: &[u8] = b"ovvc/invite/v2\0";
const V3_DOMAIN: &[u8] = b"ovvc/invite/v3\0";
const RELEASE_DOMAIN: &[u8] = b"ovvc/invite/release\0";

#[derive(Serialize)]
struct Signed<T> {
    body: T,
    signature: Vec<u8>,
}

#[derive(Serialize)]
struct LegacyBodyV1 {
    version: u8,
    guild_id: GuildId,
    guild_name: String,
    host: AuthorId,
    addresses: Vec<String>,
    created_at: u64,
    expires_at: Option<u64>,
}

#[derive(Serialize)]
struct LegacyBodyV2 {
    version: u8,
    guild_id: GuildId,
    guild_name: String,
    host: AuthorId,
    addresses: Vec<String>,
    created_at: u64,
    expires_at: Option<u64>,
    founder: AuthorId,
}

#[derive(Serialize)]
struct LegacyBodyV3 {
    version: u8,
    guild_id: GuildId,
    guild_name: String,
    host: AuthorId,
    addresses: Vec<String>,
    created_at: u64,
    expires_at: Option<u64>,
    founder: AuthorId,
    invite_id: [u8; 16],
    single_use: bool,
    invitee: Option<AuthorId>,
}

#[derive(Serialize)]
struct ReleaseBody {
    version: String,
    guild_id: GuildId,
    guild_name: String,
    host: AuthorId,
    addresses: Vec<String>,
    created_at: u64,
    expires_at: Option<u64>,
    founder: AuthorId,
    invite_id: [u8; 16],
    single_use: bool,
    invitee: Option<AuthorId>,
}

/// Sign `body` over `domain` and return the base64 wire code.
fn signed_code<T: Serialize>(identity: &Identity, domain: &[u8], body: T) -> String {
    let body_bytes = postcard::to_allocvec(&body).unwrap();
    let mut message = domain.to_vec();
    message.extend_from_slice(&body_bytes);
    let signature = identity.sign_bytes(&message);
    let encoded = postcard::to_allocvec(&Signed { body, signature }).unwrap();
    URL_SAFE_NO_PAD.encode(encoded)
}

fn legacy_v1(identity: &Identity) -> LegacyBodyV1 {
    LegacyBodyV1 {
        version: 1,
        guild_id: GuildId([7u8; 32]),
        guild_name: "legacy-v1".to_string(),
        host: identity.author_id(),
        addresses: vec!["/ip4/127.0.0.1/tcp/4001".to_string()],
        created_at: 100,
        expires_at: None,
    }
}

fn legacy_v2(identity: &Identity) -> LegacyBodyV2 {
    LegacyBodyV2 {
        version: 2,
        guild_id: GuildId([7u8; 32]),
        guild_name: "legacy-v2".to_string(),
        host: identity.author_id(),
        addresses: vec!["/ip4/127.0.0.1/tcp/4001".to_string()],
        created_at: 100,
        expires_at: None,
        founder: identity.author_id(),
    }
}

fn legacy_v3(identity: &Identity) -> LegacyBodyV3 {
    LegacyBodyV3 {
        version: 3,
        guild_id: GuildId([7u8; 32]),
        guild_name: "legacy-v3".to_string(),
        host: identity.author_id(),
        addresses: vec!["/ip4/127.0.0.1/tcp/4001".to_string()],
        created_at: 100,
        expires_at: None,
        founder: identity.author_id(),
        invite_id: [9u8; 16],
        single_use: true,
        invitee: None,
    }
}

fn release_body(identity: &Identity, version: &str) -> ReleaseBody {
    ReleaseBody {
        version: version.to_string(),
        guild_id: GuildId([7u8; 32]),
        guild_name: "release".to_string(),
        host: identity.author_id(),
        addresses: vec!["/ip4/127.0.0.1/tcp/4001".to_string()],
        created_at: 100,
        expires_at: None,
        founder: identity.author_id(),
        invite_id: [8u8; 16],
        single_use: true,
        invitee: None,
    }
}

#[test]
fn release_aligned_invite_mints_encodes_decodes_and_verifies() {
    let identity = Identity::from_seed([21u8; 32]);
    let invitee = Identity::from_seed([22u8; 32]).author_id();
    let invite = Invite::new_with_admission(
        GuildId([7u8; 32]),
        "release".to_string(),
        &identity,
        identity.author_id(),
        vec!["/ip4/127.0.0.1/tcp/4001".to_string()],
        None,
        true,
        Some(invitee),
    )
    .unwrap();

    assert_eq!(invite.body.version, INVITE_VERSION);
    assert_eq!(INVITE_VERSION, "1.0.0");
    assert!(invite.is_release_aligned());
    assert!(invite.is_admission_capable());

    let code = invite.encode().unwrap();
    let decoded = Invite::decode(&code).unwrap();
    assert_eq!(decoded, invite);
    assert!(decoded.is_release_aligned());
    decoded.verify().unwrap();
    assert_eq!(
        AdmissionProof::new(decoded.clone()).invite_id(),
        Some(invite.body.invite_id)
    );

    // A changed guild name is outside the signature's blessing.
    let mut raw = URL_SAFE_NO_PAD.decode(&code).unwrap();
    // version string: 1 length byte + 5 bytes, guild id: 32 bytes, so the
    // first guild-name byte sits at 38 + 1.
    raw[39] ^= 0x01;
    let tampered = URL_SAFE_NO_PAD.encode(raw);
    let decoded = Invite::decode(&tampered).unwrap();
    assert!(matches!(
        decoded.verify().unwrap_err(),
        CoreError::InvalidSignature
    ));
}

#[test]
fn genuine_legacy_v1_v2_and_v3_codes_still_decode_and_verify() {
    let identity = Identity::from_seed([23u8; 32]);

    let v1_code = signed_code(&identity, V1_DOMAIN, legacy_v1(&identity));
    let v1 = Invite::decode(&v1_code).unwrap();
    assert_eq!(v1.legacy_version(), Some(1));
    assert_eq!(v1.body.version, "1");
    assert!(!v1.is_release_aligned());
    assert!(!v1.is_admission_capable());
    assert_eq!(v1.body.founder, identity.author_id());
    v1.verify().unwrap();
    assert_eq!(v1.encode().unwrap(), v1_code);

    let v2_code = signed_code(&identity, V2_DOMAIN, legacy_v2(&identity));
    let v2 = Invite::decode(&v2_code).unwrap();
    assert_eq!(v2.legacy_version(), Some(2));
    assert_eq!(v2.body.version, "2");
    assert!(!v2.is_admission_capable());
    assert_eq!(v2.body.invite_id, [0u8; 16]);
    v2.verify().unwrap();
    assert_eq!(v2.encode().unwrap(), v2_code);

    let v3_code = signed_code(&identity, V3_DOMAIN, legacy_v3(&identity));
    let v3 = Invite::decode(&v3_code).unwrap();
    assert_eq!(v3.legacy_version(), Some(3));
    assert_eq!(v3.body.version, "3");
    assert!(v3.is_admission_capable());
    assert_eq!(v3.body.invite_id, [9u8; 16]);
    v3.verify().unwrap();
    assert_eq!(v3.encode().unwrap(), v3_code);
    assert_eq!(AdmissionProof::new(v3.clone()).invite_id(), Some([9u8; 16]));
}

#[test]
fn a_version_one_body_with_an_appended_founder_still_pins_the_host() {
    // The shipped decoder read a v1-tagged body that also carried a v2 founder
    // field, but the v1 signature only covers the body without it. A hostile
    // founder must be replaced by the signed host.
    let identity = Identity::from_seed([24u8; 32]);
    let attacker = Identity::from_seed([25u8; 32]);

    let mut transmitted = legacy_v2(&identity);
    transmitted.version = 1;
    transmitted.guild_name = "legacy-v1".to_string();
    transmitted.founder = attacker.author_id();

    // Sign the v1 body (no founder field) under the v1 domain.
    let v1_body = postcard::to_allocvec(&legacy_v1(&identity)).unwrap();
    let mut message = V1_DOMAIN.to_vec();
    message.extend_from_slice(&v1_body);
    let signature = identity.sign_bytes(&message);
    let code = URL_SAFE_NO_PAD.encode(
        postcard::to_allocvec(&Signed {
            body: transmitted,
            signature,
        })
        .unwrap(),
    );

    let decoded = Invite::decode(&code).unwrap();
    assert_eq!(decoded.legacy_version(), Some(1));
    assert_eq!(decoded.body.founder, identity.author_id());
    decoded.verify().unwrap();
}

#[test]
fn release_aligned_code_with_an_unsupported_string_is_refused_by_name() {
    let identity = Identity::from_seed([26u8; 32]);
    let code = signed_code(&identity, RELEASE_DOMAIN, release_body(&identity, "9.9.9"));

    let error = Invite::decode(&code).unwrap_err().to_string();
    assert!(
        error.contains("unsupported invite version: 9.9.9"),
        "unexpected error: {error}"
    );
}

#[test]
fn verify_for_accepts_the_right_binding_and_refuses_the_others() {
    let identity = Identity::from_seed([27u8; 32]);
    let author = Identity::from_seed([28u8; 32]).author_id();
    let stranger = Identity::from_seed([29u8; 32]).author_id();
    let guild = GuildId([7u8; 32]);
    let expires_at = now_unix() + 3_600;
    let invite = Invite::new_with_admission(
        guild,
        "release".to_string(),
        &identity,
        identity.author_id(),
        vec!["/ip4/127.0.0.1/tcp/4001".to_string()],
        Some(expires_at),
        false,
        Some(author),
    )
    .unwrap();
    let proof = AdmissionProof::new(invite);

    proof.verify_for(guild, author, now_unix()).unwrap();

    let error = proof
        .verify_for(guild, stranger, now_unix())
        .unwrap_err()
        .to_string();
    assert!(
        error.contains("another author"),
        "unexpected error: {error}"
    );

    let error = proof
        .verify_for(GuildId([8u8; 32]), author, now_unix())
        .unwrap_err()
        .to_string();
    assert!(
        error.contains("another commune"),
        "unexpected error: {error}"
    );

    let error = proof
        .verify_for(guild, author, expires_at)
        .unwrap_err()
        .to_string();
    assert!(error.contains("expired"), "unexpected error: {error}");
}

#[test]
fn verify_for_refuses_a_legacy_code_that_predates_admission() {
    let identity = Identity::from_seed([30u8; 32]);
    let guild = GuildId([7u8; 32]);
    let v2_code = signed_code(&identity, V2_DOMAIN, legacy_v2(&identity));
    let v2 = Invite::decode(&v2_code).unwrap();
    let error = AdmissionProof::new(v2)
        .verify_for(guild, identity.author_id(), now_unix())
        .unwrap_err()
        .to_string();
    assert!(
        error.contains("legacy version 2"),
        "unexpected error: {error}"
    );
}

#[test]
fn a_legacy_code_cannot_be_re_encoded_as_a_string_version() {
    let identity = Identity::from_seed([31u8; 32]);
    let code = signed_code(&identity, V3_DOMAIN, legacy_v3(&identity));
    let legacy = Invite::decode(&code).unwrap();

    // Re-encoding keeps the u8 shape byte for byte: the first postcard byte is
    // the version 3 counter, not the length of "1.0.0" (5).
    let re_encoded = legacy.encode().unwrap();
    assert_eq!(re_encoded, code);
    let raw = URL_SAFE_NO_PAD.decode(&re_encoded).unwrap();
    assert_eq!(raw[0], 3);

    // The same body signed under the legacy domain but written in the string
    // shape must not verify: the signing domains are disjoint.
    let mut body = release_body(&identity, INVITE_VERSION);
    body.guild_name = legacy.body.guild_name.clone();
    body.invite_id = legacy.body.invite_id;
    body.single_use = legacy.body.single_use;
    let mixed = signed_code(&identity, V3_DOMAIN, body);
    let mixed = Invite::decode(&mixed).unwrap();
    assert!(mixed.is_release_aligned());
    assert!(matches!(
        mixed.verify().unwrap_err(),
        CoreError::InvalidSignature
    ));
}
