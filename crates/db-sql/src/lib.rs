//! `db-sql` — the SQL frontend.
//!
//! Pipeline (built out in Phase 1a): **parse** (via `sqlparser`) → **bind**
//! (resolve names/types against the catalog) → **logical plan** → **rule-based
//! optimizer** → **physical plan**.
//!
//! We deliberately reuse `sqlparser` rather than hand-rolling a SQL parser — that
//! is months of undifferentiated work. The interesting, hand-built parts are the
//! binder, planner, optimizer, and executor. [`parse`] is the swappable seam:
//! downstream code should depend on our own plan types, never on the raw AST.

pub mod bind;
pub mod catalog;
pub mod plan;
pub mod value;

pub use bind::{bind, bind_sql, SqlError};
pub use catalog::{Catalog, Column, IndexSchema, TableSchema};
pub use plan::{
    AggFunc, AggSpec, BinOp, Expr, JoinKind, JoinSource, JoinStep, JoinTable, OutputItem, Plan,
};
pub use value::{decode_row, encode_row, CodecError, DataType, Value};

use sqlparser::dialect::GenericDialect;
use sqlparser::parser::{Parser, ParserError};

/// Parse a SQL string into the `sqlparser` AST.
///
/// This is the single point where the external parser is invoked, keeping it
/// swappable if we ever need custom syntax or our own parser.
pub fn parse(sql: &str) -> Result<Vec<sqlparser::ast::Statement>, ParserError> {
    Parser::parse_sql(&GenericDialect {}, sql)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_basic_select() {
        let stmts = parse("SELECT id, name FROM users WHERE id = 1").unwrap();
        assert_eq!(stmts.len(), 1);
    }

    #[test]
    fn parses_create_and_insert() {
        let stmts =
            parse("CREATE TABLE t (id INT, name TEXT); INSERT INTO t VALUES (1, 'a')").unwrap();
        assert_eq!(stmts.len(), 2);
    }

    #[test]
    fn rejects_garbage() {
        assert!(parse("SELEKT nonsense FROM").is_err());
    }
}
