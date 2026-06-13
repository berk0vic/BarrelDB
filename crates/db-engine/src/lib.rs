//! `db-engine` — the embeddable relational database.
//!
//! Ties [`db_core`]'s crash-recoverable storage to [`db_sql`]'s parser/binder
//! and a small **volcano** (iterator-style) executor. The public surface is
//! [`Database`]: open it, then `execute` SQL.
//!
//! Tables are heap files (see `db_core::heap`) whose every mutation is WAL-logged,
//! so committed data survives crashes (verified by the recovery tests in
//! `db-core`). Statements run under **autocommit** transactions. Concurrent MVCC
//! snapshot isolation and B+tree secondary indexes are planned enhancements; the
//! durability and atomicity guarantees come from the ARIES layer underneath.

mod catalog_store;
mod eval;

use db_core::recovery::RecoverableStore;
use db_core::{btree, heap, DbError, RecordId};
use db_sql::{
    bind, decode_row, encode_row, parse, Catalog, Expr, IndexSchema, Plan, TableSchema, Value,
};
use std::path::Path;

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
    /// `SELECT` produced rows under the given column headers.
    Select {
        columns: Vec<String>,
        rows: Vec<Vec<Value>>,
    },
}

/// An open relational database backed by a file + write-ahead log.
pub struct Database {
    store: RecoverableStore,
    catalog: Catalog,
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
        Ok(Database { store, catalog })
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
    /// [`Outcome`] per statement. Each statement is its own autocommit transaction
    /// and is bound against the catalog as evolved by preceding statements.
    pub fn execute(&mut self, sql: &str) -> Result<Vec<Outcome>, EngineError> {
        let stmts = parse(sql).map_err(|e| EngineError::Parse(e.to_string()))?;
        let mut outcomes = Vec::with_capacity(stmts.len());
        for stmt in &stmts {
            let plan = bind(stmt, &self.catalog)?;
            outcomes.push(self.run_plan(plan)?);
        }
        Ok(outcomes)
    }

    fn run_plan(&mut self, plan: Plan) -> Result<Outcome, EngineError> {
        match plan {
            Plan::CreateTable { name, columns } => {
                if self.catalog.get(&name).is_some() {
                    return Err(EngineError::TableExists(name));
                }
                let txn = self.store.begin()?;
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
                self.store.commit(txn)?;
                self.catalog = new_cat;
                Ok(Outcome::CreateTable { name })
            }

            Plan::CreateIndex {
                name,
                table,
                column,
            } => self.run_create_index(name, table, column),

            Plan::Insert { table, rows } => self.run_insert(table, rows),

            Plan::Select {
                table,
                projection,
                output_names,
                filter,
            } => self.run_select(table, projection, output_names, filter),
        }
    }

    fn run_create_index(
        &mut self,
        name: String,
        table: String,
        column: usize,
    ) -> Result<Outcome, EngineError> {
        let (types, first) = {
            let schema = self
                .catalog
                .get(&table)
                .ok_or_else(|| EngineError::UnknownTable(table.clone()))?;
            (schema.column_types(), schema.first_page)
        };
        let txn = self.store.begin()?;
        let root = btree::create(&mut self.store, txn)?;

        // Populate the index from existing rows (NULLs are not indexed).
        let records = heap::scan(&mut self.store, first)?;
        for (rid, bytes) in records {
            let row = decode_row(&bytes, &types)?;
            if let Value::Int(k) = row[column] {
                if let Err(e) = btree::insert(&mut self.store, txn, root, k, pack_rid(rid)) {
                    self.store.abort(txn)?;
                    return Err(map_index_err(e));
                }
            }
        }

        let mut new_cat = self.catalog.clone();
        new_cat.get_mut(&table).unwrap().indexes.push(IndexSchema {
            name,
            column,
            root_page: root,
        });
        catalog_store::save(&mut self.store, txn, &new_cat)?;
        self.store.commit(txn)?;
        self.catalog = new_cat;
        Ok(Outcome::CreateTable { name: table })
    }

    fn run_insert(&mut self, table: String, rows: Vec<Vec<Value>>) -> Result<Outcome, EngineError> {
        let (orig_last, indexes) = {
            let schema = self
                .catalog
                .get(&table)
                .ok_or_else(|| EngineError::UnknownTable(table.clone()))?;
            (schema.last_page, schema.indexes.clone())
        };
        let mut last = orig_last;
        let txn = self.store.begin()?;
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
                    if let Err(e) =
                        btree::insert(&mut self.store, txn, ix.root_page, k, pack_rid(rid))
                    {
                        self.store.abort(txn)?;
                        return Err(map_index_err(e));
                    }
                }
            }
        }
        if last != orig_last {
            let mut new_cat = self.catalog.clone();
            new_cat.get_mut(&table).unwrap().last_page = last;
            catalog_store::save(&mut self.store, txn, &new_cat)?;
            self.store.commit(txn)?;
            self.catalog = new_cat;
        } else {
            self.store.commit(txn)?;
        }
        Ok(Outcome::Insert { count })
    }

    fn run_select(
        &mut self,
        table: String,
        projection: Vec<usize>,
        output_names: Vec<String>,
        filter: Option<Expr>,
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
        let project =
            |row: &[Value]| -> Vec<Value> { projection.iter().map(|&i| row[i].clone()).collect() };

        // Index access path: a `col = <int>` predicate on an indexed column lets
        // us fetch at most one record instead of scanning the whole heap.
        if let Some(f) = &filter {
            if let Some((col, key)) = index_equality(f) {
                if let Some(ix) = indexes.iter().find(|ix| ix.column == col) {
                    let mut rows = Vec::new();
                    if let Some(packed) = btree::get(&mut self.store, ix.root_page, key)? {
                        if let Some(bytes) = heap::get(&mut self.store, unpack_rid(packed))? {
                            let row = decode_row(&bytes, &types)?;
                            if eval::eval(f, &row).is_truthy() {
                                rows.push(project(&row));
                            }
                        }
                    }
                    return Ok(Outcome::Select {
                        columns: output_names,
                        rows,
                    });
                }
            }
        }

        // Sequential scan fallback.
        let records = heap::scan(&mut self.store, first)?;
        let mut rows = Vec::new();
        for (_rid, bytes) in records {
            let row = decode_row(&bytes, &types)?;
            let keep = match &filter {
                Some(e) => eval::eval(e, &row).is_truthy(),
                None => true,
            };
            if keep {
                rows.push(project(&row));
            }
        }
        Ok(Outcome::Select {
            columns: output_names,
            rows,
        })
    }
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
}
