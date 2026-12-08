# Resume the physical stream from the save file (Option 1)

Status: research, 2026-12-07. No decision. Nothing in the code changed.

Option 1: after a restart, Straum reads its state from the save file. It
makes a new temporary physical slot, as `--wal physical` does today. It
streams the physical write-ahead log (WAL) from a start point at or before
the saved log sequence number (LSN). If the server still holds that WAL,
Straum resumes. If not, the server refuses and Straum does a full load.

Marks: **R** = read in a source (quote and URL, or file:line). **I** = my
inference. **N** = a note from an earlier session, not a tier-1 source.

Sources:

- PostgreSQL docs, version 18 (and 17 where named), fetched 2026-12-07.
- PostgreSQL source: the local tree `/Users/janbjorge/src/postgres` has
  no `REL_18_STABLE` ref. All file:line references are `master` at
  commit `0f3b42ce806a1ed5a5bf9cbe23b9e3fc1bac9095` (2026-10-19;
  `configure.ac` says `20devel`). The live check ran on PostgreSQL 18.7 and agrees with this source.
- Microsoft Learn pages for Azure Database for PostgreSQL flexible
  server, fetched 2026-12-07.

## TL;DR

- **Option 1 works on PostgreSQL 18, with one condition.** A physical
  start at an LSN older than the new slot streams. A start on WAL that is
  gone fails with SQLSTATE `58P01`. The live check shows both (R).
- **No WAL bloat is possible.** A temporary slot ends with its session.
  While Straum is down, only `wal_keep_size`, the last checkpoint and
  archiving hold WAL (R).
- **The resume window on the production server is about 29 to 39
  minutes after a save**, at the average WAL rate. Peaks make it shorter,
  down to about 19 minutes (I, from R settings). A longer outage gives a
  full load.
- **The decoder must start at a checkpoint redo point.** The save must
  record that redo LSN as well as the saved LSN (I, from R).
- **Azure is the open risk.** No Microsoft Learn page says that an
  external client can open a physical replication connection. An earlier
  live note saw `28000: no pg_hba.conf entry for replication connection`
  on an Azure test server (N). If that holds, `--wal physical` does not
  run on Azure at all, with or without Option 1.

## Q1. Can a physical start use an LSN older than the slot?

