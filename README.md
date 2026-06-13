# BarrelDB

> Part of **ProjectBTK**. Sibling repo: [Baxon](../Baxon) — the voice/messaging app that embeds this engine.

An open-source **relational SQL database engine written in Rust**, usable both as
an **embeddable library** and as a **server**. Built foundations-first, for the
long term.

> Status: **Phase 0 — scaffold.** The engine internals (storage, WAL/recovery,
> MVCC, planner, executor) are implemented in Phase 1a. See
> [`docs/ARCHITECTURE.md`](docs/ARCHITECTURE.md) and the roadmap.

## Workspace layout

| Crate | Purpose |
|-------|---------|
| [`db-core`](crates/db-core)     | Storage internals: pages, buffer pool, WAL + ARIES recovery, B+tree, MVCC. Synchronous, no networking. |
| [`db-sql`](crates/db-sql)       | SQL frontend: parse (via `sqlparser`) → bind → plan → optimize. |
| [`db-engine`](crates/db-engine) | The embeddable API (`Database`/`Connection`/`Transaction`). |
| [`db-server`](crates/db-server) | Network daemon wrapping the engine (sessions, auth, wire protocol). |
| [`db-cli`](crates/db-cli)       | A `psql`-like REPL for development and demos. |

## Build & test

```sh
cargo test          # run all unit tests
cargo run -p db-cli # try the (Phase 0) SQL parsing REPL
```

Requires a stable Rust toolchain (see `rust-toolchain.toml`) and a C linker
(`gcc`/`clang`) for linking.

## Design at a glance

- **Storage:** page-based **B+tree** (8 KiB pages), buffer pool with
  Clock/Second-Chance eviction.
- **Durability:** write-ahead log + **ARIES** crash recovery.
- **Concurrency:** **MVCC** with Snapshot Isolation.
- **Queries:** `sqlparser` → hand-built binder/planner → **rule-based** optimizer
  → **volcano** (iterator) executor.
- **Reuse line:** we hand-build the engine internals; we reuse the SQL *parser*.

## License

Apache-2.0 (see workspace `Cargo.toml`).
