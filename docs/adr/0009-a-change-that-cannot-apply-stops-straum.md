# ADR-0009: A change that can't apply stops Straum

Status: Accepted 2026-11-10; revised 2026-12-07

## Context

Some changes can't be applied to cells: a row that doesn't fit, an
altered table, a transaction too big to buffer, a slot that holds too
much WAL. Readiness also needs a measure of lag. The applied LSN means
nothing without the server's LSN, and a commit time stops on a quiet
database.

## Decision

Straum fails hard. A failure of the writer or the server logs the error
and ends the process with exit 1. The orchestrator starts Straum again,
and the new process loads from a new slot. An error of one client's
connection does not stop Straum.

Straum stops past each of these limits. The guide's `cli.md` gives
their defaults:

- `--max-transaction-rows`: the rows that one transaction changes.
- `--max-stream-memory`: the bytes of the commits that the stream
  holds. One transaction of 9,000 rows held 360 MB of text.
- `--max-retained-wal`: the WAL that the slot holds. Azure fixes
  `max_slot_wal_keep_size` at `-1`, so the server sets no limit there.
- `--max-memory` (ADR-0010).

The stream reports to the server the WAL that it has read, not what the
writer has applied. The slot is temporary and never streams twice, so
the server needs none of that WAL.

A watchdog on its own connection reads the WAL that the slot holds,
each second. Past the limit, it shuts the sockets of the stream and the
load. Then it runs `pg_terminate_backend` on the slot's session each
second until the slot is gone. A clock thread with no network ends the
stream the same way after 10 seconds without a reading.

The writer reads `pg_current_wal_insert_lsn()` once a second. Lag is
the time since the last reading that Straum had wholly applied.
`/readyz` is off past `--max-lag`. A physical slot counts its WAL
from where Straum made it, as the server recycles older WAL anyway.

Straum does not take these alternatives:

- A retry inside the process, with a backoff from 1 s to 60 s. Each
  failure left state to reset, and each orchestrator has a backoff.
- A reload of only the table that failed, while the others answer.
- A report of the applied WAL. A long load then met the WAL limit.
- One `pg_terminate_backend`. A walsender whose client reads nothing
  blocks on its FATAL and keeps the slot (PostgreSQL 17 to 19, 100 s).
- A check in the stream thread. A full queue stops it reading.
- The write position for lag. Under `synchronous_commit = off`, an
  `as_of` from it led the commit.
- pgoutput 2, which sends a large transaction in parts before its
  commit. Straum would hold the parts under `--max-stream-memory`, and
  must drop those of a transaction that aborts.

## Consequences

- Straum has one recovery path: a new start. The restart count of the
  orchestrator shows a setup that fails each start.
- The WAL limit holds when every other thread of Straum is stuck. It
  costs one connection and one query each second.
- A network cut stops Straum after 10 seconds. The server ends the
  slot's session at `wal_sender_timeout`. Its other sessions stay until
  its TCP gives up, unless the DSN sets the `tcp_` settings.
- The server writes a large transaction to disk past
  `logical_decoding_work_mem`. The DSN can raise that value.
- Lag is up to 1 second too long, never too short.
- No reply comes from a failure to the next start, as the port closes.
  The last log lines say why Straum stopped.
