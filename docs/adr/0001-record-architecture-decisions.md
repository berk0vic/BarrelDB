# ADR 0001 — Record architecture decisions

- **Status:** accepted
- **Date:** 2026-06-14

## Context

This is a long-term, open-source project with significant architectural surface
(a storage engine, a query engine, wire protocols). Decisions need to be
discoverable and their rationale preserved for contributors.

## Decision

We record significant architectural decisions as **Architecture Decision Records
(ADRs)** in `docs/adr/`, one Markdown file per decision, numbered sequentially.
Each ADR states context, the decision, and consequences. Superseded ADRs are
kept and marked, not deleted.

## Consequences

- New significant decisions get a new ADR.
- The format is the lightweight Nygard ADR style.

---

## Template (copy for new ADRs)

```
# ADR NNNN — <title>

- **Status:** proposed | accepted | superseded by ADR-XXXX
- **Date:** YYYY-MM-DD

## Context
<what forces are at play>

## Decision
<what we decided>

## Consequences
<resulting trade-offs, positive and negative>
```
