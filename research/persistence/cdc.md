# CDC / stream systems over PostgreSQL: resume without a full re-snapshot

Research date: 2026-12-07. This research examines how systems that read
PostgreSQL resume after a restart. It examines where they keep state and
source position, and if they store the two atomically. It also examines what
forces a full re-snapshot. Last, it examines how they take a large initial
snapshot that does not block.

Tags: **R** = I read it in the fetched primary source (the quote is verbatim).
**U** = unverified (memory, snippet, third party). **I** = my inference.

Source trees (shallow clones, with a pinned commit):

| Repo | Commit |
|---|---|
| readysettech/readyset | 75aee99fba429e03ded9d26aecdf66141fef1777 |
| risingwavelabs/risingwave | 96497cd80b37e28b2e4ea2b7b1c062cd3708c208 |
| electric-sql/electric | 3f9809fb0bd894cb74470d434749673492ad7acf |
| apache/flink-cdc | cead2e9f901f7f83c588449ef0d7e600de15b5df |
| MaterializeInc/materialize (docs only) | 8b4390f882fee9c7f4fe94ff99e7f67bc9a8faa8 |

I fetched the web pages on 2026-12-07. The docs pages are "latest/stable"
and have no version pin. The Debezium "stable" page did not show a version
string that I could extract.

---

## 0. PostgreSQL facts that limit each design

- **R** Temporary slots cannot survive a restart. PG 17 protocol docs,
  CREATE_REPLICATION_SLOT, https://www.postgresql.org/docs/17/protocol-replication.html :
  "Temporary slots are not saved to disk and are automatically dropped on
  error or when the session has finished."
- **R** Slot WAL cap. https://www.postgresql.org/docs/17/runtime-config-replication.html ,
  max_slot_wal_keep_size: "if restart_lsn of a replication slot falls behind
  the current LSN by more than the given size, the standby using the slot may
  no longer be able to continue replication due to removal of required WAL
  files."
- **I** Consequence for the system under study: with a TEMPORARY logical or
  physical slot, the system loses the source position at each process exit.
  After that, no local state can resume from PostgreSQL's log. The only
  options are a full reload or a permanent slot. Each system below that
  resumes uses a **permanent** slot.

---

## 1. Debezium PostgreSQL connector

Source: https://debezium.io/documentation/reference/stable/connectors/postgresql.html

**Where state + position live.** Debezium keeps no materialized state. Its
"state" is the Kafka topics. The position is the LSN in the Kafka Connect
offsets topic.
- **R** "For the PostgreSQL connector, the LSN recorded in each change event
  is the offset." / "When Kafka Connect restarts, it reads the last recorded
  offset for each connector, and starts each connector at its last recorded
  offset."

**Atomic?** No. Events and offsets are separate writes. The result is
at-least-once.
- **R** "while it is recovering from the fault, it's possible that the
  connector might emit some duplicate change events. In these abnormal
  situations, Debezium, like Kafka, provides at least once delivery of change
  events."
- **R** "The number of duplicate events depends on the offset flush period
  and the volume of data changes just before the crash." / "Consumers can
  keep track of this information, especially the LSN, to determine whether
  an event is a duplicate."

**Slot flush (when PostgreSQL may drop WAL).** The setting
lsn.flush.mode replaces the deprecated flush.lsn.source:
- **R** connector (default): "Debezium flushes the LSN after processing each
  logical replication change event."
- **R** manual: "LSN flushing is managed externally ... If you do not
  configure an external mechanism to flush the LSN, WAL files accumulate".
- **R** connector_and_driver: the JDBC keep-alive "can flush the
  server-reported keep-alive LSN, which may advance the replication slot
  beyond the stored offset".
- **R** offset.mismatch.strategy (Technology Preview) lists the cases where
  slot and offset disagree: "The replication slot has been manually advanced
  using pg_replication_slot_advance()." / "The replication slot has been
  recreated after being dropped." / "Kafka Connect offset storage has been
  corrupted or reset." Option trust_offset: "If the offset is behind the
  slot, the connector fails with an error indicating potential data loss."
