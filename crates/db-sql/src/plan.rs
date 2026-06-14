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

/// How two relations are combined in a join.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JoinKind {
    /// Only rows that match the `ON` predicate (a `CROSS JOIN` is `Inner` with no `ON`).
    Inner,
    /// All left rows; unmatched right side is `NULL`-padded.
    Left,
    /// All right rows; unmatched left side is `NULL`-padded.
    Right,
    /// All rows from both sides; unmatched cells are `NULL`-padded.
    Full,
}

/// One relation in a join's `FROM` list.
#[derive(Debug, Clone)]
pub struct JoinTable {
    /// The catalog table name to scan.
    pub name: String,
    /// Number of columns this table contributes to the combined row.
    pub width: usize,
}

/// One join after the first table: how to attach the next [`JoinTable`].
#[derive(Debug, Clone)]
pub struct JoinStep {
    pub kind: JoinKind,
    /// `ON` predicate, resolved against the combined `(left-so-far ++ this table)`
    /// row. `None` for a cross/comma join. Kept separate from the query's `WHERE`
    /// so outer joins null-pad correctly.
    pub on: Option<Expr>,
}

/// A multi-way join `FROM` source. `tables[0]` is the leftmost relation; each
/// `steps[i]` joins `tables[i + 1]` onto the rows built so far, so
/// `steps.len() == tables.len() - 1`. Column references everywhere downstream
/// index into the concatenated `(tables[0] ++ tables[1] ++ ...)` row.
#[derive(Debug, Clone)]
pub struct JoinSource {
    pub tables: Vec<JoinTable>,
    pub steps: Vec<JoinStep>,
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
    /// `SELECT [DISTINCT] projection FROM table [WHERE filter] [ORDER BY ...] [LIMIT n]`.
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
        /// `SELECT DISTINCT` — deduplicate output rows.
        distinct: bool,
    },
    /// `SELECT [DISTINCT] <group cols + aggregates> FROM table [WHERE f] [GROUP BY cols]`.
    Aggregate {
        table: String,
        /// Grouping columns (empty = a single group over the whole table).
        group_by: Vec<usize>,
        /// Output items in select-list order (group columns and aggregates).
        items: Vec<OutputItem>,
        output_names: Vec<String>,
        filter: Option<Expr>,
        distinct: bool,
    },
    /// `SELECT [DISTINCT] projection FROM <join> [WHERE filter] [ORDER BY ...] [LIMIT n]`.
    /// The executor materializes the join (applying each step's `ON`), then applies
    /// `filter` (the `WHERE`) over the combined row.
    Join {
        source: JoinSource,
        /// Output column indices into the combined row.
        projection: Vec<usize>,
        output_names: Vec<String>,
        filter: Option<Expr>,
        /// `ORDER BY` keys as `(combined_column_index, ascending)`.
        order_by: Vec<(usize, bool)>,
        limit: Option<usize>,
        distinct: bool,
    },
    /// `SELECT <group cols + aggregates> FROM <join> [WHERE f] [GROUP BY cols]` —
    /// aggregation over a materialized join.
    JoinAggregate {
        source: JoinSource,
        group_by: Vec<usize>,
        items: Vec<OutputItem>,
        output_names: Vec<String>,
        filter: Option<Expr>,
        distinct: bool,
    },
    /// `SHOW TABLES` — list the names of all user tables.
    ShowTables,
    /// `SHOW COLUMNS FROM table` / `DESCRIBE table` — list a table's columns and types.
    ShowColumns { table: String },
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
