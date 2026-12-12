//! The maintained error-code registry shared by the GUI, TUI and CLI.
//!
//! Every user-visible failure is shown as a stable code and a fixed sentence.
//! The raw daemon message can contain an author id, a peer id, a socket or a
//! log path, so a frontend never renders it. It looks the code up here and
//! shows the database text instead. The same code is the join key between the
//! error dialog, this table and `docs/ERRORS.md`.
//!
//! The daemon already classifies each diagnostic and supplies a short stable
//! `context` label at the emission site. That pair, not a substring guess, is
//! the lookup key. A context that has no entry under a class falls back to the
//! class sentence, so an unlisted condition still gets a code and no detail
//! leaks.

use ovvc_core::diagnostic::ErrorClass;

/// One entry in the error database.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ErrorCode {
    /// The stable code shown in the error dialog, for example `OVVC-E-0100`.
    pub id: &'static str,
    /// The condition class. Codes are grouped by class so the range is a
    /// second, cheap consistency check.
    pub class: ErrorClass,
    /// The daemon's stable `context` label this entry covers. `None` is the
    /// fallback for the class.
    pub context: Option<&'static str>,
    /// A short, identity-free title for the dialog row.
    pub title: &'static str,
    /// One plain sentence: what happened, without jargon.
    pub detail: &'static str,
    /// What the reader can do, or that nothing is required.
    pub action: &'static str,
}

const fn code(
    id: &'static str,
    class: ErrorClass,
    context: Option<&'static str>,
    title: &'static str,
    detail: &'static str,
    action: &'static str,
) -> ErrorCode {
    ErrorCode {
        id,
        class,
        context,
        title,
        detail,
        action,
    }
}

