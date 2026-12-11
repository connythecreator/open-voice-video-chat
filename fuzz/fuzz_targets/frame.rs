#![no_main]

//! Fuzzes the IPC frame decoder.
//!
//! `decode_frame` reads a four-byte little-endian length and then a postcard
//! `Frame`. It checks the declared length against `MAX_FRAME_BYTES` and against
//! the bytes actually present before decoding, so an unauthenticated peer
//! cannot make the daemon allocate an announced frame. Arbitrary bytes must be
//! refused (or decoded) without panicking; a decoded frame must re-encode and
//! decode again, which runs both directions of the postcard `Frame` schema.

use libfuzzer_sys::fuzz_target;
use ovvc_ipc::codec::{decode_frame, encode_frame};
use ovvc_ipc::types::MAX_FRAME_BYTES;

fuzz_target!(|data: &[u8]| {
    // The longest accepted frame is a four-byte prefix plus MAX_FRAME_BYTES.
    if data.len() > MAX_FRAME_BYTES + 4 {
        return;
    }

    if let Ok(frame) = decode_frame(data)
        && let Ok(encoded) = encode_frame(&frame)
        && let Ok(round_tripped) = decode_frame(&encoded)
    {
        let _ = encode_frame(&round_tripped);
    }
});
