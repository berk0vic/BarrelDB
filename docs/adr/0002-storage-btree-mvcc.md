# ADR 0002 — B+tree storage with MVCC; reuse the SQL parser

- **Status:** accepted
- **Date:** 2026-06-14

## Context

We are building a relational, transactional engine that also backs a desktop
app's local store (OLTP-leaning: point lookups, range scans, in-place updates).
We want to learn by hand-building the engine, but not to sink the project on
undifferentiated work.

## Decision

1. **Storage = page-based B+tree** (8 KiB pages), not LSM. B-tree matches OLTP
   read/update patterns; LSM's compaction/read-amplification complexity buys
   little here.
2. **Concurrency = MVCC** with Snapshot Isolation (readers don't block writers),
   over pure 2PL.
3. **Durability = WAL + ARIES** crash recovery, de-risked first via fault
   injection.
4. **Reuse `sqlparser`** for SQL parsing; hand-build the binder/planner/optimizer/
   executor. Keep the AST confined to one `parse` function so the parser stays
   swappable.
5. **Execution = volcano/iterator** first; vectorized/columnar deferred.

## Consequences

- We own the hard, interesting parts (storage, recovery, MVCC, planning,
  execution) and skip months of parser plumbing.
- Snapshot Isolation (not Serializable) initially; SSI can be added later.
- No analytics-grade scan performance until/unless vectorization is added.
