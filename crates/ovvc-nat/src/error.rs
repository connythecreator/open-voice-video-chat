//! Errors shared by the traversal layers.

use std::io;

/// Anything that can stop a traversal attempt.
#[derive(Debug, thiserror::Error)]
pub enum NatError {
    #[error("I/O: {0}")]
    Io(#[from] io::Error),
    #[error("protocol: {0}")]
    Protocol(&'static str),
    #[error("timed out")]
    Timeout,
    #[error("no direct path")]
    NoPath,
    #[error("unsupported: {0}")]
    Unsupported(&'static str),
}

pub type Result<T> = std::result::Result<T, NatError>;
