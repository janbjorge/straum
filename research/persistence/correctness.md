# Keep PostgreSQL authoritative when a consumer persists derived state

Research date: 2026-12-07. PostgreSQL docs: version 18 pages (fetched).
PostgreSQL source: branch REL_18_STABLE pinned at commit
`88c778592b36ccbe5508f1f556e06b099ab1f785`. Source links below use that SHA.

Tags: **R** = read by me in the fetched primary source. **U** = unverified.
**I** = my inference.

## 0. Most decision-relevant findings

1. **R** A TEMPORARY slot cannot support resume. It does not stay after the
   session.
   https://www.postgresql.org/docs/18/protocol-replication.html : "Temporary slots are not saved to disk and
   are automatically dropped on error or when the session has finished."
   **I** A restart without a reload must have a permanent slot (logical or
   physical).
   Then WAL retention, `max_slot_wal_keep_size` and slot invalidation become
   operational risks on managed PostgreSQL.
2. **R** The server can silently skip a gap on resume.
   https://www.postgresql.org/docs/18/protocol-replication.html (START_REPLICATION ... LOGICAL): "starting at
   either WAL location XXX/XXX or the slot's confirmed_flush_lsn ..., whichever
   is greater. ... starting at a different LSN than requested might not catch
   certain kinds of client errors; so the client may wish to check that
   confirmed_flush_lsn matches its expectations before issuing
   START_REPLICATION." **I** Rule: `confirmed_flush_lsn > saved_lsn` means a
   gap. Force a full reload.
3. **R** `confirmed_flush_lsn < saved_lsn` is legal after a server crash.
   https://www.postgresql.org/docs/18/logicaldecoding-explanation.html : "The current position of each slot is
   persisted only at checkpoint, so in the case of a crash the slot might
   return to an earlier LSN, which will then cause recent changes to be sent
   again". **I** So the consumer must skip changes with commit LSN <= saved LSN.
   It must not treat "slot behind" alone as divergence.
4. **R** One restore type is not detectable from the protocol: a volume or disk
   snapshot restore. https://materialize.com/docs/ingest-data/postgres/ :
   "Restoring the upstream data directory from a crash-consistent volume or
   disk snapshot rolls the database back, but preserves the timeline ID and the
   replication slot. Materialize cannot detect this kind of restore."
   **I** The only robust fix is a witness that the consumer writes into
   PostgreSQL (section 3.4), or an operator rule "after any restore, delete the
   persisted state".
