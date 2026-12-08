# Replicas: how IVM and streaming engines ingest once and serve many

Research for the question "how to run more than one Straum replica".
Date: 2026-12-08. Scope: Materialize, RisingWave, Feldera,
Noria/ReadySet, Epsio, ClickHouse (and Tinybird on it), Apache Pinot,
Apache Druid.

Marks: R = read in a primary source (URL and a short quote). U = not
verified, or a secondary source. I = my inference. The R quotes come
from the pages as fetched on 2026-12-08 through a fetch tool that
extracts text. Check a quote on the page before you copy it into an
ADR.

## Findings for Straum

1. All engines that read from PostgreSQL use one slot for each source and fan out inside the engine. None gives each serving replica its own slot (Materialize, RisingWave, ReadySet, Epsio: R).
2. Engines that let each replica consume the source on its own (Pinot, Druid) read Kafka, a log built for many readers. PostgreSQL walsenders are not such a log (I).
3. The common split: one ingest process writes a durable, ordered log plus snapshots. Serving replicas hydrate from that store and never read the upstream (Materialize persist, RisingWave Hummock, Druid deep storage: R).
4. A new replica gets state from a snapshot plus the log after it. Peer copy (ClickHouse, Pinot peer download) and recompute from source are fallbacks (R).
5. Checkpoint and resume needs a replayable input. Feldera requires "fault-tolerant connectors"; Pinot recovery "is limited by Kafka retention" (R). Without a slot, PostgreSQL WAL is replayable only within wal_keep_size, and only physically (ADR-0027).
6. So, on Azure with a logical stream, idea (a) alone cannot work. A peer save file at LSN S needs the commits after S, and only a leader commit log can give them (I).
7. Recommended shape: idea (b). One leader holds the slot, keeps a bounded in-memory commit ring keyed by LSN, and serves snapshot plus tail. Followers that fall off the ring do a full resync from the leader, never from PostgreSQL (Redis PSYNC, Materialize persist rollups: I).
8. Deploys without an answer gap: hydrate the new pod read-only until it is caught up, then switch traffic. Materialize zero-downtime upgrades do this (U). Straum readiness plus a surge rollout already has this shape (I).
9. Consistency: tag each answer with the LSN it reflects, and let a client or the load balancer refuse a replica past a lag bound. This matches ClickHouse max_replica_delay_for_distributed_queries (R) and Materialize timestamps (R).
10. Leader loss on a logical stream needs a full load on the new leader, because a new slot cannot decode older WAL. Followers keep serving stale answers with a lag tag during that load (I).

## 1. Materialize

### Mechanism

- One PostgreSQL source uses one slot. R,
  https://materialize.com/docs/sql/create-source/postgres/ :
  "using a single replication slot"; slot names are "prefixed with
  `materialize_`".
- Ingest and compute exchange data only through persist, a library
  over blob storage (S3) and a consensus store. R,
  https://materialize.com/blog/materialize-architecture/ : persist is
  "the only way for `clusterd` processes to consume their inputs";
  "storage clusters (which write data from the outside world into
  Persist)".
- Persist design. R,
  https://github.com/MaterializeInc/materialize/blob/main/doc/developer/design/20220330_persist.md
  : consensus is a "linearizable, durable, totally ordered array of
  binary records"; rollups exist so that "This prevents us from needing
  an unbounded amount of work at startup". Latency targets: "p50
  latency of under 100 ms" and "p95 latency of under 1s". The design
  targets "`O(tens)` of concurrent readers/writers". The document says
  it is a snapshot and not kept current.
- Can read from a physical standby. R, same CREATE SOURCE page:
  "Materialize can replicate from a PostgreSQL physical standby (read
  replica) instead of the primary"; "This requires PostgreSQL 16+ on
  both the primary and the standby"; "promoting that standby to a
  primary fails the source".

### How a new replica bootstraps

- R, https://materialize.com/docs/concepts/clusters/ : "Each replica
  reconstructs its in-memory state by reading from Materialize's
  storage layer"; "hydration does not read from the upstream system";
  "Existing replicas are unaffected and keep serving."
- Hydration time is not given. R,
  https://materialize.com/docs/concepts/hydration/ : "How much memory
  and time hydration needs depends on the data, not just on the
  query."

### How far behind, and what then