- **R** PG behaviour when a client asks for an LSN behind the slot: "PostgreSQL
  returns an error because the requested LSN is no longer available in the
  WAL (Postgres 14 and older) or will start from confirmed_flush_lsn
  (Postgres 15 and newer)."
  - **I** On PG 15+, PostgreSQL silently skips forward past a stale stored
    offset. A resumer must compare its own durable LSN with
    confirmed_flush_lsn itself.

**What triggers a full snapshot (snapshot.mode).**
- **R** initial (default): "The connector performs a database snapshot when
  no Kafka offsets topic exists." / "If there is a previously stored LSN in
  the Kafka offsets topic, the connector continues streaming changes from
  that position."
- **R** always: useful when "It is known that some WAL segments have been
  deleted and are no longer available." and "After a cluster failure, if a
  new primary is promoted."
- **R** when_needed: snapshot only if "It cannot detect any topic offsets."
  or "A previously recorded offset specifies a log position that is not
  available on the server."
- **R** no_data: "Use this snapshot mode only when you know that all data of
  interest is still reflected in the WAL."

**Failover.**
- **R** "When Debezium connects to a PostgreSQL primary server that runs
  PostgreSQL 17 or later, you can configure the connector to create
  replication slots that support failover." (slot.failover=true plus
  synchronized_standby_slots).

**Large snapshot that does not block: incremental snapshots** (signal-driven,
"based on the DDD-3 design document").
- **R** "Debezium captures each table in phases, in a series of configurable
  chunks." / "The default chunk size for incremental snapshots is 1024 rows."
- **R** "You can run incremental snapshots in parallel with streamed data
  capture, instead of postponing streaming until the snapshot completes."
- **R** "If the progress of an incremental snapshot is interrupted, you can
  resume it without losing any data. After the process resumes, the snapshot
  begins at the point where it stopped".
- **R** Collision rule: "If Debezium detects a match, it discards the
  buffered READ event, and writes the streamed record to the destination
  topic, because the streamed event logically supersede the static snapshot
  event."
- **R** "Debezium sorts each table by primary key and then splits the table
  into chunks". "The Debezium connector for PostgreSQL does not support
  schema changes while an incremental snapshot is running."

---

## 2. Netflix DBLog (arXiv 2010.12597)

Source: https://arxiv.org/abs/2010.12597 (HTML: https://arxiv.org/html/2010.12597),
"DBLog: A Watermark Based Change-Data-Capture Framework", Andreas Andreakis,
Ioannis Papapanagiotou, submitted 23 Oct 2020.

**Requirement it solves (R):** "(b) pause or resume at any time so that full
state capture does not need to start from the beginning for large tables
after restarting the process. (c) capture transaction log events and the
full state side by side without stalling one or the other."

**Where progress lives (R):** "DBLog processes selects in chunks and tracks
progress in a state store (currently Zookeeper) allowing them to pause and
resume from the last completed chunk." / "We are storing the last row of a
completed chunk in Zookeeper so that we can pause and resume after the
latest completed chunk."

**Chunks (R):** "Chunks are selected by sorting a table in ascending primary
key order and including rows, where the primary key is greater than the last
primary key of the previous chunk." "we only allow selects on tables that
have a primary key."

**Watermarks (R):** "Watermarks are implemented via a table that we create at
the source database." "Only a single row is inserted in the table which
stores a Universally Unique Identifier (UUID) value. A watermark is then
generated by updating the UUID value of that row."

**Algorithm 1, Watermark-based Chunk Selection (R, verbatim from
HTML, without the figure labels):**

    Input: table
    (1) pause log event processing
        lw := uuid(), hw := uuid()
    (2) update watermark table set value = lw
    (3) chunk := select next chunk from table
    (4) update watermark table set value = hw
    (5) resume log event processing
    inwindow := false
    // other steps of event processing loop
    while true do
       e := next event from changelog
       if not inwindow then
          if e is not watermark then
             append e to outputbuffer
          else if e is watermark with value lw then
             inwindow := true
       else
          if e is not watermark then
    (6)        if chunk contains e.key then
                  remove e.key from chunk
             append e to outputbuffer
          else if e is watermark with value hw then
    (7)        for each row in chunk do
                  append row to outputbuffer

**Correctness condition (R):** "As the exact position of the select is
unknown, all selected chunk rows are removed, which collide with log events
within that window. This ensures that the chunk selection can not override
the history of log changes. In order for this to work, we must read the
table state from the time of the low watermark write, or later". "We define
this capability as 'non-stale reads'." For PostgreSQL: "non-stale reads are
possible via the read committed isolation level for single select
transactions".

