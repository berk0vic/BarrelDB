# Architecture — BarrelDB

A relational SQL engine, built foundations-first. This document captures the
intended internal design; ADRs in [`adr/`](adr/) record specific decisions.

## Layering

```
db-cli / db-server          (binaries: REPL, network daemon)
        │
     db-engine              (embeddable API: Database / Connection / Transaction)
     ├── db-sql             (parse → bind → plan → optimize)
     └── db-core            (pages, buffer pool, WAL/ARIES, B+tree, MVCC)
```

`db-core` and `db-engine` are **synchronous**. Async lives only in `db-server`;
callers that need async wrap engine calls in `spawn_blocking`. Keeping the core
sync maximizes reusability (the voice/messaging app embeds it directly).

## Storage engine (`db-core`)

- **Pages** — fixed 8 KiB ([`page::PAGE_SIZE`]), the unit of I/O and buffering.
  Slotted-page layout for variable-length tuples (Phase 1a).
- **Buffer pool** — fixed set of frames; **Clock/Second-Chance** eviction;
  pin/unpin + dirty tracking; page latches (`parking_lot::RwLock`). Latches
  (physical, short) are distinct from locks (logical, transactional).
- **WAL + recovery** — write-ahead log, per-page LSN, **ARIES**
  (Analysis → Redo → Undo) with checkpoints; `crc32fast` checksums. *This is the
  riskiest component; it is de-risked first with a fault-injection harness that
  kills the process at random log points and asserts consistency on reopen.*
- **MVCC** — Postgres-style version chains, snapshot visibility, **Snapshot
  Isolation** default; write-write conflicts abort. Version layout is designed
  with GC/vacuum in mind (naive stop-the-world vacuum first).

## Query frontend (`db-sql`)

`parse` (reusing `sqlparser`) → **binder** (name/type resolution against the
catalog) → **logical plan** (Scan/Filter/Project/Join/Aggregate/Sort) →
**rule-based optimizer** (predicate & projection pushdown, constant folding,
heuristic join ordering) → **physical plan**. Cost-based optimization and
vectorized execution are explicitly deferred.

The raw `sqlparser` AST is confined to `parse`; everything downstream uses our
own plan types, keeping the parser swappable.

## Execution (`db-engine`)

**Volcano / iterator** model (pull-based, tuple-at-a-time) — simple and correct
for OLTP. Each plan node is an iterator producing tuples on demand.

## Roadmap (engine track)

- **Phase 1a (critical path):** pages → buffer manager → B+tree → WAL → ARIES
  (fault-injection tested) → MVCC; `CREATE TABLE`/`INSERT`/`SELECT … WHERE`/basic
  indexes; embeddable API + `db-cli`. Cross-checked against a SQLite oracle.
- **Later:** joins/aggregates hardening, vacuum/GC, server mode (consider the
  PostgreSQL wire protocol via `pgwire`), cost-based optimization.
