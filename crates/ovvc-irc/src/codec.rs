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
