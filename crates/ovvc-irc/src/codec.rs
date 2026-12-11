//! One IRC line: parse and serialise.
//!
//! This is deliberately independent of the session state machine. It accepts
//! the IRCv3 form `@tags :prefix COMMAND params... :trailing`, rejects malformed
//! input with an error instead of panicking, and never allocates unbounded
//! input because callers cap the line length first.

use std::collections::BTreeMap;
use std::fmt;

/// The largest line an IRC server accepts, excluding the CRLF.
pub const MAX_LINE_BYTES: usize = 8191;

/// The largest number of params (including the trailing parameter).
pub const MAX_PARAMS: usize = 15;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ParseError {
    /// The input is empty or has no command.
    Empty,
    /// The line contains a bare CR, LF or NUL outside the line terminator.
    ControlCharacter,
    /// The line is longer than [`MAX_LINE_BYTES`].
    TooLong,
    /// A tag, prefix, command or parameter is structurally invalid.
    Malformed(&'static str),
    /// More than [`MAX_PARAMS`] parameters.
    TooManyParams,
    /// A middle parameter is empty or a trailing parameter is not last.
    BadParam,
}

impl fmt::Display for ParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ParseError::Empty => f.write_str("empty IRC line"),
            ParseError::ControlCharacter => f.write_str("control character in IRC line"),
            ParseError::TooLong => f.write_str("IRC line too long"),
            ParseError::Malformed(what) => write!(f, "malformed IRC {what}"),
            ParseError::TooManyParams => f.write_str("too many IRC parameters"),
            ParseError::BadParam => f.write_str("invalid IRC parameter"),
        }
    }
}

impl std::error::Error for ParseError {}

/// A parsed IRC line.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Message {
    /// IRCv3 tags. A tag without `=` maps to `None`; `key=` maps to
    /// `Some("")`, which is a different thing on the wire.
    pub tags: BTreeMap<String, Option<String>>,
    /// The prefix without the leading `:`.
    pub prefix: Option<String>,
    /// The command, upper-cased for convenient matching. Numeric replies stay
    /// three digits.
    pub command: String,
    /// Command parameters. The last one may contain spaces when it was sent as
    /// a trailing parameter; the parser drops the leading `:`.
    pub params: Vec<String>,
}

impl Message {
    pub fn new(command: impl Into<String>) -> Self {
        Self {
            tags: BTreeMap::new(),
            prefix: None,
            command: command.into().to_uppercase(),
            params: Vec::new(),
        }
    }

    /// The first parameter, if any.
    pub fn target(&self) -> Option<&str> {
        self.params.first().map(String::as_str)
    }

    /// A tag value. A bare tag returns `Some("")`.
    pub fn tag(&self, key: &str) -> Option<&str> {
        self.tags
            .get(key)
            .map(|value| value.as_deref().unwrap_or(""))
    }

    pub fn has_tag(&self, key: &str) -> bool {
        self.tags.contains_key(key)
    }

    pub fn set_tag(&mut self, key: impl Into<String>, value: Option<impl Into<String>>) {
        self.tags.insert(key.into(), value.map(Into::into));
    }

    /// Parse one line. A single trailing `\r\n` or `\n` is accepted and
    /// removed, because socket readers usually include it; any other CR/LF is
    /// rejected rather than silently folded into a parameter.
    pub fn parse(line: &str) -> Result<Self, ParseError> {
        let line = line.strip_suffix('\n').unwrap_or(line);
        let line = line.strip_suffix('\r').unwrap_or(line);
        if line.is_empty() {
            return Err(ParseError::Empty);
        }
        if line.len() > MAX_LINE_BYTES {
            return Err(ParseError::TooLong);
        }
        if line.bytes().any(|byte| matches!(byte, b'\r' | b'\n' | 0)) {
            return Err(ParseError::ControlCharacter);
        }

        let mut rest = line;
        let mut tags = BTreeMap::new();
        if let Some(after_at) = rest.strip_prefix('@') {
            let (tag_part, tail) = after_at
                .split_once(' ')
                .ok_or(ParseError::Malformed("tag section"))?;
            parse_tags(tag_part, &mut tags)?;
            rest = tail.trim_start_matches(' ');
        }

        let mut prefix = None;
        if let Some(after_colon) = rest.strip_prefix(':') {
            let (prefix_part, tail) = after_colon
                .split_once(' ')
                .ok_or(ParseError::Malformed("prefix"))?;
            if prefix_part.is_empty() {
                return Err(ParseError::Malformed("prefix"));
            }
            prefix = Some(prefix_part.to_string());
            rest = tail.trim_start_matches(' ');
        }

        let (command, tail) = match rest.split_once(' ') {
            Some((command, tail)) => (command, tail),
            None => (rest, ""),
        };
        validate_command(command)?;

        let params = parse_params(tail)?;
        Ok(Self {
            tags,
            prefix,
            command: command.to_uppercase(),
            params,
        })
    }

