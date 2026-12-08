# ADR-0027: A restart resumes from the save file

Status: Accepted 2026-12-08; revised 2026-12-08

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
