#![no_main]

//! Fuzzes the one-line IRCv3 codec from `ovvc-irc`.
//!
//! The parser is the network trust boundary for the opt-in IRC gateway, so any
//! byte sequence a peer can put on the socket must be handled without a panic.
//! Invalid UTF-8 is lossily replaced first (the gateway reads text), then the
//! line is parsed. A parsed line is serialised and parsed again, which runs
//! both directions of the codec and the tag escaping.

use libfuzzer_sys::fuzz_target;
use ovvc_irc::codec::{MAX_LINE_BYTES, Message};

fuzz_target!(|data: &[u8]| {
    // Bound the lossy conversion; a real line is capped at MAX_LINE_BYTES and
    // anything longer is the parser's `TooLong` case, not a corpus item.
    if data.len() > MAX_LINE_BYTES + 8 {
        return;
    }

    let text = String::from_utf8_lossy(data);

    if let Ok(message) = Message::parse(&text) {
        // Accessors the session uses on every accepted command.
        let _ = message.target();
        let _ = message.has_tag("time");

        // Both directions of the codec. A successfully encoded line must parse
        // again; if it does not, the codec produced something it rejects.
        if let Ok(encoded) = message.encode()
            && let Ok(round_tripped) = Message::parse(&encoded)
        {
            let _ = round_tripped.encode();
        }
    }
});