    /// Serialise to one line, without the trailing CRLF.
    pub fn encode(&self) -> Result<String, ParseError> {
        validate_command(&self.command)?;
        if self.params.len() > MAX_PARAMS {
            return Err(ParseError::TooManyParams);
        }

        let mut out = String::with_capacity(64);
        if !self.tags.is_empty() {
            out.push('@');
            for (index, (key, value)) in self.tags.iter().enumerate() {
                if index > 0 {
                    out.push(';');
                }
                validate_tag_key(key)?;
                out.push_str(key);
                if let Some(value) = value {
                    if value.bytes().any(|byte| byte == 0) {
                        return Err(ParseError::ControlCharacter);
                    }
                    out.push('=');
                    escape_tag_value(value, &mut out);
                }
            }
            out.push(' ');
        }
        if let Some(prefix) = &self.prefix {
            if prefix.is_empty() || prefix.bytes().any(|b| matches!(b, b' ' | 0)) {
                return Err(ParseError::Malformed("prefix"));
            }
            out.push(':');
            out.push_str(prefix);
            out.push(' ');
        }
        out.push_str(&self.command);

        for (index, param) in self.params.iter().enumerate() {
            let last = index + 1 == self.params.len();
            if param.bytes().any(|b| matches!(b, 0 | b'\r' | b'\n')) {
                return Err(ParseError::BadParam);
            }
            if !last && (param.is_empty() || param.contains(' ')) {
                return Err(ParseError::BadParam);
            }
            out.push(' ');
            if last && (param.is_empty() || param.contains(' ') || param.starts_with(':')) {
                out.push(':');
            }
            out.push_str(param);
        }

        if out.len() > MAX_LINE_BYTES {
            return Err(ParseError::TooLong);
        }
        Ok(out)
    }
}

fn validate_command(command: &str) -> Result<(), ParseError> {
    if command.is_empty() {
        return Err(ParseError::Malformed("command"));
    }
    let bytes = command.as_bytes();
    let numeric = bytes.len() == 3 && bytes.iter().all(u8::is_ascii_digit);
    let alpha = bytes.iter().all(u8::is_ascii_alphabetic);
    if numeric || alpha {
        Ok(())
    } else {
        Err(ParseError::Malformed("command"))
    }
}

fn validate_tag_key(key: &str) -> Result<(), ParseError> {
    if key.is_empty()
        || key
            .bytes()
            .any(|b| matches!(b, b' ' | b';' | b'=' | b'\r' | b'\n' | 0))
    {
        Err(ParseError::Malformed("tag key"))
    } else {
        Ok(())
    }
}

fn parse_tags(part: &str, out: &mut BTreeMap<String, Option<String>>) -> Result<(), ParseError> {
    if part.is_empty() {
        return Err(ParseError::Malformed("tag section"));
    }
    for pair in part.split(';') {
        if pair.is_empty() {
            return Err(ParseError::Malformed("tag"));
        }
        let (key, value) = match pair.split_once('=') {
            Some((key, value)) => (key, Some(unescape_tag_value(value))),
            None => (pair, None),
        };
        validate_tag_key(key)?;
        out.insert(key.to_string(), value);
    }
    Ok(())
}

