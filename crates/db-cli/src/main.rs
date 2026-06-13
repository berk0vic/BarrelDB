//! `db-cli` — a psql-like REPL for development and demos.
//!
//! Phase 0: reads SQL from stdin and parses it via the engine's SQL frontend,
//! reporting what was parsed. Once Phase 1a lands the executor, this switches to
//! running statements against a real [`db_engine::Database`] and printing rows.

use std::io::{self, Write};

fn main() -> io::Result<()> {
    println!("db-cli (Phase 0 scaffold). Enter SQL, or ':q' to quit.");
    let stdin = io::stdin();
    let mut line = String::new();

    loop {
        print!("db> ");
        io::stdout().flush()?;

        line.clear();
        if stdin.read_line(&mut line)? == 0 {
            break; // EOF (Ctrl-D)
        }

        let sql = line.trim();
        if sql.is_empty() {
            continue;
        }
        if sql == ":q" || sql == ":quit" {
            break;
        }

        match db_sql::parse(sql) {
            Ok(stmts) => {
                println!("parsed {} statement(s):", stmts.len());
                for (i, stmt) in stmts.iter().enumerate() {
                    println!("  [{i}] {stmt}");
                }
            }
            Err(e) => eprintln!("parse error: {e}"),
        }
    }

    println!("bye");
    Ok(())
}
