//! Differential tests: run identical SQL against BarrelDB and SQLite and assert
//! the result sets match. SQLite is the oracle.
//!
//! Scope matches BarrelDB's current SQL subset: `INT`/`TEXT` columns, multi-row
//! `INSERT ... VALUES`, and `SELECT <cols|*> ... WHERE` with comparison and
//! `AND`/`OR`. (`BOOL` is excluded because SQLite has no native boolean type, so
//! the canonical forms would differ.) Result rows are sorted before comparison
//! since neither side guarantees order without `ORDER BY`.

use db_engine::{Database, Outcome};
use db_sql::Value;
use std::sync::atomic::{AtomicU32, Ordering};

fn canon_barrel(v: &Value) -> String {
    match v {
        Value::Null => "NULL".to_string(),
        Value::Int(i) => i.to_string(),
        Value::Text(s) => format!("'{s}'"),
        Value::Bool(b) => b.to_string(),
        Value::Float(x) => x.to_string(),
        Value::Blob(b) => format!(
            "x{}",
            b.iter().map(|x| format!("{x:02x}")).collect::<String>()
        ),
    }
}

/// Extract a single scalar cell (row 0, col 0) as f64 from a BarrelDB query.
fn barrel_scalar(db: &mut Database, sql: &str) -> f64 {
    match &db.execute(sql).unwrap()[0] {
        Outcome::Select { rows, .. } => match &rows[0][0] {
            Value::Float(x) => *x,
            Value::Int(i) => *i as f64,
            other => panic!("expected number, got {other:?}"),
        },
        other => panic!("expected SELECT, got {other:?}"),
    }
}

fn canon_sqlite(v: &rusqlite::types::Value) -> String {
    use rusqlite::types::Value as V;
    match v {
        V::Null => "NULL".to_string(),
        V::Integer(i) => i.to_string(),
        V::Real(f) => f.to_string(),
        V::Text(s) => format!("'{s}'"),
        V::Blob(_) => "<blob>".to_string(),
    }
}

fn barrel_rows(db: &mut Database, sql: &str) -> Vec<Vec<String>> {
    match &db.execute(sql).expect("barreldb query")[0] {
        Outcome::Select { rows, .. } => rows
            .iter()
            .map(|r| r.iter().map(canon_barrel).collect())
            .collect(),
        other => panic!("expected SELECT, got {other:?}"),
    }
}

fn sqlite_rows(conn: &rusqlite::Connection, sql: &str) -> Vec<Vec<String>> {
    let mut stmt = conn.prepare(sql).expect("sqlite prepare");
    let ncol = stmt.column_count();
    let mapped = stmt
        .query_map([], |row| {
            let mut out = Vec::with_capacity(ncol);
            for i in 0..ncol {
                let v: rusqlite::types::Value = row.get(i)?;
                out.push(canon_sqlite(&v));
            }
            Ok(out)
        })
        .expect("sqlite query");
    mapped.map(|r| r.unwrap()).collect()
}

struct TempPaths {
    db: std::path::PathBuf,
    log: std::path::PathBuf,
}
impl TempPaths {
    fn new() -> Self {
        static N: AtomicU32 = AtomicU32::new(0);
        let id = N.fetch_add(1, Ordering::Relaxed);
        let mut db = std::env::temp_dir();
        db.push(format!("barreldb-diff-{}-{}.db", std::process::id(), id));
        let mut log = std::env::temp_dir();
        log.push(format!("barreldb-diff-{}-{}.log", std::process::id(), id));
        let _ = std::fs::remove_file(&db);
        let _ = std::fs::remove_file(&log);
        TempPaths { db, log }
    }
}
impl Drop for TempPaths {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.db);
        let _ = std::fs::remove_file(&self.log);
    }
}

/// Apply DDL + inserts to both engines, then compare every query's sorted rows.
fn run_case(ddl: &str, inserts: &[&str], queries: &[&str]) {
    let paths = TempPaths::new();
    let mut bdb = Database::open(&paths.db, &paths.log).unwrap();
    let sconn = rusqlite::Connection::open_in_memory().unwrap();

    bdb.execute(ddl).unwrap();
    sconn.execute(ddl, []).unwrap();
    for ins in inserts {
        bdb.execute(ins).unwrap();
        sconn.execute(ins, []).unwrap();
    }

    for q in queries {
        let mut a = barrel_rows(&mut bdb, q);
        let mut b = sqlite_rows(&sconn, q);
        a.sort();
        b.sort();
        assert_eq!(a, b, "result mismatch for query: {q}");
    }
}

#[test]
fn integers_and_text_with_where() {
    run_case(
        "CREATE TABLE people (id INT, name TEXT, age INT)",
        &[
            "INSERT INTO people VALUES (1,'ada',36),(2,'bob',20),(3,'cara',51)",
            "INSERT INTO people VALUES (4,'dan',20),(5,'eve',44)",
        ],
        &[
            "SELECT * FROM people",
            "SELECT name FROM people WHERE age > 30",
            "SELECT id, name FROM people WHERE age = 20",
            "SELECT name, age FROM people WHERE id >= 2 AND id <= 4",
            "SELECT * FROM people WHERE age < 25 OR age > 50",
            "SELECT name FROM people WHERE name <> 'bob' AND age >= 36",
            "SELECT id FROM people WHERE name = 'zoe'",
            "SELECT age FROM people WHERE age >= 20 AND age <= 20",
        ],
    );
}

