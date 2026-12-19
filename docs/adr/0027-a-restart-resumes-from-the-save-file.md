# ADR-0027: A restart resumes from the save file

Status: Accepted 2026-12-08; revised 2026-12-19

## Context

Each start makes a temporary slot and loads each spec table from
PostgreSQL (ADR-0007). A full load reads every row, holds
`AccessShareLock` on each table and pins a snapshot until it commits.
Each crash, deploy and restart puts this load on the primary again
(research/PERSISTENCE.md, section 1). A physical stream can start at a
write-ahead log (WAL) position older than its slot, if the server still
holds that WAL (research/persistence/physical-resume.md, Q1).

## Decision

A restart of the physical stream (ADR-0008) resumes from the save file
(ADR-0026). The goal is less load on PostgreSQL. A resume can be
slower than a full load, and Straum still resumes.

PostgreSQL stays the source of truth. The save file is a cache that
can only skip work. Any doubt gives a full load, never a resume. Each
start deletes the file after it reads it. So a resume that fails is
never tried again, and the next start loads in full.

A save holds the cells, the log sequence number (LSN) of the last
applied commit and a checkpoint redo point. That redo point is at or
before the saved LSN, and before each transaction open at that LSN. A
resume makes a new temporary physical slot and streams from the saved
redo point. It skips each commit at or below the saved LSN (Q4). Asks
get not ready until the resume reaches where the server stood when it
began, as during a full load.

Only the rules of the server keep that WAL: the checkpoint,
`wal_keep_size` and archiving (Q2). So a long outage gives a full load,
and Straum never keeps WAL on the server while it is down. The logical
stream keeps a full load on each start, because a new logical slot
cannot decode older WAL (Q8).

The reload mode (ADR-0028) uses the save file too. It saves after each
swap, the first load included, and makes no save at a stop: the save
of the last swap is already on disk. A save holds the snapshot time of
the store in a critical section before the store, and no redo point.
A start serves the saved store in place of the first load only when
the checks below pass, a reload wrote the file, the snapshot time is
not after the clock of the server, and the age is below the interval.

The age is the clock of the server minus the snapshot time, so one
clock gives both times. The start reads the origin one time, in one
SQL statement with `pg_control_system()` and `pg_walfile_name(pg_lsn)`
on a plain connection. Each save of the run writes that origin, so a
change during the run gives a full load at the next start. The start
still deletes the file when it reads it. After a serve, Straum writes
the save again, so that a second restart before the next swap finds
it.

A start resumes only when each check passes:

- The file reads whole, and its format and spec hash agree with the
  binary and the spec (ADR-0026).
- The system identifier and the timeline are the saved ones.
- Each spec table, column and type is as saved.
- The server holds the WAL from the saved redo point. A refusal before
  the stream reaches the saved LSN gives a full load. After that LSN,
  a refusal stops Straum (ADR-0009).

By default the file lives on an `emptyDir`, which survives only a
container restart. A volume that survives a deploy is an opt-in value
of the chart, with a StatefulSet or the Recreate strategy (ADR-0012).
The default keeps the surge rollout.

We do not know if Azure allows a physical stream from outside. No
Microsoft Learn page allows it. A test on 2026-07-08 against an Azure
test server on PostgreSQL 17 got "28000: no pg_hba.conf entry for
replication connection" (Q6). This record does not claim a resume on
Azure.

Rejected:

- A permanent slot. It keeps WAL while Straum is down, and on Azure no
  setting bounds it (`max_slot_wal_keep_size` stays at -1).
- A resume of the logical stream. It must have a permanent slot,
  because a new logical slot skips older commits with no error (Q8).
- A save only at shutdown. A crash gives no save, and a large save
  rarely fits in the grace period of 30 s (PERSISTENCE.md, K6).
- A witness row or a check of WAL records. Each adds parts that can
  fail, for one rare event.
- The clock of the host that runs Straum for the age of a reload save.
  It can differ from the clock of the server.
- A header version 2 for the snapshot time. A new critical section
  makes an older build load in full, and the container stays as it is.
- A read of the origin in each round. It adds a statement to each
  round, and the next start finds a change anyway.
- No delete on read in the reload mode. A decode that crashes would
  then crash each start.

## Consequences

- A crash restart of the physical stream does no full load while the
  server holds the WAL. A deploy does no full load only with the
  opt-in volume, and then it has a gap in answers.
- The window is short. A model of the production server gives about
  29 to 39 minutes after a save at the mean WAL rate, and less at peaks
  (Q5).
- A failover, a point-in-time restore, a change of spec, schema or
  format, or a lost file gives a full load.
- A restore of PostgreSQL from a disk snapshot keeps the system
  identifier and the timeline, so the checks do not find it. After
  such a restore, delete the save file. The next start then loads in
  full.
- The logical stream gets no gain. Each of its starts loads in full.
- A resume holds one slot and one WAL sender, as a full load does
  (Q7). On Azure there is no gain until a test shows a physical stream
  from outside.
- The file holds cells and no rows, so it is not a log of changes
  (ADR-0003).
- In the reload mode, a restart inside the interval is ready at once.
  A restore from a disk snapshot, or a clone, inside the interval is
  not found. The next round corrects the store.
- In the reload mode, a schema change or a failover during the run
  makes the next start load in full. A stop during a save does too.
