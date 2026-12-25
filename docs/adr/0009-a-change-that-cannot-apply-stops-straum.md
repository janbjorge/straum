# ADR-0009: A change that can't apply stops Straum

Status: Accepted 2026-11-10; revised 2026-12-25

## Context

Straum cannot apply some changes to cells. Examples are a row that does
not fit, an altered table and a transaction too big to hold. A slot can
also hold too much WAL. Each orchestrator already restarts a process
that exits.

## Decision

A failure of the writer or the server ends Straum with exit 1. The next
start makes a new slot and loads in full. In the reload mode, a start
can serve the save file instead (ADR-0027). Straum also
stops past `--max-transaction-rows`, `--max-stream-memory`, `--max-dim-rows`,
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
not use that WAL again.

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
- Apply details that the design page once held. Each turn of the writer
  reads the WAL position when a second has passed since the last reading
  ended. The reading runs under a 200 ms `lock_timeout`, because
  `pg_publication_tables` locks each published table. At that timeout it
  skips only the check of the publication's tables. A setup problem stops
  Straum at once. On any other failure the reading tries once on a new
  connection, then gives the error of the stream thread, or else the
  verdict of the watchdog.
- The writer applies the queued commits of a batch under one lock. The
  batch ends when the queue is empty, when an ask waits, or after 10 ms.
  The wait for the lock does not count. A reading of the WAL never runs
  under the lock, so a batch delays it by 10 ms and the rest of one commit
  at most.
- The watchdog reads what the slot holds every second on its own
  connection. Past `--max-retained-wal` it shuts the sockets of the
  stream and the load, and has PostgreSQL end the session of the slot each
  second the slot is still there. Its clock shuts the same sockets after
  10 seconds without a reading.
- The memory watch reads the resident memory of the process every second,
  from `/proc/self/status`, or from `ps` where that file is missing. It
  keeps the file open, so it reads on when the connections hold every file
  descriptor. It reads once before its thread starts. A limit it cannot
  read fails the start. Without a limit, a system with no readable figure
  runs with no watch.