fn parse_params(tail: &str) -> Result<Vec<String>, ParseError> {
    let mut params = Vec::new();
    let mut rest = tail;
    loop {
        rest = rest.trim_start_matches(' ');
        if rest.is_empty() {
            break;
        }
        if params.len() >= MAX_PARAMS {
            return Err(ParseError::TooManyParams);
        }
        if let Some(trailing) = rest.strip_prefix(':') {
            if trailing.bytes().any(|b| b == 0) {
                return Err(ParseError::ControlCharacter);
            }
            params.push(trailing.to_string());
            break;
        }
        let (param, next) = match rest.split_once(' ') {
            Some((param, next)) => (param, next),
            None => (rest, ""),
        };
        if param.is_empty() {
            return Err(ParseError::BadParam);
        }
        params.push(param.to_string());
        rest = next;
    }
    Ok(params)
}

fn unescape_tag_value(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    let mut chars = value.chars();
    while let Some(ch) = chars.next() {
        if ch != '\\' {
            out.push(ch);
            continue;
        }
        match chars.next() {
            Some(':') => out.push(';'),
            Some('s') => out.push(' '),
            Some('\\') => out.push('\\'),
            Some('r') => out.push('\r'),
            Some('n') => out.push('\n'),
            // The spec says a backslash before any other character is that
            // character. A trailing backslash is kept literal.
            Some(other) => out.push(other),
            None => out.push('\\'),
        }
    }
    out
}