- Source side: the slot holds WAL while the source is down. R,
  https://materialize.com/docs/ingest-data/postgres/ : "While a source
  is disconnected, the upstream WAL accumulates behind its replication
  slot and cannot be reclaimed." They rely on
  `max_slot_wal_keep_size`; after invalidation the source must be
  re-created and "snapshots from the current state of the upstream
  database".
- Compute side: lag is a metric, not a limit. R, clusters page: lag
  "holds near-constant at a few seconds"; a lag that "climbs steadily,
  at about one minute per minute, means the cluster has stopped making
  progress."

### Failure and failover

- Replicas are active copies, not shards. R, clusters page: "each
  replica processes the full workload"; "Increasing the replication
  factor does **not** increase the cluster's work capacity." "As long
  as one replica of the cluster remains available, the cluster can
  continue to maintain dataflows and serve queries."
- First answer wins. R, https://materialize.com/blog/next-generation/
  : "Materialize can respond to a query or produce a streamed output as
  soon as the first replica responds." Safe because compute is
  deterministic (architecture blog: "Because all queries executed by
  Compute are deterministic, this has no bearing on results").
- Upstream HA: managed services change the timeline in a failover;
  Materialize Cloud then re-creates the source (R, ingest page).
- Zero-downtime upgrades: the new version hydrates every dataflow while
  it is read-only, then takes over. U (secondary summary of
  MaterializeInc/materialize PRs 40044, 40903, 40904).

### Consistency to clients

- R, next-generation blog: "it gives you the exactly correct answer at
  some specific timestamp"; "strict serializable behavior by default".
- R, ingest page: "Materialize will **never show partial results**
  based on partially replicated transactions."

### Cost

- R, https://materialize.com/docs/manage/disaster-recovery/ : "each
  replica incurs cost, calculated as `cluster size * replication
  factor`". Each replica does all the work again; replication buys
  availability, not capacity. Read capacity grows only with a bigger
  replica or more indexes on other clusters.
- Can a source cluster have more than one replica, and does each then
  read the slot? Not answered by the pages I read (open question).

### Lesson for Straum (I)

The persist split is exactly "ingest once, serve many": one slot, a
durable ordered log with rollups, and stateless-ish replicas that
hydrate from that store. Straum's analogue: the leader's save file is
the rollup, and a commit ring is the log. Blob storage is optional; the
leader can serve both over HTTP.

## 2. RisingWave

### Mechanism

- Compute nodes have roles. R,
  https://docs.risingwave.com/operate/dedicated-compute-node :
  "`serving`: Indicates that the Compute Node is read-only and
  executes batch queries only." "`streaming`: Indicates that the
  Compute Node is only available for streaming." `hybrid` is the
  default. Set with `--role` or `RW_COMPUTE_NODE_ROLE` (U, docs search
  summary).
- State lives in object storage. R,
  https://docs.risingwave.com/get-started/architecture : "All
  persistent data is stored in object storage (S3, GCS, Azure Blob)".
  A serving node needs no shared buffer and should get bigger block and
  meta caches (R, dedicated-compute-node page). So serving nodes read
  committed state from Hummock through a cache (I).
- PostgreSQL CDC: one source, one slot, many tables. R,
  https://docs.risingwave.com/ingestion/sources/postgresql/pg-cdc :
  "RisingWave manages the publication and replication slot
  automatically"; "Each source needs a unique slot." Tables are created
  FROM the shared source (R). R,
  https://docs.risingwave.com/sql/commands/sql-create-source : "Each
  downstream streaming job reads changes from the shared source
  independently, starting when that job is created."
- Checkpoints: barriers every second by default (`barrier_interval_ms
  = 1000`, R, architecture page). "the Meta Node recreates actors on
  the Streaming Node, starting from the last checkpoint snapshot" (R).

### Bootstrap, lag, failover, consistency

- A new serving node needs no hydration of its own; it reads the
  shared store (I). A new table from a shared source backfills with a
  snapshot (`snapshot` defaults to `true`, R) while the shared slot
  continues.
- Upstream failover: continues only if the logical slot was synced to
  the candidate. R, pg-cdc page: "PostgreSQL 11 through 16 do not have
  built-in logical slot failover"; on PostgreSQL 17 set
  `debezium.slot.failover = 'true'`. Error to watch: "Last recorded
  offset is no longer available".
- Transaction grouping is "best effort"; "transactions with more than
  4,096 rows or rate-limited sources can still be split across chunks"
  (R, pg-cdc page). Straum must not copy this: it applies whole commits
  (I).

### Lesson for Straum (I)

Serving replicas that read a shared store scale reads without new
upstream load. The price is a shared store (object storage plus a
compactor). For Straum the cells are small enough to copy whole; a
shared store is not needed.

## 3. Feldera

### Mechanism and bootstrap

- R, https://docs.feldera.com/pipelines/fault-tolerance : "For a
  pipeline to support checkpoints, it must use fault-tolerant
  connectors and have storage configured." "A pipeline keeps only its
  newest checkpoint on storage." `checkpoint_interval` defaults to 60
  s. "Checkpointing allows a pipeline to resume on a different host".
- Standby by checkpoint sync. R,
  https://docs.feldera.com/pipelines/checkpoint-sync : "A secondary
  pipeline continuously pulls checkpoints and activates on demand." "A
  standby pipeline does not process data." `standby_pull_interval`
  default `10s`. Activate with `POST .../activate`. Single writer: "Do
  not configure two different pipelines with the same `bucket`
  location." `take_bucket_ownership` defaults to `false`.
- A new pipeline can seed from another bucket: `read_bucket` is used
  only when the checkpoint is absent from `bucket`, and "The pipeline
  **never writes** to `read_bucket`" (R). This is idea (a) in Feldera
  form.

### Limits and consistency

- R, fault-tolerance page: `exactly_once` gives "Restart does not
  drop or duplicate input or output". "A multihost pipeline (`hosts`
  greater than 1) supports only `"at_least_once"`."
- The standby is only as fresh as its last pulled checkpoint. It then
  replays input from the checkpoint offsets, so the input must still
  hold them (I, from the connector requirement).

### Lesson for Straum (I)

Feldera's standby is idea (a) plus a replayable source. Straum has a
replayable source only for a physical stream within wal_keep_size.
The pattern fits Straum on a self-managed server, not on Azure with
logical decoding.

## 4. Noria and ReadySet

### Noria (OSDI 2018)

Source: Gjengset et al., "Noria: dynamic, partially-stateful
data-flow for high-performance web applications",
https://www.usenix.org/system/files/osdi18-gjengset.pdf (R, section
6).