/// The whole database. Keep it sorted by code.
///
/// `docs/ERRORS.md` is generated from this table and a test fails when the two
/// drift apart. Add a code here first, then regenerate the document.
pub const ERROR_CODES: &[ErrorCode] = &[
    // --- bug: an internal defect, ask for the log -------------------------
    code(
        "OVVC-E-0001",
        ErrorClass::Bug,
        None,
        "internal error",
        "Something unexpected failed inside the app.",
        "Open diagnostics and keep the log; this is worth reporting.",
    ),
    code(
        "OVVC-E-0002",
        ErrorClass::Bug,
        Some("audio service"),
        "audio helper stopped",
        "The helper that moves audio stopped unexpectedly.",
        "Rejoin the call. If it repeats, report it with the log.",
    ),
    code(
        "OVVC-E-0003",
        ErrorClass::Bug,
        Some("audio pipeline"),
        "audio pipeline stopped",
        "Audio processing stopped unexpectedly.",
        "Rejoin the call. If it repeats, report it with the log.",
    ),
    code(
        "OVVC-E-0004",
        ErrorClass::Bug,
        Some("video capture"),
        "camera pipeline stopped",
        "The camera or screen source stopped unexpectedly.",
        "Turn the camera off and on again. If it repeats, report it.",
    ),
    code(
        "OVVC-E-0005",
        ErrorClass::Bug,
        Some("storage"),
        "local store failed",
        "The local message store could not finish an operation.",
        "Keep the log; this is worth reporting.",
    ),
    code(
        "OVVC-E-0006",
        ErrorClass::Bug,
        Some("reply"),
        "unexpected reply",
        "The daemon returned a reply this window did not expect.",
        "Open diagnostics and report this with the log.",
    ),
    // --- operational: expected and retryable ------------------------------
    code(
        "OVVC-E-0100",
        ErrorClass::Operational,
        None,
        "temporary problem",
        "A temporary condition interrupted something; it can be retried.",
        "Try the action again.",
    ),
    code(
        "OVVC-E-0101",
        ErrorClass::Operational,
        Some("network"),
        "network interrupted",
        "The network connection dropped.",
        "The app reconnects on its own; check the network if it stays down.",
    ),
    code(
        "OVVC-E-0102",
        ErrorClass::Operational,
        Some("resume network"),
        "commune offline",
        "The commune could not be brought back online.",
        "Try going online again from network settings.",
    ),
    code(
        "OVVC-E-0103",
        ErrorClass::Operational,
        Some("control session"),
        "session interrupted",
        "The session with a peer was interrupted.",
        "No action is needed; the session is rebuilt.",
    ),
    code(
        "OVVC-E-0104",
        ErrorClass::Operational,
        Some("peer lookup"),
        "peer unreachable",
        "A peer could not be reached just now.",
        "No action is needed; the app retries.",
    ),
    code(
        "OVVC-E-0105",
        ErrorClass::Operational,
        Some("audio devices"),
        "device unavailable",
        "An audio device is not available right now.",
        "Reconnect the device or pick another in voice settings.",
    ),
    code(
        "OVVC-E-0106",
        ErrorClass::Operational,
        Some("audio backend"),
        "audio system unavailable",
        "The audio system did not open.",
        "Check that an audio service is running, then rejoin.",
    ),
    code(
        "OVVC-E-0107",
        ErrorClass::Operational,
        Some("audio service"),
        "audio restarting",
        "The audio helper is restarting.",
        "No action is needed; wait a moment.",
    ),
    code(
        "OVVC-E-0108",
        ErrorClass::Operational,
        Some("audio pipeline"),
        "audio stopped",
        "Audio processing stopped.",
        "Rejoin the call to start it again.",
    ),
    code(
        "OVVC-E-0109",
        ErrorClass::Operational,
        Some("webrtc media"),
        "call media did not start",
        "The call connected but media did not start.",
        "Leave and rejoin the call. Check the firewall if it repeats.",
    ),
    code(
        "OVVC-E-0110",
        ErrorClass::Operational,
        Some("rtc signalling"),
        "call setup interrupted",
        "Setting up the call was interrupted.",
        "No action is needed; the app retries.",
    ),
    code(
        "OVVC-E-0111",
        ErrorClass::Operational,
        Some("udp media"),
        "media packets blocked",
        "Call packets could not be sent.",
        "Check that the network allows UDP, then rejoin.",
    ),
    code(
        "OVVC-E-0112",
        ErrorClass::Operational,
        Some("video capture"),
        "capture stopped",
        "Camera or screen capture stopped.",
        "Turn the source off and on again.",
    ),
    code(
        "OVVC-E-0113",
        ErrorClass::Operational,
        Some("voice resync"),
        "call catching up",
        "The call is catching up with the other members.",
        "No action is needed.",
    ),
    code(
        "OVVC-E-0114",
        ErrorClass::Operational,
        Some("voice control"),
        "call update delayed",
        "A call update arrived out of date.",
        "No action is needed; the call repairs itself.",
    ),
    code(
        "OVVC-E-0115",
        ErrorClass::Operational,
        Some("media key"),
        "call encryption renegotiating",
        "Call encryption is being renegotiated.",
        "No action is needed; audio resumes when it finishes.",
    ),
    code(
        "OVVC-E-0116",
        ErrorClass::Operational,
        Some("firewall"),
        "incoming connections may be blocked",
        "The firewall may be blocking this machine.",
        "Open diagnostics for the exact firewall command.",
    ),
    code(
        "OVVC-E-0117",
        ErrorClass::Operational,
        Some("control frame"),
        "session update was out of date",
        "A session update arrived out of date.",
        "No action is needed.",
    ),
    code(
        "OVVC-E-0118",
        ErrorClass::Operational,
        Some("control heartbeat"),
        "heartbeat missed",
        "A session heartbeat was missed.",
        "No action is needed; the session recovers.",
    ),
    code(
        "OVVC-E-0119",
        ErrorClass::Operational,
        Some("voice quality"),
        "quality report delayed",
        "A call quality report was delayed.",
        "No action is needed.",
    ),
    code(
        "OVVC-E-0120",
        ErrorClass::Operational,
        Some("voice state"),
        "call state delayed",
        "A call state update was delayed.",
        "No action is needed.",
    ),
    code(
        "OVVC-E-0121",
        ErrorClass::Operational,
        Some("low bandwidth"),
        "connection too slow",
        "The connection cannot carry the selected quality.",
        "Lower the call quality in voice settings.",
    ),
    code(
        "OVVC-E-0122",
        ErrorClass::Operational,
        Some("storage"),
        "local storage unavailable",
        "The local store could not read or write just now.",
        "Check free space and permissions. Diagnostics has the log.",
    ),
    code(
        "OVVC-E-0123",
        ErrorClass::Operational,
        Some("attachment"),
        "file could not be read",
        "A file could not be read from this machine.",
        "Check that the file exists and can be read, then try again.",
    ),
    code(
        "OVVC-E-0124",
        ErrorClass::Operational,
        Some("files"),
        "file could not be opened",
        "The file was saved but could not be opened.",
        "Open it from its folder yourself. Diagnostics has the log.",
    ),
    code(
        "OVVC-E-0125",
        ErrorClass::Operational,
        Some("invite"),
        "invite has no address",
        "The commune has no address a friend can dial yet.",
        "Take the commune online, then create the invite.",
    ),
    code(
        "OVVC-E-0126",
        ErrorClass::Operational,
        Some("dm call"),
        "direct call not available",
        "The direct call could not be reached just now.",
        "Check that the person is online and try again.",
    ),
    // --- user: the request was refused or named nothing --------------------
    code(
        "OVVC-E-0200",
        ErrorClass::User,
        None,
        "action not completed",
        "That action could not be completed.",
        "Check the value and try again.",
    ),
    code(
        "OVVC-E-0201",
        ErrorClass::User,
        Some("peer lookup"),
        "not found",
        "That person or commune was not found.",
        "Check the invite or the name.",
    ),
    code(
        "OVVC-E-0202",
        ErrorClass::User,
        Some("voice profile"),
        "quality not available",
        "That call quality is not available here.",
        "Pick a lower quality in voice settings.",
    ),
    code(
        "OVVC-E-0203",
        ErrorClass::User,
        Some("control frame"),
        "request not accepted",
        "That request was not accepted.",
        "Refresh the screen and try again.",
    ),
    code(
        "OVVC-E-0204",
        ErrorClass::User,
        Some("audio devices"),
        "device not found",
        "That audio device was not found.",
        "Pick another device in voice settings.",
    ),
    code(
        "OVVC-E-0205",
        ErrorClass::User,
        Some("invite"),
        "invite not valid",
        "That invite is not valid or has expired.",
        "Ask for a fresh invite.",
    ),
    code(
        "OVVC-E-0206",
        ErrorClass::User,
        Some("join"),
        "commune not joined",
        "The commune could not be joined.",
        "Check the invite and that the host is online.",
    ),
    code(
        "OVVC-E-0207",
        ErrorClass::User,
        Some("attachment"),
        "file not sent",
        "That file could not be sent.",
        "Check its size and type, then try again.",
    ),
    code(
        "OVVC-E-0208",
        ErrorClass::User,
        Some("profile"),
        "profile change refused",
        "That profile change was refused.",
        "Check the value and try again.",
    ),
    code(
        "OVVC-E-0209",
        ErrorClass::User,
        Some("connect"),
        "address not valid",
        "That address is not a dialable multiaddress.",
        "Check the address and try again.",
    ),
    code(
        "OVVC-E-0210",
        ErrorClass::User,
        Some("dm"),
        "no commune open",
        "A direct message needs a commune to start from.",
        "Open or join a commune first.",
    ),
    code(
        "OVVC-E-0211",
        ErrorClass::User,
        Some("roles"),
        "role name not valid",
        "That role name is empty or too long.",
        "Use a non-empty name within the limit.",
    ),
    code(
        "OVVC-E-0212",
        ErrorClass::User,
        Some("permission"),
        "not permitted",
        "Your role does not allow that action.",
        "Ask a commune manager for the permission.",
    ),
    code(
        "OVVC-E-0213",
        ErrorClass::User,
        Some("dm call"),
        "direct call not started",
        "That direct call could not be started.",
        "Check that the person is online and try again.",
    ),
    code(
        "OVVC-E-0214",
        ErrorClass::User,
        Some("DM_FRIENDS_ONLY"),
        "direct messages are restricted",
        "This person only accepts direct messages from friends.",
        "Send a friend request first, or ask them to allow messages.",
    ),
    code(
        "OVVC-E-0215",
        ErrorClass::User,
        Some("PEER_BLOCKED"),
        "person is blocked",
        "This person is on your block list.",
        "Remove the block in privacy settings before messaging.",
    ),
    // --- security: a trust check refused something -------------------------
    code(
        "OVVC-E-0300",
        ErrorClass::Security,
        None,
        "security check failed",
        "A security check refused something.",
        "No action is needed; the app refuses it safely.",
    ),
    code(
        "OVVC-E-0301",
        ErrorClass::Security,
        Some("control frame"),
        "session message refused",
        "A session message did not verify and was refused.",
        "No action is needed.",
    ),
    code(
        "OVVC-E-0302",
        ErrorClass::Security,
        Some("voice control"),
        "call message refused",
        "A call message did not verify and was refused.",
        "No action is needed.",
    ),
    code(
        "OVVC-E-0303",
        ErrorClass::Security,
        Some("media key"),
        "call encryption did not verify",
        "Call encryption did not verify and media was refused.",
        "Leave and rejoin the call.",
    ),
    code(
        "OVVC-E-0304",
        ErrorClass::Security,
        Some("session"),
        "session did not verify",
        "The session did not verify.",
        "No action is needed.",
    ),
    code(
        "OVVC-E-0305",
        ErrorClass::Security,
        Some("invite"),
        "invite did not verify",
        "The invite did not verify.",
        "Ask for a fresh invite from the host.",
    ),
    // --- policy: a commune rule refused the action -------------------------
    code(
        "OVVC-E-0400",
        ErrorClass::Policy,
        None,
        "commune policy refused",
        "Commune policy refused that action.",
        "Ask a commune manager if it should be allowed.",
    ),
    code(
        "OVVC-E-0401",
        ErrorClass::Policy,
        Some("voice profile"),
        "call quality limited",
        "Commune policy limits call quality.",
        "Pick a lower quality in voice settings.",
    ),
    code(
        "OVVC-E-0402",
        ErrorClass::Policy,
        Some("roles"),
        "role cannot do that",
        "Your role does not allow that action.",
        "Ask a commune manager for the permission.",
    ),
    code(
        "OVVC-E-0403",
        ErrorClass::Policy,
        Some("permission"),
        "not permitted here",
        "That action is not permitted in this commune.",
        "Ask a commune manager if it should be allowed.",
    ),
];

