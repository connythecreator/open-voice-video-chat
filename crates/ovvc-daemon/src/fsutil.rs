//! Filesystem helpers shared by the daemon's small persisted files.
//!
//! Both the notification settings and the peer-network intent are rewritten
//! whole, so a crash part-way through must leave the previous record readable
//! rather than a truncated one.

use std::fs::{self, File};
use std::io::{self, Write};
use std::path::Path;

/// Write `bytes` to `path` atomically.
///
/// The data goes to a sibling temporary file, is flushed to disk, and is then
/// renamed over the destination. A crash leaves either the previous file or
/// the complete new one, never a half-written record.
pub(crate) fn write_atomic(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let temporary = path.with_extension("tmp");
    let written = (|| {
        let mut file = File::create(&temporary)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        fs::rename(&temporary, path)
    })();
    if written.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    written
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_write_replaces_the_file_and_leaves_no_temporary() {
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join("state.json");
        write_atomic(&path, b"first").expect("first write");
        assert_eq!(fs::read(&path).expect("read"), b"first");

        write_atomic(&path, b"second").expect("second write");
        assert_eq!(fs::read(&path).expect("read"), b"second");
        assert!(
            !path.with_extension("tmp").exists(),
            "the temporary file outlived the rename"
        );
    }
}