**Cost (R):** "Log processing is paused only briefly as steps 2-4 are
expected to be fast: watermark updates are single write operations and the
chunk selection runs on a primary key index with a limit."

**I (fit to the system under study):** DBLog emits row events, and the
system under study folds rows into aggregates. Step (6)
"remove e.key from chunk" requires a per-key comparison only inside one
chunk window. Because of this, the aggregate server would buffer one chunk
of rows (not the table). The watermark table is a write on the source. The
system would require a write grant or a logical-message equivalent
(pg_logical_emit_message). The second option is my inference, and it is not
in the paper.

---

## 3. Materialize

**Storage: persist = blob + consensus.** Design doc at a pinned commit:
https://github.com/MaterializeInc/materialize/blob/8b4390f882fee9c7f4fe94ff99e7f67bc9a8faa8/doc/developer/design/20220330_persist.md
- **R** (line ~82) "_blob_: A durable `&str key -> (possibly large) &[u8]` value store. The
  production implementation is S3 (or other cloud storage)." "A filesystem
  implementation may be used for a single-binary `materialized` deployment."
- **R** (line ~85) "_consensus_: A durable log with `&[u8]` entries, linearizing
  writes concurrently from multiple places."
- **R** (line ~398) "`CompareAndSet(sequence_number, data) -> bool`: Atomically insert
  `data` into `Consensus` if the most recent record at insert time was inserted at
  [sequence_number]".
- **R** "blobs are atomically written, write-once, modify-never."

**How the source position connects to state.** Storage architecture doc,
https://github.com/MaterializeInc/materialize/blob/8b4390f882fee9c7f4fe94ff99e7f67bc9a8faa8/doc/developer/platform/architecture-storage.md
- **R** ""Reclock" each input, by choosing and recording in `persist` shards a
  collection of source addresses that are monotonically increasing".
- **R** Restart recipe: "1. To start, determine `t` the `min` write frontier in
  `persist` for all shards of outputs and all state." "2. From time `t` onward,
  rehydrate the "state"" "3. Restart each raw source from the addresses
  found in the persisted reclocking collection at `t`."
- **R** "Our choice of `t` should never regress, and as it advances we are
  certain that we can resume from input addresses indicated by the
  reclocking collection."