- Base tables are durable: "Noria persists base tables in RocksDB".
  "Persistence reduces Noria's write throughput by about 5%".
- Recovery recomputes: "Noria handles failures by rebuilding the
  data-flow." "It then streams the persistent base table data from
  RocksDB to rebuild fully-stateful operators and views. Partial
  operators are instead populated through on-demand upqueries."
- The authors call this a limit: "it re-computes data-flow state on
  failure; recovering from snapshots or data-flow replicas would be
  more efficient".
- Reads: "Noria uses double-buffered hash tables for external views";
  "it can improve read throughput by 10x over a single-buffered hash
  table". Readers are separate from the writer thread.
- The MySQL adapter is "a dedicated stateless adapter" (R).

### ReadySet

- One upstream stream, cached results kept current. R,
  https://github.com/readysettech/readyset : it "keeps cached query
  results in sync with your database automatically by utilizing your
  database's replication stream".
- Deployment modes. R, https://readyset.io/docs/reference/config-options
  : `standalone` "Run an entire deployment of Readyset in this process
  (Adapter and Server)"; `adapter` "Run this process as an Adapter with
  no locally cached data (requires a Server to be run separately)".
  `embedded-readers` keeps reader state in the adapter and needs
  `--no-readers` on the server (U, search summary of the same page).
- Slots: "For Postgres, this ends up being a suffix of the replication
  slot", with "prefixes of `readyset_` and `readyset_resnapshot_`" (R,
  config-options). So one server uses one slot, plus a second slot for
  a re-snapshot (I).
- Storage: `--storage-dir` "The path to the directory where Readyset
  stores replicated table data" (R). Replicated tables live in RocksDB
  on the server, so a restart does not need a new snapshot when the
  slot still holds the WAL (U).
- Snapshot: `--max-parallel-snapshot-tables`, default "Number of
  available cores - 1" (R).
- Read scaling: many adapters in front of one server (U, deepwiki
  summary). With `embedded-readers`, each adapter holds reader copies
  that the server keeps current (U). This is "one writer, many reader
  replicas fed by the writer", idea (b).
- Known contention: "one thread applies replicated writes and serves
  fills" (U, GitHub issue 1746 title).

### Lesson for Straum (I)

