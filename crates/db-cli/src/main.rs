//! `db-cli` — a psql-like REPL for BarrelDB.
//!
//! Opens (or creates) a database file and runs SQL statements against the real
//! engine, printing result rows. Usage:
//!
//! ```text
//! db-cli [PATH]      # PATH.db + PATH.wal (default: ./barreldb)
//! ```
//!
//! Enter SQL terminated by `;` (statements may span lines). `:q` quits.

use db_engine::{Database, Outcome};
use std::io::{self, Write};

fn main() -> io::Result<()> {
    let base = std::env::args()
        .nth(1)
        .unwrap_or_else(|| "barreldb".to_string());
    let db_path = format!("{base}.db");
    let log_path = format!("{base}.wal");

    let mut db = match Database::open(&db_path, &log_path) {
        Ok(db) => db,
        Err(e) => {
            eprintln!("failed to open database '{db_path}': {e}");
            std::process::exit(1);
        }
    };
    println!("BarrelDB CLI — database '{db_path}'. End statements with ';', or ':q' to quit.");

    let stdin = io::stdin();
    let mut buf = String::new();
    let mut line = String::new();
    loop {
        print!(
            "{} ",
            if buf.is_empty() {
                "barreldb>"
            } else {
                "      ...>"
            }
        );
        io::stdout().flush()?;

        line.clear();
        if stdin.read_line(&mut line)? == 0 {
            break; // EOF
        }
        let trimmed = line.trim();
        if buf.is_empty() && (trimmed == ":q" || trimmed == ":quit") {
            break;
        }
        buf.push_str(&line);

        // Execute once we have a complete (semicolon-terminated) statement batch.
        if buf.trim_end().ends_with(';') {
            run(&mut db, buf.trim());
            buf.clear();
        }
    }

    if let Err(e) = db.checkpoint() {
        eprintln!("warning: checkpoint failed: {e}");
    }
    println!("bye");
    Ok(())
}

fn run(db: &mut Database, sql: &str) {
    match db.execute(sql) {
        Ok(outcomes) => outcomes.iter().for_each(print_outcome),
        Err(e) => eprintln!("error: {e}"),
    }
}

fn print_outcome(out: &Outcome) {
    match out {
        Outcome::CreateTable { name } => println!("CREATE TABLE {name}"),
        Outcome::Insert { count } => println!("INSERT {count}"),
        Outcome::Delete { count } => println!("DELETE {count}"),
        Outcome::Update { count } => println!("UPDATE {count}"),
        Outcome::Select { columns, rows } => print_table(columns, rows),
        Outcome::Begin => println!("BEGIN"),
        Outcome::Commit => println!("COMMIT"),
        Outcome::Rollback => println!("ROLLBACK"),
    }
}

fn print_table(columns: &[String], rows: &[Vec<db_sql::Value>]) {
    // Column widths from headers and cell values.
    let mut widths: Vec<usize> = columns.iter().map(|c| c.len()).collect();
    for row in rows {
        for (i, cell) in row.iter().enumerate() {
            widths[i] = widths[i].max(cell.to_string().len());
        }
    }
    let sep = |w: &[usize]| {
        let parts: Vec<String> = w.iter().map(|&x| "-".repeat(x + 2)).collect();
        format!("+{}+", parts.join("+"))
    };

    println!("{}", sep(&widths));
    let header: Vec<String> = columns
        .iter()
        .enumerate()
        .map(|(i, c)| format!(" {c:<width$} ", width = widths[i]))
        .collect();
    println!("|{}|", header.join("|"));
    println!("{}", sep(&widths));
    for row in rows {
        let cells: Vec<String> = row
            .iter()
            .enumerate()
            .map(|(i, c)| format!(" {:<width$} ", c.to_string(), width = widths[i]))
            .collect();
        println!("|{}|", cells.join("|"));
    }
    println!("{}", sep(&widths));
    println!(
        "({} row{})",
        rows.len(),
        if rows.len() == 1 { "" } else { "s" }
    );
}