- **I** Atomicity does not come from one write. It comes from the minimum
  frontier across shards and from deterministic replay. The replay rewrites
  the same data idempotently (**R**: "The writes *should* be identical, owing to the
  determinism of the pipeline so far.").

**PostgreSQL source resume.** https://materialize.com/docs/sql/create-source/postgres/
- **R** "Restarting Materialize. The source resumes from its committed LSN and
  does not re-snapshot already-ingested data."
- **R** "Recovery after an interruption depends on the WAL that the
  replication slot is holding still being available upstream."
- **R** Snapshot: "When a source is created, Materialize parallelizes the
  initial snapshot across the cluster's workers and, on PostgreSQL 14 and
  later, splits each table's read across workers."
  (https://materialize.com/docs/ingest-data/postgres/)
- **R** When you add a table, it blocks the others:
  "During this snapshotting, the data
  ingestion for the existing subsources for the same source is temporarily
  blocked."

**What forces re-ingest (drop and re-create the source)**, same page,
"Operations that require re-creating the source":
- **R** PITR / timeline change: "Restoring the source database from a backup
  ... increments the PostgreSQL timeline and is detected as a
  discontinuity." Error: "Expected timeline ID 8 but got 9". "The same error
  covers other events that change the timeline, such as a managed failover
  between replicas."
- **R** Volume/disk snapshot restore: "Materialize cannot detect this kind of
  restore. The source keeps running without an error, but its contents
  diverge from upstream."
- **R** Physical replica promotion: "Expected pg_is_in_recovery()=true but got
  false".
- **R** Slot invalidated: "PostgreSQL invalidates a replication slot once the
  WAL it holds exceeds max_slot_wal_keep_size." "Some hosted PostgreSQL
  services set this value for you and do not allow it to be raised."
- **R** Slot dropped or rebuilt from base backup: "a new slot starts at the
  current LSN, past the point the source needs to resume from." Error: "slot
  overcompacted. Requested LSN ... but only LSNs >= ... are available".
- **R** DROP PUBLICATION, or a major version upgrade: "does not preserve the
  replication slot, so there is no in-place recovery."
- **R** Table level: some events put the table "into an error state".
  These events are TRUNCATE, drop or rename of a table, drop of an ingested
  column, and a replica identity that is not FULL.
- **R** Overlap during a rolling update:
  "the source may report replication slot ... is active
  while the upstream releases the slot from the previous connection."

---

## 4. RisingWave

**State store / checkpoints.**
- **R** https://docs.risingwave.com/get-started/architecture : "For
  checkpointing: The Meta Node sends barriers to the Streaming Nodes. These
  nodes commit their state and propagate the barriers downstream. ... Once all
  checkpoint barriers are collected and the state is uploaded to the object
  store, the checkpoint process completes". "By default, RisingWave
  generates one barrier every 1 second (barrier_interval_ms = 1000)."
  "It performs compaction on the LSM-tree-based storage". "If memory is
  insufficient, disk cache can serve as an intermediary tier between the
  in-memory block cache and the object store."
- **R** https://docs.risingwave.com/reference/fault-tolerance : "RisingWave
  adopts the Chandy-Lamport algorithm to create checkpoints." "checkpoints are
  created incrementally. States generated since the last checkpoint are
  persisted incrementally to remote storage."
- **R** https://docs.risingwave.com/reference/key-concepts : "All durable state
  is stored in the Hummock storage engine backed by object storage".

**CDC offset vs checkpoint (source code, commit 96497cd8).**
- **R** src/connector/src/source/cdc/postgres.rs:33
  `const NEEDS_OFFSET_COMMIT_ON_CHECKPOINT: bool = true;`
- **R** src/connector/src/source/cdc/mod.rs:127 "When true, the consumed offset
  is committed back to the upstream database on each checkpoint via a JNI
  call. The CDC reader passes the flag to the Java engine, which then holds
  back Debezium's acknowledgement of each record until that commit."
- **R** src/stream/src/executor/source/source_executor.rs:1329 "Commit last
  consumed offset to upstream DB, so that old data can be discarded." and
  :1358 the worker waits on `HummockReadEpoch::Committed(epoch.0)` before
  it commits. The doc comment says: "only ack after checkpoint to avoid data loss."
- **I** Pattern: the source offset is part of the checkpointed split state
  in Hummock (atomic with operator state, same epoch). RisingWave
  acknowledges the PostgreSQL slot only after that epoch is durable.

**CDC backfill (large snapshot).**
- **R** https://docs.risingwave.com/ingestion/sources/postgresql/pg-cdc :
  "snapshot.batch_size ... The default value is 1000."
  "backfill.parallelism ... When set to a value greater than 0, enables
  parallelized CDC backfill." "backfill_num_rows_per_split ... default value
  is 100000."
- **R** src/stream/src/executor/backfill/cdc/state.rs:36 state schema
  "| `split_id` | `pk...` | `backfill_finished` | `row_count` | `cdc_offset` |"
  - **I** RisingWave persists the backfill progress (last PK + CDC offset)
    for each split. After an interruption, the backfill resumes from the
    last PK.
- **R** Failover: "The promoted server still retains the WAL needed by
  RisingWave's last committed LSN." and PG 17 "set debezium.slot.failover =
  'true' so the slot is created with FAILOVER true."

---

## 5. Feldera

**Checkpoints.** https://docs.feldera.com/pipelines/fault-tolerance
- **R** "Checkpoints & fault tolerance features are only available in Feldera
  Enterprise Edition."
- **R** "Feldera implements checkpoints by writing a checkpoint - a
  consistent snapshot of the system's state, including computation and the
  input and output connectors - to storage. On resume, Feldera loads its state
  from the checkpoint, and then restarts each connector at the point where it
  left off." (I replaced the em dash in the original with "-")
- **R** At-least-once: "If the pipeline crashes, it resumes from the most
  recent checkpoint, restarting input connectors from the point just before
  the checkpoint. Output already produced beyond the checkpoint will be
  produced again".
- **R** Exactly-once: "it loads its state from the most recent checkpoint,
  then replays any data from input connectors previously processed beyond
  that checkpoint. If replay produces output that was previously sent to
  output connectors, it discards that output."
- **R** "by default Feldera automatically writes a checkpoint every 60
  seconds." "A pipeline keeps only its newest checkpoint on storage."
- **R** Kubernetes: "on SIGTERM, for example when Kubernetes evicts its pod, a
  pipeline writes a checkpoint and then exits." ... "set it longer than a
  checkpoint takes."
- **R** Connector table: "PostgreSQL CDC" = checkpoint-and-resume yes,
  at-least-once yes, exactly-once no.
- **R** DR: https://docs.feldera.com/pipelines/checkpoint-sync "Feldera can
  synchronize pipeline checkpoints to an S3-compatible object store and
  restore them at startup." and https://docs.feldera.com/pipelines/fault-tolerance-overview
  "In the case that state cannot be restored from a local or remote
  checkpoint, the pipeline will need to backfill the data from its source."

**PostgreSQL CDC connector.** https://docs.feldera.com/connectors/sources/postgresql-cdc/
- **R** "With fault tolerance enabled, the connector delivers every change at
  least once: the replication slot advances only past changes that a Feldera
  checkpoint contains."
- **R** "How often the pipeline checkpoints is therefore how often the
  replication slot advances with fault tolerance enabled."
- **R** The initial read has no chunks and cannot resume: "The initial read of a table is
  all or nothing. A checkpoint holding only part of it would be unusable,
  because PostgreSQL streams changes from the replication slot once the read
  is complete and cannot supply the missing rows later." "Reading a large
  table can hold checkpoints back for as long as the read takes". "A
  pipeline that stops or crashes before its initial read of a table
  finishes reads that table again on the next start".
- **R** Identity: "Changing any of those values creates a different
  replication identity and can cause a new snapshot." Also "the pipeline
  discards the connector's checkpointed state when a program change requires
  a backfill".

**Spill to disk.** https://docs.feldera.com/operations/memory
- **R** "Feldera pipelines store most of their state in persistent storage
  (enabled by default)." "a pipeline can have a 1 TB storage footprint, but
  only use a few GB or RAM." Cache default "512 MiB per worker". "Bloom
  filters ... approximately 19 bits of memory per key on storage". "batches
  exceeding a configured size are written to persistent storage" with
  min_spill_size default "10 MiB".

---

## 6. ReadySet

Source tree commit 75aee99f.

**Persistent base tables + offset in one RocksDB write.**
dataflow-state/src/persistent_state/mod.rs
- **R** lines 3-4: "stores rows (currently only for base tables) in
  [RocksDB], an on-disk key-value store."
- **R** lines 58-62: "we need to persist the *offset* in that replication log
  of the last record that we have successfully applied. To maintain
  atomicity, these offsets are stored inside of rocksdb as part of the
  persisted [`PersistentMeta`], and updated as part of every write."
- **R** ~line 2898: `self.set_replication_offset(&mut batch, offset.clone());` (the offset
  goes into the same WriteBatch as the rows).
- **R** line 2867: "don't write full mat entries to a WAL, we don't care about
  recovery as we'll rebuild the full mat node on restart."
  - **I** Only base tables are durable. Derived (cached) views rebuild.

**Slot acknowledgement = min persisted offset.**
replicators/src/postgres_connector/connector.rs
- **R** line 36: "Cap on how long the standby status update will wait for the
  controller's `min_persisted_replication_offset` RPC."
- **R** ~line 843 (antithesis assertion text): "min_persisted RPC failure never
  advances the acked LSN past the last confirmed frontier".

**When it re-snapshots.**
- **R** line 353: "If we don't have a consistent replication offset to start
  replicating from or if we need to perform a full resnapshot, drop and
  recreate our replication slot."
- **R** line 535: "`TEMPORARY` - we only use it for a resnapshotting slot,
  otherwise we want the slot to persist when connection to primary is down".
- **R** replicators/tests/tests.rs:934 "Restarting without a resnapshot
  resumes each catalog from its own offsets." and :1581 "RENAME will cause
  resnapshot".
- **R** snapshot.rs:1324 comment "(RI changes now trigger resnapshot)".
- **U** I did not find a public ReadySet docs page for this. The docs URL
  that I tried (docs.readyset.io/reference/...) returned 404 and redirected
  to readyset.io/docs.

---

## 7. Apache Flink CDC + Flink checkpointing

**Incremental snapshot framework.** flink-cdc commit cead2e9f,
docs/content/docs/connectors/flink-sources/mysql-cdc.md
- **R** lines 732-737, "Offset Signal Algorithm": "(1) Record current binlog
  position as `LOW` offset (2) Read and buffer the snapshot chunk records by
  executing statement `SELECT * FROM MyTable WHERE id > chunk_low AND id <= chunk_high`
  (3) Record current binlog position as `HIGH` offset (4) Read the binlog
  records that belong to the snapshot chunk from `LOW` offset to `HIGH`
  offset (5) Upsert the read binlog records into the buffered chunk records,
  and emit all records in the buffer as final output (all as INSERT records)
  of the snapshot chunk (6) Continue to read and emit binlog records belong to
  the chunk after the `HIGH` offset in *single binlog reader*."
- **R** line 739: "The algorithm is inspired by the [DBLog paper]".
- **R** line 687: "If a failure happens, the source can be restored and
  continue to read chunks from last finished chunks."
- **R** "binlog reader will start to read data until there is a complete
  checkpoint after snapshot chunks finished to make sure all snapshot data
  has been consumed by downstream."
- **I** Difference from DBLog: Flink CDC reads the log position directly
  (no watermark-table write). Then it reconciles by upsert. For PostgreSQL,
  the equivalent is pg_current_wal_lsn() before and after. I did not read
  the PostgreSQL dialect code that does this.

**PostgreSQL specifics.** https://nightlies.apache.org/flink/flink-cdc-docs-stable/docs/connectors/flink-sources/postgres-cdc/
- **R** "the incremental snapshot has many advantages, including: (1) source
  can be parallel during snapshot reading, (2) source can perform checkpoints
  in the chunk granularity during snapshot reading".
- **R** scan.lsn-commit.checkpoints-num-delay: "once the LSN offset is
  committed, earlier offsets become invalid. To ensure access to earlier LSN
  offsets for job recovery, we delay the LSN commit by
  scan.lsn-commit.checkpoints-num-delay (default value is 3) checkpoints."
- **R** postgres-cdc.md:535 startup mode "`committed-offset`: Skip snapshot phase
  and start reading events from a `confirmed_flush_lsn` offset of replication
  slot."
- **R** scan.incremental.snapshot.backfill.skip: "Skipping backfill might lead
  to data inconsistency ... (only at-least-once semantic is promised)."

**Flink checkpoint papers.**
- **R** Carbone et al., "Lightweight Asynchronous Snapshots for Distributed
  Dataflows", https://arxiv.org/abs/1506.08603 : "we propose Asynchronous
  Barrier Snapshotting (ABS), a lightweight algorithm suited for modern
  dataflow execution engines that minimises space requirements. ABS persists
  only operator states on acyclic execution topologies while keeping a
  minimal record log on cyclic dataflows."
- **R** same, Section 5: "every task t (1) retrieves from persistent storage
  its associated state for the snapshot s_t and sets it as its initial state,
  (2) recovers its backup log and processes all contained records, (3) starts
  ingesting records from its input channels."
- **R** Carbone, Ewen, Fora, Haridi, Richter, Tzoumas, "State Management in
  Apache Flink", PVLDB 10(12) 2017,
  https://www.vldb.org/pvldb/vol10/p1718-carbone.pdf : "It is additionally
  required for all data sources to rollback input from the epoch where the
  snapshot occurred. Flink's data sources provide this functionality
  out-of-the-box by maintaining offsets to the latest record processed prior
  to an epoch from external logging systems." "This approach assumes that
  external logging systems ... index and sequence data across partitions in a
  durable manner".
- **R** same, Section 4.2: "The out-of-core state backend based on RocksDB
  exploits the LSM (log-structured merge) tree ... Upon taking a snapshot,
  the synchronous triggerSnapshot() call simply marks the current version,
  which prevents all state as of that version to be overwritten during
  compactions." "the LSM-based data structure also lends itself to
  incremental snapshots, which write only parts to the snapshot store that
  changed since the previous snapshots."
- **R** https://nightlies.apache.org/flink/flink-docs-stable/docs/ops/state/large_state_tuning/ :
  "incremental checkpoints only record the changes compared to the previous
  completed checkpoint, instead of producing a full, self-contained backup of
  the state backend."

---

## 8. ElectricSQL and PeerDB

**Electric (commit 3f9809fb).** Shape logs on local disk + permanent slot.
- **R** website/docs/sync/guides/deployment.md:154 "The file system location
  configured via `ELECTRIC_STORAGE_DIR` and the data Electric stores there must
  survive sync service's restarts. For example, when using Kubernetes, you'll
  want to create a persistent volume".
- **R** deployment.md:157 "The persistent state that Electric maintains in
  Postgres (via the logical replication publication and replication slot)
  **must** stay in sync with the shape data cached on disk by Electric."
- **R** website/docs/sync/api/config.md:191 (CLEANUP_REPLICATION_SLOTS_ON_SHUTDOWN,
  temporary slot): "If Electric crashes or loses its database connection ...
  the temporary slot is lost. The next instance starts with a fresh slot and
  clients connected to old shapes will receive `409` (must-refetch)
  responses, requiring a full resync."
- **R** upgrading.md:307 (ephemeral storage, for example ECS): "each instance must
  have its own replication slot and maintains its own shape data
  independently." Shared storage uses an advisory lock:
  "`SELECT pg_advisory_lock(hashtext('electric_slot_{stream_id}'))`" and the
  example Deployment uses "maxSurge: 1" / "maxUnavailable: 0".
- **R** lib/electric/replication/shape_log_collector/flush_tracker.ex:31 "We
  need to tell Postgres accurately (enough) when we've actually flushed the
  data it sent us." and "our flush acknowledgement should take a complicated
  minimum across all shapes".
- **R** lib/electric/shapes/consumer.ex:632 "Skip transactions already applied
  and persisted (e.g. replayed from the persistent replication slot on
  restart) - ones at or below `latest_offset`." and "the replication slot
  replays whole transactions from a commit boundary (`confirmed_flush_lsn`)."
- **R** postgres/replication_client/connection_setup.ex:166 on a new
  publication: "we have to drop it and create a new one, while also
  invalidating existing shapes."
- **R** db_connection_error.ex: "slot has been invalidated because it exceeded
  the maximum reserved size."

**PeerDB.** https://docs.peerdb.io/mirror/cdc-pg-pg
- **R** "we will first do a full initial load of all the selected tables ...
  Then the continuous sync process will start using WAL".
- **R** "Snapshot Number of Rows Per Partition ... Default is 500000." "Snapshot
  Maximum Parallel Workers ... Default is 1." "Snapshot Number of Tables In
  Parallel ... Default is 4."
- Not found: a PeerDB docs statement about where PeerDB stores the LSN, or
  what forces a resync. **U** (memory, not verified): PeerDB stores flow state in
  its catalog database and runs on Temporal.

---

## 9. arXiv 2608.00501: claim check

- **R** https://arxiv.org/abs/2608.00501 exists. Title: "Machine-Checked
  Dual-Write Recovery from a Commit Log". Author: Andreas Andreakis (single
  author). Submitted 1 Aug 2026, v5 11 Sep 2026. cs.DB.
- **R** Abstract: "The main result is an impossibility theorem for source-only
  recovery. We construct two reachable post-crash states with the same durable
  source-side state and different sink acceptance records. Any recovery policy
  based only on the source side must duplicate an effect in one state or leave
  it undelivered in the other." "An authoritative, complete, and current sink
  acceptance record lets recovery compute the missing operations when source
  coordinates distinguish them."
- **R** Conclusion (HTML): "A source checkpoint tracks progress, but cannot
  replace the sink's acceptance record."
- **R** It cites a companion paper, arXiv 2605.31475, "A Theoretical Study of
  DBLog: Certified Virtual Cuts for a Snapshot-Equivalent Replay of Live
  Databases", Andreas Andreakis (fetched abstract page: submitted 29 May 2026).
- **Verdict:** The note "Andreakis 2026: resume needs a sink-side acceptance
  record" is **substantially correct**, with two precisions. (a) The result
  is an impossibility for *source-only* recovery of a dual write between two
  independent systems. (b) The sufficient condition is an "authoritative,
  complete, and current" sink acceptance record (plus fencing). It holds
  only while the system keeps dedup state and source history ("bounded
  deduplication state and truncated source history limit the lifetime of the
  guarantee").
- **I** Map to the system under study: the "sink" is the aggregate
  server's own durable store. Assume that the store commits aggregate cells
  and the applied LSN in one atomic write. ReadySet, Materialize, RisingWave
  and Feldera all do this in some form. Then the store's own LSN *is* the
  acceptance record, and PostgreSQL's confirmed_flush_lsn is only a retention
  hint. The impossibility applies only if the design trusts
  confirmed_flush_lsn (the source side) as the resume point. Debezium trust_slot is exactly that
  design.

---

## 10. Cross-system synthesis (all I if not marked otherwise)

| System | Durable state | Source position stored | Atomic with state? | Slot ack rule |
|---|---|---|---|---|
| Debezium | Kafka topics | Kafka Connect offsets | No (R: at-least-once) | after each event (R) |
| DBLog | none (output stream) | Zookeeper (R) | No | n/a |
| Materialize | persist (S3 + consensus) (R) | reclocking shard (R) | Yes, with min frontier + determinism (R) | committed LSN (R) |
| RisingWave | Hummock on object store (R) | split state in checkpoint | Yes, same epoch | after epoch committed (R) |
| Feldera | checkpoint on local/S3 (R) | in checkpoint (R) | Yes | slot passes only checkpointed changes (R) |
| ReadySet | RocksDB base tables (R) | PersistentMeta in same WriteBatch (R) | Yes (R) | min persisted offset (R) |
| Flink CDC | RocksDB state, checkpoint | split/offset state | Yes (checkpoint) | delayed 3 checkpoints (R) |
| Electric | shape logs on disk (R) | per-shape latest_offset | per shape | min across shapes (R) |

Common rules across the systems that resume:

1. Use a **permanent** slot. A temporary slot causes a full resync on each
   reconnect (PG docs R, Electric R). ReadySet uses a temporary slot only for
   a re-snapshot (R).
2. Store the applied LSN **in the same durable write** as the state, and
   acknowledge to PostgreSQL only up to the minimum durable LSN.
3. On start, compare the stored LSN with the slot. A full resync is
   necessary if the stored LSN < confirmed_flush_lsn. It is also necessary
   if the slot is missing or invalidated, or if the timeline changed
   (Materialize R list, Debezium when_needed R). A reader cannot detect a disk-snapshot restore of
   PostgreSQL (Materialize R).
4. Large initial load: chunk by primary key, persist "last PK done", and
   reconcile each chunk against the log window (DBLog / Debezium / Flink CDC,
   R). Feldera shows the cost when a system does not do this: an
   all-or-nothing initial read that blocks checkpoints (R).
5. Spill: an LSM (RocksDB, Hummock, Feldera storage) with an in-memory cache
   is the common shape for "state larger than RAM" (Flink VLDB R, Feldera R,
   RisingWave R).

Deployment notes for the system under study:
- A rolling update with maxSurge 1 puts two pods on one slot name. Only one
  connection at a time can use a slot (Materialize R: "replication slot ... is
  active"). Electric solves this with an advisory lock and shared storage, or
  with per-instance slots (R).
- A read-only root fs is not an obstacle: Electric requires a mounted
  persistent volume (R). On ephemeral storage (Fargate), the docs give two
  options. One is a per-instance slot with full resync (Electric R). The
  other is checkpoint sync to an object store (Feldera R, RisingWave R,
  Materialize R).
- Managed PostgreSQL may fix max_slot_wal_keep_size (Materialize R: "Some
  hosted PostgreSQL services set this value for you and do not allow it to
  be raised."). Then PostgreSQL can invalidate a slot that a reader holds
  during long downtime. After that, a full reload is unavoidable.

## Gaps

- PeerDB resume/resync behaviour: I found no primary source.
- ReadySet: source code only. I found no docs page.
- Flink CDC PostgreSQL dialect: I quoted the chunk algorithm from the MySQL
  page. The PostgreSQL page says that it uses the same incremental framework.
  I did not read the PostgreSQL-specific Java code.
- The Debezium page version has no pin (the page is "stable" on the fetch date).
- RisingWave: I inferred the atomicity of offset with operator state from
  code (wait for Committed epoch, then commit offset), not from a docs
  statement.
