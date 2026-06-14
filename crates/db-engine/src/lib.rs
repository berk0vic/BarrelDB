//! `db-engine` — the embeddable relational database.
//!
//! Ties [`db_core`]'s crash-recoverable storage to [`db_sql`]'s parser/binder
//! and a small **volcano** (iterator-style) executor. The public surface is
//! [`Database`]: open it, then `execute` SQL.
//!
//! Tables are heap files (see `db_core::heap`) whose every mutation is WAL-logged,
//! so committed data survives crashes (verified by the recovery tests in
//! `db-core`). Unique B+tree secondary indexes accelerate `col = <int>` lookups.
//! Transactions are explicit (`BEGIN`/`COMMIT`/`ROLLBACK`) or autocommit per
//! statement; atomicity and durability come from the ARIES layer underneath.
//! (Concurrent MVCC snapshot isolation across multiple connections is future work
//! — the engine is currently single-connection.)

mod catalog_store;
mod eval;

use db_core::recovery::RecoverableStore;
use db_core::{btree, heap, DbError, RecordId};
use db_sql::{
    bind, decode_row, encode_row, parse, AggFunc, AggSpec, Catalog, Expr, IndexSchema, JoinKind,
    JoinSource, OutputItem, Plan, TableSchema, Value,
};
use std::collections::{HashMap, HashSet};
use std::path::Path;

// Re-export the value type so embedders depend only on `db-engine`.
pub use db_sql::Value as SqlValue;

/// Pack a record location into the `u64` value stored in a B+tree index.
fn pack_rid(rid: RecordId) -> u64 {
    (rid.page << 16) | rid.slot as u64
}
fn unpack_rid(v: u64) -> RecordId {
    RecordId {
        page: v >> 16,
        slot: (v & 0xFFFF) as u16,
    }
}

/// Find a usable index equality `column == <int literal>` at the top level of a
/// predicate (directly or as a conjunct of `AND`). Returns `(column, key)`.
fn index_equality(expr: &Expr) -> Option<(usize, i64)> {
    match expr {
        Expr::Binary { op, left, right } => match op {
            db_sql::BinOp::Eq => match (left.as_ref(), right.as_ref()) {
                (Expr::Column(c), Expr::Literal(Value::Int(k))) => Some((*c, *k)),
                (Expr::Literal(Value::Int(k)), Expr::Column(c)) => Some((*c, *k)),
                _ => None,
            },
            db_sql::BinOp::And => index_equality(left).or_else(|| index_equality(right)),
            _ => None,
        },
        _ => None,
    }
}

/// Accumulator for one aggregate over a group.
#[derive(Default)]
struct AggAccum {
    count: u64,
    i_sum: i64,
    f_sum: f64,
    saw_int: bool,
    saw_float: bool,
    avg_sum: f64,
    avg_n: u64,
    min: Option<Value>,
    max: Option<Value>,
}

impl AggAccum {
    fn new() -> Self {
        Self::default()
    }

    fn update(&mut self, spec: &AggSpec, row: &[Value]) {
        match spec.func {
            AggFunc::Count => match spec.column {
                Some(c) if matches!(row[c], Value::Null) => {} // COUNT(col) skips NULLs
                _ => self.count += 1,
            },
            AggFunc::Sum => match spec.column.map(|c| &row[c]) {
                Some(Value::Int(v)) => {
                    self.i_sum += *v;
                    self.saw_int = true;
                }
                Some(Value::Float(v)) => {
                    self.f_sum += *v;
                    self.saw_float = true;
                }
                _ => {}
            },
            AggFunc::Avg => match spec.column.map(|c| &row[c]) {
                Some(Value::Int(v)) => {
                    self.avg_sum += *v as f64;
                    self.avg_n += 1;
                }
                Some(Value::Float(v)) => {
                    self.avg_sum += *v;
                    self.avg_n += 1;
                }
                _ => {}
            },
            AggFunc::Min => {
                if let Some(c) = spec.column {
                    self.fold(&row[c], true);
                }
            }
            AggFunc::Max => {
                if let Some(c) = spec.column {
                    self.fold(&row[c], false);
                }
            }
        }
    }

    fn fold(&mut self, v: &Value, is_min: bool) {
        if matches!(v, Value::Null) {
            return;
        }
        let slot = if is_min { &mut self.min } else { &mut self.max };
        let want = if is_min {
            std::cmp::Ordering::Less
        } else {
            std::cmp::Ordering::Greater
        };
        match slot {
            None => *slot = Some(v.clone()),
            Some(cur) if eval::order_cmp(v, cur) == want => *slot = Some(v.clone()),
            _ => {}
        }
    }

    fn finish(&self, spec: &AggSpec) -> Value {
        match spec.func {
            AggFunc::Count => Value::Int(self.count as i64),
            AggFunc::Sum => {
                if self.saw_float {
                    Value::Float(self.f_sum + self.i_sum as f64)
                } else if self.saw_int {
                    Value::Int(self.i_sum)
                } else {
                    Value::Null
                }
            }
            AggFunc::Avg => {
                if self.avg_n > 0 {
                    Value::Float(self.avg_sum / self.avg_n as f64)
                } else {
                    Value::Null
                }
            }
            AggFunc::Min => self.min.clone().unwrap_or(Value::Null),
            AggFunc::Max => self.max.clone().unwrap_or(Value::Null),
        }
    }
}