**R.** Protocol, `START_REPLICATION`
(https://www.postgresql.org/docs/18/protocol-replication.html):

> "Instructs server to start streaming WAL, starting at WAL location
> XXX/XXX. If TIMELINE option is specified, streaming starts on timeline
> tli; otherwise, the server's current timeline is selected. The server
> can reply with an error, for example if the requested section of WAL
> has already been recycled. On success, the server responds with a
> CopyBothResponse message, and then starts to stream WAL to the
> frontend."

> "If a slot's name is provided via slot_name, it will be updated as
> replication progresses so that the server knows which WAL segments, and
> if hot_standby_feedback is on which transactions, are still needed by
> the standby."

The PostgreSQL 17 page has the same first paragraph
(https://www.postgresql.org/docs/17/protocol-replication.html).

**R.** Protocol, `CREATE_REPLICATION_SLOT` (same page):

> "RESERVE_WAL [ boolean ] If true, this physical replication slot
> reserves WAL immediately. Otherwise, WAL is only reserved upon
> connection from a streaming replication client. The default is false."

> "TEMPORARY Specify that this replication slot is a temporary one.
> Temporary slots are not saved to disk and are automatically dropped on
> error or when the session has finished."

**R.** Source, `StartReplication` in
`src/backend/replication/walsender.c`:

- Lines 891-904: with a slot, the walsender acquires it and checks only
  that it is not logical. The comment at 899-903 says: "We don't need to
  verify the slot's restart_lsn here; instead we rely on the caller
  requesting the starting point to use.  If the WAL segment doesn't
  exist, we'll fail later."
- Lines 1007-1013: the only start point check on the current timeline is
  "requested starting point %X/%08X is ahead of the WAL flush position of
  this server %X/%08X". There is no lower bound.
- Line 1016: `sentPtr = cmd->startpoint;`. The start point is used as
  given.
- Lines 952-953 (timeline branch): "If you ask for too old a starting
  point, you'll get an error later when we fail to find the requested WAL
  segment in pg_wal."

**R.** Source, `ReplicationSlotReserveWal` in
`src/backend/replication/slot.c` lines 1753-1759: a physical slot
reserves from `GetRedoRecPtr()`, "the location of the last redo LSN".
A logical slot on a primary reserves from `GetXLogInsertRecPtr()` (line
1763).

**R.** Logical start, `src/backend/replication/logical/logical.c` lines
630-654: a start before `confirmed_flush` is moved forward: "%X/%08X has
been already streamed, forwarding to %X/%08X".

**I.** A physical start is not moved forward. The walsender streams from
the requested LSN, also when that LSN is before the slot's
`restart_lsn`, and also with no slot. The only test is whether the
segment file exists. The live check below confirms this on 18.7 for a
temporary slot with `RESERVE_WAL` and for no slot.

**I.** The slot does not protect the WAL between the start point and its
own `restart_lsn`. A checkpoint during the catch-up can remove a segment
that Straum has not read yet. Then the stream ends with the Q3 error.
`PhysicalConfirmReceivedLocation` (walsender.c 2522-2541) sets
`restart_lsn` to the flushed LSN of each standby status update, also to
an older LSN. Lines 2652-2657 call it for each update with a slot. So a
first status update with the start point can protect the rest of the
catch-up. I did not test this.

## Q2. Which WAL does the server keep when no slot holds it?

**R.** https://www.postgresql.org/docs/18/wal-configuration.html:

> "In the event of a crash, the crash recovery procedure looks at the
> latest checkpoint record to determine the point in the WAL (known as
> the redo record) from which it should start the REDO operation. Any
> changes made to data files before that point are guaranteed to be
> already on disk. Hence, after a checkpoint, WAL segments preceding the
> one containing the redo record are no longer needed and can be recycled
> or removed. (When WAL archiving is being done, the WAL segments must be
> archived before being recycled or removed.)"

> "A checkpoint is begun every checkpoint_timeout seconds, or if
> max_wal_size is about to be exceeded, whichever comes first."

> "Independently of max_wal_size, the most recent wal_keep_size megabytes
> of WAL files plus one additional WAL file are kept at all times. Also,
> if WAL archiving is used, old segments cannot be removed or recycled
> until they are archived. [...] Similarly, if WAL summarization is
> enabled, old segments are kept until they are summarized."

> "When old WAL segment files are no longer needed, they are removed or
> recycled (that is, renamed to become future segments in the numbered
> sequence)."

**R.** https://www.postgresql.org/docs/18/runtime-config-wal.html:

> "checkpoint_timeout (integer) Maximum time between automatic WAL
> checkpoints. [...] The default is five minutes (5min)."

> "max_wal_size (integer) Maximum size to let the WAL grow during
> automatic checkpoints. This is a soft limit; WAL size can exceed
> max_wal_size under special circumstances, such as heavy load, a failing
> archive_command or archive_library, or a high wal_keep_size setting."

> "min_wal_size (integer) As long as WAL disk usage stays below this
> setting, old WAL files are always recycled for future use at a
> checkpoint, rather than removed."

> "summarize_wal (boolean) Enables the WAL summarizer process. [...] The
> default is off."

**R.** https://www.postgresql.org/docs/18/runtime-config-replication.html:

> "wal_keep_size (integer) Specifies the minimum size of past WAL files
> kept in the pg_wal directory, in case a standby server needs to fetch
> them for streaming replication. If a standby server connected to the
> sending server falls behind by more than wal_keep_size megabytes, the
> sending server might remove a WAL segment still needed by the standby,
> in which case the replication connection will be terminated."

> "If wal_keep_size is zero (the default), the system doesn't keep any
> extra segments for standby purposes, so the number of old WAL segments
> available to standby servers is a function of the location of the
> previous checkpoint and status of WAL archiving."

**R.** Source, `src/backend/access/transam/xlog.c`:

- Lines 8196-8215 (`CreateCheckPoint`): WAL removal starts from the
  segment of `RedoRecPtr`. `KeepLogSeg` can move it back, then
  `RemoveOldXlogFiles` runs.
- Lines 8926-8993 (`KeepLogSeg`): three things move the limit back.
  The oldest slot LSN (8937-8958), the oldest LSN that the WAL summarizer
  has not read (8964-8972), and `wal_keep_size` (8975-8988). Nothing
  else.
- Lines 4026-4034 (`RemoveOldXlogFiles`): a segment goes only if
  `XLogArchiveCheckDone` says that the archiver is done with it.
- Lines 3844-3866 (`CheckXLogRemoved`): the server records the last
  removed segment.

**I.** A slotless reader, or a new temporary slot, keeps nothing older.
WAL removal happens only at the end of a checkpoint. At that moment the
server keeps WAL from the older of two points: the redo point of that
checkpoint, and `wal_keep_size` back from the checkpoint record. An
unarchived segment and an unsummarized segment also stay. Azure sets
`archive_mode` to `always` (Q5), so a slow archiver can keep more. This
is not a bound that Straum can count on.

## Q3. The error when the WAL is gone

**R.** Source, `WalSndSegmentOpen` in walsender.c lines 3364-3378:

> "If the file is not found, assume it's because the standby asked for a
> too old WAL segment that has already been removed or recycled."

It reports `errcode_for_file_access()` with
`"requested WAL segment %s has already been removed"`. In
`src/backend/utils/error/elog.c` lines 916-919, `ENOENT` gives
`ERRCODE_UNDEFINED_FILE`. `src/backend/utils/errcodes.txt` line 446:
`58P01 E ERRCODE_UNDEFINED_FILE undefined_file`.

**R.** `XLogSendPhysical` calls `CheckXLogRemoved` after each read
(walsender.c 3642-3643). `CheckXLogRemoved` (xlog.c 3854-3863) gives the
same message with `errcode_for_file_access()`. There `errno` is the
saved `errno` of the caller. An `errno` that is not in the list gives
`ERRCODE_INTERNAL_ERROR` (elog.c 958-960).

**R.** Docs, Appendix A
(https://www.postgresql.org/docs/18/errcodes-appendix.html): "58P01 |
undefined_file", in "Class 58 — System Error (errors external to
PostgreSQL itself)".

**R (live).** The server sends `CopyBothResponse` first. Then it sends
the `ErrorResponse`. The live check shows this order for a slot and for
no slot. The source agrees: `CopyBothResponse` at walsender.c 997-1001,
the segment open in `WalSndLoop` after it (line 1028).

**I.** Straum sees the error after `START_REPLICATION` succeeds, as the
first message in the copy stream. It is not a reply to the command. To
detect "cannot resume", Straum must match the message text
"requested WAL segment ... has already been removed". SQLSTATE `58P01`
is the usual code, but the `CheckXLogRemoved` path can give `XX000`.
The same error can also come later, in the catch-up (Q1). Straum must
treat it as "cannot resume" until the stream reaches the saved LSN, and
as a stream failure after that.

## Q4. Full-page images and where a resume must start

**R.** https://www.postgresql.org/docs/18/runtime-config-wal.html
(`full_page_writes`; the 17 page has the same text):

> "When this parameter is on, the PostgreSQL server writes the entire
> content of each disk page to WAL during the first modification of that
> page after a checkpoint."

> "(Because WAL replay always starts from a checkpoint, it is sufficient
> to do this during the first change of each page after a checkpoint.
> Therefore, one way to reduce the cost of full-page writes is to
> increase the checkpoint interval parameters.)"

**R.** https://www.postgresql.org/docs/18/wal-reliability.html:

> "To guard against such failures, PostgreSQL periodically writes full
> page images to permanent WAL storage before modifying the actual page
> on disk."

**R.** Source, `src/backend/access/transam/xloginsert.c` line 698:
`needs_backup = (page_lsn <= RedoRecPtr);`.

**R.** Straum:

- `crates/straum-pg/src/wal/heap.rs` lines 6-7: "A page comes whole the
  first time it changes after the redo point, so one Straum lacks is an
  error." The error is `Problem::PageWithoutImage`, "a change to a page
  Straum has no image of" (`crates/straum-pg/src/wal.rs`).
- `heap.rs` `apply` and `evict`: at each checkpoint record Straum
  lets go of each page whose LSN is at or before the redo point.
- `crates/straum-pg/src/physical.rs` `Physical::start`: Straum makes
  `CREATE_REPLICATION_SLOT {slot} TEMPORARY PHYSICAL (RESERVE_WAL)`,
  reads the slot's `restart_lsn` (the redo point), and starts there.
- `crates/straum-pg/src/wal/transactions.rs` (header): the stream finds
  "the point from which every commit is whole in the WAL Straum reads,
  as `snapbuild.c` finds it". A transaction open at the start waits for
  the load (`problem.rs`, "--wal physical waited ... for transactions
  open before it started").
- ADR-0008 and `docs/src/how-it-works.md` ("The physical stream") say
  the same: the stream starts at the last redo point.
- ADR-0027, Consequences: "The physical stream (ADR-0008) keeps its
  temporary slot and loads in full. The save does not hold its page
  state."

**I.** A resume at the saved LSN S, with no page state, fails. A page
that changed between the last redo point and S comes with no image after
S. The decoder then stops with `PageWithoutImage`. There are two ways
to fix this:

1. **Start at a redo point R at or before S, and replay R to S.** Each
   page that changes after R comes whole at its first change, because
   its page LSN is at or before R. Straum rebuilds its pages from R and
   drops each commit at or below S, as the logical resume skips them.
   R must also be at or before the first record of each transaction that
   is open at S. If not, a commit after S is not whole, and Straum has no
   load to fill it. So the save records R and S.
2. **Save the page state and the open transactions with the cells, and
   start at S.** This removes the replay. But the save then holds rows,
   which ADR-0003 does not allow for the save file, and it is much larger.

Way 1 fits the current save file better. It costs a shorter window: R is
older than S by up to one checkpoint interval, or more with a long
transaction.

**I.** What the decoder needs for way 1 (not changed here):

- `Physical::start` takes the start LSN from the save, not from the
  slot's `restart_lsn`.
- The pipeline takes a "skip commits at or below S" bound.
- The consistency logic must reach "every commit whole" at or before S
  when it reads from R. If not, Straum does a full load.
- The first status update sends R, so that the slot holds the WAL of the
  catch-up (Q1). Today `stream.rs` `status_update` sends the applied
  LSN.

## Q5. The resume window on the production server

**R.** Azure server parameters (Microsoft Learn, each version tab):

- https://learn.microsoft.com/en-us/azure/postgresql/parameters/parameters-replication-sending-servers
  `wal_keep_size`: "Default value | 400", "Allowed values | 400",
  "Parameter type | read-only". `max_slot_wal_keep_size`: "Default value
  | -1", "read-only".
- https://learn.microsoft.com/en-us/azure/postgresql/parameters/parameters-write-ahead-log-checkpoints
  `checkpoint_timeout`: "Default value | 600", "Allowed values |
  30-86400", "dynamic". `checkpoint_completion_target`: "Default value |
  0.9". `max_wal_size`: "Depends on resources (vCores, RAM, or disk
  space) allocated to the server." The disk table has "256 GiB | 20480
  MiB".
- https://learn.microsoft.com/en-us/azure/postgresql/parameters/parameters-write-ahead-log-archiving
  `archive_mode`: "Default value | always", "read-only".
  `archive_timeout`: "Default value | 300", "read-only".
- https://learn.microsoft.com/en-us/azure/postgresql/parameters/parameters-write-ahead-log-settings
  `full_page_writes`: "Default value | on", "read-only".

Verified: `wal_keep_size` 400 (read-only), the default
`checkpoint_timeout` 600, and 20480 MiB as one value of the
`max_wal_size` table. Not verified: the values that the production
server uses now. The 600 s and 20480 MB come from the note of
2026-11-16 (pg_stat_wal and settings read through pglens). I did not
find `summarize_wal` on Microsoft Learn (the page I tried gave 404).

**Model (I).** A checkpoint starts every 600 s. It ends at 0.9 of that,
540 s later, and removes WAL only then. Let R be a redo point at time 0.
R goes at the end of the first later checkpoint where the
`wal_keep_size` limit has passed R. Let T400 be the time to write
400 MiB at rate r.

```text
r      = 1079 GiB / 73.8 days
T400   = 400 MiB / r
remove = min over k >= 1 of (600 k + 540) such that 600 k + 540 - T400 > 0
window = remove - (S - R)        with 0 <= S - R <= 600 s
```

Output of `python3 /tmp/physres/window.py`:

```text
rate = 1079 GiB / 73.8 d = 14.62 GiB/day = 0.1733 MiB/s
T400 = 400 MiB / rate = 2308 s = 38.5 min
resume point R = a redo point at t=0; R removed at end of checkpoint k=3: t = 2340 s = 39.0 min after R
save just after R (S = R): window after save = 2340 s = 39.0 min
save just before next checkpoint (S = R + 600 s): window after save = 1740 s = 29.0 min
wal_keep_size 0: R removed at end of ckpt 1 = 1140 s after R
at 2x average rate: T400 = 1154 s; R removed 1740 s after R
at 5x average rate: T400 = 462 s; R removed 1140 s after R
at 10x average rate: T400 = 231 s; R removed 1140 s after R
max_wal_size 20480 MiB at average rate = 32.8 h (so timed checkpoints, not size, trigger at this rate)
```

**I.** At the average rate, a restart within about 29 to 39 minutes
after a save can resume. The WAL rate changes during the day. At peak,
`wal_keep_size` covers less time, and the redo rule sets the floor:
1140 s after R, so 540 s (9 minutes) to 1140 s (19 minutes) after the
save. I treated "GB" in pg_stat_wal output and "MB" in
`wal_keep_size` as 1024-based units. A long transaction open at the save
moves R back and makes the window shorter. A slow archiver makes it
longer, but Straum cannot count on that. The 16 MiB segment size rounds
each limit down to a segment edge. This model ignores that.

## Q6. Does Azure allow an external physical replication client?

**R.** Microsoft Learn:

- https://learn.microsoft.com/en-us/azure/postgresql/configure-maintain/concepts-logical:
  "Grant the admin user replication permissions." and
  `ALTER ROLE <adminname> WITH REPLICATION;`. The page is about logical
  replication and logical decoding.
- https://learn.microsoft.com/en-us/azure/postgresql/configure-maintain/concepts-limits:
  "An Azure Database for PostgreSQL flexible server reserves 15
  connections for physical replication and monitoring of the Azure
  Database for PostgreSQL flexible server."
- https://learn.microsoft.com/en-us/azure/postgresql/read-replica/concepts-read-replicas:
  "Replicas are updated asynchronously by using the PostgreSQL engine's
  native physical replication technology."
- https://learn.microsoft.com/en-us/azure/postgresql/security/security-access-control:
  "Since this service is a managed PaaS service, only Microsoft is part
  of the superuser role."

No page that I read says that an external client can, or cannot, open a
physical replication connection.

**R.** PostgreSQL:

- https://www.postgresql.org/docs/18/auth-pg-hba-conf.html: "The value
  replication specifies that the record matches if a physical replication
  connection is requested, however, it doesn't match with logical
  replication connections."
- `src/backend/libpq/auth.c` lines 527-531: for a physical walsender
  (`am_walsender && !am_db_walsender`) with no matching line, the error
  is `ERRCODE_INVALID_AUTHORIZATION_SPECIFICATION`, "no pg_hba.conf entry
  for replication connection from host ...". `errcodes.txt` line 274
  gives `28000`.
- `ClientAuthentication` runs at `postinit.c` line 268. The
  `REPLICATION` attribute check is later, at line 1011 ("permission
  denied to start WAL sender").

**N.** A note of 2026-07-08 (pgnudge `doctor`, live, an Azure test
server on PostgreSQL 17) says: `START_REPLICATION PHYSICAL` gave
"28000: no pg_hba.conf entry for replication connection". A note of
2026-11-16 says that Straum ships `--wal physical` for the Azure
production server, and that the work for a `REPLICATION` role and the
network path remains.

**R.** Straum docs: `docs/src/postgresql.md` line 32 says `--wal
physical` works "Not RDS, Aurora or Cloud SQL, which don't hand out the
physical stream". Azure is not on that list. ADR-0008 and ADR-0009 do not
name Azure for physical replication. ADR-0009 names Azure only for
`max_slot_wal_keep_size`.

**I.** The two notes do not contradict each other. The first is a live
refusal from `pg_hba.conf`. The second is a plan that nobody tested on
Azure. A `28000` from `pg_hba.conf` comes before the role check. So a
role with `REPLICATION` does not change it, unless Azure writes its
`pg_hba.conf` from the role attributes. A logical connection names a
database, so it passes a line for that database. This explains why
logical decoding works on Azure and the physical stream may not.
**Status: open.** Test it: run `straum check --wal physical` with a
`LOGIN REPLICATION` role against the Azure test server. If it fails with
`28000`, `docs/src/postgresql.md` line 32 must name Azure, and Option 1
does not help on Azure.

## Q7. What else does a temporary physical slot hold?

**R.** https://www.postgresql.org/docs/18/view-pg-replication-slots.html:

> "xmin xid The oldest transaction that this slot needs the database to
> retain. VACUUM cannot remove tuples deleted by any later transaction."

> "catalog_xmin xid The oldest transaction affecting the system catalogs
> that this slot needs the database to retain."

**R.** https://www.postgresql.org/docs/18/warm-standby.html (26.2.6):

> "Similarly, hot_standby_feedback on its own, without also using a
> replication slot, provides protection against relevant rows being
> removed by vacuum, but provides no protection during any time period
> when the standby is not connected."

**R.** Source: a physical slot gets `xmin` and `catalog_xmin` only in
`PhysicalReplicationSlotNewXmin` (walsender.c 2663). The callers are at
2800 and 2848, in the handling of hot standby feedback messages. Straum
sends no such message: `rg "b'h'|hot.standby" crates/straum-pg/src` finds
nothing. `status_update` in `crates/straum-pg/src/stream.rs` sends only
`'r'`.

**R.** https://www.postgresql.org/docs/18/runtime-config-replication.html:
"max_replication_slots (integer) Specifies the maximum number of
replication slots (see Section 26.2.6) that the server can support. The
default is 10." In `slot.c` lines 459-463, `ReplicationSlotCreate`
gives "all replication slots are in use" when no slot is free, for each
kind of slot.

**I.** A temporary physical slot holds no `xmin` and no `catalog_xmin`
for Straum. It uses one of `max_replication_slots` (Azure default 10,
static; HA needs 4, per the Azure page above) and one WAL sender while
it lives. It holds WAL only from its `restart_lsn`, and only while the
session lives.

## Q8. Logical mode

**R.** https://www.postgresql.org/docs/18/protocol-replication.html,
`consistent_point`: "The WAL location at which the slot became
consistent. This is the earliest location from which streaming can start
on this replication slot." `slot.c` line 1763 reserves a new logical
slot on a primary at `GetXLogInsertRecPtr()`. `logical.c` lines
630-654 move an older start forward to `confirmed_flush`.

**I.** A new logical slot cannot decode WAL from before its creation.
A start at an older LSN moves forward without an error, so it skips
commits in silence. Option 1 works only for `--wal physical`. The
logical stream needs the permanent slot of ADR-0027.

## Live check

PostgreSQL 18.7 in `docker compose`, project `straum-physres-<ms>`, a
throwaway compose file in `/tmp/physres/live`. Settings:
`wal_level=replica`, `max_wal_size=32MB`, `min_wal_size=32MB`,
`checkpoint_timeout=1h`, `archive_mode=off`, `wal_keep_size` through
`ALTER SYSTEM`. The client is `/tmp/physres/live/repl.py`, a small
Python client of the replication protocol (stdlib only). It opens a
physical replication connection (`replication=true`). `pg_receivewal`
cannot take a start LSN, so I did not use it. I tore the project down
after the run.

Set up, and note an LSN before a load of 200,000 rows:

```text
$ psql -c "SELECT version()"
PostgreSQL 18.7 (Debian 18.7-1.pgdg13+2) on aarch64-unknown-linux-gnu, ...
$ psql -c "ALTER SYSTEM SET wal_keep_size = '256MB'"   (then pg_reload_conf)
$ psql -c "CHECKPOINT"
$ psql -c "SELECT pg_current_wal_lsn()"
0/17A2A30
$ psql -c "SELECT pg_walfile_name('0/17A2A30')"
000000010000000000000001
$ psql -c "INSERT INTO t SELECT g, repeat('x', 200) FROM generate_series(1, 200000) g"
INSERT 0 200000
$ psql -c "CHECKPOINT"
$ psql -c "SELECT redo_lsn, pg_walfile_name(redo_lsn) FROM pg_control_checkpoint()"
0/4A2D498|000000010000000000000004
$ psql -c "SELECT count(*), min(name), max(name) FROM pg_ls_waldir() WHERE ..."
4|000000010000000000000001|000000010000000000000004
```

A. `wal_keep_size` 256 MB still holds segment 1. A new temporary slot
reserves from the new redo point. A start at the older LSN streams, with
the slot and without it:

```text
$ python3 repl.py slot 0/17A2A30 3
CREATE_REPLICATION_SLOT -> [['physres', '0/0', None, None]]
READ_REPLICATION_SLOT -> ['slot_type', 'restart_lsn', 'restart_tli'] [['physical', '0/4A2D498', '1']]
requested start is BEFORE the slot restart_lsn
send: START_REPLICATION SLOT physres PHYSICAL 0/17A2A30
got CopyBothResponse: the server accepted START_REPLICATION
first XLogData dataStart 0/017A2A30
streamed 52996920 bytes, from 0/017A2A30 to 0/04A2D568

$ python3 repl.py noslot 0/17A2A30 3
send: START_REPLICATION PHYSICAL 0/17A2A30
got CopyBothResponse: the server accepted START_REPLICATION
first XLogData dataStart 0/017A2A30
streamed 52996920 bytes, from 0/017A2A30 to 0/04A2D568
```

B. `wal_keep_size` 0, three `pg_switch_wal()` and two `CHECKPOINT`.
Segment 1 is gone. The same starts fail after `CopyBothResponse`:

```text
$ psql -c "SHOW wal_keep_size"
0
$ psql -c "SELECT redo_lsn, pg_walfile_name(redo_lsn) FROM pg_control_checkpoint()"
0/7000200|000000010000000000000007
$ psql -c "SELECT count(*), min(name), max(name) FROM pg_ls_waldir() WHERE ..."
2|000000010000000000000007|000000010000000000000008

$ python3 repl.py slot 0/17A2A30 3
READ_REPLICATION_SLOT -> ... [['physical', '0/7000200', '1']]
send: START_REPLICATION SLOT physres PHYSICAL 0/17A2A30
got CopyBothResponse: the server accepted START_REPLICATION
got ErrorResponse: severity=ERROR sqlstate=58P01 message="requested WAL segment 000000010000000000000001 has already been removed"

$ python3 repl.py noslot 0/17A2A30 3
send: START_REPLICATION PHYSICAL 0/17A2A30
got CopyBothResponse: the server accepted START_REPLICATION
got ErrorResponse: severity=ERROR sqlstate=58P01 message="requested WAL segment 000000010000000000000001 has already been removed"

server log:
ERROR:  requested WAL segment 000000010000000000000001 has already been removed
STATEMENT:  START_REPLICATION SLOT physres PHYSICAL 0/17A2A30
```

A first run used `-c wal_keep_size=256MB` on the command line. There
`ALTER SYSTEM SET wal_keep_size = 0` had no effect, because the command
line wins. I discarded that run.

## What Option 1 needs in Straum (I)

Save content, in addition to the HEADER of `docs/src/save-file.md`:

- The saved LSN S (exists) and its timeline (exists).
- The start LSN R: a checkpoint redo point at or before S, and at or
  before the first record of each transaction open at S.
- The system identifier (`IDENTIFY_SYSTEM`), to refuse another server.
- The WAL page format inputs that the setup check reads today: the
  major version and `wal_segment_size`.

Start check, in this order:

1. The ADR-0027 checks that apply: file, spec hash, format, system
   identifier, timeline, witness row, spec tables and types.
2. `CREATE_REPLICATION_SLOT ... TEMPORARY PHYSICAL (RESERVE_WAL)`, as
   today.
3. `START_REPLICATION SLOT ... PHYSICAL R`. Send a status update with R
   at once, so that the slot holds the catch-up WAL.
4. Read from R. Rebuild pages. Drop each commit at or below S. Apply the
   rest.

Fallback to a full load, with the file deleted first (ADR-0027):

- An `ErrorResponse` with "requested WAL segment ... has already been
  removed" before the stream reaches S. Match the text, not only
  `58P01`.
- `PageWithoutImage`, or no "every commit whole" point at or before S.
- A start check that fails.

After S, the same error is a stream failure, as today.

## Open points

- **Azure physical replication (Q6).** Test `straum check --wal
  physical` with a `LOGIN REPLICATION` role on the Azure test server.
  This decides if Option 1, and `--wal physical`, run on Azure.
- **The status update that protects the catch-up (Q1).** It comes from
  the source. I did not test it live.
- **The production values.** `checkpoint_timeout` 600 and
  `max_wal_size` 20480 MB come from the note of 2026-11-16, not from a
  new read. The WAL rate at peak hours is not measured. The window at peak
  is a model.
- **`summarize_wal` on Azure.** Not found on Microsoft Learn.
- **The `XX000` path of `CheckXLogRemoved`.** From the source only. The
  live check gave `58P01` each time.
- **No `REL_18_STABLE` in the local source tree.** The file:line
  references are `master` (20devel). The live check on 18.7 agrees on
  the behaviour that Option 1 needs.
- **ADR-0027 rejects a temporary slot** for the logical stream. Option 1
  changes only the physical consequence. A decision needs its own record
  or a revision of ADR-0027.
