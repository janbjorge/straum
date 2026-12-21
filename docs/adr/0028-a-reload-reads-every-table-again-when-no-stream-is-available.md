# ADR-0028: A reload reads every table again when no stream is available

Status: Accepted 2026-12-18; revised 2026-12-21

## Context

The logical stream needs more than `SELECT`: logical decoding and a
role with `REPLICATION`. Some managed PostgreSQL services do not give
the `REPLICATION` attribute or logical decoding. On such a server
Straum could not start.

## Decision

`--reload-every SECONDS` selects the reload mode for `run`, `check`
and `plan`. The role needs only
`SELECT`. Straum makes no slot, no publication and no replication
connection, and it needs no `REPLICA IDENTITY`.

A round reads `pg_current_wal_insert_lsn()`, then opens one
`READ ONLY`, `REPEATABLE READ` transaction on one plain connection.
It loads every table of the spec in that snapshot into a new store
beside the served store. It swaps the new store in under the write
lock, and drops the old store after it releases the lock. Asks answer
the served store until the swap (design.md, "A reload round").

The position of a swap is the larger of the insert position read
before the snapshot and the last position plus 1. In the reload mode
the position is a label of the store. A commit below it can be absent
from the store until the next round. A client must not use it to read
its own write. The swap clears what each commit touched, so the next
run of each feed after a swap reads its whole ask (ADR-0024).

A failed round keeps the served store, logs the error, and the next
round runs at the next interval. This is the exception that ADR-0009
names. A failed first load still ends Straum.

The next round falls due one interval after the last round started. A
round that takes longer than the interval logs a line. The next round
then falls due one interval after it ends, so rounds never run back to
back. Lag counts from the start of the round that made the served
store. So it grows to about the interval plus the time of a round, and
`--max-lag` at or below `--reload-every` is a usage error. The
operator sets `--max-lag` above the interval plus the time of a round.

Two stores are in memory during a round. The guard of ADR-0010 checks
only the rounds before the first round that succeeds. Size
`--max-memory` and the container above two times the store.

With `--save-dir`, the reload mode saves after each swap, and a start
serves a save that is younger than the interval (ADR-0027).
`--save-dir` without `--reload-every` is a usage error. A standby is
refused as the source, as for the logical stream. A `SQL_ASCII`
database is refused, as for the logical stream.

The reload mode replaced the physical stream (ADR-0008) on 2026-12-19.
That stream needed a role with `REPLICATION` too. On Amazon RDS and
Aurora no role can open it, and an Azure test server refused it on
2026-07-08. The reload mode needs only `SELECT`, on each server that
Straum supports.

Rejected:

- A skip of a round when nothing changed, by a change counter or a
  compare of positions. A read-only scan can write WAL through hint
  bits, so the position moves with no change. And a position that does
  not move does not prove that no row changed for the snapshot. Each
  check is one more thing to prove.
- A stop at each failed round. A round builds beside the served store,
  so a failure leaves no state to reset.

## Consequences

- A role with only `SELECT` can feed Straum, on any server that
  Straum supports.
- Freshness is the interval plus the time of a round, not the time of
  one commit.
- Each round reads every row of every spec table. The cost grows with
  the size of the tables, not with the rate of changes.
- Each round is one long transaction on the server. It holds back
  vacuum for its time, and its `ACCESS SHARE` locks make a rewrite or
  a drop of a spec table wait.
- A round needs memory for two stores.
- The limits of the logical stream, such as `--max-retained-wal`, have
  no effect in the reload mode.

## Measured

On 2026-12-19, `straum run bench/trips.sql --reload-every 60` ran on
the six months of taxi trips of the performance page, with
`--max-lag 3600` and `--save-dir`. `just taxi shell` started PostgreSQL
with the trips, and the binary of `just build` ran by hand beside it.
Each load and each round read 20,332,093 rows. A start with no save
was ready 12.43 to 12.75 s after the start, in five starts. In three
later rounds, the load took 12.7, 12.7 and 12.9 s, and the time from
the snapshot to the end of the save was 13.1 to 13.3 s.

Each of four saves after a swap took 0.4 s, and the save file had 406
MiB. A restart that served a save younger than the interval was ready
0.51 to 0.52 s after the start, in three restarts.

The memory numbers come from the Linux image of `just image` (musl).
The image ran in Docker on an Apple M2 Pro (arm64), with PostgreSQL
18. Each measured round peaked at 400 to 407 MiB of resident memory,
approximately 2.00 times the resident memory after the first load,
because two stores were in memory. The longest run had 255 rounds.
The binary of `just build` on macOS peaked at 2.25 to 2.58 times the
resident memory before a round, because macOS gives memory back late.

Between rounds, the resident memory increased over the rounds. After
the first load, Straum held about 203 MiB. After 60 rounds at an
interval of 30 s, it held 304 MiB. After 255 rounds at an interval of
10 s, it held 382 MiB at its lowest point between two rounds. The peak
of a round did not increase. Leave a margin of 2.2 times: it covered
each measured round.

Some runs had a container memory limit of 2.05 to 2.3 times the
resident memory after the first load, with the save directory on a
volume. Straum completed the first load, four rounds and each save.
At the limit, the kernel freed the page cache of the save file and
stopped no process.

A run had 60 rounds, a limit of 2.3 times, `--max-memory` at 2.2
times and a save directory. It skipped no round and stopped no
process. With `--max-memory` at 1.9 times, Straum skipped each round
and served the store of the first load. At 2.1 times and above, each
round completed.
