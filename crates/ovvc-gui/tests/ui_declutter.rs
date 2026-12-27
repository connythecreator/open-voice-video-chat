//! The window must not leak cryptographic or transport internals, even at
//! Expert. Detailed facts belong to the daemon log.
//!
//! This scans the non-test string literals in `src/`, so protocol field names
//! such as `key_epoch` are not mistaken for UI copy. Comments are ignored
//! because they may name what was removed.

use std::fs;
use std::path::{Path, PathBuf};

/// Every word or fragment that used to be shown and must not come back.
const FORBIDDEN: [&str; 18] = [
    "e2ee",
    "epoch",
    "net:online",
    "net:offline",
    "identity key",
    "peer-to-peer",
    "signed logs",
    "tui",
    "trust signed",
    "rtt=",
    "lost=",
    "relay=",
    "sealed per packet",
    "fingerprint",
    "key schedule",
    "x25519",
    "ml-kem",
    "hybrid",
];

fn rust_sources(dir: &Path, out: &mut Vec<PathBuf>) {
    let entries = fs::read_dir(dir).unwrap_or_else(|error| panic!("read {dir:?}: {error}"));
    for entry in entries {
        let path = entry.expect("directory entry").path();
        if path.is_dir() {
            rust_sources(&path, out);
        } else if path.extension().is_some_and(|extension| extension == "rs") {
            out.push(path);
        }
    }
}

/// Return the contents of every string literal in `source`. Rust identifiers
/// and comments stay out, so `audio.e2ee` is not UI copy and a comment may say
/// what was removed.
fn string_literals(source: &str) -> Vec<String> {
    let bytes = source.as_bytes();
    let mut out = Vec::new();
    let mut index = 0;
    while index < bytes.len() {
        // Line comments and doc comments.
        if bytes[index] == b'/' && index + 1 < bytes.len() && bytes[index + 1] == b'/' {
            while index < bytes.len() && bytes[index] != b'\n' {
                index += 1;
            }
            continue;
        }
        // Block comments.
        if bytes[index] == b'/' && index + 1 < bytes.len() && bytes[index + 1] == b'*' {
            index += 2;
            while index + 1 < bytes.len() && !(bytes[index] == b'*' && bytes[index + 1] == b'/') {
                index += 1;
            }
            index = (index + 2).min(bytes.len());
            continue;
        }
        // Character literals and lifetimes.
        if bytes[index] == b'\'' {
            let mut cursor = index + 1;
            if cursor < bytes.len() && bytes[cursor] == b'\\' {
                cursor += 2;
            } else {
                cursor += 1;
            }
            if cursor < bytes.len() && bytes[cursor] == b'\'' {
                index = cursor + 1;
            } else {
                index += 1;
            }
            continue;
        }
        // Raw strings: r"..." and r#"..."#.
        if bytes[index] == b'r'
            && index + 1 < bytes.len()
            && (bytes[index + 1] == b'"' || bytes[index + 1] == b'#')
        {
            let mut cursor = index + 1;
            let mut hashes = 0;
            while cursor < bytes.len() && bytes[cursor] == b'#' {
                hashes += 1;
                cursor += 1;
            }
            if cursor < bytes.len() && bytes[cursor] == b'"' {
                cursor += 1;
                let start = cursor;
                let mut end = None;
                while cursor < bytes.len() {
                    if bytes[cursor] == b'"' {
                        let mut after = cursor + 1;
                        let mut seen = 0;
                        while after < bytes.len() && bytes[after] == b'#' && seen < hashes {
                            seen += 1;
                            after += 1;
                        }
                        if seen == hashes {
                            end = Some((cursor, after));
                            break;
                        }
                    }
                    cursor += 1;
                }
                match end {
                    Some((close, after)) => {
                        out.push(String::from_utf8_lossy(&bytes[start..close]).into_owned());
                        index = after;
                    }
                    None => index = bytes.len(),
                }
                continue;
            }
        }
        // Normal strings, including `b"..."` and format strings.
        if bytes[index] == b'"' {
            index += 1;
            let mut literal = String::new();
            while index < bytes.len() {
                match bytes[index] {
                    b'\\' => {
                        index += 1;
                        if index < bytes.len() {
                            literal.push(match bytes[index] {
                                b'n' => '\n',
                                b't' => '\t',
                                b'r' => '\r',
                                other => other as char,
                            });
                            index += 1;
                        }
                    }
                    b'"' => {
                        index += 1;
                        break;
                    }
                    b'\n' => {
                        index += 1;
                        break;
                    }
                    other => {
                        literal.push(other as char);
                        index += 1;
                    }
                }
            }
            out.push(literal);
            continue;
        }
        index += 1;
    }
    out
}

/// The production portion of a file: everything before its trailing
/// `#[cfg(test)] mod ...` block. Test modules may build fixtures with protocol
/// field names and quote the old copy while checking that it is gone.
fn production_source(source: &str) -> &str {
    let mut offset = 0;
    let mut cfg_start = None;
    for line in source.split_inclusive('\n') {
        let trimmed = line.trim();
        if let Some(start) = cfg_start {
            if trimmed.is_empty() {
                offset += line.len();
                continue;
            }
            if trimmed.starts_with("mod ") || trimmed.starts_with("pub mod ") {
                return &source[..start];
            }
            cfg_start = None;
        }
        if trimmed == "#[cfg(test)]" {
            cfg_start = Some(offset);
        }
        offset += line.len();
    }
    source
}

#[test]
fn the_gui_sources_never_show_crypto_or_transport_internals() {
    let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut files = Vec::new();
    rust_sources(&src, &mut files);
    assert!(!files.is_empty(), "no GUI sources found under {src:?}");

    for file in files {
        let source =
            fs::read_to_string(&file).unwrap_or_else(|error| panic!("read {file:?}: {error}"));
        for literal in string_literals(production_source(&source)) {
            let lower = literal.to_lowercase();
            for term in FORBIDDEN {
                assert!(
                    !lower.contains(term),
                    "{file:?} still has UI copy containing {term:?}: {literal:?}"
                );
            }
        }
    }
}
