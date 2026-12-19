# ADR-0027: A restart resumes from the save file

Status: Accepted 2026-12-08; revised 2026-12-19

## Context

Each start loads each spec table from PostgreSQL (ADR-0007). A full
load reads every row, holds `AccessShareLock` on each table and pins a
snapshot until it commits. Each crash, deploy and restart puts this
load on the primary again (research/PERSISTENCE.md, section 1). In the
reload mode (ADR-0028), each round is such a load too.

## Decision

A restart in the reload mode serves the save file (ADR-0026) in place
of the first load. The goal is less load on PostgreSQL. The logical
stream keeps a full load on each start, because a new logical slot
cannot decode older WAL (Q8). Until 2026-12-19 a restart of the
physical stream (ADR-0008) resumed from the save file. That stream and
its resume are removed.

PostgreSQL stays the source of truth. The save file is a cache that
can only skip work. Any doubt gives a full load, never a serve. Each
start moves the file aside, to `straum.save.serving`, before it
decodes the file. So a crash in a decode leaves no save file, and the
next start loads in full. After a serve, the start puts the file back.

The reload mode saves after each swap, the first load included, and
makes no save at a stop: the save of the last swap is already on disk.
A save holds the cells and the snapshot time of the store, in a
critical section before the store.

The age is the clock of the server minus the snapshot time, so one
clock gives both times. The start reads the origin one time, in one
SQL statement with `pg_control_system()` and `pg_walfile_name(pg_lsn)`
on a plain connection. Each save of the run writes that origin, so a
change during the run gives a full load at the next start. After a
serve, Straum puts the file back, so that a second restart before
the next swap finds it. A serve writes no new store.

A start serves the saved store only when each check passes:

- The file reads whole, and its format and spec hash agree with the
  binary and the spec (ADR-0026).
- The file holds the snapshot time. A file with none gives a full load.
- The system identifier and the timeline are the saved ones.
- Each spec table, column and type is as saved.
- The snapshot time is not after the clock of the server, and the age
  is below the interval.

By default the file lives on an `emptyDir`, which survives only a
container restart. A volume that survives a deploy is an opt-in value
of the chart, with a StatefulSet or the Recreate strategy (ADR-0012).
The default keeps the surge rollout.

Rejected:

- A resume of the logical stream. It must have a permanent slot,
  because a new logical slot skips older commits with no error (Q8). A
  permanent slot keeps WAL while Straum is down, and on Azure no
  setting bounds it (`max_slot_wal_keep_size` stays at -1).
- A save only at shutdown. A crash gives no save, and a large save
  rarely fits in the grace period of 30 s (PERSISTENCE.md, K6).
- The clock of the host that runs Straum for the age of a save. It can
  differ from the clock of the server.
- A new header version for the snapshot time. A new critical section
  makes an older build load in full, and the container stays as it is.
- A read of the origin in each round. It adds a statement to each
  round, and the next start finds a change anyway.
- A file that stays in place during a decode. A decode that crashes
  would then crash each start.
- A new write after each serve. It encodes and syncs the whole store
  only to put back the file that the start moved aside.

## Consequences

- A restart inside the interval is ready at once. A deploy is ready at
  once only with the opt-in volume.
- A failover, a point-in-time restore, a change of spec, schema or
  format, a stop during a save, or a lost file gives a full load.
- A restore from a disk snapshot, or a clone, inside the interval is
  not found, because it keeps the system identifier and the timeline.
  The next round corrects the store.
- The logical stream gets no gain. Each of its starts loads in full.
- The file holds cells and no rows, so it is not a log of changes
  (ADR-0003).
