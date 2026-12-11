#![no_main]

//! Fuzzes the string invite codec.
//!
//! The invariant is decode-only: a code arrives as an out-of-band string, so
//! arbitrary text must be rejected (or decoded) without panicking. Both shapes
//! the decoder accepts are covered by the corpus: a release-aligned
//! `INVITE_VERSION` string body and the legacy v1/v2/v3 `u8` bodies. The
//! accessors that callers use to branch on the shape are exercised for every
//! successful decode, and `encode` is asked to re-emit the code so both the
//! legacy and release-aligned writers run.

use libfuzzer_sys::fuzz_target;
use ovvc_core::Invite;

fuzz_target!(|data: &[u8]| {
    if data.len() > 16 * 1024 {
        return;
    }

    // Invite codes are text; invalid UTF-8 is not a code and is simply
    // rejected before the decoder sees it.
    let Ok(text) = std::str::from_utf8(data) else {
        return;
    };

    if let Ok(invite) = Invite::decode(text) {
        // Verification must not panic on a structurally valid but forged or
        // expired code. The result is deliberately ignored.
        let _ = invite.verify();
        let _ = invite.verify_signed();

        // The two shape accessors must agree: a release-aligned code has no
        // legacy u8 version, and a legacy code always reports one.
        assert_eq!(
            invite.is_release_aligned(),
            invite.legacy_version().is_none(),
            "invite shape accessors disagree"
        );

        // Admission capability and the address list are read by callers even
        // for codes that fail verification.
        let _ = invite.is_admission_capable();
        let _ = invite.body.addresses.len();

        // Re-encode, then decode the re-encoded text. `encode` writes through
        // the legacy struct for a legacy body and through the string-version
        // struct otherwise, so this exercises both writers from a decoded code.
        if let Ok(encoded) = invite.encode()
            && let Ok(round_tripped) = Invite::decode(&encoded)
        {
            let _ = round_tripped.verify();
            let _ = round_tripped.encode();
        }
    }
});
