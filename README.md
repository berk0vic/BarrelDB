<div align="center">

# 🛢️ BarrelDB

### A relational SQL database engine, hand-built in Rust — foundations first.

*Storage, durability, concurrency, planning, and execution — written from scratch, for the long term.*

[![Built with Rust](https://img.shields.io/badge/Built%20with-Rust-CE412B?logo=rust&logoColor=white)](https://www.rust-lang.org/)
[![Toolchain](https://img.shields.io/badge/toolchain-stable-blue?logo=rust)](rust-toolchain.toml)
[![License: Apache-2.0](https://img.shields.io/badge/License-Apache%202.0-D22128.svg)](#-license)
[![Status](https://img.shields.io/badge/status-Phase%201a%20%E2%80%94%20engine%20working-success)](#-roadmap)
[![Architecture](https://img.shields.io/badge/storage-B%2Btree%20%2B%20WAL%2FARIES%20%2B%20MVCC-6E40C9)](docs/ARCHITECTURE.md)

</div>

---

> **Part of ProjectBTK.** Sibling repo: **Baxon** — the voice/messaging app that embeds this engine as its local store.

BarrelDB is an open-source **relational SQL database engine written in Rust**, usable both as an
**embeddable library** *and* as a **server**. The philosophy is simple: own the hard, interesting
parts — page storage, crash recovery, MVCC, query planning, execution — and build them by hand,
correctly, so they last. The only thing we *reuse* on the database side is the SQL parser.

```sql
barreldb> CREATE TABLE users (id INT, name TEXT, age INT);
CREATE TABLE users
barreldb> INSERT INTO users VALUES (1,'alice',30),(2,'bob',25),(3,'carol',30);
INSERT 3
barreldb> SELECT age, COUNT(*) FROM users GROUP BY age;
+-----+----------+
| age | COUNT(*) |
+-----+----------+
| 30  | 2        |
| 25  | 1        |
+-----+----------+
(2 rows)
```

> Every row above came out of the **real engine** — parsed, planned, executed against a B+tree on
> disk, and durably written through the WAL. Close it, reopen it, the data is still there.

---

## ✨ Highlights

| | |
|---|---|
| 🌳 **B+tree storage** | Page-based (8 KiB pages), slotted layout for variable-length tuples. OLTP-tuned: fast point lookups, range scans, in-place updates. |
| 🛟 **Crash-safe durability** | Write-ahead log + full **ARIES** recovery (Analysis → Redo → Undo), per-page LSN, CRC32 checksums, checkpoints. De-risked first with a fault-injection harness. |
| 🔀 **MVCC concurrency** | Postgres-style version chains with **Snapshot Isolation** — readers never block writers; write-write conflicts abort. |
| 🧠 **Real query engine** | `sqlparser` → hand-built **binder → logical plan → rule-based optimizer → volcano executor**. Predicate/projection pushdown, constant folding, heuristic join ordering. |
| 🔗 **Multi-way & outer joins** | 3+ table joins with `INNER` / `LEFT` / `RIGHT` / `FULL OUTER`, self-joins via aliases, `GROUP BY` aggregation **over joins**, and `SELECT DISTINCT`. |
| 📦 **Embeddable *and* server** | Synchronous core embeds directly into any Rust app; the async server wraps it for networked access. |
| ✅ **Verified against SQLite** | Differential tests run identical SQL against BarrelDB and SQLite and assert the result sets match. SQLite is the oracle. |

---

## 🏗️ Architecture at a glance

```
        db-cli / db-server          binaries: psql-like REPL, network daemon
                │
            db-engine               embeddable API: Database / Connection / Transaction
            ├── db-sql              parse → bind → plan → optimize
            └── db-core             pages · buffer pool · WAL/ARIES · B+tree · MVCC
```

`db-core` and `db-engine` are **fully synchronous** — async lives only in `db-server`. Keeping the
core sync maximizes reusability: the voice/messaging app embeds it directly, and async callers just
wrap engine calls in `spawn_blocking`.

### Workspace crates

| Crate | Responsibility |
|-------|----------------|
| [`db-core`](crates/db-core)     | Storage internals: pages, buffer pool (Clock/Second-Chance eviction), WAL + ARIES recovery, B+tree, MVCC. Synchronous, no networking. |
| [`db-sql`](crates/db-sql)       | SQL frontend: parse (via `sqlparser`) → bind → logical plan → rule-based optimize. |
| [`db-engine`](crates/db-engine) | The embeddable API — `Database` / `Connection` / `Transaction`. |
| [`db-server`](crates/db-server) | **PostgreSQL-wire** network daemon — connect `psql`, DBeaver, JDBC, `psycopg`, … with no custom driver. |
| [`db-cli`](crates/db-cli)       | A `psql`-like REPL for development and demos. |

📖 Full design write-up: [`docs/ARCHITECTURE.md`](docs/ARCHITECTURE.md) · Decisions recorded as [ADRs](docs/adr/).

---

## 🚀 Quick start

**Requirements:** a stable Rust toolchain (pinned in [`rust-toolchain.toml`](rust-toolchain.toml)) and a C linker (`gcc`/`clang`).

```sh
# Clone
git clone https://github.com/<you>/BarrelDB.git
cd BarrelDB

# Build & test the whole workspace
cargo test

# Fire up the interactive SQL REPL
cargo run -p db-cli            # uses ./barreldb.db + ./barreldb.wal
cargo run -p db-cli /tmp/mydb  # custom database path
```

In the REPL, terminate statements with `;` (they can span multiple lines), and type `:q` to quit.

### Embed it in your own Rust app

```rust
use db_engine::{Database, Outcome};

fn main() -> anyhow::Result<()> {
    // Opens (creating if needed) and runs crash recovery on an existing database.
    let mut db = Database::open("app.db", "app.wal")?;

    db.execute("CREATE TABLE notes (id INT, body TEXT);")?;
    db.execute("INSERT INTO notes VALUES (1, 'hello barrel');")?;

    for outcome in db.execute("SELECT * FROM notes;")? {
        if let Outcome::Select { columns, rows } = outcome {
            println!("{columns:?}");
            for row in rows {
                println!("{row:?}");
            }
        }
    }

    db.checkpoint()?; // flush a recovery checkpoint
    Ok(())
}
```

### Connect a GUI (DBeaver, DataGrip) or `psql`

BarrelDB speaks the **PostgreSQL wire protocol**, so any Postgres client connects with **no custom driver**:

```sh
cargo run -p db-server            # serves ./barreldb.db on 127.0.0.1:5432 (no password)
cargo run -p db-server /tmp/mydb  # custom database path
```

Then point a client at it:

```sh
psql -h 127.0.0.1 -p 5432 -U postgres        # any user works; no password
```

**In DBeaver:** *New Connection → PostgreSQL →* host `127.0.0.1`, port `5432`, database `postgres`, any username, no password. Open a SQL editor and run `CREATE TABLE` / `INSERT` / `SELECT` / joins against the real engine. The server logs every query to stdout (`tracing`), so you can follow activity like a real database.

> **Discovering your schema:** use `SHOW TABLES` and `DESCRIBE <table>` (or `SHOW COLUMNS FROM <table>`) — these work in the REPL, over the wire, and from your own app. DBeaver's *navigator tree* relies on Postgres `pg_catalog` introspection, which BarrelDB does not emulate yet, so browse with `SHOW TABLES` in the SQL editor for now.
>
> **Heads-up:** the engine is single-connection, so the server serializes clients behind a mutex (multiple connections work, but one query runs at a time). With no `BARRELDB_USER`/`PASSWORD` set, the default is **no authentication, localhost only** — convenient for local development.

---

## 🌐 Hosting on a server (VPS / VM)

The server is configured by environment variables (or a positional path arg):

| Variable | Default | Purpose |
|----------|---------|---------|
| `BARRELDB_DATA` | `barreldb` | Database base path (`.db` + `.wal`). |
| `BARRELDB_LISTEN` | `127.0.0.1:5432` | Address/port to bind. |
| `BARRELDB_USER` / `BARRELDB_PASSWORD` | *(none)* | Enable **SCRAM-SHA-256** auth (set both, or neither). |
| `BARRELDB_TLS_CERT` / `BARRELDB_TLS_KEY` | *(none)* | PEM cert + key to enable **TLS** (set both, or neither). |

**Safety guard:** the server **refuses to start** on a non-loopback address without authentication, and warns if it binds publicly without TLS. You can't accidentally expose an open database.

### Run it publicly (auth + TLS)

```sh
# obtain a TLS cert (e.g. Let's Encrypt / certbot), then:
BARRELDB_LISTEN=0.0.0.0:5432 \
BARRELDB_USER=admin \
BARRELDB_PASSWORD='a-long-random-secret' \
BARRELDB_TLS_CERT=/etc/barreldb/fullchain.pem \
BARRELDB_TLS_KEY=/etc/barreldb/privkey.pem \
db-server /var/lib/barreldb/data
```

Clients then connect with the password over TLS — e.g. `psql "host=db.example.com user=admin sslmode=require"`, or in DBeaver set **SSL = require** and enter the username/password.

### Run under systemd

```ini
# /etc/systemd/system/barreldb.service
[Unit]
Description=BarrelDB server
After=network.target

[Service]
User=barreldb
Environment=BARRELDB_LISTEN=0.0.0.0:5432
Environment=BARRELDB_USER=admin
Environment=BARRELDB_PASSWORD=a-long-random-secret
Environment=BARRELDB_TLS_CERT=/etc/barreldb/fullchain.pem
Environment=BARRELDB_TLS_KEY=/etc/barreldb/privkey.pem
ExecStart=/opt/barreldb/db-server /var/lib/barreldb/data
Restart=on-failure

[Install]
WantedBy=multi-user.target
```

```sh
cargo build --release -p db-server     # -> target/release/db-server
sudo systemctl enable --now barreldb
journalctl -u barreldb -f              # follow query logs
```

### ⚠️ Before you expose it to the internet

Auth + TLS close the biggest holes, but this is a young engine — please also:

- **Firewall the port** to known client IPs where possible (`ufw allow from <ip> to any port 5432`).
- Know the limits: **single-connection** (one query at a time — a slow query blocks others, so it is **not** hardened against denial-of-service), no connection limits, no rate limiting.
- **Don't trust it with irreplaceable data yet.** Keep backups (copy the `.db` + `.wal`); it's Phase-1a.
- Prefer an **SSH tunnel** if it's only you: keep `BARRELDB_LISTEN=127.0.0.1:5432` and `ssh -L 5432:127.0.0.1:5432 user@host` (DBeaver has a built-in SSH-tunnel tab). That needs no open port and no TLS setup.

---

## 🧩 Supported SQL

BarrelDB implements a focused, correct subset — and grows it deliberately.

**Today**

- **DDL** — `CREATE TABLE`, `CREATE INDEX`
- **DML** — multi-row `INSERT ... VALUES`, `UPDATE ... SET ... WHERE`, `DELETE ... WHERE`
- **Queries** — `SELECT` with projection / `*`, `WHERE` (comparisons, `AND` / `OR`), `ORDER BY`, `LIMIT`, `DISTINCT`
- **Aggregation** — `GROUP BY` with `COUNT`, `SUM`, `MIN`, `MAX`, `AVG` — including **over joins**
- **Joins** — **multi-way** (3+ tables); `INNER`, `LEFT`, `RIGHT`, and `FULL OUTER`; `CROSS` / comma joins; self-joins via table aliases (`ON` is kept separate from `WHERE` so outer joins null-pad correctly)
- **Transactions** — `BEGIN` / `COMMIT` / `ROLLBACK`
- **Introspection** — `SHOW TABLES`, `DESCRIBE <table>` / `SHOW COLUMNS FROM <table>`
- **Types** — `INT`, `TEXT`, `BOOL`, `REAL`, `BLOB`
- **Access** — embeddable Rust library, `psql`-like CLI, **or a PostgreSQL-wire server** for GUI tools

**Not yet** *(the binder reports these as unsupported, by design)*

- `OFFSET`, `WITH` (CTEs), `FETCH`
- `JOIN ... USING` / `NATURAL JOIN`, `IN` / subquery predicates
- `UPDATE ... FROM`

---

## 🔬 Design decisions (the short version)

- **Storage = B+tree, not LSM.** B-trees match OLTP read/update patterns; LSM compaction and
  read-amplification buy little here. *([ADR-0002](docs/adr/0002-storage-btree-mvcc.md))*
- **Concurrency = MVCC + Snapshot Isolation**, over pure two-phase locking — readers don't block writers.
- **Durability = WAL + ARIES**, the riskiest component, so it's built and fault-injection-tested first.
- **Reuse the parser, hand-build everything else.** The raw `sqlparser` AST is confined to a single
  `parse` function so the parser stays swappable — the binder, planner, optimizer, and executor are all ours.
- **Volcano / iterator execution** first (simple and correct for OLTP); vectorized/columnar deferred.

---

## 🗺️ Roadmap

- ✅ **Phase 1a — critical path (current):** pages → buffer manager → B+tree → WAL → ARIES
  (fault-injection tested) → MVCC; core DML + `SELECT … WHERE`, aggregates, joins, transactions;
  embeddable API + `db-cli`. Cross-checked against a SQLite oracle.
- 🔜 **Next:** join/aggregate hardening, vacuum/GC for MVCC versions, server mode (likely the
  PostgreSQL wire protocol via `pgwire`), and cost-based optimization.

---

## 🤝 Contributing

BarrelDB is built foundations-first and welcomes thoughtful contributions. The codebase favors
clarity and correctness over cleverness; every decision of consequence gets an [ADR](docs/adr/).
Start with [`docs/ARCHITECTURE.md`](docs/ARCHITECTURE.md), run `cargo test`, and open an issue to
discuss anything substantial before sending a PR.

---

## 📜 License

Licensed under the **Apache License, Version 2.0**. See the workspace [`Cargo.toml`](Cargo.toml).

<div align="center">

**BarrelDB** — *built by hand, for the long term.* 🛢️

</div>
