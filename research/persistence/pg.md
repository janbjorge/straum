# PostgreSQL mechanics to resume a replication consumer after a restart

Scope: research only. I fetched the sources on 2026-12-07.

- Docs: PostgreSQL 18 manual, `https://www.postgresql.org/docs/18/...`. The
  doc header says that PostgreSQL 19 is now "Current" (released 2026-11-19). I
  used the version 18 pages because the target is 17+.
- Source: `postgres/postgres` branch `REL_18_STABLE`, at the fixed commit
  `88c778592b36ccbe5508f1f556e06b099ab1f785`. The links below use
  `https://github.com/postgres/postgres/blob/88c778592b36ccbe5508f1f556e06b099ab1f785/src/backend/...#Lnn`.
- Tags: **R** = read in the fetched primary source. **U** = unverified (search
  snippet, third party). **I** = my inference.

---

## 1. Permanent and temporary slots, slot fields, start position, duplicates

**1.1 Temporary slots disappear with the session. [R]**
https://www.postgresql.org/docs/18/view-pg-replication-slots.html (column `temporary`):
> "True if this is a temporary replication slot. Temporary slots are not saved
> to disk and are automatically dropped on error or when the session has
> finished."

The same text for `CREATE_REPLICATION_SLOT ... TEMPORARY` is in
https://www.postgresql.org/docs/18/protocol-replication.html.

**1.2 Permanent slots are crash-safe and independent of the connection. [R]**
https://www.postgresql.org/docs/18/logicaldecoding-explanation.html (47.2.2):
> "Slots persist independently of the connection using them and are crash-safe."

**1.3 Meaning of the fields. [R]**
https://www.postgresql.org/docs/18/view-pg-replication-slots.html:
- `restart_lsn`: "The address (LSN) of oldest WAL which still might be
  required by the consumer of this slot and thus won't be automatically removed
  during checkpoints unless this LSN gets behind more than
  max_slot_wal_keep_size from the current LSN."
- `confirmed_flush_lsn`: "The address (LSN) up to which the logical slot's
  consumer has confirmed receiving data. Data corresponding to the transactions
  committed before this LSN is not available anymore. NULL for physical slots."
- `catalog_xmin`: "The oldest transaction affecting the system catalogs that
  this slot needs the database to retain. VACUUM cannot remove catalog tuples
  deleted by any later transaction."

**1.4 START_REPLICATION ... LOGICAL <lsn> starts at max(lsn, confirmed_flush). [R]**
https://www.postgresql.org/docs/18/protocol-replication.html:
> "Instructs server to start streaming WAL for logical replication, starting at
> either WAL location XXX/XXX or the slot's confirmed_flush_lsn (see Section
> 53.20), whichever is greater. [...] starting at a different LSN than requested
> might not catch certain kinds of client errors; so the client may wish to
> check that confirmed_flush_lsn matches its expectations before issuing
> START_REPLICATION."

