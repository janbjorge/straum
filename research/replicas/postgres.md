# Replicas: the PostgreSQL side of N readers (2026-12-08)

Research only. Source: PostgreSQL `REL_18_STABLE` at commit
`36e2211758b707fbba6b52903c7fcf62c43ab08a` (called `@36e2211` below;
paths are under `src/backend/`). Each claim has a mark: R (read in a
primary source, with a quote), U (unverified or secondary) or I (my
inference).

## Findings for Straum

1. A physical WAL sender copies WAL bytes from WAL buffers or WAL files and does not decode. Its cost is a copy and the network (R, walsender.c:3379-3392).
2. Each logical WAL sender reads all WAL from files and decodes each record itself. N logical pods cost about N times the decode CPU on the server (R, walsender.c:1116, 3486-3499; Azure doc says the same).
3. Each Straum pod holds one WAL sender and one slot. Azure PG18: `max_wal_senders` 10 (5-100, static), HA takes 4 of each. So 6 remain for all CDC and Straum pods (R, Azure params page).
4. A full pool gives FATAL 53300 "number of requested standby connections exceeds max_wal_senders" at connect, not a queue (R, storage/lmgr/proc.c:450-454).
5. Azure PG18 fixes `wal_keep_size` at 400 MB, read-only. A resume from any save older than that, or older than the last checkpoint's redo, gets "WAL removed" and must load in full (R, Azure params page; xlog.c:8039-8052).
6. A physical stream from a cascading standby works in PostgreSQL. A standby has the same system identifier, so a save is portable between a primary and its standbys while the timeline holds (R/I, walsender.c:857-861, 3184-3245).
7. On a standby, `pg_current_wal_lsn()` and `pg_log_standby_snapshot()` fail, and `CHECKPOINT` is a restartpoint request. Straum's physical path must change those calls to use a standby (R, xlogfuncs.c:202-211, 274-281; tcop/utility.c:246-255).
8. The Azure 28000 refusal came from a physical-only connection (`replication=true`). Straum opens `replication=database`, which `pg_hba` matches by database name, and PostgreSQL runs `START_REPLICATION ... PHYSICAL` on it. So `--wal physical` may work on Azure: test it first (R, auth.c:521-525, walsender.c:2211-2212, straum-pg wire.rs:105; I for Azure).
9. Logical decoding on a read replica is possible since PG16, and Microsoft says Flexible Server supports it. It moves the decode and the COPY off the primary, but needs `wal_level=logical` and `hot_standby_feedback` (R, PG18 docs; U for PG18 on Azure).
10. Failover slots do not fit Straum: they must be persistent, logical, made on the primary, and synced only to a direct standby (R, slot.c:365-377; slotsync.c:1033-1036). Best PostgreSQL-side shape: one WAL sender per Straum cluster, fan-out in Straum (I).

## 1. Physical WAL sender (primary)

