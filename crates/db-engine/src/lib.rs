//! `db-engine` — the embeddable database API.
//!
//! This is the public, **synchronous**, in-process surface that applications
//! (including the voice/messaging client's `client-core`) link against. It ties
//! `db-core` (storage) and `db-sql` (query frontend) together.
//!
//! Phase 0 establishes the API shape; statements parse but execution returns
//! [`DbError::Unimplemented`] until Phase 1a wires the planner to the storage
//! engine. Keeping the surface sync (callers wrap in `spawn_blocking`) keeps the
//! engine simple and maximally reusable.

use db_core::{DbError, Result};

/// A handle to an open database.
pub struct Database {
    // Phase 1a: holds the buffer pool, WAL, catalog, and MVCC manager.
    _private: (),
}

impl Database {
    /// Open (or create) a database at `path`.
    ///
    /// Phase 0: an in-memory placeholder that ignores `path`.
    pub fn open(_path: impl AsRef<std::path::Path>) -> Result<Self> {
        Ok(Database { _private: () })
    }

    /// Open a new session/connection to this database.
    pub fn connect(&self) -> Connection {
        Connection { _private: () }
    }
}

/// A session against a [`Database`]. Statements execute on a connection, and
/// transactions are scoped to it.
pub struct Connection {
    _private: (),
}

impl Connection {
    /// Execute a statement that returns no rows (DDL/DML).
    ///
    /// Phase 0: parses to validate syntax, then reports the executor is not yet
    /// implemented.
    pub fn execute(&self, sql: &str) -> Result<()> {
        db_sql::parse(sql).map_err(|e| DbError::Sql(e.to_string()))?;
        Err(DbError::Unimplemented(
            "execute: planner/executor (Phase 1a)",
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn open_connect_and_validate_sql() {
        let db = Database::open("ignored.db").unwrap();
        let conn = db.connect();
        // Valid SQL parses but execution is not yet implemented.
        match conn.execute("SELECT 1") {
            Err(DbError::Unimplemented(_)) => {}
            other => panic!("expected Unimplemented, got {other:?}"),
        }
        // Invalid SQL surfaces as a Sql error.
        assert!(matches!(
            conn.execute("NOT SQL AT ALL"),
            Err(DbError::Sql(_))
        ));
    }
}