Source: `CreateDecodingContext`,
https://github.com/postgres/postgres/blob/88c778592b36ccbe5508f1f556e06b099ab1f785/src/backend/replication/logical/logical.c#L651-L669:
> "else if (start_lsn < slot->data.confirmed_flush) { /* It might seem like we
> should error out in this case, but it's pretty common for a client to
> acknowledge a LSN it doesn't have to do anything for, and thus didn't store
> persistently [...] */ elog(LOG, "%X/%X has been already streamed, forwarding
> to %X/%X", ...); start_lsn = slot->data.confirmed_flush;"

- lsn < confirmed_flush: the server moves forward to confirmed_flush and
  gives no error. It writes a message at LOG level. [R]
- lsn > confirmed_flush: logical decoding still reads WAL from `restart_lsn`
  (https://github.com/postgres/postgres/blob/88c778592b36ccbe5508f1f556e06b099ab1f785/src/backend/replication/walsender.c#L1525-L1527: "Start reading WAL from the oldest
  required WAL. XLogBeginRead(..., MyReplicationSlot->data.restart_lsn)"). The
  requested LSN becomes the start point for output. [R for the read
  position. I: the server then skips the commits between confirmed_flush and
  lsn. The reason is that the code gives start_lsn as the start point of the
  snapshot builder (logical.c#L672-L673). I did not trace the skip in reorderbuffer.c.]
- `InvalidXLogRecPtr` (0/0) means "continue from last position"
  (logical.c#L646-L650). [R]

**1.5 confirmed_flush never moves backward. [R]**
https://github.com/postgres/postgres/blob/88c778592b36ccbe5508f1f556e06b099ab1f785/src/backend/replication/logical/logical.c#L1935-L1946:
> "Prevent moving the confirmed_flush backwards, as this could lead to data
> duplication issues caused by replicating already replicated changes. [...]
> After a restart, the client can send the prior LSN that it stored persistently
> as an acknowledgement, but we need to ignore such an LSN."

**1.6 Duplicates after a server crash: yes. [R]**
https://www.postgresql.org/docs/18/logicaldecoding-explanation.html (47.2.2):
> "A logical slot will emit each change just once in normal operation. The
> current position of each slot is persisted only at checkpoint, so in the case
> of a crash the slot might return to an earlier LSN, which will then cause
> recent changes to be sent again when the server restarts. Logical decoding
> clients are responsible for avoiding ill effects from handling the same
> message more than once. Clients may wish to record the last LSN they saw when
> decoding and skip over any repeated data or (when using the replication
> protocol) request that decoding start from that LSN rather than letting the
> server determine the start point. The Replication Progress Tracking feature is
> designed for this purpose, refer to replication origins."

Source detail, https://github.com/postgres/postgres/blob/88c778592b36ccbe5508f1f556e06b099ab1f785/src/backend/replication/slot.c#L2163-L2169 (`CheckPointReplicationSlots`):
> "Slot's data is not flushed each time the confirmed_flush LSN is updated as
> that could lead to frequent writes. However, we decide to force a flush of all
> logical slot's data at the time of shutdown if the confirmed_flush LSN is
> changed since we last flushed it to disk."

So a clean shutdown persists confirmed_flush. A crash (or failover) can move
it back to the last checkpoint. [R + I]

**Design consequence [I]:** the consumer must store its own applied LSN
durably and atomically with its state. It must send that LSN in
START_REPLICATION. Because of 1.4, the server will never go back before
confirmed_flush. Because of 1.6, the server can go back to an older
confirmed_flush than the consumer saw. The consumer must skip each
transaction whose commit/end LSN <= its stored LSN.

---

## 2. How the built-in subscriber applies a change only once: origins

**2.1 Purpose. [R]**
https://www.postgresql.org/docs/18/replication-origins.html (Chapter 48):
> "One nontrivial part of building a replication solution is to keep track of
> replay progress in a safe manner. When the applying process, or the whole
> cluster, dies, it needs to be possible to find out up to where data has
> successfully been replicated. Naive solutions to this, such as updating a row
> in a table for every replayed transaction, have problems like run-time
> overhead and database bloat."

> "Using the replication origin infrastructure a session can be marked as
> replaying from a remote node (using the pg_replication_origin_session_setup()
> function). Additionally the LSN and commit time stamp of every source
> transaction can be configured on a per transaction basis using
> pg_replication_origin_xact_setup(). If that's done replication progress will
> persist in a crash safe manner."

**2.2 Atomicity mechanism: origin LSN in the local commit record. [R]**
https://github.com/postgres/postgres/blob/88c778592b36ccbe5508f1f556e06b099ab1f785/src/backend/replication/logical/origin.c#L26-L33:
> "Replication progress is tracked in a shared memory table (ReplicationState)
> that's dumped to disk every checkpoint. [...] To allow doing so we store the
> original LSN (from the originating system) of a transaction in the commit
> record. That allows to recover the precise replayed state after crash
> recovery; without requiring synchronous commits."

**2.3 The apply worker uses it. [R]**
https://github.com/postgres/postgres/blob/88c778592b36ccbe5508f1f556e06b099ab1f785/src/backend/replication/logical/worker.c#L2298-L2302 (`apply_handle_commit_internal`):
> "Update origin state so we can restart streaming from correct position in
> case of crash. */ replorigin_session_origin_lsn = commit_data->end_lsn;"

At start, the apply worker sets the start position,
https://github.com/postgres/postgres/blob/88c778592b36ccbe5508f1f556e06b099ab1f785/src/backend/replication/logical/worker.c#L4616:
`origin_startpos = replorigin_session_get_progress(false);`. It then uses
this value as the stream start point
(`options->startpoint = *origin_startpos`, worker.c#L4482). [R]

**2.4 Functions. [R]**
https://www.postgresql.org/docs/18/functions-admin.html (Table 9.103):
- `pg_replication_origin_advance(node_name, lsn)`: "Sets replication progress
  for the given node to the given location. This is primarily useful for
  setting up the initial location [...] Be aware that careless use of this
  function can lead to inconsistently replicated data."
- `pg_replication_origin_progress(node_name, flush)`: "Returns the replay
  location for the given replication origin. The parameter flush determines
  whether the corresponding local transaction will be guaranteed to have been
  flushed to disk or not."

**Relevance [I]:** origins help only when the consumer's state is in the
same PostgreSQL as the origin. The aggregate server keeps its state outside
PostgreSQL. So it must copy the pattern, not the feature. Write the source
`end_lsn` in the same atomic write as the aggregate cells (same fsync / same
file rename / same embedded-DB transaction). This write is the exact
equivalent of "store the original LSN in the commit record".

---

## 3. Cost of a permanent slot when the consumer does not run

**3.1 The slot holds WAL and catalog rows. [R]**
https://www.postgresql.org/docs/18/logicaldecoding-explanation.html:
> "Replication slots persist across crashes and know nothing about the state of
> their consumer(s). They will prevent removal of required resources even when
> there is no connection using them. This consumes storage because neither
> required WAL nor required rows from the system catalogs can be removed by
> VACUUM as long as they are required by a replication slot. In extreme cases
> this could cause the database to shut down to prevent transaction ID
> wraparound (see Section 24.1.5). So if a slot is no longer required it should
> be dropped."

Logical slots hold only catalog rows, not user-table rows (snapbuild.c,
https://github.com/postgres/postgres/blob/88c778592b36ccbe5508f1f556e06b099ab1f785/src/backend/replication/logical/snapbuild.c#L25-L27):
> "This definition has the advantage that we only need to prevent removal of
> catalog rows, while normal table's rows can still be removed." [R]

**3.2 max_slot_wal_keep_size. [R]**
https://www.postgresql.org/docs/18/runtime-config-replication.html:
> "Specify the maximum size of WAL files that replication slots are allowed to
> retain in the pg_wal directory at checkpoint time. If max_slot_wal_keep_size
> is -1 (the default), replication slots may retain an unlimited amount of WAL
> files. [...] If this value is specified without units, it is taken as
> megabytes. This parameter can only be set in the postgresql.conf file or on
> the server command line."

GUC definition:
https://github.com/postgres/postgres/blob/88c778592b36ccbe5508f1f556e06b099ab1f785/src/backend/utils/misc/guc_tables.c#L3093-L3103
(`PGC_SIGHUP`, `GUC_UNIT_MB`, default `-1`). A reload applies the new value
of a SIGHUP parameter. A restart is not necessary. [R]

**3.3 wal_status values. [R]**
https://www.postgresql.org/docs/18/view-pg-replication-slots.html:
> "reserved means that the claimed files are within max_wal_size.
> extended means that max_wal_size is exceeded but the files are still
> retained, either by the replication slot or by wal_keep_size.
> unreserved means that the slot no longer retains the required WAL files and
> some of them are to be removed at the next checkpoint. This typically occurs
> when max_slot_wal_keep_size is set to a non-negative value. This state can
> return to reserved or extended.
> lost means that this slot is no longer usable."

`safe_wal_size`: "The number of bytes that can be written to WAL such that
this slot is not in danger of getting in state "lost". It is NULL for lost
slots, as well as if max_slot_wal_keep_size is -1." [R]

**3.4 invalidation_reason values (PG18). [R]** same page:
> "wal_removed means that the required WAL has been removed.
> rows_removed means that the required rows have been removed. It is set only
> for logical slots.
> wal_level_insufficient means that the primary doesn't have a wal_level
> sufficient to perform logical decoding. It is set only for logical slots.
> idle_timeout means that the slot has remained inactive longer than the
> configured idle_replication_slot_timeout duration."

`inactive_since`: "The time when the slot became inactive. NULL if the slot is
currently being streamed." [R]

**3.5 idle_replication_slot_timeout (new in PG18). [R]**
https://www.postgresql.org/docs/18/runtime-config-replication.html:
> "Invalidate replication slots that have remained inactive (not used by a
> replication connection) for longer than this duration. If this value is
> specified without units, it is taken as seconds. A value of zero (the
> default) disables the idle timeout invalidation mechanism."
> "Slot invalidation due to idle timeout occurs during checkpoint."

GUC definition:
https://github.com/postgres/postgres/blob/88c778592b36ccbe5508f1f556e06b099ab1f785/src/backend/utils/misc/guc_tables.c#L3117-L3126:
`PGC_SIGHUP`, `GUC_UNIT_S`, default `0`. These are the slots that the timeout can
invalidate:
https://github.com/postgres/postgres/blob/88c778592b36ccbe5508f1f556e06b099ab1f785/src/backend/replication/slot.c#L1725-L1740
(`CanInvalidateIdleSlot`):
> "1. Idle timeout is set 2. Slot has reserved WAL 3. Slot is inactive 4. The
> slot is not being synced from the primary while the server is in recovery."

The timeout applies to physical and logical slots, because that function does
not check the slot type. [R for the code. I that "no type check" means both.]

**Consequence [I]:** an aggregate server can stop and leave a permanent slot.
On a default server, this slot makes pg_wal grow without limit. The consumer
must treat
`wal_status = 'lost'` or any non-NULL `invalidation_reason` as "full
reload required". The consumer must not assume that the operator set one of
the two limits.

---

## 4. Slots across failover, and pg_upgrade

**4.1 PG17 failover slots. [R]**
https://www.postgresql.org/docs/18/protocol-replication.html:
`CREATE_REPLICATION_SLOT ... FAILOVER [ boolean ]`: "If true, the slot is
enabled to be synced to the standbys so that logical replication can be resumed
after failover. The default is false."

Requirements,
https://www.postgresql.org/docs/18/logicaldecoding-explanation.html (47.2.3):
> "enabling sync_replication_slots on the standby is required. [...] it is
> mandatory to have a physical replication slot between the primary and the
> standby (i.e., primary_slot_name should be configured on the standby), and
> hot_standby_feedback must be enabled on the standby. It is also necessary to
> specify a valid dbname in the primary_conninfo. It's highly recommended that
> the said physical replication slot is named in synchronized_standby_slots
> list on the primary, to prevent the subscriber from consuming changes faster
> than the hot standby."

> "Only persistent slots that have attained synced state as true on the standby
> before failover can be used for logical replication after failover. Temporary
> synced slots cannot be used for logical decoding".

Temporary slots cannot be failover slots:
https://github.com/postgres/postgres/blob/88c778592b36ccbe5508f1f556e06b099ab1f785/src/backend/replication/slot.c#L380-L386:
> "Do not allow users to create failover enabled temporary slots, because
> temporary slots will not be synced to the standby."

`synchronized_standby_slots`
(https://www.postgresql.org/docs/18/runtime-config-replication.html):
> "Logical WAL sender processes will send decoded changes to plugins only after
> the specified replication slots confirm receiving WAL. This guarantees that
> logical replication failover slots do not consume changes until those changes
> are received and flushed to corresponding physical standbys."

Slot sync is asynchronous. The standby copy can be behind the primary copy
(https://www.postgresql.org/docs/18/logical-replication-failover.html: "Because the slot synchronization logic
copies asynchronously, it is necessary to confirm that replication slots have
been synced to the standby server before the failover happens."). [R]

**4.2 Non-failover slot on promotion: lost. [R + I]**
- Base backups do not contain slots:
  https://www.postgresql.org/docs/18/protocol-replication.html (BASE_BACKUP):
  "pg_dynshmem, pg_notify, pg_replslot, pg_serial, pg_snapshots, pg_stat_tmp,
  and pg_subtrans are copied as empty directories". [R]
- Azure states it directly for PG16 and earlier: "logical replication slots
  aren't automatically preserved on the standby server after a failover"
  (https://learn.microsoft.com/en-us/azure/postgresql/high-availability/concepts-high-availability). [R]
- Inference: if you create a slot without FAILOVER, the promoted standby does
  not have that slot. [I] Also, the slotsync worker copies only slots with
  `failover = true` (Azure: "only logical replication slots created with the
  failover option enabled are synchronized to the standby",
  https://learn.microsoft.com/en-us/azure/postgresql/flexible-server/concepts-logical). [R]

**4.3 Slot sync can be late, and it does not accept unsafe slots. [R]**
https://github.com/postgres/postgres/blob/88c778592b36ccbe5508f1f556e06b099ab1f785/src/backend/replication/logical/slotsync.c#L17-L25:
> "If the WAL corresponding to the remote's restart_lsn is not available on the
> physical standby or the remote's catalog_xmin precedes the oldest xid [...]
> the slot will be marked as RS_TEMPORARY. Once the primary server catches up,
> the slot will be marked as RS_PERSISTENT (which means sync-ready)".

**4.4 pg_upgrade migrates logical slots (old cluster >= 17). [R]**
https://www.postgresql.org/docs/18/logical-replication-upgrade.html:
> "pg_upgrade attempts to migrate logical slots. [...] Migration of logical
> slots is only supported when the old cluster is version 17.0 or later.
> Logical slots on clusters before version 17.0 will silently be ignored."
That page gives these prerequisites. The new cluster has `wal_level` =
logical. `max_replication_slots` >= the old slot count. The new cluster has
the output plugins. Also, "All slots on the old cluster must be usable".
Also, "The new cluster must not have
permanent logical slots". [R]
https://www.postgresql.org/docs/18/pgupgrade.html: "If the old primary is version 17.0 or later, then only
logical slots on the primary are copied to the new standby, but other slots on
the old standby are not copied". [R] A managed service may not use this path
for a major upgrade. [I, not verified per provider]

---

## 5. How to detect that the server is "the same"

**5.1 IDENTIFY_SYSTEM. [R]**
https://www.postgresql.org/docs/18/protocol-replication.html:
> "systemid (text) The unique system identifier identifying the cluster. This
> can be used to check that the base backup used to initialize the standby came
> from the same cluster.
> timeline (int8) Current timeline ID. Also useful to check that the standby is
> consistent with the primary.
> xlogpos (text) Current WAL flush location."

SQL equivalent: `pg_control_system()` returns `system_identifier` (bigint)
(https://www.postgresql.org/docs/18/functions-info.html, Table 9.90). `pg_control_checkpoint()`
returns `timeline_id` (Table 9.89). [R]

**5.2 A backup and a standby keep the system identifier. [R + I]**
- The systemid text above says that it checks if a base backup "came from the
  same cluster". So a base backup, a physical standby and a PITR restore keep
  the same systemid. [I from R]
- `pg_createsubscriber` changes it explicitly with `pg_resetwal`
  (https://www.postgresql.org/docs/18/app-pgcreatesubscriber.html: "pg_createsubscriber changes the system
  identifier using pg_resetwal."). [R]
- So systemid alone does NOT detect a failover, a PITR restore or a clone. [I]

**5.3 PITR creates a new timeline. [R]**
https://www.postgresql.org/docs/18/continuous-archiving.html (25.3.6):
> "Whenever an archive recovery completes, a new timeline is created to identify
> the series of WAL records generated after that recovery."
A standby promotion also starts a new timeline (end of archive recovery). [I]

**5.4 Slots after restore. [R]**
https://www.postgresql.org/docs/18/continuous-archiving.html (25.3.3):
> "It is often a good idea to also omit from the backup the files within the
> cluster's pg_replslot/ directory [...] copying the replication slots isn't
> expected to be particularly useful, since the contents of those slots will
> likely be badly out of date by the time the new primary comes on line."
pg_basebackup copies pg_replslot as empty (5.4 / 4.2). [R] A managed PITR
creates a new server (Azure: "When you're using the point-in-time restore
(PITR) feature, the system creates the new server",
https://learn.microsoft.com/en-us/azure/postgresql/flexible-server/concepts-limits). [R]
I did not verify if a provider snapshot restore keeps `pg_replslot`. [U]

**Identity check proposal [I]:** persist `(systemid, timeline, slot_name,
LSN)` with the state. At resume, make sure that all these conditions are true:

- The systemid is the same.
- The slot exists, and the server did not invalidate it.
- `confirmed_flush_lsn <= stored LSN`.
- The stored LSN is on the current timeline history. The TIMELINE_HISTORY
  command exists for this check
  (https://www.postgresql.org/docs/18/protocol-replication.html).

If one condition is false, do a full reload. A slot can also be absent when
all other conditions are true. Examples are a temporary slot, a failover
without FAILOVER, and a drop by the provider (see section 8).

---

## 6. pgoutput after resume

**6.1 The server sends Relation messages again in each new session. [R + I]**
https://www.postgresql.org/docs/18/protocol-logical-replication.html (55.5.3):
> "Before the first DML message for a given relation OID, a Relation message
> will be sent, describing the schema of that relation. Subsequently, a new
> Relation message will be sent if the relation's definition has changed since
> the last Relation message was sent for it."
Source: the "already sent" flag is in a cache for each process,
https://github.com/postgres/postgres/blob/88c778592b36ccbe5508f1f556e06b099ab1f785/src/backend/replication/pgoutput/pgoutput.c#L108-L113 ("The schema_sent flag determines
if the current schema record for the relation [...] was already sent to the
subscriber") and `init_rel_sync_cache(CacheMemoryContext)` (pgoutput.c#L570).
A new walsender process starts with an empty cache. So in each session, a
Relation message comes before the first change for each relation. [I from R]

**6.2 ALTER when the consumer did not run. [R + I]**
Logical decoding uses historic catalog snapshots,
https://github.com/postgres/postgres/blob/88c778592b36ccbe5508f1f556e06b099ab1f785/src/backend/replication/logical/snapbuild.c#L5-L14:
> "Infrastructure for building historic catalog snapshots based on contents of
> the WAL [...] The aim is to build a snapshot that behaves the same as a
> freshly taken MVCC snapshot would have at the time the XLogRecord was
> generated."
When the catalog changes, pgoutput resets the flag (pgoutput.c#L2129-L2134):
> "Reset schema_sent status as the relation definition may have changed."
So the decoder uses the old column list for rows from before the ALTER. A new
Relation message comes before the first row after the ALTER. [I from R] The
consumer must validate each Relation message again against its stored schema.
A stored state for an old schema must have a rule (reject / reload) for a
column change. [I]

---

## 7. Physical slots

**7.1 What restart_lsn holds.** The `restart_lsn` definition is the same as
in 1.3. For a physical slot, the server sets it to the flush position that the
client sends,
https://github.com/postgres/postgres/blob/88c778592b36ccbe5508f1f556e06b099ab1f785/src/backend/replication/walsender.c#L2425-L2442 (`PhysicalConfirmReceivedLocation`):
`slot->data.restart_lsn = lsn; ... ReplicationSlotsComputeRequiredLSN();`. [R]
The server does not fsync the slot at each update
(walsender.c#L2447-L2451: "One could argue that the
slot should be saved to disk now, but that'd be energy wasted [...] we'll just
potentially be more conservative in removing files."). [R]

`RESERVE_WAL`: "If true, this physical replication slot reserves WAL
immediately. Otherwise, WAL is only reserved upon connection from a streaming
replication client. The default is false." (https://www.postgresql.org/docs/18/protocol-replication.html) [R]

**7.2 Resume from any LSN the server still has. [R]**
https://github.com/postgres/postgres/blob/88c778592b36ccbe5508f1f556e06b099ab1f785/src/backend/replication/walsender.c#L850-L853:
> "We don't need to verify the slot's restart_lsn here; instead we rely on the
> caller requesting the starting point to use. If the WAL segment doesn't
> exist, we'll fail later."
Failure text (walsender.c#L3133): `requested WAL segment %s has already been
removed`. [R] So a physical consumer may restart from any LSN >= the slot's
restart_lsn, because the server keeps that WAL. It can possibly restart from
an older LSN, if the server did not recycle that WAL yet. [I]
A physical consumer can report its durable saved LSN as its flush position.
Then it has the same retention guarantee that pg_receivewal uses
(https://www.postgresql.org/docs/18/app-pgreceivewal.html: with a
slot, it "will report a flush position to the server, indicating when each
segment has been synchronized to disk so that the server can remove that
segment if it is not otherwise needed"). [R]

**7.3 Physical slot and the page-image path. [I]** To build rows again from
page images, the consumer must have the full-page image of each page after the
last checkpoint before the resume LSN. As an alternative, it must have a
persisted copy of the page cache. A physical slot keeps only WAL from
restart_lsn. It does not keep a state of the data pages. I did not do more
research on this topic here.

---

## 8. Managed services

### Azure Database for PostgreSQL flexible server

**8.1 max_slot_wal_keep_size has the fixed value -1. [R]**
https://learn.microsoft.com/en-us/azure/postgresql/flexible-server/server-parameters-table-replication-sending-servers
(`max_slot_wal_keep_size` row, every version tab): "Default value -1",
"Allowed values -1", "Parameter type read-only".
`idle_replication_slot_timeout` is not on that page. [R: absent from the
fetched text. I did not verify if you can set it.]

**8.2 Automatic slot drop and read-only. [R]**
https://learn.microsoft.com/en-us/azure/postgresql/flexible-server/concepts-logical:
> "The primary server automatically switches to read-only mode when the storage
> usage reaches 95 percent, or when the available capacity is less than 5 GiB.
> If the storage threshold exceeds a certain limit, and the logical replication
> slot isn't in use (due to a nonavailable subscriber), Azure Database for
> PostgreSQL flexible server automatically drops that unused logical
> replication slot."
The same text is in
https://learn.microsoft.com/en-us/azure/postgresql/flexible-server/concepts-limits.
The page does not give the "certain limit". [R]

**8.3 HA failover. [R]**
https://learn.microsoft.com/en-us/azure/postgresql/high-availability/concepts-high-availability:
> "In PostgreSQL 16 and earlier, logical replication slots aren't automatically
> preserved on the standby server after a failover. To maintain logical
> replication across failover, you must: Enable the pg_failover_slots extension"
> "Starting with PostgreSQL 17, logical replication slot synchronization is
> supported natively. [...] Set sync_replication_slots to on. Set
> hot_standby_feedback to on."
> "System views (for example, querying pg_replication_slots) only show the
> state on the primary and don't confirm whether slots are synchronized to the
> standby." It names the Azure Monitor metric
> `logical_replication_slot_sync_status`.
concepts-logical: "only logical replication slots created with the failover
option enabled are synchronized to the standby." [R]
Note: planned maintenance (minor version upgrade) on HA servers causes a
failover ("the process promotes the standby to primary", same page). [R] So on
Azure HA, routine maintenance causes the loss of a non-failover slot. [I]

### AWS RDS for PostgreSQL / Aurora

**8.4 max_slot_wal_keep_size on RDS. [R]**
https://docs.aws.amazon.com/AmazonRDS/latest/UserGuide/USER_PostgreSQL.Replication.ReadReplicas.Mechanisms-versions.html:
> "The max_slot_wal_keep_size parameter controls the quantity of WAL data that
> the RDS for PostgreSQL DB instance retains in the pg_wal directory to serve
> slots. [...] The default value for this parameter is -1".
Only third-party runbooks say that you can set it in a custom parameter group.
[U]

**8.5 RDS PG17 slot sync. [R]**
https://docs.aws.amazon.com/AmazonRDS/latest/UserGuide/Appendix.PostgreSQL.CommonDBATasks.pglogical.slot.synchronization.html:
This page lists `rds.logical_slot_sync_dbname` on the standby,
`synchronized_standby_slots` on the primary, `sync_replication_slots` = 1,
and: "With a failover-enabled subscription slot and the above parameter values,
when a standby is promoted, the subscriber can alter its subscription to this
newly promoted instance and continue logical replication seamlessly." This page
is about read-replica promotion. I did not find the behaviour on a classic
Multi-AZ instance failover in the AWS docs. [U]

**8.6 RDS Multi-AZ DB cluster. [R]**
https://docs.aws.amazon.com/AmazonRDS/latest/UserGuide/USER_MultiAZDBCluster_LogicalRepl.html:
> "When you create a new logical replication slot on the writer DB instance of a
> Multi-AZ DB cluster, the slot is asynchronously copied to each reader DB
> instance in the cluster." [...] "some changes might be lost due to a cluster
> failover or network issue."

**8.7 Aurora: conflicting, from an AWS blog (not the user guide). [R, conflicting]**
https://aws.amazon.com/blogs/database/migrate-amazon-aurora-postgresql-across-major-versions-with-active-debezium-cdc-connectors-using-native-logical-replication/:
> "PostgreSQL 17 failover slots aren't available on Aurora PostgreSQL. The
> community PostgreSQL 17 feature sync_replication_slots is not exposed as a
> modifiable parameter on Aurora. After a writer failover on Aurora PostgreSQL
> 17, replication slots must still be recreated and Debezium reconnected, the
> same operational behavior as PostgreSQL 14."
The same post, "Scenario 1: Aurora writer failover": "The subscription
reconnects automatically [...] because the subscription is designed to resume
from its last confirmed LSN." and says these scenarios are "expected [...]
behavior that you should validate". The Aurora user guide pages that I fetched
(AuroraPostgreSQL.Replication.Logical*.html) say nothing about failover. Treat
Aurora slot survival as unknown. [U]

### Google Cloud SQL

**8.8 max_slot_wal_keep_size is settable. [R]**
https://cloud.google.com/sql/docs/postgres/flags: row `max_slot_wal_keep_size`
"integer 102400 ... 10485760", "Unit is MB", Restart column "No". The minimum
102400 MB is 100 GiB. The maximum 10485760 MB is 10240 GiB. I calculated
these values with python. [R]

**8.9 Failover slots only on Enterprise Plus DR. [R]**
https://cloud.google.com/sql/docs/postgres/advanced-dr-logical-failover-slot:
"switchover and replica failover on instances with Cloud SQL Enterprise Plus
edition", requires "PostgreSQL version 17 or later", flags
`cloudsql.logical_decoding=on:hot_standby_feedback=on:sync_replication_slots=on:cloudsql.logical_slot_sync_dbname=postgres`,
and "Cloud SQL doesn't automatically remove this orphaned slot from the new
replica". I did not find the behaviour of logical slots on a regular
regional-HA failover in the fetched pages. [U]

**8.10 Inactive slots. [R]**
https://cloud.google.com/sql/docs/postgres/replication/configure-logical-replication:
> "A slot that's not actively used to track data causes PostgreSQL to hold
> onto WAL segments indefinitely, causing the disk space to grow
> indefinitely. [...] Retained WAL files and logical replication snapshots from
> inactive replication slots are also included in backups, which can cause
> backup restore operations to time out".

---

## Summary for the decision [I unless marked]

1. The documented PostgreSQL pattern is a permanent slot and a consumer-side
   LSN that the consumer stores atomically with the state (origins, 2.2).
   PostgreSQL documents that the server can send a change two times (1.6 R).
   Dedupe by LSN is mandatory.
2. The server moves a start LSN that is too old to confirmed_flush, and it
   gives no error (1.4 R). Ack only LSNs that are durable on the consumer
   side. If not, a crash of the consumer loses data with no error.
3. A permanent slot holds WAL and catalog_xmin with no limit by default (3.1,
   3.2 R). Azure sets the limit to -1, and you cannot change it (8.1 R). Azure
   can drop an inactive slot when storage is high (8.2 R). The consumer must
   detect a lost or absent slot and do a full reload. The reload path is
   always necessary.
4. Without FAILOVER and provider support, each HA failover loses the slot
   (4.2, 8.3). On Azure, planned maintenance also loses it. Then a resume is
   not possible, and a full reload occurs. Temporary slots cannot be failover
   slots (4.1 R).
5. systemid does not change on failover or PITR (5.2 I). Check that the slot
   exists. Check that confirmed_flush_lsn <= stored LSN. Check the timeline.
6. Relation messages come again in each session and after ALTER (6.1, 6.2).
   The stored state must have a stored schema for comparison.
7. Physical path: a slot keeps only WAL, from restart_lsn. For a resume, the
   consumer must also persist the page images (7.3 I).

## Not verified / gaps

- I did not trace in reorderbuffer.c the exact behaviour when start LSN >
  confirmed_flush (the skip of the commits between them).
- AWS classic Multi-AZ instance failover and Aurora failover behaviour for
  logical slots: I found no statement in the AWS user guide.
- Cloud SQL regular HA failover behaviour for logical slots: I did not find
  it.
- Azure: if you can set `idle_replication_slot_timeout`. Also the size of the
  "certain limit" that causes an automatic slot drop.
- If provider snapshot restores keep `pg_replslot`.