Noria and ReadySet keep a durable copy of the base tables so that
recovery never reads upstream. Straum keeps only cells, so its
recovery source is PostgreSQL or a peer. The ReadySet split (one
server with the slot, many adapters that hold reader copies) is the
nearest product to idea (b).

## 5. Epsio

- R, https://docs.epsio.io/under-the-hood/cdc-forwarder : "Epsio on
  startup creates a logical replication slot to read from". "The
  forwarder writes to an internal buffer that is consumed by the
  Execution Engine." "The CDC forwarder also supports graceful
  shutdown, retaining its last state for a seamless restart."
- Serving: results are written back to the source database. R,
  https://docs.epsio.io/ : "To retrieve the results, query the newly
  created Epsio view." So read scaling is the database's read scaling,
  and Epsio needs no serving replicas (I).
- HA deployment and `promote_instance` exist in the docs navigation,
  but I could not fetch them (404). Open question.

### Lesson for Straum (I)

The forwarder pattern (one slot, a local buffer that frees the slot
fast, then compute) splits "keep the slot current" from "apply". A
Straum leader can do the same: confirm the flush LSN only for what it
applied, and buffer the rest for followers.

## 6. ClickHouse and Tinybird

### Mechanism

- MaterializedPostgreSQL: "Creates ClickHouse table with an initial
  data dump of PostgreSQL table and starts the replication process"
  (R, https://clickhouse.com/docs/engines/table-engines/integrations/materialized-postgresql).
  The database engine gives "fewer connections and fewer replication
  slots". "Not supported in ClickHouse Cloud." `_version` "equals
  `LSN` position in `WAL`". Experimental.
- ReplicatedMergeTree: a new replica copies data from peers. R,
  https://clickhouse.com/docs/engines/table-engines/mergetree-family/replication
  : "the data will be copied from the other replicas to the new one
  after running the query." "In other words, the new replica syncs
  itself with the others." Inserts are idempotent; lag: "recently
  inserted data appears on the other replicas with some latency".
- Bounded staleness on reads: `max_replica_delay_for_distributed_queries`
  and `fallback_to_stale_replicas_for_distributed_queries` (R, same
  page).
- SharedMergeTree (ClickHouse Cloud): R,
  https://clickhouse.com/docs/cloud/reference/shared-merge-tree :
  "allows for hundreds of replicas for each table"; "Unlike
  ReplicatedMergeTree, SharedMergeTree doesn't require replicas to
  communicate with each other"; "all communication happens through
  shared storage and clickhouse-keeper". Stale reads: use
  `select_sequential_consistency` or `SYSTEM SYNC REPLICA
  LIGHTWEIGHT`.
- Incremental materialized views are insert triggers (R,
  https://clickhouse.com/docs/materialized-view/incremental-materialized-view
  : "shifting computation ... from query time to insert time"). The
  view runs on the replica that takes the insert, and its result parts
  replicate like other parts (U). So results are computed once and
  copied, not computed on each replica (I).
- Tinybird runs on ClickHouse; its materialized views follow the same
  model (U).

### Lesson for Straum (I)

"Compute once, replicate results" and "new replica pulls from a peer"
are both normal in ClickHouse. Straum's cells are its results, so a
follower can take cells from the leader instead of applying commits.
But applying commits is cheap and deterministic, and a commit stream is
smaller than repeated cell copies. Use cell copy only for bootstrap.

## 7. Apache Pinot (real-time tables)

### Mechanism

- Each replica consumes the stream on its own and syncs only at
  segment end. U, StarTree blog by Pinot authors,
  https://startree.ai/resources/inside-the-flight-path-of-real-time-ingestion-in-apache-pinot-part-2/
  : "Realtime tables typically run with multiple replicas consuming
  the same Kafka partition"; replicas "ingest independently and only
  synchronize at segment boundaries."
- Segment completion protocol, controller statuses. R,
  https://github.com/apache/pinot/blob/master/pinot-common/src/main/java/org/apache/pinot/common/protocols/SegmentCompletionProtocol.java
  : HOLD; CATCH_UP "Server should consume stream events to catch up to
  the offset contained in this response"; DISCARD "Server should
  discard the rows in memory"; KEEP "Server should build a segment out
  of the rows in memory"; COMMIT; NOT_LEADER.
- R, https://docs.pinot.apache.org/operators/operating-pinot/tuning/realtime
  : "a winner server is chosen as a committer amongst all replicas by
  the controller." "If they are unable to catchup, they are asked to
  download the segment from the controller." Consuming segments are
  "never flushed to stable storage by Pinot."

### Bootstrap and lag

- A new or restarted server downloads completed segments. R,
  https://docs.pinot.apache.org/architecture-and-concepts/components/table/segment/deep-store
  : "New server nodes in a cluster will pull down a copy of segment
  files from the deep store." The consuming segment is rebuilt from
  Kafka.
- Peer download when the deep store is down. R,
  https://docs.pinot.apache.org/operators/operating-pinot/decoupling-controller-from-the-data-path
  : "the corresponding segments can still be downloaded directly from
  the Pinot servers"; `"peerSegmentDownloadScheme": "http"`; "only
  works for real-time tables using the Low Level Consumer (LLC) mode."
- Bound: "recovery is limited by Kafka retention" (R,
  https://docs.pinot.apache.org/manage-data/data-import/pinot-stream-ingestion).
  Lag metrics: `recordsLagMap`, `recordsAvailabilityLagMap` (R).
- `realtime.segment.flush.threshold.time` "must be smaller than the
  stream retention for the topic" (R, tuning page).

### Consistency

Replicas of a consuming segment can answer at different offsets until
commit. The broker picks one replica for each segment (I). No
read-your-writes guarantee is documented (open question).

### Lesson for Straum (I)

Independent consumption works because Kafka fan-out is cheap and
retention is long. Each extra PostgreSQL consumer costs a walsender, a
slot and, for logical, a decoder process on the primary. Straum should
not copy this pattern past two replicas. Pinot's DISCARD-and-download
step is a good model for "follower in doubt: drop state, copy from the
leader".

## 8. Apache Druid

### Mechanism

- Ingest and query are separate. R,
  https://druid.apache.org/docs/latest/design/storage : "Druid has an
  architectural separation between ingestion and querying." Real-time
  tasks serve fresh data: "Data is queryable as soon as it is added to
  an uncommitted segment."
- Handoff: the task pushes a segment to deep storage, then "it waits
  for a Historical service to load the segment"; "The Historical loads
  the segment and begins serving it"; then the task "will exit" (R,
  storage page). The Coordinator polls metadata "by default, every 1
  minute" (R).
- Task replicas consume the same partitions. R,
  https://druid.apache.org/docs/latest/ingestion/supervisor :
  `replicas` default `1`; "Druid always assigns task replicas to
  different workers to provide resiliency against process failure."
  "workerCapacity = 2 * replicas * taskCount".

### Bootstrap, lag, failure

- R, https://druid.apache.org/docs/latest/design/architecture : "Druid
  bootstraps from deep storage even if every single data server is lost
  and re-provisioned." Historicals "don't accept writes."
- Historicals load from deep storage and keep a local cache:
  "Historical services search the local segment cache upon startup and
  advertise the segments found there" (R,
  https://druid.apache.org/docs/latest/design/historical).
- Bound: no data loss "assuming the tasks run before the stream purges
  those offsets" (R, supervisor page). `resetOffsetAutomatically`
  defaults to `false`, so ingestion halts instead of skipping data (R).
- Lost replicas: "Druid will reload these unavailable segments on
  other Historicals as quickly as possible" (R, storage page).
- Exactly-once from Kafka: "Kafka indexing tasks read events using
  Kafka partition and offset mechanism to guarantee exactly-once
  ingestion" (R, https://druid.apache.org/docs/latest/ingestion/kafka-ingestion).

### Lesson for Straum (I)

Druid's `resetOffsetAutomatically = false` is the same rule as
Straum's "doubt gives a full load or a stop, never a skip". The deep
storage handoff is the general form of "snapshot in a shared place,
servers load it". Straum's snapshot is small, so the leader itself can
be the deep storage.

## Patterns

Each pattern names where it appears and how it maps to the Straum
ideas (a) to (d).

P1. One slot per source, fan out inside. Materialize, RisingWave,
ReadySet, Epsio, ClickHouse MaterializedPostgreSQL (R). Straum: the
leader of idea (b). The PostgreSQL cost stays one walsender and one
full load, whatever the replica count.

P2. Durable ordered log plus rollups (snapshot + tail). Materialize
persist (R), Feldera checkpoints (R), Redis PSYNC (U, out of scope).
Bootstrap = newest snapshot at LSN S, then the log from S. The log is
bounded because a snapshot can replace it. Straum: save file = rollup,
commit ring = log.

P3. Full resync when the log no longer covers you. Redis PSYNC
fallback (U), Pinot DISCARD then download (R). The resync source is a
peer or a store, not the upstream. Straum: a follower behind the
ring's oldest LSN fetches a new snapshot from the leader.

P4. Independent consumption, converge at boundaries. Pinot segment
completion (R), Druid task replicas (R). Needs a source with cheap
fan-out and long retention. Straum: today's model, one stream per pod.
Fine for two pods; it does not meet "less load on PostgreSQL".

P5. Active replication of deterministic compute. Materialize replicas
(R). Two replicas that apply the same commits give the same cells.
Straum: compare a cell hash at a given LSN between leader and
follower, to find a divergence early (I).

P6. Shared-storage stateless servers. ClickHouse SharedMergeTree,
RisingWave serving nodes, Druid Historicals (R). Needs object storage
and a compactor. Straum: not needed now; the state is small and fits
in one HTTP transfer (I).

P7. Peer copy for a new replica. ClickHouse ReplicatedMergeTree (R),
Pinot peer download (R). Straum: idea (a) with the leader or any
caught-up follower as the peer.

P8. Warm standby by checkpoint pull. Feldera `standby_pull_interval`
(R). Works only with a replayable source. Straum: only with a physical
stream inside wal_keep_size.

P9. Read-only hydration, then promote. Materialize zero-downtime
upgrades (U). Straum: a new pod bootstraps from the leader (P2 or P7),
reports not ready until its LSN reaches the leader's, then takes
traffic. No answer gap and no new PostgreSQL load in a deploy.

P10. Bounded staleness at the router. ClickHouse
`max_replica_delay_for_distributed_queries` (R), Materialize lag
metrics (R). Straum: each answer carries the LSN that it reflects; a
replica past a lag bound reports not ready.

P11. Recompute from source as the last step. Noria (R), Materialize
re-created source (R), Druid halt (R). Straum: full load. Keep it the
only path when any check fails.

P12. Single writer, fenced. Feldera bucket ownership (R), Pinot
controller leader and NOT_LEADER (R), Noria controller in ZooKeeper
(R). Straum: one leader holds the slot, chosen by a Kubernetes Lease
(I). A follower must refuse a stream from a pod that is not the
current lease holder.

## Sketch for Straum (all I)

This sketch only combines the patterns above. It is not a decision.

1. Leader: the pod that holds the Lease. It owns the one slot
   (logical or physical) and applies commits as today. It keeps a ring
   of decoded commits by LSN, bounded by bytes and by count. It serves
   two endpoints: a snapshot (the save file bytes at LSN S) and a tail
   (commits after an LSN, as a stream).
2. Follower: asks for the tail from its own LSN. If the leader answers
   "LSN older than ring", the follower gets a snapshot and then the
   tail (P2, P3). It never opens a replication connection. It needs
   no plain SQL connection either, if the leader also sends schema
   changes and the spec hash in the stream (open question).
3. Leader loss: followers keep serving and report rising lag (P10). A
   new leader takes the Lease and does what a single pod does now:
   physical resume from its own state if the checks pass, else a full
   load. On logical, this is always a full load.
4. Deploy: surge one pod, bootstrap it from the leader (P9), roll the
   leader last. The leader change in a rollout still costs one full
   load on a logical stream (open question 1).
5. Bounds: ring bytes, snapshot transfer concurrency, follower count.
   A slow follower falls off the ring; the leader never blocks on it.

## Open questions

1. Can a leader handover on a logical stream avoid a full load? Only
   with a slot that outlives the old leader (a permanent slot). Azure
   fixes `max_slot_wal_keep_size=-1`, so WAL growth is unbounded
   unless Straum drops the slot itself. See the postgres report.
2. Materialize: can a cluster that hosts a PostgreSQL source have more
   than one replica, and does each replica then read the slot? The
   pages I read do not say.
3. ReadySet: the exact protocol between the server and
   `embedded-readers` adapters, and what an adapter does when it falls
   behind. Read the readyset-server source at a named tag.
4. Epsio HA and `promote_instance`: the docs pages gave 404.
5. Pinot: which replica does a broker query for a consuming segment,
   and can two queries see offsets that go back in time?
6. Druid: do both task replicas publish, or does the supervisor pick
   one? The pages I read do not say.
7. Straum: is the follower tail a stream of decoded commits (small,
   needs the apply code) or of cell deltas (larger, no apply)? P5
   favours commits plus a hash check.
