//! Blob transfer.
//!
//! The wire still carries one whole blob per frame (`Op::PutBlob` and
//! `Op::GetBlob`), so [`BlobReader`] yields bounded chunks from the bytes the
//! daemon returned without allocating a second copy. A true chunked transfer
//! needs new wire ops and is deliberately not implemented in this slice.

use ovvc_core::{AttachmentId, BLOB_CHUNK_BYTES};

/// The content address of one blob.
pub type BlobId = AttachmentId;

/// The largest slice [`BlobReader::read_chunk`] returns.
pub const CHUNK_BYTES: usize = BLOB_CHUNK_BYTES;

/// A forward-only reader over one blob.
///
/// The bytes are owned by the reader, so a chunk borrows from it and a caller
/// copies only what it needs. Consuming slowly applies backpressure at the
/// caller's own pace; the SDK does not read another blob until this reader is
/// dropped.
#[derive(Debug)]
pub struct BlobReader {
    bytes: Vec<u8>,
    offset: usize,
}

impl BlobReader {
    pub(crate) fn new(bytes: Vec<u8>) -> Self {
        Self { bytes, offset: 0 }
    }

    /// The total size of the blob.
    pub fn len(&self) -> usize {
        self.bytes.len()
    }

    /// Whether the blob has no bytes.
    pub fn is_empty(&self) -> bool {
        self.bytes.is_empty()
    }

    /// Bytes not yet yielded.
    pub fn remaining(&self) -> usize {
        self.bytes.len().saturating_sub(self.offset)
    }

    /// The next chunk, at most [`CHUNK_BYTES`], or `None` at the end.
    pub fn read_chunk(&mut self) -> Option<&[u8]> {
        if self.offset >= self.bytes.len() {
            return None;
        }
        let end = (self.offset + CHUNK_BYTES).min(self.bytes.len());
        let chunk = &self.bytes[self.offset..end];
        self.offset = end;
        Some(chunk)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_reader_yields_the_blob_in_bounded_chunks() {
        let bytes = vec![7u8; CHUNK_BYTES + 11];
        let mut reader = BlobReader::new(bytes.clone());
        assert_eq!(reader.len(), bytes.len());
        assert_eq!(
            reader.read_chunk().map(|chunk| chunk.len()),
            Some(CHUNK_BYTES)
        );
        assert_eq!(reader.read_chunk().map(|chunk| chunk.len()), Some(11));
        assert!(reader.read_chunk().is_none());
        assert_eq!(reader.remaining(), 0);
    }
}