5. **R** PITR and promotion change the timeline (same vendor page, and
   https://www.postgresql.org/docs/18/continuous-archiving.html: "Whenever an archive recovery completes, a new
   timeline is created"). **I** Persist `(systemid, timeline)` with the state.
   Any change forces a reload. Some managed services change the timeline on
   routine HA events, so expect extra reloads (Materialize page, quoted in 3.3).
6. **R** Table rewrites affect physical-WAL mode. VACUUM FULL / CLUSTER write
   "a new copy of the table" (https://www.postgresql.org/docs/18/sql-vacuum.html). **I** The relfilenode
   changes. Persist `pg_class.relfilenode` per table and reload on mismatch.

## 1. Events that make persisted state + saved LSN diverge

Columns: what happens, what the consumer sees on resume, and the check.

### 1.1 Restore from backup / PITR
- **R** New timeline. https://www.postgresql.org/docs/18/continuous-archiving.html : "Whenever an archive
  recovery completes, a new timeline is created to identify the series of WAL
  records generated after that recovery."
- **R** Same system identifier for a physical backup. https://www.postgresql.org/docs/18/protocol-replication.html
  (IDENTIFY_SYSTEM `systemid`): "The unique system identifier identifying the
  cluster. This can be used to check that the base backup used to initialize
  the standby came from the same cluster." Also https://www.postgresql.org/docs/18/app-pgverifybackup.html: the
  manifest must "match the system identifier with pg_control of the backup
  directory". **I** A physical restore keeps `systemid`. Only `timeline`
  shows the difference.
- **R** Slots are not in a base backup. https://www.postgresql.org/docs/18/protocol-replication.html (BASE_BACKUP
  excluded files list) does not name slots directly. The vendor page says "the
  upstream is rebuilt from a base backup (which does not carry replication
  slots)" (https://materialize.com/docs/ingest-data/postgres/). Tag: vendor
  statement **R** (read), PostgreSQL-side claim **U** (I did not find the
  `pg_replslot` exclusion line in the fetched text).
- Detection: IDENTIFY_SYSTEM `timeline` is different. The slot does not exist.
- **I** Managed PITR (Azure Flexible Server, RDS, Cloud SQL) usually restores
  to a *new server*. I did **not verify** if `systemid` stays the same there.

### 1.2 Volume / disk snapshot restore (same timeline, slot kept)
- **R** Not detectable by timeline or slot (quote in section 0, item 4).
- **R** Vendor: "Not every rewind is caught this way. A rewind that leaves the
  slot able to serve the LSN the source asks for, such as restoring from a
  volume or disk snapshot, raises no error at all."
- **I** Partial check: `pg_current_wal_lsn() < saved_lsn` proves a rewind.
  It fails after the restored server writes past `saved_lsn`. Use the witness
  of section 3.4.

### 1.3 Promotion of a standby / failover
- **R** Timeline switch: https://www.postgresql.org/docs/18/warm-standby.html : "set to latest (the default),
  to make the standby server follow the timeline change that occurs at
  failover to another standby."
- **R** Slots on the old primary are not on the new primary unless you
  configure failover slots: https://www.postgresql.org/docs/18/logicaldecoding-explanation.html : "The logical
  replication slots on the primary can be synchronized to the hot standby by
  using the failover parameter of pg_create_logical_replication_slot ...
  Additionally, enabling sync_replication_slots on the standby is required."
- **R** Columns: `failover` ("True if this is a logical slot enabled to be
  synced to the standbys"), `synced` (https://www.postgresql.org/docs/18/view-pg-replication-slots.html).
- **I** A temporary slot cannot be a failover slot in practice (PostgreSQL
  does not persist it). Expect "slot missing" plus a new timeline. Force a
  reload.

### 1.4 pg_upgrade
- **I** New system identifier. **R** basis: initdb creates it from time and PID
  (https://github.com/postgres/postgres/blob/88c778592b36ccbe5508f1f556e06b099ab1f785/src/backend/access/transam/xlog.c#L5094-L5097
  `sysidentifier = ((uint64) tv.tv_sec) << 32;`). pg_upgrade only transfers
  next OID, next XID, epoch and multixact through pg_resetwal
  (https://github.com/postgres/postgres/blob/88c778592b36ccbe5508f1f556e06b099ab1f785/src/bin/pg_upgrade/pg_upgrade.c#L196 `"\"%s/pg_resetwal\" -o %u ..."`,
  #L758-L767 `-x`, `-e`, `-c`). I found no transfer of
  `system_identifier` in pg_upgrade.c (rg found no match).
- **R** Logical slots migrate only from 17+: https://www.postgresql.org/docs/18/logical-replication-upgrade.html :
  "Migration of logical slots is only supported when the old cluster is
  version 17.0 or later." Prerequisite: the slots must consume all WAL
  (https://github.com/postgres/postgres/blob/88c778592b36ccbe5508f1f556e06b099ab1f785/src/bin/pg_upgrade/check.c#L2280-L2299 "ensure that all logical
  replication slots have consumed all the WAL before shutdown").
- **R** pg_upgrade creates each migrated slot again:
  https://github.com/postgres/postgres/blob/88c778592b36ccbe5508f1f556e06b099ab1f785/src/bin/pg_upgrade/pg_upgrade.c#L989-L997
  `pg_catalog.pg_create_logical_replication_slot(`. **I** You cannot compare
  LSNs on the new cluster with the saved LSN. pg_upgrade does not migrate
  temporary slots. They do not exist when the old cluster is down.
- **R** Vendor view: "A PostgreSQL major version upgrade rewrites the on-disk
  format and does not preserve the replication slot" (Materialize page).
- Detection: `systemid` changes. `server_version_num` also changes.

### 1.5 pg_resetwal
- **R** Keeps `systemid` if pg_control is readable
  (https://github.com/postgres/postgres/blob/88c778592b36ccbe5508f1f556e06b099ab1f785/src/bin/pg_resetwal/pg_resetwal.c#L407-L408 `if (!read_controlfile())
  GuessControlValues();`). pg_resetwal makes a new one only when it must
  guess (#L674-L683 "Create a new unique installation identifier, since we can no
  longer use any old XLOG records.").
- **R** The data can be inconsistent: https://www.postgresql.org/docs/18/app-pgresetwal.html : "the database might
  contain inconsistent data due to partially-committed transactions."
- **R** pg_resetwal normally keeps the timeline:
  "The first part is the “timeline ID” and should
  usually be kept the same."
- **I** You cannot always detect this (the systemid and timeline stay the
  same). Slot state after reset: not verified.

### 1.6 Slot dropped and recreated with the same name
- **R** pg_replication_slots has no creation id or creation time column (column
  list in https://www.postgresql.org/docs/18/view-pg-replication-slots.html; I saw none). **I** Detect it by
  `confirmed_flush_lsn > saved_lsn` (a new slot starts at the current LSN).
- **R** Debezium lists this case: "The replication slot has been recreated
  after being dropped." and its `trust_offset` mode "fails with an error
  indicating potential data loss" if the offset is behind the slot
  (https://debezium.io/documentation/reference/stable/connectors/postgresql.html,
  Debezium 3.7, `offset.mismatch.strategy`).

### 1.7 Slot invalidated
- **R** https://www.postgresql.org/docs/18/view-pg-replication-slots.html `invalidation_reason`:
  "wal_removed means that the required WAL has been removed. rows_removed means
  that the required rows have been removed." Also `wal_level_insufficient`
  and (18) "idle_timeout means that the slot has remained inactive longer than
  the configured idle_replication_slot_timeout duration."
- **R** `conflicting`: "True if this logical slot conflicted with recovery (and
  so is now invalidated)."
- **R** Cause: https://www.postgresql.org/docs/18/runtime-config-replication.html `max_slot_wal_keep_size`:
  "if restart_lsn of a replication slot falls behind the current LSN by more
  than the given size, the standby using the slot may no longer be able to
  continue replication due to removal of required WAL files."
- Detection: `invalidation_reason IS NOT NULL` or `wal_status = 'lost'`.
  Force a reload.

### 1.8 ALTER PUBLICATION ADD/DROP TABLE while down
- **R** https://www.postgresql.org/docs/18/sql-alterpublication.html : "adding tables/schemas to a publication
  that is already subscribed to will require an ALTER SUBSCRIPTION ... REFRESH
  PUBLICATION action on the subscribing side in order to become effective."
- **I** pgoutput sends no message when the membership changes. Nothing
  copied the rows of an added table. Check at start: compare the saved table set with
  `pg_publication_tables` (or the configured set). Mismatch: reload that
  table (or all).

### 1.9 REPLICA IDENTITY change
- **R** https://www.postgresql.org/docs/18/sql-altertable.html : "This form changes the information which is
  written to the write-ahead log to identify rows which are updated or
  deleted."
- **R** The stream shows it: the Relation message carries "Replica identity
  setting for the relation (same as relreplident in pg_class)"
  (https://www.postgresql.org/docs/18/protocol-logicalrep-message-formats.html).
- **I** An aggregate store must have old values for UPDATE/DELETE. A change
  to a value other than FULL can make the old values unavailable. Check `relreplident`
  at start and on each Relation message.

### 1.10 Table rewrite / relfilenode change (VACUUM FULL, CLUSTER, ALTER TYPE)
- **R** Logical decoding does not decode them as row changes:
  https://github.com/postgres/postgres/blob/88c778592b36ccbe5508f1f556e06b099ab1f785/src/backend/access/heap/rewriteheap.c#L628-L634 "While rewriting the heap
  for VACUUM FULL / CLUSTER, ... The main heap is WAL-logged as XLOG FPI
  records, which are not logically decoded."
  https://github.com/postgres/postgres/blob/88c778592b36ccbe5508f1f556e06b099ab1f785/src/backend/replication/logical/decode.c#L441-L447 (XLOG_HEAP2_REWRITE)
  "we don't need to do anything here."
  https://github.com/postgres/postgres/blob/88c778592b36ccbe5508f1f556e06b099ab1f785/src/backend/replication/logical/reorderbuffer.c#L2367-L2372 "Ignore
  temporary heaps created during DDL unless the plugin has asked for them."
- **I** Logical mode is safe because the data does not change.
  Physical-WAL mode: the relfilenode changes and the new pages arrive as FPI
  records. Check
  `pg_class.relfilenode` / `pg_relation_filenode()` at start
  (https://www.postgresql.org/docs/18/functions-admin.html: "Returns the “filenode” number currently assigned
  to the specified relation.").
- **R** A column type change rewrites the table: https://www.postgresql.org/docs/18/sql-altertable.html "Changing the type
  of an existing column will normally cause the entire table and its indexes
  to be rewritten." The stream shows it as a new Relation message (next
  item).

### 1.11 TRUNCATE
- **R** Logical decoding decodes it: https://github.com/postgres/postgres/blob/88c778592b36ccbe5508f1f556e06b099ab1f785/src/backend/replication/logical/decode.c#L1098
  `change->action = REORDER_BUFFER_CHANGE_TRUNCATE;`. The pgoutput Truncate
  message ('T') is in https://www.postgresql.org/docs/18/protocol-logicalrep-message-formats.html.
- **I** This occurs only when the publication publishes `truncate`. I did not
  read the default in CREATE PUBLICATION again (**U**).

### 1.12 Unlogged tables and SET UNLOGGED / SET LOGGED
- **R** Logical decoding does not decode them: https://github.com/postgres/postgres/blob/88c778592b36ccbe5508f1f556e06b099ab1f785/src/include/utils/rel.h#L714-L725 "We don't log
  information for unlogged tables (since they don't WAL log anyway)".
- **R** SET LOGGED/UNLOGGED rewrites the table (make_new_heap +
  finish_heap_swap: https://github.com/postgres/postgres/blob/88c778592b36ccbe5508f1f556e06b099ab1f785/src/backend/commands/tablecmds.c#L6018 and #L6036).
- **I** While a table is unlogged, changes reach neither stream. Check
  `pg_class.relpersistence = 'p'` at start. Reload each table that was 'u' at
  any time. Only the relfilenode change (rewrite) shows a short UNLOGGED
  period between two starts.

### 1.13 session_replication_role = replica
- **R** https://www.postgresql.org/docs/18/runtime-config-client.html : "Controls firing of replication-related
  triggers and rules for the current session."
- **I** It does not change what PostgreSQL writes to WAL. Logical decoding
  still decodes the changes. The only risk: triggers that the consumer uses
  (none here) do not fire.

### 1.14 DDL, sequences, large objects, types/enums
- **R** https://www.postgresql.org/docs/18/logical-replication-restrictions.html : "The database schema and DDL
  commands are not replicated." "Sequence data is not replicated." "Large
  objects (see Chapter 33) are not replicated."
- **R** Schema change signal: https://www.postgresql.org/docs/18/protocol-logical-replication.html : "a new
  Relation message will be sent if the relation's definition has changed since
  the last Relation message was sent for it." "For a non-built-in type OID, a
  Type message will be sent before the Relation message".
- **I** On resume the session cache is empty, so the first DML per table sends a
  Relation message. Compare it with the saved schema (column names, type OIDs,
  typmods, replica identity). Mismatch: reload. The consumer does not see a DDL
  without a DML after it until the next DML. Check `pg_attribute` at start
  too.
- **I** Enum: ALTER TYPE ADD VALUE does not rewrite rows. Value counts keyed by
  label stay correct. An enum RENAME VALUE changes what the saved keys
  refer to, without a row change: compare `pg_enum` at start. I did not
  verify this in the source.

## 2. Detection tools

- **R** IDENTIFY_SYSTEM returns `systemid`, `timeline`, `xlogpos`, `dbname`
  (https://www.postgresql.org/docs/18/protocol-replication.html). Source:
  https://github.com/postgres/postgres/blob/88c778592b36ccbe5508f1f556e06b099ab1f785/src/backend/replication/walsender.c#L420-L421 `GetSystemIdentifier()`
  and #L459-L463 (column 1 system identifier, column 2 timeline).
- **R** `pg_control_system()` has `system_identifier bigint`
  (https://www.postgresql.org/docs/18/functions-info.html, Table 9.90).
- **R** TIMELINE_HISTORY tli returns "the timeline history file for timeline
  tli" (https://www.postgresql.org/docs/18/protocol-replication.html). **I** Use it to accept a timeline change
  only if the saved LSN is before the switch point. Even then, a promotion
  does not prove the new primary had the same data at the saved LSN unless the
  standby was synchronous. Safe default: reload.
- **R** WAL itself carries the system id. A reader rejects other systems:
  https://github.com/postgres/postgres/blob/88c778592b36ccbe5508f1f556e06b099ab1f785/src/backend/access/transam/xlogreader.c#L1285-L1290 "WAL file is from
  different database system". **I** This is important for physical-WAL mode.
- **R** pg_replication_slots columns (https://www.postgresql.org/docs/18/view-pg-replication-slots.html):
  `slot_type`, `datoid`, `temporary`, `restart_lsn`,
  `confirmed_flush_lsn` ("Data corresponding to the transactions committed
  before this LSN is not available anymore"), `wal_status`, `two_phase`,
  `inactive_since`, `conflicting`, `invalidation_reason`, `failover`,
  `synced`.
- **R** `pg_current_xact_id()` returns xid8: "a 64-bit type xid8 that does not
  wrap around during the life of an installation" (https://www.postgresql.org/docs/18/functions-info.html).
  **I** It is monotonic only on one history. A rollback restore makes it go
  back. It is a weak witness. Compare the saved xid8 with the current xid8. A
  current value < saved proves a rewind. A current value >= saved proves
  nothing.

### Startup check list (I)
Reload all if any item fails:
1. `systemid` equal to saved.
2. `timeline` equal to saved.
3. Slot exists, `temporary = false`, `invalidation_reason IS NULL`,
   `wal_status <> 'lost'`, plugin and `datoid` as saved.
4. `confirmed_flush_lsn <= saved_lsn <= pg_current_wal_lsn()`.
5. Per table: OID, `relfilenode` (physical mode), `relpersistence = 'p'`,
   `relreplident`, columns and type OIDs, publication membership equal to saved.
6. Witness row (3.4) equal to saved nonce.

## 3. Verification and reconciliation in practice

### 3.1 Statistics counters are not a witness
- **R** https://www.postgresql.org/docs/18/monitoring-stats.html : "when starting from an unclean shutdown (e.g.,
  after an immediate shutdown, a server crash, starting from a base backup, and
  point-in-time recovery), all statistics counters are reset." Also
  `pg_stat_reset()` "Resets all statistics counters for the current database
  to zero." **I** `n_tup_ins/upd/del` cannot prove equality. This holds in 18,
  not only before 15.

### 3.2 Vendor re-sync rules
- **R** Debezium `snapshot.mode=when_needed`: snapshot if "A previously recorded
  offset specifies a log position that is not available on the server."
  Debezium advises `always`
  "After a cluster failure, if a new primary is promoted."
  (Debezium PostgreSQL connector page, version 3.7.)
- **R** Debezium ad hoc snapshots exist because snapshot data "might become
  stale, lost, or incomplete".

### 3.3 Materialize: the timeline pin and what it cannot catch
- **R** https://materialize.com/docs/ingest-data/postgres/ : PITR "increments
  the PostgreSQL timeline and is detected as a discontinuity" ("Expected
  timeline ID 8 but got 9"). Disk snapshot restore: "cannot detect". HA:
  "Some managed PostgreSQL services increment the timeline during routine
  high-availability operations ... Materialize cannot distinguish these from a
  genuine restore". If you disable the check: "silently ingesting across one can
  corrupt the contents of the source."

### 3.4 Cheap aggregate check against PostgreSQL (I)
- Compare per-bucket `COUNT(*)` and `SUM(col)` from PostgreSQL with the
  restored cells, at the snapshot of resume. This is exact for the cells it
  checks. The cost is one scan for each table that it checks. So, check a
  sample: the newest buckets plus a random set. A full check costs about the same as a reload.
- Witness row: the consumer writes a random nonce into a small table in
  PostgreSQL. It does this in the same transaction scope as its checkpoint.
  It commits, receives the commit LSN through the stream, then persists
  `(nonce, lsn)`. At start, read the row, and reload if it does not exist or
  has a different nonce. This check finds a disk snapshot restore. The
  consumer must have write privilege and one table in the user database.
- I found no primary source for "Netflix data reconciliation", PeerDB or
  Fivetran re-sync triggers: **not researched to R level**.

## 4. Principle: write state and position atomically, and rebuild on mismatch

- **R** Kafka: "The consumer’s position is stored as a message in an internal
  topic, so we can write the offset to Kafka in the same transaction as the
  output topics receiving the processed data. If the transaction is aborted,
  the consumer’s stored position will revert to its old value"
  (https://kafka.apache.org/41/design/design/).
- **R** Flink: TwoPhaseCommitSinkFunction "extracts the common logic of the
  two-phase commit protocol and makes it possible to build end-to-end
  exactly-once applications". Also: "The starting of a checkpoint represents the
  “pre-commit” phase"
  (https://flink.apache.org/2018/02/28/an-overview-of-end-to-end-exactly-once-processing-in-apache-flink-with-apache-kafka-too/).
- **R** PostgreSQL replication origins: "Naive solutions to this, such as
  updating a row in a table for every replayed transaction, have problems ...
  If that's done replication progress will persist in a crash safe manner."
  (https://www.postgresql.org/docs/18/replication-origins.html). Also https://www.postgresql.org/docs/18/logicaldecoding-explanation.html:
  "Clients may wish to record the last LSN they saw when decoding and skip over
  any repeated data".
- **I** For a file store: write cells and `{systemid, timeline, slot, lsn,
  schema fingerprint}` in one file (or one manifest that names the data
  files), fsync, then rename. Load only a manifest whose checksum is valid.
  Advance the slot (`confirmed_flush`) only after the rename is durable.
  Otherwise the slot can pass the saved LSN and item 4 of the check list fails
  on every restart.

## Not verified
- Managed-service behavior for systemid/timeline on PITR, HA failover and major
  upgrade (Azure Flexible Server, RDS, Cloud SQL).
- Exact BASE_BACKUP exclusion of `pg_replslot` in PostgreSQL docs.
- CREATE PUBLICATION default for `publish` (truncate).
- Enum RENAME VALUE effect on the stream.