fn escape_tag_value(value: &str, out: &mut String) {
    for ch in value.chars() {
        match ch {
            ';' => out.push_str("\\:"),
            ' ' => out.push_str("\\s"),
            '\\' => out.push_str("\\\\"),
            '\r' => out.push_str("\\r"),
            '\n' => out.push_str("\\n"),
            other => out.push(other),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_tags_prefix_middle_params_and_trailing() {
        let line = "@time=2026-01-01T00:00:00Z;msgid=abc;draft/reply=parent;flag;escaped=a\\:b\\sc\\\\d \
                    :nick!u@host PRIVMSG #room :hello world";
        let message = Message::parse(line).expect("parse");

        assert_eq!(message.command, "PRIVMSG");
        assert_eq!(message.prefix.as_deref(), Some("nick!u@host"));
        assert_eq!(message.params, vec!["#room", "hello world"]);
        assert_eq!(message.target(), Some("#room"));
        assert_eq!(message.tag("time"), Some("2026-01-01T00:00:00Z"));
        assert_eq!(message.tag("msgid"), Some("abc"));
        assert_eq!(message.tag("draft/reply"), Some("parent"));
        assert_eq!(message.tag("escaped"), Some("a;b c\\d"));
        assert!(message.has_tag("flag"));
        assert_eq!(message.tag("flag"), Some(""), "a bare tag is empty");
        assert_eq!(message.tag("absent"), None);
    }

    #[test]
    fn an_empty_trailing_param_is_kept() {
        let message = Message::parse("PRIVMSG #room :").expect("parse");
        assert_eq!(message.params, vec!["#room", ""]);
        assert_eq!(message.encode().expect("encode"), "PRIVMSG #room :");
    }

    #[test]
    fn a_line_with_only_a_command_round_trips() {
        let message = Message::parse("PING").expect("parse");
        assert!(message.tags.is_empty());
        assert_eq!(message.prefix, None);
        assert_eq!(message.command, "PING");
        assert!(message.params.is_empty());
        assert_eq!(message.encode().expect("encode"), "PING");
    }

    #[test]
    fn serialisation_escapes_every_tag_special_character() {
        let mut message = Message::new("PRIVMSG");
        message.prefix = Some("nick!u@host".to_string());
        message.params = vec!["#room".to_string(), "a b".to_string()];
        message.set_tag("t", Some("a;b c\\d\r\n"));

        let encoded = message.encode().expect("encode");
        assert!(
            encoded.contains("t=a\\:b\\sc\\\\d\\r\\n"),
            "unexpected escaping: {encoded}"
        );
        assert!(!encoded.contains('\r'));
        assert!(!encoded.contains('\n'));

        let parsed = Message::parse(&encoded).expect("parse");
        assert_eq!(parsed, message);
        assert_eq!(parsed.tag("t"), Some("a;b c\\d\r\n"));
    }

    #[test]
    fn a_full_message_round_trips() {
        let mut message = Message::new("PRIVMSG");
        message.prefix = Some("nick!u@host".to_string());
        message.params = vec!["#room".to_string(), "hello world".to_string()];
        message.set_tag("msgid", Some("abc"));
        message.set_tag("flag", None::<String>);
        message.set_tag("empty", Some(""));

        let encoded = message.encode().expect("encode");
        let parsed = Message::parse(&encoded).expect("parse");
        assert_eq!(parsed, message);
    }

    #[test]
    fn malformed_lines_are_errors_not_panics() {
        // Empty, including the CRLF-only form a socket can deliver.
        assert_eq!(Message::parse(""), Err(ParseError::Empty));
        assert_eq!(Message::parse("\r\n"), Err(ParseError::Empty));
        assert_eq!(Message::parse("\n"), Err(ParseError::Empty));

        // A tag section with no separator, and a tag with no key.
        assert_eq!(
            Message::parse("@tag"),
            Err(ParseError::Malformed("tag section"))
        );
        assert_eq!(
            Message::parse("@=value PING"),
            Err(ParseError::Malformed("tag key"))
        );
        assert_eq!(
            Message::parse("@a=b;; PING"),
            Err(ParseError::Malformed("tag"))
        );

        // A bare prefix marker.
        assert_eq!(Message::parse(":"), Err(ParseError::Malformed("prefix")));
        assert_eq!(
            Message::parse(": PING"),
            Err(ParseError::Malformed("prefix"))
        );

        // NUL and stray CR/LF are control characters.
        assert_eq!(Message::parse("PING \0"), Err(ParseError::ControlCharacter));
        assert_eq!(
            Message::parse("PING a\rb"),
            Err(ParseError::ControlCharacter)
        );

        // Commands and parameters are validated.
        assert_eq!(
            Message::parse("P!NG"),
            Err(ParseError::Malformed("command"))
        );
        assert_eq!(
            Message::parse("PRIVMSG #a :hello :again"),
            Ok(Message {
                tags: BTreeMap::new(),
                prefix: None,
                command: "PRIVMSG".to_string(),
                // The trailing parameter is not special inside itself.
                params: vec!["#a".to_string(), "hello :again".to_string()],
            })
        );

        // Too many parameters.
        let mut too_many = String::from("PRIVMSG");
        for index in 0..=MAX_PARAMS {
            too_many.push(' ');
            too_many.push(char::from(b'a' + index as u8));
        }
        assert_eq!(Message::parse(&too_many), Err(ParseError::TooManyParams));

        // A line above the cap.
        let too_long = format!("PING {}", "a".repeat(MAX_LINE_BYTES));
        assert_eq!(Message::parse(&too_long), Err(ParseError::TooLong));

        // Encoding refuses the same over-long line.
        let mut oversized = Message::new("PRIVMSG");
        oversized.params = vec!["#room".to_string(), "a".repeat(MAX_LINE_BYTES)];
        assert_eq!(oversized.encode(), Err(ParseError::TooLong));
    }

    #[test]
    fn invalid_utf8_is_handled_lossily_and_never_panics() {
        // The session reads bytes and converts with `from_utf8_lossy` before
        // parsing, so the same path is exercised here.
        let raw = b"@note=bad\xFF PING :ok";
        let line = String::from_utf8_lossy(raw);
        let message = Message::parse(&line).expect("lossy line parses");
        assert_eq!(message.command, "PING");
        assert_eq!(message.params, vec!["ok"]);
        assert!(
            message
                .tag("note")
                .is_some_and(|value| value.contains('\u{FFFD}'))
        );

        // Even a truncated multi-byte sequence becomes replacement characters
        // rather than a decoding panic.
        let raw = b"PRIVMSG #room :\xE2\x82";
        let line = String::from_utf8_lossy(raw);
        let message = Message::parse(&line).expect("lossy line parses");
        assert_eq!(message.params, vec!["#room", "\u{FFFD}"]);
    }
}
