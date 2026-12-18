# ADR-0009: A change that can't apply stops Straum

Status: Accepted 2026-11-10; revised 2026-12-18

## Context

Straum cannot apply some changes to cells. Examples are a row that does
not fit, an altered table and a transaction too big to hold. A slot can
also hold too much WAL. Each orchestrator already restarts a process
that exits.

## Decision

A failure of the writer or the server ends Straum with exit 1. The next
start makes a new slot and loads in full, or the physical stream
resumes from the save file (ADR-0027). Straum also
stops past `--max-transaction-rows`, `--max-stream-memory`,
`--max-retained-wal` and `--max-memory` (ADR-0010). Azure fixes
`max_slot_wal_keep_size` at `-1`, so there `--max-retained-wal` is the
only WAL limit.

A reload round is the one exception. The writer of `Writer::reloading`
loads every table into a new store beside the served store. A round
that fails keeps the served store, and the next round tries again. The
round leaves no state to reset, because the served store does not change
until the swap. A failed first load and a failed stream still end
Straum.

The exception applies to each failure of a round: its open, its loads
and its reading of the WAL. The memory watch of `--max-memory` still
ends Straum during a round.

The stream reports the WAL that it has read, not the WAL that the writer
has applied. A temporary slot never streams twice, so the server does
not use that WAL again. A resume makes a new slot and starts at the
redo point of the save file (ADR-0027).

A watchdog on its own connection reads the WAL that the slot holds each
second. Past the limit, or when it cannot read the slot for 10 seconds,
it shuts the sockets of the stream. Then it ends the slot's session each
second until the slot is gone. This works when no other thread of Straum
moves.

Once a second, the writer reads `pg_current_wal_insert_lsn()`. Lag is
the time since the last value that Straum has wholly applied. `/readyz`
is off past `--max-lag`.

In the reload mode, the writer reads no position between rounds. A
round reads it two times: before the snapshot and at the swap. The lag
is then the time since the start of the round that made
the served store (ADR-0028).

Rejected:

- A retry inside the process, other than a reload round. Each failure
  left state to reset.
- A report of the applied WAL. A long load then met the WAL limit.
- One `pg_terminate_backend`. A walsender whose client reads nothing
  keeps the slot after it (PostgreSQL 17 to 19).
- pgoutput 2. Straum would hold the parts of a large transaction under
  the same `--max-stream-memory`.

## Consequences

- Straum has one recovery path for a stream and for a first load: a
  new start. A failed reload round keeps the served store.
- A network cut stops Straum after 10 seconds. With Straum's TCP times,
  the server ended an idle session and a session that sent data 62 s to
  68 s after a cut. The test used PostgreSQL 18 on Linux. With the
  defaults of the server, both sessions were still there after 7
  minutes. The script that measured this is in git history. Its last
  commit is ebb19183: `git show ebb19183:bench/tcp_cut.py`.
- No reply comes between a failure and the next start. The last log
  lines say why Straum stopped.