**Mechanism.** `XLogSendPhysical()` computes how far it may send, then
copies at most `MAX_SEND_SIZE` per message. `MAX_SEND_SIZE` is
`XLOG_BLCKSZ * 16` (R, [walsender.c:111](https://github.com/postgres/postgres/blob/36e2211758b707fbba6b52903c7fcf62c43ab08a/src/backend/replication/walsender.c#L111)),
131072 bytes at the default 8 kB block. It reads WAL buffers first, then
the WAL files:

> `/* attempt to read WAL from WAL buffers first */`
> `rbytes = WALReadFromBuffers(...)`
> `/* now read the remaining WAL from WAL file */`

(R, [walsender.c:3378-3392](https://github.com/postgres/postgres/blob/36e2211758b707fbba6b52903c7fcf62c43ab08a/src/backend/replication/walsender.c#L3378)). There
is no parse of records. After the read it calls `CheckXLogRemoved()`
(R, walsender.c:3398-3399), so a recycled segment gives an error, never
wrong bytes.

**Wake-up.** Physical and logical senders sleep on two different
condition variables: "physical walsenders can't send data until it's
been flushed" and "logical walsenders on standby can't decode and send
data until it's been applied" (R, [walsender.c:3747-3774](https://github.com/postgres/postgres/blob/36e2211758b707fbba6b52903c7fcf62c43ab08a/src/backend/replication/walsender.c#L3747)).
Each WAL flush wakes all physical senders (R, xlog.c:2910, 3085,
`WalSndWakeupProcessRequests(true, !RecoveryInProgress())`).

**Cost.** CPU per sender is about a memcpy of the WAL rate, plus
`write()` to the socket (I). Azure's page: "For physical replication
it's not that important, because the WAL senders don't consume CPU so
intensively, and they tend to be bounded by network bandwidth first"
(R, [Azure params](https://learn.microsoft.com/en-us/azure/postgresql/parameters/parameters-replication-sending-servers)).
A sender that lags behind `wal_buffers` reads files; that is page
cache or disk I/O on the primary (I). A 2026 hackers thread reports
walsender file reads cut from 407 MB to 818 kB when more readers use
the buffers (U, [thread](http://www.mail-archive.com/pgsql-hackers@lists.postgresql.org/msg238924.html)).
No published per-sender CPU number for physical senders was found.

**Bootstrap.** `CREATE_REPLICATION_SLOT ... PHYSICAL (RESERVE_WAL)` sets
`restart_lsn` to the last redo pointer: "return the location of the
last redo LSN, where a base backup has to start replay at" (R,
[slot.c:1610-1617](https://github.com/postgres/postgres/blob/36e2211758b707fbba6b52903c7fcf62c43ab08a/src/backend/replication/slot.c#L1610)). `START_REPLICATION`
at an older LSN works only while the segment is still in `pg_wal`.

**Lag.** With a slot, WAL stays until the slot moves, bounded only by
`max_slot_wal_keep_size` (R, xlog.c:8001-8031). Azure fixes that at -1
(R, Azure params). Straum's `--max-retained-wal` is the only bound.

## 2. Logical WAL sender (primary)

**Mechanism.** Each logical sender has its own `xlogreader`. Each call
of `XLogSendLogical()` reads one record and gives it to the decoder:

> `record = XLogReadRecord(logical_decoding_ctx->reader, &errm);`
> `LogicalDecodingProcessRecord(logical_decoding_ctx, ...);`

(R, [walsender.c:3486-3499](https://github.com/postgres/postgres/blob/36e2211758b707fbba6b52903c7fcf62c43ab08a/src/backend/replication/walsender.c#L3486)).
`LogicalDecodingProcessRecord()` dispatches every record to its
resource manager (R, [decode.c:113-116](https://github.com/postgres/postgres/blob/36e2211758b707fbba6b52903c7fcf62c43ab08a/src/backend/replication/logical/decode.c#L113)).
The filter on the database comes after that, per record type, for
example `if (target_locator.dbOid != ctx->slot->data.database)` (R,
decode.c:922, 972, 1038, 1140, 1231). So each sender reads and parses
all WAL of the cluster, also WAL of other databases and other tables.

The page read callback for logical senders uses only `WALRead()`, which
reads WAL files (R, [walsender.c:1116](https://github.com/postgres/postgres/blob/36e2211758b707fbba6b52903c7fcf62c43ab08a/src/backend/replication/walsender.c#L1116)).
PG18 has no WAL buffer path for logical senders (I from the code; a
2026 patch adds one, U).

Changes of open transactions go into a reorder buffer per sender. Above
`logical_decoding_work_mem` the largest transaction spills to disk (R,
[reorderbuffer.c:4012-4086](https://github.com/postgres/postgres/blob/36e2211758b707fbba6b52903c7fcf62c43ab08a/src/backend/replication/logical/reorderbuffer.c#L4012)).
So a large transaction costs N spill files for N senders (I).

**Cost.** Azure says: "Each worker has to decode the entire WAL, even
if it only replicates the operations affecting a single table ... it's
better to not have many more WAL senders than vCores" (R, Azure params).
A 2020 report had 15 logical senders on a 16-core primary: "very high
spikes of CPU activity ... 100% load on all CPUs ... all WAL senders
consumed about the same amount, even those connected to databases where
nothing happened" (R, [Marc Cousin, pgsql-hackers, 2020-01-06](https://www.postgresql.org/message-id/ff8d58cc-8f5a-b0f2-9705-98d7ff923fad@gmail.com)).
A fix for `GetFlushRecPtr` contention cut sender CPU "by a factor of
15" for them. The current code caches the flush pointer for that reason
(R, walsender.c:3473-3480). The base decode cost per sender stays.

**Bootstrap.** A new logical slot starts at the current insert LSN and
logs a running-transactions record at once on a primary (R,
slot.c:1618-1645). It cannot decode older WAL; Straum already knows
this (ADR-0027, Q8).

## 3. Limits: `max_wal_senders` and `max_replication_slots`

- `max_wal_senders` is a separate pool from `max_connections`. The
  sum `max_connections + autovacuum_worker_slots + max_worker_processes
  + max_wal_senders` must stay under a hard limit (R,
  [postinit.c:561-569](https://github.com/postgres/postgres/blob/36e2211758b707fbba6b52903c7fcf62c43ab08a/src/backend/utils/init/postinit.c#L561)). Both
  parameters are `PGC_POSTMASTER`: a change needs a restart (R,
  guc_tables.c:3072, 3083).
- Pool full: the backend dies at start with
  `FATAL: number of requested standby connections exceeds
  "max_wal_senders" (currently %d)`, SQLSTATE 53300 (R,
  [proc.c:450-454](https://github.com/postgres/postgres/blob/36e2211758b707fbba6b52903c7fcf62c43ab08a/src/backend/storage/lmgr/proc.c#L450)). There is no wait.
- Slots full: `all replication slots are in use`, hint `Free one or
  increase "max_replication_slots"` (R, [slot.c:424-425](https://github.com/postgres/postgres/blob/36e2211758b707fbba6b52903c7fcf62c43ab08a/src/backend/replication/slot.c#L424)).
- The docs say to set `max_wal_senders` "slightly higher than the
  maximum number of expected clients", because "Abrupt disconnection of
  a streaming client might leave an orphaned connection slot behind
  until a timeout is reached" (R,
  [runtime-config-replication](https://www.postgresql.org/docs/18/runtime-config-replication.html)).
  That timeout is `wal_sender_timeout`, 60 s by default (R, same page;
  Azure default 60000 ms). A crash loop of N pods can hold 2N senders
  for up to a minute (I).
- A standby must have `max_wal_senders` at or above the primary's, or
  "queries will not be allowed in the standby server" (R, same page).

## 4. WAL retention: `wal_keep_size` against slots

`KeepLogSeg()` takes the oldest slot `restart_lsn`, caps it by
`max_slot_wal_keep_size` if that is not -1, then keeps at least
`wal_keep_size`:

> `/* but, keep at least wal_keep_size if that's set */`

(R, [xlog.c:7991-8055](https://github.com/postgres/postgres/blob/36e2211758b707fbba6b52903c7fcf62c43ab08a/src/backend/access/transam/xlog.c#L7991)). The same
function runs at restartpoints on a standby (R, xlog.c:7808, 7821).
So a temporary slot on a standby holds WAL on that standby.

Azure PG18: `wal_keep_size` default `400`, allowed `400`, read-only
(R, Azure params). With 16 MB segments that is 25 segments (computed).
The resume window of ADR-0027 is therefore the larger of "WAL since the
last checkpoint's redo" and 400 MB, on Azure (I). Azure read replicas
use slots on the primary, and "the WAL files are only deleted once
received at the replica" (R,
[Azure read replicas](https://learn.microsoft.com/en-us/azure/postgresql/read-replica/concepts-read-replicas)).
A lagging Azure replica thus keeps more WAL on the primary, and that
WAL also serves a Straum resume (I). Do not count on it.

PG18 adds `idle_replication_slot_timeout` (default 0, off). It
invalidates only inactive slots, at checkpoint (R, PG18 docs). Azure
exposes it as dynamic (R, [Azure standby params](https://learn.microsoft.com/en-us/azure/postgresql/parameters/parameters-replication-standby-servers)).
It does not bound an active slot that lags.

## 5. Physical stream from a cascading standby

**Works.** `StartReplication()` checks `RecoveryInProgress()` and uses
`GetStandbyFlushRecPtr()` on a standby (R,
[walsender.c:857-864](https://github.com/postgres/postgres/blob/36e2211758b707fbba6b52903c7fcf62c43ab08a/src/backend/replication/walsender.c#L857)). On a standby
it sends WAL that is replayed, or received if streamed: "Attempt to send
all WAL that has already been replayed ... it's also OK to send any WAL
that has been received but not replayed" (R, walsender.c:3189-3195).
A temporary physical slot with `RESERVE_WAL` works on a standby; the
only standby block on slot creation is for `failover` slots (R,
slot.c:365-377).

**Timeline switch.** When the standby is promoted, or its upstream
switches timeline, the sent timeline "has become historic". The sender
streams to the switch point and stops (R,
[walsender.c:3209-3245](https://github.com/postgres/postgres/blob/36e2211758b707fbba6b52903c7fcf62c43ab08a/src/backend/replication/walsender.c#L3209)). The
protocol then returns the next timeline ID and the switch LSN (R,
[protocol-replication](https://www.postgresql.org/docs/18/protocol-replication.html):
"the server sends a result set with one row and two columns, indicating
the next timeline in this server's history"). A start LSN not in the
server's history gives "requested starting point %X/%X on timeline %u is
not in this server's history" (R, walsender.c:913). Straum saves the
timeline and loads in full on a change; that rule holds here (I).

**What a standby refuses.**
- `pg_current_wal_lsn()`, `pg_current_wal_insert_lsn()`,
  `pg_current_wal_flush_lsn()`, `pg_switch_wal()`: "recovery is in
  progress", hint "WAL control functions cannot be executed during
  recovery" (R, [xlogfuncs.c:176-185, 274-324](https://github.com/postgres/postgres/blob/36e2211758b707fbba6b52903c7fcf62c43ab08a/src/backend/access/transam/xlogfuncs.c#L274)).
  Use `pg_last_wal_replay_lsn()` or the `xlogpos` of
  `IDENTIFY_SYSTEM` (I).
- `pg_log_standby_snapshot()`: "recovery is in progress" (R,
  xlogfuncs.c:202-211). Straum calls it in
  `crates/straum-pg/src/source.rs:359`.
- `CHECKPOINT` is allowed: "we interpret a CHECKPOINT command during
  recovery as a request for a restartpoint instead" (R,
  [utility.c:246-255](https://github.com/postgres/postgres/blob/36e2211758b707fbba6b52903c7fcf62c43ab08a/src/backend/tcop/utility.c#L246)). A restartpoint is
  skipped if no new checkpoint record was replayed: "skipping
  restartpoint, already performed at %X/%X" (R, xlog.c:7667-7681). So
  on a standby the redo point moves only when the primary checkpoints
  (I). `pg_control_checkpoint()` on a standby gives the last
  restartpoint's redo, which is at or before the primary's (I).

**Same system identifier.** A physical standby is a copy of the primary
cluster, so `IDENTIFY_SYSTEM` gives the same `systemid`, and the same
timeline until a promotion (I, from the protocol doc: systemid "can be
used to check that the base backup used to initialize the standby came
from the same cluster"). LSNs are the same on both. A save made from a
stream of the primary can resume from a standby, and the reverse (I).

**Cost.** On the standby: one sender, copies like section 1. A 2023
report found the standby's startup process spent "the majority of the
time in WalSndWakeup()", "~35% slowdown" while it replayed many small
records, after the PG16 change for logical decoding on standby (R,
[Andres Freund, 2023-05-09](https://www.postgresql.org/message-id/20230509190247.3rrplhdgem6su6cg%40awork3.anarazel.de)).
PG16 fixed it with the condition variables of section 1 (U, commit
`bc971f4025c` per secondary sources). Cascading is asynchronous, and
"Hot standby feedback propagates upstream" (R,
[warm-standby](https://www.postgresql.org/docs/18/warm-standby.html)).

## 6. Logical decoding on a standby (PG16 and later)

**Requirements.** `wal_level` must be `logical` on the primary: "logical
decoding on standby requires "wal_level" >= "logical" on the primary"
(R, [logical.c:169-182](https://github.com/postgres/postgres/blob/36e2211758b707fbba6b52903c7fcf62c43ab08a/src/backend/replication/logical/logical.c#L169)). The
docs: "`hot_standby_feedback` should be set on the standby ... It's
highly recommended to use a physical slot between the primary and the
standby" (R,
[logicaldecoding-explanation](https://www.postgresql.org/docs/18/logicaldecoding-explanation.html)).

**Slot creation waits.** On a standby the slot starts at the replay
pointer, and "an attempt to create a logical slot on standby will cause
it to wait for an xl_running_xact record to be logged independently on
the primary" (R, [slot.c:1600-1619](https://github.com/postgres/postgres/blob/36e2211758b707fbba6b52903c7fcf62c43ab08a/src/backend/replication/slot.c#L1600)).
The standby cannot log one itself (R, snapbuild.c:1497-1506). The
primary's background writer logs one each 15 s when there is WAL
activity (R, [bgwriter.c:70, 274](https://github.com/postgres/postgres/blob/36e2211758b707fbba6b52903c7fcf62c43ab08a/src/backend/postmaster/bgwriter.c#L70),
`LOG_SNAPSHOT_INTERVAL_MS 15000`, condition `!RecoveryInProgress()`).
So a slot on a standby takes up to about 15 s, longer on an idle
primary, unless someone calls `pg_log_standby_snapshot()` on the
primary (I).

**Snapshot export.** `CREATE_REPLICATION_SLOT ... (SNAPSHOT 'export')`
has a standby branch: the wait for running transactions "is not needed
during recovery, because the decoded commit record has been replayed
already" (R, [snapbuild.c:476-485](https://github.com/postgres/postgres/blob/36e2211758b707fbba6b52903c7fcf62c43ab08a/src/backend/replication/logical/snapbuild.c#L476)).
So Straum's load under the slot snapshot can run on the standby (I; not
tested). A long COPY on a standby can be cancelled by recovery conflicts
after `max_standby_streaming_delay`, 30 s default on Azure (R, Azure
standby params), unless `hot_standby_feedback` is on; then the
primary's vacuum waits for the standby's xmin (I).

**Invalidation.** "if any required rows get removed, the slot gets
invalidated" and slots get invalidated "if `wal_level` on the primary
is reduced to less than `logical`" (R, PG18 docs). Straum treats a
lost slot as "load again"; that fits (I).

**Cost.** Same as section 2, but on the standby. The primary pays one
physical sender for the replica, which Azure already pays for each read
replica (I).

## 7. Failover slots and slot sync (PG17 and later)

- Only logical slots made with `failover`; a physical slot cannot have
  it (R, walsender.c:1202-1207, "conflicting or redundant options" when
  kind is not logical).
- A temporary slot cannot have it, and a standby cannot make one:
  "cannot enable failover for a replication slot created on the
  standby" (R, [slot.c:365-377](https://github.com/postgres/postgres/blob/36e2211758b707fbba6b52903c7fcf62c43ab08a/src/backend/replication/slot.c#L365)).
- Sync needs `sync_replication_slots`, `primary_slot_name`,
  `hot_standby_feedback`, `wal_level >= logical` and `dbname` in
  `primary_conninfo` (R, [slotsync.c:1050-1140](https://github.com/postgres/postgres/blob/36e2211758b707fbba6b52903c7fcf62c43ab08a/src/backend/replication/logical/slotsync.c#L1050)).
  Sync from a cascading standby: "cannot synchronize replication slots
  from a standby server" (R, slotsync.c:1033-1036).
- "Only persistent slots that have attained synced state as true on the
  standby before failover can be used" (R, PG18 docs).
- Azure PG18: `sync_replication_slots` dynamic, `synchronized_standby_slots`
  read-only, `primary_slot_name` read-only (R, Azure standby params).
  Azure: "For PostgreSQL 17 and later versions, slot synchronization is
  supported natively" (R, [Azure logical](https://learn.microsoft.com/en-us/azure/postgresql/configure-maintain/concepts-logical)).

For Straum: a failover slot is a permanent slot, which ADR-0027 rejects
for unbounded WAL on Azure. A permanent slot on Azure can also be
dropped: "If the storage threshold exceeds a certain limit, and the
logical replication slot isn't in use ... automatically drops that
unused logical replication slot" (R, Azure logical). No gain (I).

## 8. Azure Database for PostgreSQL Flexible Server

Pages read 2026-12-08; `ms.date` in brackets.

**Senders and slots** [params page, no date shown]. PG18:
`max_wal_senders` default `10`, allowed `5-100`, static.
`max_replication_slots` default `10`, allowed `2-262143`, static.
The default is not per SKU on this page (R). "If you enable high
availability, you need a minimum of 4 `max_wal_senders`", and the same
for slots (R). A second note on the same page says "2 (if HA is
enabled)" for senders; the pages disagree (R). With HA and defaults, 6
senders remain (computed from 10 and 4). Above 100 only by request:
"contact us, describe your scenario in detail" (R).

**Connections** [2026-07-08]. "reserves 15 connections for physical
replication and monitoring" (R,
[limits](https://learn.microsoft.com/en-us/azure/postgresql/configure-maintain/concepts-limits)).
This is about `max_connections`; WAL senders are a separate pool in
PostgreSQL (section 3). No documented limit on replication connections
from outside clients beyond `max_wal_senders` was found.

**External replication connections.** Microsoft staff, 2022-05-20:
"Streaming replication is not yet supported that is because Azure PG
has additional internal DBs and hence doesn't work. you can do
logical/pglogical/logical decoding replication" (R,
[Q&A 857554](https://learn.microsoft.com/en-us/answers/questions/857554/azure-postgresql-flexible-server-external-streamin)).
A 2023 answer says `pg_hba.conf` changes are not supported (U, via
search). Straum's test on 2026-07-08: "28000: no pg_hba.conf entry for
replication connection" (R, ADR-0027; the test used pgnudge, per
research/persistence/physical-resume.md Q6). The logical path gets
through, because Azure lets the admin `ALTER ROLE ... WITH REPLICATION`
(R, Azure logical).

That error text is only for a physical-only connection: `if
(am_walsender && !am_db_walsender)` then "no pg_hba.conf entry for
replication connection" (R, [auth.c:521-525](https://github.com/postgres/postgres/blob/36e2211758b707fbba6b52903c7fcf62c43ab08a/src/backend/libpq/auth.c#L521)).
The keyword `replication` in `pg_hba.conf` "doesn't match with logical
replication connections ... logical replication connections do specify
[a database]" (R, [pg_hba docs](https://www.postgresql.org/docs/18/auth-pg-hba-conf.html)).
A `replication=database` connection can issue all replication commands
(R, protocol doc: "the replication commands shown below as well as
normal SQL commands"), and the server runs a physical
`START_REPLICATION` on it: `if (cmd->kind == REPLICATION_KIND_PHYSICAL)
StartReplication(cmd);` (R, [walsender.c:2211-2212](https://github.com/postgres/postgres/blob/36e2211758b707fbba6b52903c7fcf62c43ab08a/src/backend/replication/walsender.c#L2211)).
Straum's replication connection already sends `replication=database`
(R, `crates/straum-pg/src/wire.rs:105`). So Straum's physical stream
goes through the same `pg_hba` line as logical decoding (I). The
2026-07-08 refusal does not apply to it (I). This is the most important
thing to test on Azure. One side effect: such a sender has
`MyDatabaseId` set, so it shows as kind logical and waits on the
logical condition variable (R, walsender.c:3039-3042). On a primary,
flushes wake both kinds (R, xlog.c:2910), so this costs nothing (I).

**Read replicas** [2026-07-13]. "Replicas are updated asynchronously by
using the PostgreSQL engine's native physical replication technology.
Streaming replication by using replication slots is the default
operation mode." "You can replicate from the primary server to up to
five replicas." Cascading: "up to 30 read replica servers", two tiers
of five (R, [read replicas](https://learn.microsoft.com/en-us/azure/postgresql/read-replica/concepts-read-replicas)).
Each replica is a full server, billed for vCores and storage (R). Lag:
"with persistent heavy write-intensive primary workloads, the
replication lag can continue to grow" (R). In edge cases "the server
might drop the replication slot", and the replica falls back to
"file-based log shipping" (R). A replica's `max_wal_senders` must be at
or above the primary's (R). Connect "by using the user accounts
available on the primary server" (R). The page says nothing about a
replication connection from an outside client to a replica. I expect
the same `pg_hba` rule as on the primary (I). Logical decoding from a
replica: "PostgreSQL 16 introduces ... the ability to perform logical
replication directly from read replicas" (R, Microsoft Tech Community,
A. Kucharczyk, 2023-11-15,
[post](https://techcommunity.microsoft.com/blog/adforpostgresql/general-availability-of-postgresql-16-on-azure-database-for-postgresql---flexibl/3980354)).
No Learn page says it for PG18, and one third-party guide says no (U).

**HA standby** [2026-11-12]. "You can't use the standby HA server for
read queries." "Clients always connect to the end hostname of the
primary database server." HA has a standby plus a "WAL replica server"
for quorum commit (R,
[HA](https://learn.microsoft.com/en-us/azure/postgresql/high-availability/concepts-high-availability)).
So the HA standby is not a source for Straum (R).

**Storage guard.** "The primary server automatically switches to
read-only mode when the storage usage reaches 95 percent, or when the
available capacity is less than 5 GiB" (R, Azure logical).

## 9. Each option, PostgreSQL side only

| Option | Senders on primary | Slots | Decode on primary | Works on Azure |
| --- | --- | --- | --- | --- |
| N pods, logical, each loads | N | N temp | N times | yes (R) |
| N pods, physical, each resumes | N | N temp | none | likely, via `replication=database` (I) |
| (a) seed from peer, then resume (physical) | N | N temp | none | as above (I) |
| (a) seed from peer, logical | not possible without a permanent slot (R, ADR-0027 Q8) | | | |
| (b) leader reads, peers follow | 1 | 1 temp | 1 time (logical) | yes (I) |
| (c) raw WAL relay | 1 | 1 temp | none | as above (I) |
| (d) logical from read replica | 0, plus 1 for the replica | on replica | 0; 1 per pod on replica | PG16 claim (U) |
| (d) physical from read replica | 0 | on replica | none | not documented; same `pg_hba` question (I) |

Notes (I):
- (a) helps only the physical path, and only while the peer's save
  redo point is inside checkpoint plus 400 MB on Azure.
- (b) keeps PostgreSQL load at one pod, whatever N is. A leader change
  needs a new slot, and on logical a full load, unless (a) also works.
- (d) logical moves COPY and decode to a server that the customer pays
  for, and keeps N senders there. It needs `wal_level=logical` on the
  primary, a restart, and `hot_standby_feedback` on the replica.

## Patterns

- **Database walsender for a physical stream.** A `replication=database`
  connection passes the `pg_hba` line of its database and can still run
  a physical stream. Managed services that allow logical decoding may
  thus allow a physical stream (R for PostgreSQL; I for services).
- **Byte relay, not decode relay.** PostgreSQL's own fan-out (cascading
  standby) relays WAL bytes, which are cheap to send, and each receiver
  replays. A Straum relay of raw WAL does the same; a relay of decoded
  commits moves the decode once (R for cascading; I for Straum).
- **One decoder per source.** Logical decoding cost is linear in
  senders and independent of what each sender wants. Put one decoder in
  front of N consumers (R, section 2; Azure: "not many more WAL senders
  than vCores").
- **Same LSN space on a physical family.** A primary and its physical
  standbys share system id and LSNs. A position saved against one is
  valid against the others on the same timeline (I).
- **Timeline as the fence.** A promotion ends the old timeline at a
  known LSN. A reader that saved (systemid, timeline, LSN) can detect
  the fork with `TIMELINE_HISTORY` and fall back to a full load (R for
  protocol; I for use).
- **Retention by the server's own rules.** Without a slot, only
  `wal_keep_size`, checkpoints and archiving keep WAL. That bound is
  safe and small; on Azure it is 400 MB plus the checkpoint distance (R).
- **Leave headroom in the sender pool.** Orphaned senders hold a pool
  entry until `wal_sender_timeout` (R). A fleet of readers needs
  `max_wal_senders` of about twice its size, or one sender in total (I).

## Open questions

1. Does Azure PG18 accept Straum's `replication=database` connection
   with `CREATE_REPLICATION_SLOT ... TEMPORARY PHYSICAL` and
   `START_REPLICATION ... PHYSICAL`? PostgreSQL allows it (R,
   walsender.c:2211-2212). Run `straum check --wal physical` against
   the Azure test server. If it works, (a) and (c) open on Azure.
2. Does an Azure PG18 read replica accept an outside replication
   connection, physical or logical? Test both.
3. Does `CREATE_REPLICATION_SLOT ... TEMPORARY LOGICAL pgoutput
   (SNAPSHOT 'export')` plus a COPY work on an Azure read replica, and
   how long does slot creation wait at the real write rate?
4. Which default `max_wal_senders` does each Azure SKU get at
   provision? The page gives 10 and no SKU table.
5. How much CPU does one logical sender use on the target server at the
   real WAL rate? No published per-sender number for PG17 or PG18 was
   found. Measure with `pg_stat_io` and `pidstat` on a test server.
6. Is the "2 if HA" or "4 if HA" figure correct for `max_wal_senders`?
   The Azure pages disagree.
