//! Errors raised by the bundled redb-backed store.
//!
//! [`StoreError`] exists so the store can use `?` on redb's error types while
//! the [`Storage`](ovvc_core::Storage) trait stays backend-agnostic. Anything
//! that is not a domain error is preserved as a message in
//! [`CoreError::Backend`].

use ovvc_core::error::CoreError;

#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    #[error(transparent)]
    Core(#[from] CoreError),

    #[error("io error: {0}")]
    Io(#[from] std::io::Error),

    #[error("serialization error: {0}")]
    Postcard(#[from] postcard::Error),

    #[error("database error: {0}")]
    Database(#[from] redb::DatabaseError),

    #[error("transaction error: {0}")]
    Transaction(#[from] redb::TransactionError),

    #[error("table error: {0}")]
    Table(#[from] redb::TableError),

    #[error("storage error: {0}")]
    Storage(#[from] redb::StorageError),

    #[error("commit error: {0}")]
    Commit(#[from] redb::CommitError),
}

pub type Result<T> = std::result::Result<T, StoreError>;

impl From<StoreError> for CoreError {
    fn from(error: StoreError) -> Self {
        match error {
            StoreError::Core(error) => error,
            StoreError::Io(error) => CoreError::Io(error),
            StoreError::Postcard(error) => CoreError::Postcard(error),
            other => CoreError::Backend(other.to_string()),
        }
    }
}
