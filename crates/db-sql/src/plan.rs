//! The logical plan — the bound, resolved representation the executor runs.
//!
//! Binding (in [`crate::bind`]) turns a parsed SQL statement plus a [`Catalog`]
//! into one of these. Column references are resolved to **indices**, literals to
//! [`Value`]s, so the executor needs no further name/type resolution.

use crate::catalog::Column;
use crate::value::Value;

/// A binary operator usable in a `WHERE` expression.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BinOp {
    Eq,
    NotEq,
    Lt,
    LtEq,
    Gt,
    GtEq,
    And,
    Or,
}

/// A scalar expression over a row (used for `WHERE` predicates).
#[derive(Debug, Clone, PartialEq)]
pub enum Expr {
    /// A reference to the i-th column of the scanned row.
    Column(usize),
    /// A constant.
    Literal(Value),
    /// A binary operation.
    Binary {
        op: BinOp,
        left: Box<Expr>,
        right: Box<Expr>,
    },
}

/// An aggregate function (no `AVG` yet — it would need a float type).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AggFunc {
    Count,
    Sum,
    Min,
    Max,
    Avg,
}

/// One aggregate to compute: the function and its argument column (`None` for
/// `COUNT(*)`).
#[derive(Debug, Clone)]
pub struct AggSpec {
    pub func: AggFunc,
    pub column: Option<usize>,
}

/// One item in an aggregate query's output list.
#[derive(Debug, Clone)]
pub enum OutputItem {
    /// A grouping column, by table-column index.
    Column(usize),
    /// An aggregate expression.
    Agg(AggSpec),
}

/// A bound statement ready for execution.
#[derive(Debug, Clone)]
pub enum Plan {
    /// `CREATE TABLE name (cols...)`.
    CreateTable { name: String, columns: Vec<Column> },
    /// `CREATE INDEX name ON table(column)` — a unique B+tree index on one column.
    CreateIndex {
        name: String,
        table: String,
        column: usize,
    },
    /// `INSERT INTO table VALUES (...)` — rows are pre-evaluated, type-checked
    /// constants in table-column order.
    Insert {
        table: String,
        rows: Vec<Vec<Value>>,
    },
    /// `SELECT projection FROM table [WHERE filter] [ORDER BY ...] [LIMIT n]`.
    Select {
        table: String,
        /// Indices of the columns to output.
        projection: Vec<usize>,
        /// Output column names (for headers), parallel to `projection`.
        output_names: Vec<String>,
        /// Optional `WHERE` predicate.
        filter: Option<Expr>,
        /// `ORDER BY` keys as `(table_column_index, ascending)`, most significant
        /// first. Empty means unordered.
        order_by: Vec<(usize, bool)>,
        /// Optional `LIMIT` (max rows to return).
        limit: Option<usize>,
    },
    /// `SELECT <group cols + aggregates> FROM table [WHERE f] [GROUP BY cols]`.
    Aggregate {
        table: String,
        /// Grouping columns (empty = a single group over the whole table).
        group_by: Vec<usize>,
        /// Output items in select-list order (group columns and aggregates).
        items: Vec<OutputItem>,
        output_names: Vec<String>,
        filter: Option<Expr>,
    },
    /// Two-table inner join. The executor concatenates each matching left+right
    /// row and applies `filter` (the merged `ON` + `WHERE`) over the combined row.
    Join {
        left_table: String,
        right_table: String,
        /// Number of columns in the left table (where the right's columns begin).
        left_cols: usize,
        /// Output column indices into the combined (left ++ right) row.
        projection: Vec<usize>,
        output_names: Vec<String>,
        filter: Option<Expr>,
    },
    /// `DELETE FROM table [WHERE filter]`.
    Delete { table: String, filter: Option<Expr> },
    /// `UPDATE table SET col = expr, ... [WHERE filter]`.
    Update {
        table: String,
        /// `(column_index, value_expr)` assignments.
        assignments: Vec<(usize, Expr)>,
        filter: Option<Expr>,
    },
    /// `BEGIN` / `START TRANSACTION`.
    Begin,
    /// `COMMIT`.
    Commit,
    /// `ROLLBACK`.
    Rollback,
}