/// Errors surfaced by the engine.
#[derive(Debug, thiserror::Error)]
pub enum EngineError {
    #[error(transparent)]
    Core(#[from] db_core::DbError),
    #[error(transparent)]
    Bind(#[from] db_sql::SqlError),
    #[error(transparent)]
    Codec(#[from] db_sql::CodecError),
    #[error("parse error: {0}")]
    Parse(String),
    #[error("table already exists: {0}")]
    TableExists(String),
    #[error("unknown table: {0}")]
    UnknownTable(String),
    #[error("unique constraint violated: duplicate value in indexed column")]
    DuplicateIndexKey,
    #[error("unsupported: {0}")]
    Unsupported(String),
    #[error("catalog is too large to fit on one page")]
    CatalogTooLarge,
    #[error("corrupt catalog: {0}")]
    CatalogCorrupt(String),
}

/// The result of executing one statement.
#[derive(Debug, PartialEq)]
pub enum Outcome {
    /// `CREATE TABLE` succeeded.
    CreateTable { name: String },
    /// `INSERT` added `count` rows.
    Insert { count: usize },
    /// `DELETE` removed `count` rows.
    Delete { count: usize },
    /// `UPDATE` modified `count` rows.
    Update { count: usize },
    /// `SELECT` produced rows under the given column headers.
    Select {
        columns: Vec<String>,
        rows: Vec<Vec<Value>>,
    },
    /// `BEGIN` started a transaction.
    Begin,
    /// `COMMIT` committed the active transaction.
    Commit,
    /// `ROLLBACK` rolled back the active transaction.
    Rollback,
}

/// An open relational database backed by a file + write-ahead log.
pub struct Database {
    store: RecoverableStore,
    catalog: Catalog,
    /// The active explicit transaction (from `BEGIN`), if any. When `None`,
    /// each statement runs in its own autocommit transaction.
    current_txn: Option<u64>,
    /// Catalog snapshot taken at `BEGIN`, restored on `ROLLBACK`.
    catalog_at_begin: Option<Catalog>,
}

impl Database {
    /// Open (creating if necessary) the database at `db_path` with log `log_path`,
    /// running crash recovery on an existing database.
    pub fn open(
        db_path: impl AsRef<Path>,
        log_path: impl AsRef<Path>,
    ) -> Result<Self, EngineError> {
        let mut store = RecoverableStore::open(db_path, log_path)?;
        let catalog = if store.page_count() <= 1 {
            // Fresh database: allocate the catalog page and write an empty catalog.
            let cp = store.allocate()?;
            debug_assert_eq!(cp, catalog_store::CATALOG_PAGE);
            let txn = store.begin()?;
            catalog_store::save(&mut store, txn, &Catalog::new())?;
            store.commit(txn)?;
            Catalog::new()
        } else {
            store.recover()?;
            catalog_store::load(&mut store)?
        };
        Ok(Database {
            store,
            catalog,
            current_txn: None,
            catalog_at_begin: None,
        })
    }

    /// Whether an explicit (`BEGIN`) transaction is currently open.
    pub fn in_transaction(&self) -> bool {
        self.current_txn.is_some()
    }

    /// The current catalog (schema metadata).
    pub fn catalog(&self) -> &Catalog {
        &self.catalog
    }

    /// Flush buffered pages to disk (a clean-shutdown checkpoint).
    pub fn checkpoint(&mut self) -> Result<(), EngineError> {
        self.store.checkpoint()?;
        Ok(())
    }

    /// Parse and execute one or more `;`-separated statements, returning an
    /// [`Outcome`] per statement.
    ///
    /// Outside an explicit `BEGIN`, each statement runs in its own autocommit
    /// transaction. Within `BEGIN`…`COMMIT`, all statements share one transaction
    /// and are atomic; `ROLLBACK` (or any statement error) undoes the whole
    /// transaction via the WAL. Statements are bound against the catalog as
    /// evolved by preceding statements (with uncommitted DDL reverted on rollback).
    pub fn execute(&mut self, sql: &str) -> Result<Vec<Outcome>, EngineError> {
        let stmts = parse(sql).map_err(|e| EngineError::Parse(e.to_string()))?;
        let mut outcomes = Vec::with_capacity(stmts.len());
        for stmt in &stmts {
            let plan = bind(stmt, &self.catalog).map_err(|e| {
                self.abort_current_on_error();
                EngineError::from(e)
            })?;
            let out = match plan {
                Plan::Begin => self.begin_txn()?,
                Plan::Commit => self.commit_txn()?,
                Plan::Rollback => self.rollback_txn()?,
                other => {
                    let (txn, autocommit) = self.stmt_txn()?;
                    match self.run_plan(other, txn) {
                        Ok(o) => {
                            if autocommit {
                                self.store.commit(txn)?;
                            }
                            o
                        }
                        Err(e) => {
                            if autocommit {
                                let _ = self.store.abort(txn);
                            } else {
                                self.abort_current_on_error();
                            }
                            return Err(e);
                        }
                    }
                }
            };
            outcomes.push(out);
        }
        Ok(outcomes)
    }

    fn begin_txn(&mut self) -> Result<Outcome, EngineError> {
        if self.current_txn.is_some() {
            return Err(EngineError::Unsupported(
                "nested transactions are not supported".into(),
            ));
        }
        self.current_txn = Some(self.store.begin()?);
        self.catalog_at_begin = Some(self.catalog.clone());
        Ok(Outcome::Begin)
    }

    fn commit_txn(&mut self) -> Result<Outcome, EngineError> {
        match self.current_txn.take() {
            Some(txn) => {
                self.store.commit(txn)?;
                self.catalog_at_begin = None;
                Ok(Outcome::Commit)
            }
            None => Err(EngineError::Unsupported(
                "COMMIT without an active transaction".into(),
            )),
        }
    }

    fn rollback_txn(&mut self) -> Result<Outcome, EngineError> {
        match self.current_txn.take() {
            Some(txn) => {
                self.store.abort(txn)?;
                if let Some(cat) = self.catalog_at_begin.take() {
                    self.catalog = cat;
                }
                Ok(Outcome::Rollback)
            }
            None => Err(EngineError::Unsupported(
                "ROLLBACK without an active transaction".into(),
            )),
        }
    }

    /// After an error inside an explicit transaction, abort it and restore the
    /// catalog (the transaction is dead and must be rolled back).
    fn abort_current_on_error(&mut self) {
        if let Some(txn) = self.current_txn.take() {
            let _ = self.store.abort(txn);
            if let Some(cat) = self.catalog_at_begin.take() {
                self.catalog = cat;
            }
        }
    }

    /// The transaction to run the next statement under: the open explicit
    /// transaction, or a fresh autocommit one (the `bool` is `true` for autocommit).
    fn stmt_txn(&mut self) -> Result<(u64, bool), EngineError> {
        match self.current_txn {
            Some(txn) => Ok((txn, false)),
            None => Ok((self.store.begin()?, true)),
        }
    }

    /// Execute one bound statement under transaction `txn`. Does **not** commit;
    /// the caller manages the transaction lifecycle. Catalog changes are written
    /// within `txn` and reflected in memory immediately (reverted on rollback).
    fn run_plan(&mut self, plan: Plan, txn: u64) -> Result<Outcome, EngineError> {
        match plan {
            Plan::CreateTable { name, columns } => {
                if self.catalog.get(&name).is_some() {
                    return Err(EngineError::TableExists(name));
                }
                let page = self.store.allocate()?;
                heap::format_page(&mut self.store, txn, page)?;
                let mut new_cat = self.catalog.clone();
                new_cat.add(TableSchema {
                    name: name.clone(),
                    columns,
                    first_page: page,
                    last_page: page,
                    indexes: Vec::new(),
                });
                catalog_store::save(&mut self.store, txn, &new_cat)?;
                self.catalog = new_cat;
                Ok(Outcome::CreateTable { name })
            }

            Plan::CreateIndex {
                name,
                table,
                column,
            } => self.run_create_index(name, table, column, txn),

            Plan::Insert { table, rows } => self.run_insert(table, rows, txn),

            Plan::Aggregate {
                table,
                group_by,
                items,
                output_names,
                filter,
                distinct,
            } => self.run_aggregate(table, group_by, items, output_names, filter, distinct),

            Plan::Join {
                source,
                projection,
                output_names,
                filter,
                order_by,
                limit,
                distinct,
            } => self.run_join(
                source,
                projection,
                output_names,
                filter,
                order_by,
                limit,
                distinct,
            ),

            Plan::JoinAggregate {
                source,
                group_by,
                items,
                output_names,
                filter,
                distinct,
            } => self.run_join_aggregate(source, group_by, items, output_names, filter, distinct),

            Plan::ShowTables => Ok(self.run_show_tables()),

            Plan::ShowColumns { table } => self.run_show_columns(table),

            Plan::Delete { table, filter } => self.run_delete(table, filter, txn),

            Plan::Update {
                table,
                assignments,
                filter,
            } => self.run_update(table, assignments, filter, txn),

            Plan::Select {
                table,
                projection,
                output_names,
                filter,
                order_by,
                limit,
                distinct,
            } => self.run_select(table, projection, output_names, filter, order_by, limit, distinct),

            Plan::Begin | Plan::Commit | Plan::Rollback => {
                unreachable!("transaction-control plans are handled in execute()")
            }
        }
    }

    /// `SHOW TABLES` — one row per user table, sorted by name.
    fn run_show_tables(&self) -> Outcome {
        let mut names: Vec<String> = self.catalog.tables.iter().map(|t| t.name.clone()).collect();
        names.sort();
        Outcome::Select {
            columns: vec!["table".to_string()],
            rows: names.into_iter().map(|n| vec![Value::Text(n)]).collect(),
        }
    }

    /// `SHOW COLUMNS FROM t` / `DESCRIBE t` — one row per column: `(column, type)`.
    fn run_show_columns(&self, table: String) -> Result<Outcome, EngineError> {
        let schema = self
            .catalog
            .get(&table)
            .ok_or_else(|| EngineError::UnknownTable(table.clone()))?;
        let rows = schema
            .columns
            .iter()
            .map(|c| vec![Value::Text(c.name.clone()), Value::Text(c.ty.to_string())])
            .collect();
        Ok(Outcome::Select {
            columns: vec!["column".to_string(), "type".to_string()],
            rows,
        })
    }

    fn run_create_index(
        &mut self,
        name: String,
        table: String,
        column: usize,
        txn: u64,
    ) -> Result<Outcome, EngineError> {
        let (types, first) = {
            let schema = self
                .catalog
                .get(&table)
                .ok_or_else(|| EngineError::UnknownTable(table.clone()))?;
            (schema.column_types(), schema.first_page)
        };
        let root = btree::create(&mut self.store, txn)?;

        // Populate the index from existing rows (NULLs are not indexed).
        let records = heap::scan(&mut self.store, first)?;
        for (rid, bytes) in records {
            let row = decode_row(&bytes, &types)?;
            if let Value::Int(k) = row[column] {
                btree::insert(&mut self.store, txn, root, k, pack_rid(rid))
                    .map_err(map_index_err)?;
            }
        }

        let mut new_cat = self.catalog.clone();
        new_cat.get_mut(&table).unwrap().indexes.push(IndexSchema {
            name,
            column,
            root_page: root,
        });
        catalog_store::save(&mut self.store, txn, &new_cat)?;
        self.catalog = new_cat;
        Ok(Outcome::CreateTable { name: table })
    }

    fn run_insert(
        &mut self,
        table: String,
        rows: Vec<Vec<Value>>,
        txn: u64,
    ) -> Result<Outcome, EngineError> {
        let (orig_last, indexes) = {
            let schema = self
                .catalog
                .get(&table)
                .ok_or_else(|| EngineError::UnknownTable(table.clone()))?;
            (schema.last_page, schema.indexes.clone())
        };
        let mut last = orig_last;
        let count = rows.len();
        for row in &rows {
            let bytes = encode_row(row);
            let (rid, new_last) = heap::insert(&mut self.store, txn, last, &bytes)?;
            if let Some(np) = new_last {
                last = np;
            }
            // Maintain each index (skip NULL keys).
            for ix in &indexes {
                if let Value::Int(k) = row[ix.column] {
                    btree::insert(&mut self.store, txn, ix.root_page, k, pack_rid(rid))
                        .map_err(map_index_err)?;
                }
            }
        }
        if last != orig_last {
            let mut new_cat = self.catalog.clone();
            new_cat.get_mut(&table).unwrap().last_page = last;
            catalog_store::save(&mut self.store, txn, &new_cat)?;
            self.catalog = new_cat;
        }
        Ok(Outcome::Insert { count })
    }

    fn run_delete(
        &mut self,
        table: String,
        filter: Option<Expr>,
        txn: u64,
    ) -> Result<Outcome, EngineError> {
        let (types, first, indexes) = {
            let schema = self
                .catalog
                .get(&table)
                .ok_or_else(|| EngineError::UnknownTable(table.clone()))?;
            (
                schema.column_types(),
                schema.first_page,
                schema.indexes.clone(),
            )
        };
        let mut count = 0;
        for (rid, bytes) in heap::scan(&mut self.store, first)? {
            let row = decode_row(&bytes, &types)?;
            let matches = filter
                .as_ref()
                .is_none_or(|e| eval::eval(e, &row).is_truthy());
            if matches {
                heap::delete(&mut self.store, txn, rid)?;
                for ix in &indexes {
                    if let Value::Int(k) = row[ix.column] {
                        btree::delete(&mut self.store, txn, ix.root_page, k)?;
                    }
                }
                count += 1;
            }
        }
        Ok(Outcome::Delete { count })
    }

    fn run_update(
        &mut self,
        table: String,
        assignments: Vec<(usize, Expr)>,
        filter: Option<Expr>,
        txn: u64,
    ) -> Result<Outcome, EngineError> {
        let (types, first, orig_last, indexes) = {
            let schema = self
                .catalog
                .get(&table)
                .ok_or_else(|| EngineError::UnknownTable(table.clone()))?;
            (
                schema.column_types(),
                schema.first_page,
                schema.last_page,
                schema.indexes.clone(),
            )
        };
        let mut last = orig_last;
        let mut count = 0;
        for (rid, bytes) in heap::scan(&mut self.store, first)? {
            let row = decode_row(&bytes, &types)?;
            let matches = filter
                .as_ref()
                .is_none_or(|e| eval::eval(e, &row).is_truthy());
            if !matches {
                continue;
            }
            // New row: assignments are evaluated against the *old* row.
            let mut new_row = row.clone();
            for (col, expr) in &assignments {
                new_row[*col] = eval::eval(expr, &row);
            }
            // Delete the old version (heap + indexes), then insert the new one.
            heap::delete(&mut self.store, txn, rid)?;
            for ix in &indexes {
                if let Value::Int(k) = row[ix.column] {
                    btree::delete(&mut self.store, txn, ix.root_page, k)?;
                }
            }
            let (nrid, new_last) = heap::insert(&mut self.store, txn, last, &encode_row(&new_row))?;
            if let Some(np) = new_last {
                last = np;
            }
            for ix in &indexes {
                if let Value::Int(k) = new_row[ix.column] {
                    btree::insert(&mut self.store, txn, ix.root_page, k, pack_rid(nrid))
                        .map_err(map_index_err)?;
                }
            }
            count += 1;
        }
        if last != orig_last {
            let mut new_cat = self.catalog.clone();
            new_cat.get_mut(&table).unwrap().last_page = last;
            catalog_store::save(&mut self.store, txn, &new_cat)?;
            self.catalog = new_cat;
        }
        Ok(Outcome::Update { count })
    }

    /// Materialize a multi-way join into combined rows, applying each step's `ON`
    /// predicate and null-padding for outer joins. Tables are scanned once into
    /// memory and folded left-to-right with a nested-loop join. (No optimizer yet.)
    fn materialize_join(&mut self, source: &JoinSource) -> Result<Vec<Vec<Value>>, EngineError> {
        let mut table_rows: Vec<Vec<Vec<Value>>> = Vec::with_capacity(source.tables.len());
        for t in &source.tables {
            let (types, first) = {
                let schema = self
                    .catalog
                    .get(&t.name)
                    .ok_or_else(|| EngineError::UnknownTable(t.name.clone()))?;
                (schema.column_types(), schema.first_page)
            };
            let mut rows = Vec::new();
            for (_rid, bytes) in heap::scan(&mut self.store, first)? {
                rows.push(decode_row(&bytes, &types)?);
            }
            table_rows.push(rows);
        }

        let mut acc: Vec<Vec<Value>> = table_rows[0].clone();
        let mut acc_width = source.tables[0].width;
        for (i, step) in source.steps.iter().enumerate() {
            let right = &table_rows[i + 1];
            let rwidth = source.tables[i + 1].width;
            let mut next: Vec<Vec<Value>> = Vec::new();
            let mut right_matched = vec![false; right.len()];

            for l in &acc {
                let mut matched = false;
                for (ri, r) in right.iter().enumerate() {
                    let mut combined = l.clone();
                    combined.extend_from_slice(r);
                    let ok = step
                        .on
                        .as_ref()
                        .is_none_or(|e| eval::eval(e, &combined).is_truthy());
                    if ok {
                        next.push(combined);
                        matched = true;
                        right_matched[ri] = true;
                    }
                }
                // Unmatched left row is kept (null-padded) for LEFT/FULL joins.
                if !matched && matches!(step.kind, JoinKind::Left | JoinKind::Full) {
                    let mut combined = l.clone();
                    combined.resize(acc_width + rwidth, Value::Null);
                    next.push(combined);
                }
            }
            // Unmatched right rows are kept (null-padded) for RIGHT/FULL joins.
            if matches!(step.kind, JoinKind::Right | JoinKind::Full) {
                for (ri, r) in right.iter().enumerate() {
                    if !right_matched[ri] {
                        let mut combined = vec![Value::Null; acc_width];
                        combined.extend_from_slice(r);
                        next.push(combined);
                    }
                }
            }
            acc = next;
            acc_width += rwidth;
        }
        Ok(acc)
    }

    #[allow(clippy::too_many_arguments)]
    fn run_join(
        &mut self,
        source: JoinSource,
        projection: Vec<usize>,
        output_names: Vec<String>,
        filter: Option<Expr>,
        order_by: Vec<(usize, bool)>,
        limit: Option<usize>,
        distinct: bool,
    ) -> Result<Outcome, EngineError> {
        let mut combined = self.materialize_join(&source)?;
        if let Some(f) = &filter {
            combined.retain(|row| eval::eval(f, row).is_truthy());
        }
        // ORDER BY over combined rows (may reference any joined column), then project.
        if !order_by.is_empty() {
            combined.sort_by(|a, b| sort_key(a, b, &order_by));
        }
        let mut rows: Vec<Vec<Value>> = combined
            .iter()
            .map(|row| projection.iter().map(|&i| row[i].clone()).collect())
            .collect();
        if distinct {
            dedup_rows(&mut rows);
        }
        if let Some(n) = limit {
            rows.truncate(n);
        }
        Ok(Outcome::Select {
            columns: output_names,
            rows,
        })
    }

    fn run_join_aggregate(
        &mut self,
        source: JoinSource,
        group_by: Vec<usize>,
        items: Vec<OutputItem>,
        output_names: Vec<String>,
        filter: Option<Expr>,
        distinct: bool,
    ) -> Result<Outcome, EngineError> {
        let mut combined = self.materialize_join(&source)?;
        if let Some(f) = &filter {
            combined.retain(|row| eval::eval(f, row).is_truthy());
        }
        let mut rows = compute_aggregate(&combined, &group_by, &items);
        if distinct {
            dedup_rows(&mut rows);
        }
        Ok(Outcome::Select {
            columns: output_names,
            rows,
        })
    }

    fn run_aggregate(
        &mut self,
        table: String,
        group_by: Vec<usize>,
        items: Vec<OutputItem>,
        output_names: Vec<String>,
        filter: Option<Expr>,
        distinct: bool,
    ) -> Result<Outcome, EngineError> {
        let (types, first) = {
            let schema = self
                .catalog
                .get(&table)
                .ok_or_else(|| EngineError::UnknownTable(table.clone()))?;
            (schema.column_types(), schema.first_page)
        };

        // Collect the WHERE-passing rows, then group/aggregate them.
        let mut source_rows: Vec<Vec<Value>> = Vec::new();
        for (_rid, bytes) in heap::scan(&mut self.store, first)? {
            let row = decode_row(&bytes, &types)?;
            if filter
                .as_ref()
                .is_none_or(|e| eval::eval(e, &row).is_truthy())
            {
                source_rows.push(row);
            }
        }
        let mut rows = compute_aggregate(&source_rows, &group_by, &items);
        if distinct {
            dedup_rows(&mut rows);
        }
        Ok(Outcome::Select {
            columns: output_names,
            rows,
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn run_select(
        &mut self,
        table: String,
        projection: Vec<usize>,
        output_names: Vec<String>,
        filter: Option<Expr>,
        order_by: Vec<(usize, bool)>,
        limit: Option<usize>,
        distinct: bool,
    ) -> Result<Outcome, EngineError> {
        let (types, first, indexes) = {
            let schema = self
                .catalog
                .get(&table)
                .ok_or_else(|| EngineError::UnknownTable(table.clone()))?;
            (
                schema.column_types(),
                schema.first_page,
                schema.indexes.clone(),
            )
        };

        // Collect the full (pre-projection) rows that match the filter, using the
        // index point-lookup path when possible, else a sequential scan.
        let mut matched: Vec<Vec<Value>> = Vec::new();
        let mut used_index = false;
        if let Some(f) = &filter {
            if let Some((col, key)) = index_equality(f) {
                if let Some(ix) = indexes.iter().find(|ix| ix.column == col) {
                    used_index = true;
                    if let Some(packed) = btree::get(&mut self.store, ix.root_page, key)? {
                        if let Some(bytes) = heap::get(&mut self.store, unpack_rid(packed))? {
                            let row = decode_row(&bytes, &types)?;
                            if eval::eval(f, &row).is_truthy() {
                                matched.push(row);
                            }
                        }
                    }
                }
            }
        }
        if !used_index {
            for (_rid, bytes) in heap::scan(&mut self.store, first)? {
                let row = decode_row(&bytes, &types)?;
                if filter
                    .as_ref()
                    .is_none_or(|e| eval::eval(e, &row).is_truthy())
                {
                    matched.push(row);
                }
            }
        }

        // ORDER BY (stable, multi-key) over full rows, then project, DISTINCT, LIMIT.
        if !order_by.is_empty() {
            matched.sort_by(|a, b| sort_key(a, b, &order_by));
        }
        let mut rows: Vec<Vec<Value>> = matched
            .iter()
            .map(|row| projection.iter().map(|&i| row[i].clone()).collect())
            .collect();
        if distinct {
            dedup_rows(&mut rows);
        }
        if let Some(n) = limit {
            rows.truncate(n);
        }
        Ok(Outcome::Select {
            columns: output_names,
            rows,
        })
    }
}

/// Multi-key stable ordering comparator for `ORDER BY` `(column, ascending)` keys.
fn sort_key(a: &[Value], b: &[Value], order_by: &[(usize, bool)]) -> std::cmp::Ordering {
    for &(col, asc) in order_by {
        let ord = eval::order_cmp(&a[col], &b[col]);
        let ord = if asc { ord } else { ord.reverse() };
        if ord != std::cmp::Ordering::Equal {
            return ord;
        }
    }
    std::cmp::Ordering::Equal
}

/// Group `rows` by `group_by` columns and evaluate `items` (group columns and
/// aggregates) for each group. With no `group_by`, produces one row over all
/// input (or a single zero/NULL row when there are no input rows).
fn compute_aggregate(
    rows: &[Vec<Value>],
    group_by: &[usize],
    items: &[OutputItem],
) -> Vec<Vec<Value>> {
    // group key (encoded group-column values) -> (group values, accumulators)
    let mut groups: HashMap<Vec<u8>, (Vec<Value>, Vec<AggAccum>)> = HashMap::new();
    // With no GROUP BY there is always exactly one (possibly empty) group.
    if group_by.is_empty() {
        groups.insert(
            Vec::new(),
            (Vec::new(), items.iter().map(|_| AggAccum::new()).collect()),
        );
    }
    for row in rows {
        let group_values: Vec<Value> = group_by.iter().map(|&c| row[c].clone()).collect();
        let key = encode_row(&group_values);
        let entry = groups.entry(key).or_insert_with(|| {
            (
                group_values.clone(),
                items.iter().map(|_| AggAccum::new()).collect(),
            )
        });
        for (i, item) in items.iter().enumerate() {
            if let OutputItem::Agg(spec) = item {
                entry.1[i].update(spec, row);
            }
        }
    }
    let mut out = Vec::with_capacity(groups.len());
    for (_key, (group_values, accums)) in groups {
        let row = items
            .iter()
            .enumerate()
            .map(|(i, item)| match item {
                OutputItem::Column(idx) => {
                    let pos = group_by.iter().position(|c| c == idx).unwrap();
                    group_values[pos].clone()
                }
                OutputItem::Agg(spec) => accums[i].finish(spec),
            })
            .collect();
        out.push(row);
    }
    out
}

/// Remove duplicate rows in place, preserving first-seen order.
fn dedup_rows(rows: &mut Vec<Vec<Value>>) {
    let mut seen = HashSet::new();
    rows.retain(|r| seen.insert(encode_row(r)));
}

/// Map a B+tree duplicate-key error to the engine's unique-constraint error.
fn map_index_err(e: DbError) -> EngineError {
    match e {
        DbError::DuplicateKey => EngineError::DuplicateIndexKey,
        other => EngineError::Core(other),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU32, Ordering};

    struct TempDb {
        db: std::path::PathBuf,
        log: std::path::PathBuf,
    }
    impl TempDb {
        fn new() -> Self {
            static N: AtomicU32 = AtomicU32::new(0);
            let id = N.fetch_add(1, Ordering::Relaxed);
            let mut db = std::env::temp_dir();
            db.push(format!("barreldb-eng-{}-{}.db", std::process::id(), id));
            let mut log = std::env::temp_dir();
            log.push(format!("barreldb-eng-{}-{}.log", std::process::id(), id));
            let _ = std::fs::remove_file(&db);
            let _ = std::fs::remove_file(&log);
            TempDb { db, log }
        }
        fn open(&self) -> Database {
            Database::open(&self.db, &self.log).unwrap()
        }
    }
    impl Drop for TempDb {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.db);
            let _ = std::fs::remove_file(&self.log);
        }
    }

    fn rows_of(out: &Outcome) -> &Vec<Vec<Value>> {
        match out {
            Outcome::Select { rows, .. } => rows,
            _ => panic!("expected Select outcome"),
        }
    }

    #[test]
    fn create_insert_select_roundtrip() {
        let t = TempDb::new();
        let mut db = t.open();
        db.execute("CREATE TABLE users (id INT, name TEXT, active BOOL)")
            .unwrap();
        let ins = db
            .execute("INSERT INTO users VALUES (1, 'ada', true), (2, 'bob', false)")
            .unwrap();
        assert_eq!(ins[0], Outcome::Insert { count: 2 });

        let out = db.execute("SELECT id, name FROM users").unwrap();
        let rows = rows_of(&out[0]);
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0], vec![Value::Int(1), Value::Text("ada".into())]);
        assert_eq!(rows[1], vec![Value::Int(2), Value::Text("bob".into())]);
    }

    #[test]
    fn where_filter_and_projection() {
        let t = TempDb::new();
        let mut db = t.open();
        db.execute("CREATE TABLE t (id INT, name TEXT)").unwrap();
        db.execute("INSERT INTO t VALUES (1,'a'),(2,'b'),(3,'c'),(4,'d')")
            .unwrap();
        let out = db
            .execute("SELECT name FROM t WHERE id >= 2 AND id < 4")
            .unwrap();
        let rows = rows_of(&out[0]);
        assert_eq!(
            rows,
            &vec![vec![Value::Text("b".into())], vec![Value::Text("c".into())]]
        );
    }

    #[test]
    fn data_persists_across_reopen_with_recovery() {
        let t = TempDb::new();
        {
            let mut db = t.open();
            db.execute("CREATE TABLE k (id INT, v TEXT)").unwrap();
            db.execute("INSERT INTO k VALUES (7, 'seven')").unwrap();
            // drop without an explicit checkpoint — recovery must restore it
        }
        let mut db = t.open();
        let out = db.execute("SELECT id, v FROM k WHERE id = 7").unwrap();
        let rows = rows_of(&out[0]);
        assert_eq!(
            rows,
            &vec![vec![Value::Int(7), Value::Text("seven".into())]]
        );
    }

    #[test]
    fn many_rows_spill_multiple_pages_and_scan_back() {
        let t = TempDb::new();
        let mut db = t.open();
        db.execute("CREATE TABLE big (id INT, blob TEXT)").unwrap();
        for i in 0..200 {
            db.execute(&format!(
                "INSERT INTO big VALUES ({i}, '{}')",
                "x".repeat(100)
            ))
            .unwrap();
        }
        let out = db.execute("SELECT id FROM big WHERE id = 199").unwrap();
        assert_eq!(rows_of(&out[0]), &vec![vec![Value::Int(199)]]);
        let all = db.execute("SELECT id FROM big").unwrap();
        assert_eq!(rows_of(&all[0]).len(), 200);
    }

    #[test]
    fn duplicate_table_errors() {
        let t = TempDb::new();
        let mut db = t.open();
        db.execute("CREATE TABLE a (id INT)").unwrap();
        assert!(matches!(
            db.execute("CREATE TABLE a (id INT)"),
            Err(EngineError::TableExists(_))
        ));
    }

    #[test]
    fn index_point_lookup_matches_seqscan() {
        let t = TempDb::new();
        let mut db = t.open();
        db.execute("CREATE TABLE u (id INT, name TEXT)").unwrap();
        for i in 0..500 {
            db.execute(&format!("INSERT INTO u VALUES ({i}, 'n{i}')"))
                .unwrap();
        }
        db.execute("CREATE INDEX ON u (id)").unwrap();
        assert_eq!(db.catalog().get("u").unwrap().indexes.len(), 1);

        // Index access path (id = k) must return the same row as a full scan.
        let out = db.execute("SELECT id, name FROM u WHERE id = 321").unwrap();
        assert_eq!(
            rows_of(&out[0]),
            &vec![vec![Value::Int(321), Value::Text("n321".into())]]
        );
        // Missing key → empty result via the index path.
        assert_eq!(
            rows_of(&db.execute("SELECT id FROM u WHERE id = 9999").unwrap()[0]).len(),
            0
        );
    }

    #[test]
    fn index_maintained_on_insert_and_enforces_uniqueness() {
        let t = TempDb::new();
        let mut db = t.open();
        db.execute("CREATE TABLE u (id INT, name TEXT)").unwrap();
        db.execute("CREATE INDEX ON u (id)").unwrap();
        db.execute("INSERT INTO u VALUES (1, 'a'), (2, 'b')")
            .unwrap();

        // Lookup via the index after inserts that maintained it.
        let out = db.execute("SELECT name FROM u WHERE id = 2").unwrap();
        assert_eq!(rows_of(&out[0]), &vec![vec![Value::Text("b".into())]]);

        // Duplicate indexed value is rejected (unique constraint).
        assert!(matches!(
            db.execute("INSERT INTO u VALUES (1, 'dup')"),
            Err(EngineError::DuplicateIndexKey)
        ));
        // The failed insert was rolled back: id=1 still maps to 'a', count stays 2.
        assert_eq!(
            rows_of(&db.execute("SELECT name FROM u WHERE id = 1").unwrap()[0]),
            &vec![vec![Value::Text("a".into())]]
        );
        assert_eq!(
            rows_of(&db.execute("SELECT id FROM u").unwrap()[0]).len(),
            2
        );
    }

    #[test]
    fn rollback_undoes_inserts_commit_keeps_them() {
        let t = TempDb::new();
        let mut db = t.open();
        db.execute("CREATE TABLE t (id INT)").unwrap();

        db.execute("BEGIN").unwrap();
        db.execute("INSERT INTO t VALUES (1),(2),(3)").unwrap();
        assert_eq!(
            rows_of(&db.execute("SELECT id FROM t").unwrap()[0]).len(),
            3
        ); // sees own writes
        db.execute("ROLLBACK").unwrap();
        assert_eq!(
            rows_of(&db.execute("SELECT id FROM t").unwrap()[0]).len(),
            0
        );

        db.execute("BEGIN").unwrap();
        db.execute("INSERT INTO t VALUES (7)").unwrap();
        db.execute("COMMIT").unwrap();
        assert_eq!(
            rows_of(&db.execute("SELECT id FROM t").unwrap()[0]),
            &vec![vec![Value::Int(7)]]
        );
    }

    #[test]
    fn rollback_reverts_ddl() {
        let t = TempDb::new();
        let mut db = t.open();
        db.execute("BEGIN").unwrap();
        db.execute("CREATE TABLE ghost (id INT)").unwrap();
        assert!(db.catalog().get("ghost").is_some());
        db.execute("ROLLBACK").unwrap();
        assert!(db.catalog().get("ghost").is_none());
        // The name is free again after rollback.
        db.execute("CREATE TABLE ghost (id INT)").unwrap();
        assert!(db.catalog().get("ghost").is_some());
    }

    #[test]
    fn error_in_transaction_aborts_whole_transaction() {
        let t = TempDb::new();
        let mut db = t.open();
        db.execute("CREATE TABLE u (id INT)").unwrap();
        db.execute("CREATE INDEX ON u (id)").unwrap();
        db.execute("INSERT INTO u VALUES (1)").unwrap();

        db.execute("BEGIN").unwrap();
        db.execute("INSERT INTO u VALUES (2)").unwrap();
        // Duplicate indexed key fails and aborts the transaction (incl. the 2).
        assert!(matches!(
            db.execute("INSERT INTO u VALUES (1)"),
            Err(EngineError::DuplicateIndexKey)
        ));
        assert!(!db.in_transaction());
        let out = db.execute("SELECT id FROM u").unwrap();
        assert_eq!(rows_of(&out[0]).len(), 1); // only the original committed row remains
    }

    #[test]
    fn commit_without_transaction_errors() {
        let t = TempDb::new();
        let mut db = t.open();
        assert!(matches!(
            db.execute("COMMIT"),
            Err(EngineError::Unsupported(_))
        ));
    }

    #[test]
    fn committed_transaction_survives_reopen() {
        let t = TempDb::new();
        {
            let mut db = t.open();
            db.execute("CREATE TABLE t (id INT, v TEXT)").unwrap();
            db.execute("BEGIN").unwrap();
            db.execute("INSERT INTO t VALUES (1,'a'),(2,'b')").unwrap();
            db.execute("COMMIT").unwrap();
        }
        let mut db = t.open();
        assert_eq!(
            rows_of(&db.execute("SELECT id FROM t").unwrap()[0]).len(),
            2
        );
    }

    #[test]
    fn delete_removes_matching_rows() {
        let t = TempDb::new();
        let mut db = t.open();
        db.execute("CREATE TABLE t (id INT, v TEXT)").unwrap();
        db.execute("INSERT INTO t VALUES (1,'a'),(2,'b'),(3,'c')")
            .unwrap();
        assert_eq!(
            db.execute("DELETE FROM t WHERE id = 2").unwrap()[0],
            Outcome::Delete { count: 1 }
        );
        let out = db.execute("SELECT id FROM t").unwrap();
        let mut ids: Vec<_> = rows_of(&out[0]).iter().map(|r| r[0].clone()).collect();
        ids.sort_by_key(|v| match v {
            Value::Int(i) => *i,
            _ => 0,
        });
        assert_eq!(ids, vec![Value::Int(1), Value::Int(3)]);
    }

    #[test]
    fn update_modifies_matching_rows_and_keeps_index() {
        let t = TempDb::new();
        let mut db = t.open();
        db.execute("CREATE TABLE t (id INT, v TEXT)").unwrap();
        db.execute("CREATE INDEX ON t (id)").unwrap();
        db.execute("INSERT INTO t VALUES (1,'a'),(2,'b')").unwrap();
        assert_eq!(
            db.execute("UPDATE t SET v = 'B' WHERE id = 2").unwrap()[0],
            Outcome::Update { count: 1 }
        );
        // Index still resolves id=2 to its (new) record after the update.
        let out = db.execute("SELECT v FROM t WHERE id = 2").unwrap();
        assert_eq!(rows_of(&out[0]), &vec![vec![Value::Text("B".into())]]);
        let out = db.execute("SELECT v FROM t WHERE id = 1").unwrap();
        assert_eq!(rows_of(&out[0]), &vec![vec![Value::Text("a".into())]]);
    }

    #[test]
    fn delete_then_reinsert_same_indexed_key_works() {
        let t = TempDb::new();
        let mut db = t.open();
        db.execute("CREATE TABLE t (id INT)").unwrap();
        db.execute("CREATE INDEX ON t (id)").unwrap();
        db.execute("INSERT INTO t VALUES (5)").unwrap();
        db.execute("DELETE FROM t WHERE id = 5").unwrap();
        // The index entry was removed, so re-inserting the same key must succeed.
        db.execute("INSERT INTO t VALUES (5)").unwrap();
        let out = db.execute("SELECT id FROM t WHERE id = 5").unwrap();
        assert_eq!(rows_of(&out[0]), &vec![vec![Value::Int(5)]]);
        assert_eq!(
            rows_of(&db.execute("SELECT id FROM t").unwrap()[0]).len(),
            1
        );
    }

    #[test]
    fn blob_values_roundtrip_and_filter() {
        let t = TempDb::new();
        let mut db = t.open();
        db.execute("CREATE TABLE b (id INT, data BLOB)").unwrap();
        db.execute("INSERT INTO b VALUES (1, X'deadbeef'), (2, X'00ff')")
            .unwrap();
        let out = db.execute("SELECT data FROM b WHERE id = 1").unwrap();
        assert_eq!(
            rows_of(&out[0]),
            &vec![vec![Value::Blob(vec![0xde, 0xad, 0xbe, 0xef])]]
        );
        // BLOB equality in WHERE.
        let out = db.execute("SELECT id FROM b WHERE data = X'00ff'").unwrap();
        assert_eq!(rows_of(&out[0]), &vec![vec![Value::Int(2)]]);
    }

    #[test]
    fn index_survives_reopen() {
        let t = TempDb::new();
        {
            let mut db = t.open();
            db.execute("CREATE TABLE u (id INT, v TEXT)").unwrap();
            db.execute("INSERT INTO u VALUES (10,'x'),(20,'y'),(30,'z')")
                .unwrap();
            db.execute("CREATE INDEX ON u (id)").unwrap();
        }
        let mut db = t.open();
        let out = db.execute("SELECT v FROM u WHERE id = 20").unwrap();
        assert_eq!(rows_of(&out[0]), &vec![vec![Value::Text("y".into())]]);
    }

    /// A small users/cities/orders schema shared by the join tests.
    fn join_fixture() -> (TempDb, Database) {
        let t = TempDb::new();
        let mut db = t.open();
        db.execute("CREATE TABLE users (id INT, name TEXT, city_id INT)")
            .unwrap();
        db.execute("CREATE TABLE cities (cid INT, cname TEXT)")
            .unwrap();
        db.execute("CREATE TABLE orders (oid INT, uid INT, amount INT)")
            .unwrap();
        db.execute("INSERT INTO users VALUES (1,'alice',10),(2,'bob',20),(3,'carol',10),(4,'dave',99)")
            .unwrap();
        db.execute("INSERT INTO cities VALUES (10,'NYC'),(20,'LA'),(30,'SF')")
            .unwrap();
        db.execute("INSERT INTO orders VALUES (100,1,50),(101,1,20),(102,2,30),(103,3,70)")
            .unwrap();
        (t, db)
    }

    #[test]
    fn three_way_inner_join() {
        let (_t, mut db) = join_fixture();
        let out = db
            .execute(
                "SELECT u.name, c.cname, o.amount FROM users u \
                 JOIN cities c ON u.city_id = c.cid \
                 JOIN orders o ON o.uid = u.id ORDER BY o.amount",
            )
            .unwrap();
        assert_eq!(
            rows_of(&out[0]),
            &vec![
                vec![Value::Text("alice".into()), Value::Text("NYC".into()), Value::Int(20)],
                vec![Value::Text("bob".into()), Value::Text("LA".into()), Value::Int(30)],
                vec![Value::Text("alice".into()), Value::Text("NYC".into()), Value::Int(50)],
                vec![Value::Text("carol".into()), Value::Text("NYC".into()), Value::Int(70)],
            ]
        );
    }

    #[test]
    fn left_join_null_pads_unmatched() {
        let (_t, mut db) = join_fixture();
        // dave's city_id (99) has no matching city → NULL city name.
        let out = db
            .execute("SELECT u.name, c.cname FROM users u LEFT JOIN cities c ON u.city_id = c.cid ORDER BY u.id")
            .unwrap();
        let rows = rows_of(&out[0]);
        assert_eq!(rows.len(), 4);
        assert_eq!(rows[3], vec![Value::Text("dave".into()), Value::Null]);
    }

    #[test]
    fn right_join_null_pads_unmatched() {
        let (_t, mut db) = join_fixture();
        // SF (cid 30) has no users → NULL user name.
        let out = db
            .execute("SELECT u.name, c.cname FROM users u RIGHT JOIN cities c ON u.city_id = c.cid ORDER BY c.cid")
            .unwrap();
        let rows = rows_of(&out[0]);
        assert_eq!(rows.last().unwrap(), &vec![Value::Null, Value::Text("SF".into())]);
    }

    #[test]
    fn full_outer_join_keeps_both_unmatched_sides() {
        let (_t, mut db) = join_fixture();
        let out = db
            .execute("SELECT u.name, c.cname FROM users u FULL OUTER JOIN cities c ON u.city_id = c.cid")
            .unwrap();
        let rows = rows_of(&out[0]);
        // 3 matched (alice, bob, carol) + dave (no city) + SF (no user) = 5.
        assert_eq!(rows.len(), 5);
        assert!(rows.contains(&vec![Value::Text("dave".into()), Value::Null]));
        assert!(rows.contains(&vec![Value::Null, Value::Text("SF".into())]));
    }

    #[test]
    fn aggregate_over_join_groups_combined_rows() {
        let (_t, mut db) = join_fixture();
        // Total order amount per city. NYC: alice(50+20)+carol(70)=140; LA: bob(30).
        let out = db
            .execute(
                "SELECT c.cname, COUNT(*), SUM(o.amount) FROM cities c \
                 JOIN users u ON u.city_id = c.cid \
                 JOIN orders o ON o.uid = u.id GROUP BY c.cname",
            )
            .unwrap();
        let mut rows: Vec<_> = rows_of(&out[0]).clone();
        rows.sort_by(|a, b| match (&a[0], &b[0]) {
            (Value::Text(x), Value::Text(y)) => x.cmp(y),
            _ => std::cmp::Ordering::Equal,
        });
        assert_eq!(
            rows,
            vec![
                vec![Value::Text("LA".into()), Value::Int(1), Value::Int(30)],
                vec![Value::Text("NYC".into()), Value::Int(3), Value::Int(140)],
            ]
        );
    }

    #[test]
    fn distinct_single_table() {
        let (_t, mut db) = join_fixture();
        let out = db
            .execute("SELECT DISTINCT city_id FROM users ORDER BY city_id")
            .unwrap();
        assert_eq!(
            rows_of(&out[0]),
            &vec![vec![Value::Int(10)], vec![Value::Int(20)], vec![Value::Int(99)]]
        );
    }

    #[test]
    fn distinct_over_join() {
        let (_t, mut db) = join_fixture();
        // alice and carol are both in NYC → NYC must appear once.
        let out = db
            .execute("SELECT DISTINCT c.cname FROM users u JOIN cities c ON u.city_id = c.cid")
            .unwrap();
        assert_eq!(rows_of(&out[0]).len(), 2);
    }

    #[test]
    fn self_join_via_aliases() {
        let (_t, mut db) = join_fixture();
        // Pairs of distinct users sharing a city (alice & carol, both city 10).
        let out = db
            .execute(
                "SELECT a.name, b.name FROM users a JOIN users b ON a.city_id = b.city_id \
                 WHERE a.id < b.id",
            )
            .unwrap();
        assert_eq!(
            rows_of(&out[0]),
            &vec![vec![Value::Text("alice".into()), Value::Text("carol".into())]]
        );
    }
}