/// Resolve the class fallback. Every class has exactly one `context: None`
/// entry; the tests enforce it.
fn fallback(class: ErrorClass) -> &'static ErrorCode {
    ERROR_CODES
        .iter()
        .find(|entry| entry.class == class && entry.context.is_none())
        .expect("every error class has a fallback code")
}

/// Look up the code for a classified diagnostic.
///
/// The exact `(class, context)` pair wins. A context that only has an entry
/// under another class, or an unlisted context, falls back to the class
/// sentence rather than showing the raw message.
pub fn lookup(class: ErrorClass, context: Option<&str>) -> &'static ErrorCode {
    if let Some(context) = context.map(str::trim).filter(|value| !value.is_empty())
        && let Some(entry) = ERROR_CODES
            .iter()
            .find(|entry| entry.class == class && entry.context == Some(context))
    {
        return entry;
    }
    fallback(class)
}

/// Resolve a stored code id, for a dialog that keeps ids rather than a
/// reference across frames.
pub fn by_id(id: &str) -> Option<&'static ErrorCode> {
    ERROR_CODES.iter().find(|entry| entry.id == id)
}

/// Render the whole database as the Markdown table in `docs/ERRORS.md`.
///
/// The document is generated from this table; a test compares the two so a new
/// code cannot land without its user-facing sentence.
pub fn markdown() -> String {
    let mut out = String::from(
        "# Error codes\n\n\
         This file is generated from `crates/ovvc-frontend/src/errors.rs`.\n\
         Do not edit it by hand. Every user-visible failure is shown by its code\n\
         and the sentence below; the raw daemon message, which can contain an\n\
         identity, a peer id or a path, is never rendered.\n\n\
         The class names the expected cause, not a dismissal. An `operational`\n\
         code that recurs without a network, device or OS event is investigated\n\
         as an internal defect. A bug can surface as any class.\n\n\
         | Code | Class | Expected cause | Context | Title | What happened | What to do |\n\
         | --- | --- | --- | --- | --- | --- | --- |\n",
    );
    for entry in ERROR_CODES {
        out.push_str(&format!(
            "| `{}` | {} | {} | {} | {} | {} | {} |\n",
            entry.id,
            entry.class.label(),
            entry.class.expected_cause(),
            entry.context.unwrap_or("(class fallback)"),
            entry.title,
            entry.detail,
            entry.action
        ));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codes_are_unique_sorted_and_grouped_by_class() {
        let mut previous = "";
        for entry in ERROR_CODES {
            assert!(
                entry.id.starts_with("OVVC-E-"),
                "{} does not use the error prefix",
                entry.id
            );
            assert_eq!(entry.id.len(), "OVVC-E-0000".len(), "{}", entry.id);
            assert!(entry.id > previous, "{} is out of order", entry.id);
            previous = entry.id;
            let number: u16 = entry.id["OVVC-E-".len()..]
                .parse()
                .unwrap_or_else(|_| panic!("{} is not numeric", entry.id));
            let expected = match entry.class {
                ErrorClass::Bug => 1..100,
                ErrorClass::Operational => 100..200,
                ErrorClass::User => 200..300,
                ErrorClass::Security => 300..400,
                ErrorClass::Policy => 400..500,
            };
            assert!(
                expected.contains(&number),
                "{} is outside its class range",
                entry.id
            );
        }
    }

    #[test]
    fn every_class_has_exactly_one_fallback() {
        for class in [
            ErrorClass::Bug,
            ErrorClass::Operational,
            ErrorClass::User,
            ErrorClass::Security,
            ErrorClass::Policy,
        ] {
            let fallbacks = ERROR_CODES
                .iter()
                .filter(|entry| entry.class == class && entry.context.is_none())
                .count();
            assert_eq!(fallbacks, 1, "{class} has {fallbacks} fallbacks");
        }
    }

    #[test]
    fn lookup_prefers_the_exact_context_and_never_leaks_a_message() {
        let exact = lookup(ErrorClass::Operational, Some("network"));
        assert_eq!(exact.id, "OVVC-E-0101");
        let other_class = lookup(ErrorClass::Bug, Some("network"));
        assert_eq!(other_class.id, "OVVC-E-0001");
        let unlisted = lookup(ErrorClass::Security, Some("no such context"));
        assert_eq!(unlisted.id, "OVVC-E-0300");
        let blank = lookup(ErrorClass::User, Some("   "));
        assert_eq!(blank.id, "OVVC-E-0200");
        // The GUI's own contexts are exact entries, not class fallbacks.
        assert_eq!(lookup(ErrorClass::Bug, Some("reply")).id, "OVVC-E-0006");
        assert_eq!(
            lookup(ErrorClass::Operational, Some("attachment")).id,
            "OVVC-E-0123"
        );
        assert_eq!(
            lookup(ErrorClass::Operational, Some("files")).id,
            "OVVC-E-0124"
        );
        assert_eq!(
            lookup(ErrorClass::Operational, Some("invite")).id,
            "OVVC-E-0125"
        );
        assert_eq!(
            lookup(ErrorClass::Operational, Some("dm call")).id,
            "OVVC-E-0126"
        );
        assert_eq!(lookup(ErrorClass::User, Some("connect")).id, "OVVC-E-0209");
        assert_eq!(lookup(ErrorClass::User, Some("dm")).id, "OVVC-E-0210");
        assert_eq!(lookup(ErrorClass::User, Some("roles")).id, "OVVC-E-0211");
        assert_eq!(
            lookup(ErrorClass::User, Some("permission")).id,
            "OVVC-E-0212"
        );
        assert_eq!(lookup(ErrorClass::User, Some("dm call")).id, "OVVC-E-0213");
        assert_eq!(
            lookup(ErrorClass::User, Some("DM_FRIENDS_ONLY")).id,
            "OVVC-E-0214"
        );
        assert_eq!(
            lookup(ErrorClass::User, Some("PEER_BLOCKED")).id,
            "OVVC-E-0215"
        );
        assert_eq!(
            by_id("OVVC-E-0303").map(|entry| entry.title),
            Some("call encryption did not verify")
        );
        assert!(by_id("OVVC-E-9999").is_none());
    }

    #[test]
    fn user_facing_text_has_no_identity_or_path() {
        for entry in ERROR_CODES {
            for text in [entry.title, entry.detail, entry.action] {
                assert!(!text.contains('/'), "{} contains a path: {text}", entry.id);
                assert!(
                    !text.contains('@'),
                    "{} contains an identity: {text}",
                    entry.id
                );
                assert!(
                    !text
                        .split(|c: char| !c.is_ascii_hexdigit())
                        .any(|word| word.len() >= 16),
                    "{} contains a long identifier: {text}",
                    entry.id
                );
            }
        }
    }

    #[test]
    fn the_document_matches_the_database() {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../docs/ERRORS.md");
        let generated = markdown();
        if std::env::var_os("OVVC_UPDATE_ERRORS_DOC").is_some() {
            std::fs::write(&path, &generated).expect("write docs/ERRORS.md");
            return;
        }
        let current = std::fs::read_to_string(&path)
            .unwrap_or_else(|error| panic!("read {}: {error}", path.display()));
        assert!(
            current == generated,
            "docs/ERRORS.md is stale; run OVVC_UPDATE_ERRORS_DOC=1 cargo test -p ovvc-frontend --lib errors"
        );
    }
}
