//! `db-core` — the storage engine internals.
//!
//! This crate is **synchronous** and free of networking. It is the foundation
//! that `db-sql` and `db-engine` build upon. The layers (built in Phase 1a) are:
//!
//! - [`page`]   — fixed-size page primitives (the unit of disk I/O & buffering)
//! - [`disk`]     — disk manager: positioned page I/O + the file meta page
//! - [`buffer`]   — buffer pool with Clock/Second-Chance eviction
//! - [`wal`]      — write-ahead log (record format, LSN-as-offset, torn-tail safe)
//! - [`recovery`] — ARIES crash recovery (analysis → redo → undo with CLRs)
//! - `btree`      — B+tree access method (Phase 1a)
//! - `mvcc`       — multi-version concurrency control / Snapshot Isolation (Phase 1a)
//!
//! See `docs/ARCHITECTURE.md` and `docs/adr/` for the design rationale.

pub mod btree;
pub mod buffer;
pub mod disk;
pub mod error;
pub mod heap;
pub mod page;
pub mod recovery;
pub mod wal;

pub use buffer::{BufferPool, PageGuard};
pub use disk::DiskManager;
pub use error::{DbError, Result};
pub use heap::RecordId;
pub use page::{Page, PageId, PAGE_SIZE};
pub use recovery::RecoverableStore;
pub use wal::{LogRecord, Lsn, Wal};