#[test]
fn text_ordering_and_equality() {
    run_case(
        "CREATE TABLE words (w TEXT, n INT)",
        &["INSERT INTO words VALUES ('apple',1),('banana',2),('cherry',3),('apple',4)"],
        &[
            "SELECT w, n FROM words WHERE w = 'apple'",
            "SELECT n FROM words WHERE w < 'c'",
            "SELECT w FROM words WHERE w >= 'banana'",
            "SELECT * FROM words WHERE w <> 'apple' OR n = 1",
        ],
    );
}

#[test]
fn negative_numbers_and_boundaries() {
    run_case(
        "CREATE TABLE t (k INT, v INT)",
        &["INSERT INTO t VALUES (-5, 100),(0, 0),(5, -100),(10, 50)"],
        &[
            "SELECT * FROM t WHERE k < 0",
            "SELECT v FROM t WHERE k >= -5 AND k < 10",
            "SELECT k FROM t WHERE v = 0 OR k = 0",
            "SELECT * FROM t WHERE k > -100",
        ],
    );
}

#[test]
fn inner_joins_match_oracle() {
    let paths = TempPaths::new();
    let mut bdb = Database::open(&paths.db, &paths.log).unwrap();
    let sconn = rusqlite::Connection::open_in_memory().unwrap();
    for sql in [
        "CREATE TABLE users (id INT, name TEXT)",
        "CREATE TABLE orders (uid INT, item TEXT, qty INT)",
        "INSERT INTO users VALUES (1,'ada'),(2,'bob'),(3,'cara')",
        "INSERT INTO orders VALUES (1,'book',2),(1,'pen',5),(2,'lamp',1),(9,'ghost',1)",
    ] {
        bdb.execute(sql).unwrap();
        sconn.execute(sql, []).unwrap();
    }
    for q in [
        "SELECT users.name, orders.item FROM users JOIN orders ON users.id = orders.uid",
        "SELECT name, item, qty FROM users JOIN orders ON id = uid",
        "SELECT users.name, orders.qty FROM users, orders WHERE users.id = orders.uid AND orders.qty >= 2",
        "SELECT * FROM users JOIN orders ON users.id = orders.uid",
        "SELECT name FROM users JOIN orders ON id = uid WHERE qty > 1",
    ] {
        let mut a = barrel_rows(&mut bdb, q);
        let mut b = sqlite_rows(&sconn, q);
        a.sort();
        b.sort();
        assert_eq!(a, b, "JOIN mismatch for: {q}");
    }
}

#[test]
fn avg_and_real_match_oracle() {
    let paths = TempPaths::new();
    let mut bdb = Database::open(&paths.db, &paths.log).unwrap();
    let sconn = rusqlite::Connection::open_in_memory().unwrap();
    for sql in [
        "CREATE TABLE m (id INT, score REAL)",
        "INSERT INTO m VALUES (1, 10.0),(2, 3.5),(3, 7.25),(4, 100.0)",
    ] {
        bdb.execute(sql).unwrap();
        sconn.execute(sql, []).unwrap();
    }
    // AVG/SUM over REAL — compared numerically to avoid float-formatting differences.
    for q in [
        "SELECT AVG(score) FROM m",
        "SELECT SUM(score) FROM m",
        "SELECT AVG(id) FROM m",
        "SELECT MIN(score) FROM m",
        "SELECT MAX(score) FROM m",
    ] {
        let a = barrel_scalar(&mut bdb, q);
        let b: f64 = sconn.query_row(q, [], |r| r.get(0)).unwrap();
        assert!(
            (a - b).abs() < 1e-9,
            "AVG/REAL mismatch for {q}: {a} vs {b}"
        );
    }
    // REAL equality/range in WHERE.
    let out = bdb
        .execute("SELECT id FROM m WHERE score > 7.0 AND score < 50.0")
        .unwrap();
    let ids = match &out[0] {
        Outcome::Select { rows, .. } => rows.len(),
        _ => 0,
    };
    assert_eq!(ids, 2); // 10.0 and 7.25
}

#[test]
fn aggregates_match_oracle() {
    run_case(
        "CREATE TABLE sales (region TEXT, amount INT)",
        &["INSERT INTO sales VALUES ('e',10),('e',20),('w',5),('w',15),('n',100)"],
        &[
            "SELECT COUNT(*) FROM sales",
            "SELECT SUM(amount) FROM sales",
            "SELECT MIN(amount), MAX(amount) FROM sales",
            "SELECT region, COUNT(*) FROM sales GROUP BY region",
            "SELECT region, SUM(amount) FROM sales GROUP BY region",
            "SELECT region, MIN(amount), MAX(amount), COUNT(*) FROM sales GROUP BY region",
            "SELECT COUNT(*) FROM sales WHERE amount > 10",
            "SELECT COUNT(*) FROM sales WHERE amount > 1000",
            "SELECT region, COUNT(*) FROM sales WHERE amount > 1000 GROUP BY region",
        ],
    );
}

