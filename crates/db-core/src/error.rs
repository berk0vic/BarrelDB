//! Engine-core error type.

use thiserror::Error;

/// Errors produced by the storage engine core.
#[derive(Debug, Error)]
pub enum DbError {
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),

    #[error("page {0} is out of bounds")]
    PageOutOfBounds(u64),

    #[error("corrupt data: {0}")]
    Corruption(String),

    #[error("buffer pool exhausted: all frames are pinned")]
    BufferPoolExhausted,

    #[error("duplicate key in unique index")]
    DuplicateKey,

    #[error("sql error: {0}")]
    Sql(String),

    #[error("not yet implemented: {0}")]
    Unimplemented(&'static str),
}

/// Convenient result alias for engine-core operations.
pub type Result<T> = std::result::Result<T, DbError>;
