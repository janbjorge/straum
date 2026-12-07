# ADR-0009: A change that can't apply stops Straum

Status: Accepted 2026-11-10; revised 2026-12-07

## Context

Some changes can't be applied to cells: a row that doesn't fit, an
altered table, a transaction too big to hold, or a slot that holds too
much WAL. Each orchestrator already restarts a process that exits.

## Decision

A failure of the writer or the server ends Straum with exit 1. The next
start loads from a new slot. Straum also stops past
`--max-transaction-rows`, `--max-stream-memory`, `--max-retained-wal`
and `--max-memory` (ADR-0010). Azure fixes `max_slot_wal_keep_size` at
`-1`, so there `--max-retained-wal` is the only WAL limit.

The stream reports the WAL that it has read, not the WAL that the
writer has applied. A temporary slot never streams twice, so the server
needs none of that WAL.

A watchdog on its own connection reads the WAL that the slot holds each
second. Past the limit, or after 10 seconds without a reading, it shuts
the sockets of the stream. Then it ends the slot's session each second
until the slot is gone. This works when all other threads are stuck.

Lag is the time since the last `pg_current_wal_insert_lsn()` reading
that Straum has wholly applied. `/readyz` is off past `--max-lag`.

Rejected:

- A retry inside the process. Each failure left state to reset.
- A report of the applied WAL. A long load then met the WAL limit.
- One `pg_terminate_backend`. A walsender whose client reads nothing
  keeps the slot after it (PostgreSQL 17 to 19).
- pgoutput 2. Straum would hold the parts of a large transaction under
  the same `--max-stream-memory`.

## Consequences

- Straum has one recovery path: a new start.
- A network cut stops Straum after 10 seconds. With Straum's TCP times,
  the server ended an idle and a sending session 62 s to 68 s after a
  cut (PostgreSQL 18, Linux). With its defaults, both were still there
  after 7 minutes. `just tcp-cut` measures this again.
- No reply comes between a failure and the next start. The last log
  lines say why Straum stopped.