#[test]
fn order_by_and_limit_match_oracle() {
    // ORDER BY results are compared *in order* (not sorted), so this validates
    // BarrelDB's sort against SQLite's. Sort keys are distinct to avoid tie
    // ambiguity between the two engines.
    let paths = TempPaths::new();
    let mut bdb = Database::open(&paths.db, &paths.log).unwrap();
    let sconn = rusqlite::Connection::open_in_memory().unwrap();
    for sql in [
        "CREATE TABLE people (id INT, name TEXT, age INT)",
        "INSERT INTO people VALUES (1,'ada',36),(2,'bob',20),(3,'cara',51),(4,'dan',44),(5,'eve',28)",
    ] {
        bdb.execute(sql).unwrap();
        sconn.execute(sql, []).unwrap();
    }
    for q in [
        "SELECT name, age FROM people ORDER BY age",
        "SELECT name FROM people ORDER BY age DESC",
        "SELECT name, age FROM people ORDER BY age LIMIT 3",
        "SELECT id FROM people ORDER BY id DESC LIMIT 2",
        "SELECT name FROM people WHERE age > 25 ORDER BY age",
        "SELECT id FROM people ORDER BY id LIMIT 0",
    ] {
        // No sorting here — order matters.
        assert_eq!(
            barrel_rows(&mut bdb, q),
            sqlite_rows(&sconn, q),
            "ORDER BY mismatch for: {q}"
        );
    }
}

#[test]
fn delete_and_update_match_oracle() {
    let paths = TempPaths::new();
    let mut bdb = Database::open(&paths.db, &paths.log).unwrap();
    let sconn = rusqlite::Connection::open_in_memory().unwrap();

    let setup = [
        "CREATE TABLE t (id INT, grp INT, label TEXT)",
        "INSERT INTO t VALUES (1,1,'a'),(2,1,'b'),(3,2,'c'),(4,2,'d'),(5,3,'e')",
        "DELETE FROM t WHERE grp = 2",
        "UPDATE t SET label = 'X' WHERE id = 1",
        "UPDATE t SET grp = 9 WHERE grp = 3",
    ];
    for sql in setup {
        bdb.execute(sql).unwrap();
        sconn.execute(sql, []).unwrap();
    }

    for q in [
        "SELECT id, grp, label FROM t",
        "SELECT id FROM t WHERE grp = 9",
        "SELECT label FROM t WHERE id = 1",
        "SELECT id FROM t WHERE grp = 2",
    ] {
        let mut a = barrel_rows(&mut bdb, q);
        let mut b = sqlite_rows(&sconn, q);
        a.sort();
        b.sort();
        assert_eq!(a, b, "DML mismatch for: {q}");
    }
}

#[test]
fn index_path_matches_oracle() {
    // Build the same table + index on both engines, then run equality lookups
    // (which BarrelDB answers via its B+tree index path) and compare to SQLite.
    let paths = TempPaths::new();
    let mut bdb = Database::open(&paths.db, &paths.log).unwrap();
    let sconn = rusqlite::Connection::open_in_memory().unwrap();

    for ddl in [
        "CREATE TABLE acct (id INT, owner TEXT, bal INT)",
        "CREATE INDEX idx_acct_id ON acct (id)",
    ] {
        bdb.execute(ddl).unwrap();
        sconn.execute(ddl, []).unwrap();
    }
    for i in 0..400 {
        let ins = format!("INSERT INTO acct VALUES ({i}, 'u{}', {})", i % 7, i * 3);
        bdb.execute(&ins).unwrap();
        sconn.execute(&ins, []).unwrap();
    }

    for q in [
        "SELECT id, owner, bal FROM acct WHERE id = 0",
        "SELECT owner FROM acct WHERE id = 199",
        "SELECT bal FROM acct WHERE id = 399",
        "SELECT id FROM acct WHERE id = 1000",
        "SELECT id, bal FROM acct WHERE id = 50 AND bal > 100",
    ] {
        let mut a = barrel_rows(&mut bdb, q);
        let mut b = sqlite_rows(&sconn, q);
        a.sort();
        b.sort();
        assert_eq!(a, b, "index-path mismatch for: {q}");
    }
}

#[test]
fn spanning_many_pages_matches_oracle() {
    let inserts: Vec<String> = (0..300)
        .map(|i| format!("INSERT INTO big VALUES ({i}, '{}')", "y".repeat(60)))
        .collect();
    let insert_refs: Vec<&str> = inserts.iter().map(|s| s.as_str()).collect();
    run_case(
        "CREATE TABLE big (id INT, pad TEXT)",
        &insert_refs,
        &[
            "SELECT id FROM big WHERE id >= 250",
            "SELECT id FROM big WHERE id = 0 OR id = 299",
            "SELECT pad FROM big WHERE id = 150",
        ],
    );
}
