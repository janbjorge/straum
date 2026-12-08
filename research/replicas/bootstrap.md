# Replicas: bootstrap from a snapshot plus a log tail

Research for the question "how do we run more than one Straum replica".
Topic of this file: how other systems start a new replica from a snapshot
and a log tail, and how they do a partial resync. Date: 2026-12-08.

Marks: **R** = read in a primary source (URL and short quote given).
**U** = not verified, or from a secondary source. **I** = my inference.
Quotes come from the pages and source files named in each section. Source
files were read at the tag in the URL.

## Findings for Straum

1. Each system tags its snapshot with one exact log position and a history id: Redis (replid, offset), Raft (lastIncludedIndex, term), LiteFS (TXID, checksum). The save file already does this with (system id, timeline, redo point, LSN) (R, I).
2. Each log tail is bounded by size, count or time, never by the slowest reader: Redis repl-backlog-size, etcd 5000 catch-up entries, ClickHouse max_replicated_logs_to_keep=1000, LiteFS retention=10m. A reader that falls off gets a full resync (R).
3. The full resync comes from a peer (Redis, Raft, ClickHouse, LiteFS) or from object storage (Flink, Feldera, RisingWave, Materialize). It does not come from the source system. Only ReadySet snapshots the source again, and it uses a permanent slot (R).
4. The closest model is Materialize: one source holds one slot and ingests once. Replicas do the same work and hydrate from storage, and the docs say hydration "does not read from the upstream system" (R).
5. PostgreSQL LSNs give one offset space to all Straum pods on one (system id, timeline). So a follower can resume at an LSN from any leader whose ring covers that LSN. Straum needs no Redis replid2 trick (I).
6. Idea (a) is a Redis full sync with the tail from PostgreSQL. The peer must make a fresh save on request, because a save is useful only while its redo point is in wal_keep_size, about 29 to 39 min (I).
7. Idea (b) is Redis PSYNC or Raft with no votes: a leader keeps a bounded ring of decoded commits. A follower that falls off takes a fresh snapshot from the leader, not a COPY from PostgreSQL. This gives 1 walsender for N pods (I).
8. Straum has no client writes, so split brain costs only one extra walsender. A loose Kubernetes Lease (LiteFS style) is sufficient, and Raft quorum is not necessary (I).
9. Gate readiness on catch-up, as Kafka Streams KIP-441 (acceptable.recovery.lag=10000) and Materialize zero-downtime resize do. Make a new pod, wait until it is hydrated, then retire the old pod. This removes the answer gap at a deploy (R, I).
10. Put the applied LSN in each answer, as Materialize frontiers and the Redis offset do. A client can then ask "at least LSN X", which is like Redis WAIT (I).

## 1. Redis and Valkey replication

**Mechanism.** The master sends a stream of commands to each replica.
Each master has a replication ID and an offset. "every given pair of:
Replication ID, offset ... Identifies an exact version of the dataset of a
master" (R,
https://redis.io/docs/latest/operate/oss_and_stack/management/replication/).
The offset grows "even if no replica is actually connected" (R, same page).

**Partial resync (PSYNC).** "When replicas connect to masters, they use
the PSYNC command to send their old master replication ID and the offsets
they processed so far" (R, same page). The master checks the range in
memory. Source, redis 7.4.0 'src/replication.c':

    if (!server.repl_backlog ||
        psync_offset < server.repl_backlog->offset ||
        psync_offset > (server.repl_backlog->offset + server.repl_backlog->histlen))
    ... "Unable to partial resync with replica %s for lack of backlog"

(R, https://raw.githubusercontent.com/redis/redis/7.4.0/src/replication.c,
lines 755-761). A replication ID that does not match also gives a full sync:
"Partial resynchronization not accepted: Replication ID mismatch" (R, same
file, line 739).

**Backlog bound.** 'repl-backlog-size' defaults to '1mb'. "The backlog is
only allocated if there is at least one replica connected."
'repl-backlog-ttl' defaults to '3600' (R,
https://raw.githubusercontent.com/redis/redis/7.4.0/redis.conf). The
backlog is a ring of fixed size. It never grows to hold a slow replica (R).
A second bound is the output buffer of each replica:
'client-output-buffer-limit replica 256mb 64mb 60' (R, same file). A
replica past that limit is disconnected. It then tries PSYNC, and if that
fails it gets a full sync (U).

**Full sync (new replica, or off the backlog).** "The master starts a
background saving process to produce an RDB file. At the same time it
starts to buffer all new write commands ... the master transfers the
database file to the replica ... The master will then send all buffered
commands" (R, replication docs). "If the master receives multiple
concurrent replica synchronization requests, it performs a single
background save in to serve all of them" (R). The snapshot position is
the offset at the fork, and the buffered tail starts at that offset (R, I).

**Diskless sync.** "the child process directly sends the RDB over the wire
to replicas, without using the disk" (R). 'repl-diskless-sync yes' is the
default in 7.4. 'repl-diskless-sync-delay 5' waits 5 s so that more
replicas can share one transfer (R, redis.conf). On the receiver,
'repl-diskless-load' defaults to 'disabled' (R).

**Valkey dual-channel replication (Valkey 8.0).** "the snapshot is
transferred on one channel" while "the replica itself accumulates the
concurrent command stream on the other". "This takes the buffering off the
primary" "in exchange for the replica needing memory for the accumulated
stream". Key: 'dual-channel-replication-enabled' (R,
https://valkey.io/topics/replication/).

**Failover.** A promoted replica keeps two IDs. It "sets its secondary ID
to its main ID, remembering what was the offset when this ID switch
happened. Later it will select a new random replication ID". Then
"replicas connecting to the newly promoted master don't have to perform a
full sync" (R). The new ID is necessary because "the old master is still
working as a master because of some network partition" can occur (R).
A replica that stops cleanly can store its replication info in the RDB
and do a partial sync after a restart (R, section "Partial sync after
restarts and failovers").

**Consistency to clients.** Asynchronous. "Redis replicas asynchronously
acknowledge the amount of data they receive". WAIT "does not turn a set of
Redis instances into a CP system" (R). 'replica-serve-stale-data yes' is
the default: a replica answers with old data while the link is down (R,
redis.conf). After a full sync the replica blocks while it loads the new
dataset (R, replication docs).

**Danger noted by Redis.** A master with no persistence that restarts
empty makes all replicas empty: "they'll effectively destroy their copy of
the data" (R). For Straum: a follower must never accept a snapshot that is
older than its own state with the same history (I).

**Cost.** One fork and one RDB for each full sync. The backlog memory is
fixed. Each replica has one output buffer on the master (R, I).

## 2. Kafka Streams: changelog topics, standby and warmup replicas

**Mechanism.** "For each state store, it maintains a replicated changelog
Kafka topic in which it tracks any state updates." "Log compaction is
enabled on the changelog topics so that old data can be purged safely" (R,
https://raw.githubusercontent.com/apache/kafka/3.9.0/docs/streams/architecture.html).

**Bootstrap.** A new instance restores "by replaying the corresponding
changelog topics prior to resuming the processing" (R, same page). So the
state comes from the log (the broker), not from a peer and not from the
input source. The local store (RocksDB under 'state.dir') plus a local
offset file lets a restart replay only the tail (U).

**Standby replicas.** 'num.standby.replicas', default '0': "The number of
standby replicas for each task." (R,
https://raw.githubusercontent.com/apache/kafka/3.9.0/streams/src/main/java/org/apache/kafka/streams/StreamsConfig.java).
A standby reads the changelog all the time. Since 2.6, "a task is only
ever assigned to an instance with a fully caught-up local copy of the
state" (R, architecture.html).

**Warmup (KIP-441).** 'acceptable.recovery.lag' default '10_000L':
"The maximum acceptable lag (number of offsets to catch up) for a client to
be considered caught-up enough". 'max.warmup.replicas' default '2'.
'probing.rebalance.interval.ms' default 10 min (R, StreamsConfig.java).
"In each rebalance, the leader assigns active tasks only to instances that
are ready to begin processing them immediately." The warmup cap exists "to
throttle how much extra broker traffic and cluster state would be used for
moving tasks" (R,
https://cwiki.apache.org/confluence/display/KAFKA/KIP-441%3A+Smooth+Scaling+Out+for+Kafka+Streams).

**Fall behind.** Compaction bounds the changelog by key count, not by time.
So a replica can always replay from offset 0, but the time to do it grows
with the state (I). If the local offset is out of range, the store is wiped
and restored in full (U).

**Lesson for Straum.** Move load only to a caught-up replica, with a lag
threshold and a cap on parallel warmups (I).

## 3. Apache Flink: checkpoints and savepoints

**Mechanism.** "A Savepoint is a consistent image of the execution state of
a streaming job" (R,
https://nightlies.apache.org/flink/flink-docs-stable/docs/ops/state/savepoints/).
The source offset is part of that state. The Kafka source split state "also
stores current consuming offset of the partition" (R,
https://nightlies.apache.org/flink/flink-docs-stable/docs/connectors/datastream/kafka/).

**Position match.** The snapshot holds the offset, so a restore starts the
source at that offset. "Kafka source does NOT rely on committed offsets for
fault tolerance." The commit to Kafka "is only for exposing the progress"
(R, Kafka connector page). This is the same as Straum's save of the LSN
together with the cells (I).

**Bootstrap.** From a checkpoint or savepoint path in durable storage:
'bin/flink run -s :checkpointMetaDataPath' (R,
https://nightlies.apache.org/flink/flink-docs-stable/docs/ops/state/checkpoints/).
Savepoints "can generally be moved by moving (or copying) the entire
savepoint directory" (R, savepoints page).

**Fall behind / log gone.** If offsets were deleted, the source "continues
from the earliest offset still in the log" when 'auto.offset.reset' is set
(R, Kafka connector page). This is silent data loss for derived state. It
is the opposite of the Straum rule "doubt gives a full load" (I).

**Guard on state shape.** By default a restore must "map all state of the
savepoint back to the program". '--allowNonRestoredState' drops that check,
and "Improper usage of this feature could result in significant issues
with the correctness" (R). Straum's spec hash is the same guard (I).

**HA.** One JobManager restarts all tasks from the last checkpoint. Flink
has no hot replicas of a job (U).

## 4. Raft InstallSnapshot (etcd)

**Mechanism.** "The leader uses a new RPC called InstallSnapshot to send
snapshots to followers that are too far behind" (R, Raft paper section 7,
https://raft.github.io/raft.pdf). "The snapshot's last included index and
term serve to position the snapshot in the log preceding entry 6" (R,
Figure 12 caption). The follower "discards its entire log; it is all
superseded by the snapshot" when the snapshot holds new information (R).

**When the leader sends a snapshot.** etcd raft v3.6.0 'raft.go': "The log
probably got truncated at >= pr.Next, so we can't catch up the follower log
anymore. Send a snapshot instead." (R,
https://raw.githubusercontent.com/etcd-io/raft/v3.6.0/raft.go, line 625).
Until the snapshot is applied, the leader "paused sending replication
messages" to that follower (R, line 685).

**Backlog bound.** etcd v3.5.17 'server.go':
'DefaultSnapshotCount = 100000' and 'DefaultSnapshotCatchUpEntries uint64 =
5000', "the number of entries for a slow follower to catch-up after
compacting the raft storage entries". Compaction keeps
'snapi - s.Cfg.SnapshotCatchUpEntries' (R,
https://raw.githubusercontent.com/etcd-io/etcd/v3.5.17/server/etcdserver/server.go).
While a snapshot is in flight, "etcd will pause compaction", and it holds
that for 'releaseDelayAfterSnapshot = 30 * time.Second' (R, same file).
So the log can grow for the time of one snapshot transfer, then it is
bounded again (I).

**New member.** "A newly joined etcd member starts with no data, thus
demanding more updates from leader until it catches up". A learner
"joins the cluster as a non-voting member until it catches up". Promotion
is refused until "the number of entries to replicate to learner is less
than 1/10 of snapshot count" (R,
https://etcd.io/docs/v3.5/learning/design-learner/).

**Consistency.** Linearizable reads go through the leader or a ReadIndex
check. A learner rejects client reads (R, learner page; U for ReadIndex).

**Lesson for Straum.** A Straum follower is a learner that never votes.
Straum does not need quorum, because PostgreSQL decides the order (I).

## 5. ClickHouse ReplicatedMergeTree

**Mechanism.** Keeper (or ZooKeeper) holds a shared log of actions. Each
replica copies log entries to its own queue and fetches parts from peers
over HTTP. "Replication is asynchronous and multi-master." "During
replication, only the source data to insert is transferred over the
network" (R,
https://clickhouse.com/docs/engines/table-engines/mergetree-family/replication).

**Bootstrap.** "the data will be copied from the other replicas to the new
one" (R, same page). In 'createReplica': "It is not the first replica, we
will mark it as "lost", to immediately repair (clone) from existing
replica." Code: 'is_lost_value = replicas_stat.numChildren ? "1" : "0"'
(R,
https://raw.githubusercontent.com/ClickHouse/ClickHouse/v24.8.1.2684-lts/src/Storages/StorageReplicatedMergeTree.cpp,
lines 1046-1047). 'cloneReplica' copies the queue and the log pointer of a
source replica, then queues fetches: "Add to the queue jobs to receive all
the active parts that the reference/master replica has" (R, line 3145). If
the source changes during the copy: "Log pointer of source replica {}
changed while we loading queue nodes. Will retry." (R, line 3057). If the
source becomes lost: "Can not clone replica, because the {} became lost"
(R, line 3050).

**Backlog bound.** 'max_replicated_logs_to_keep' default '1000': "How many
records may be in log, if there is inactive replica."
'min_replicated_logs_to_keep' default '10' (R,
https://raw.githubusercontent.com/ClickHouse/ClickHouse/v24.8.1.2684-lts/src/Storages/MergeTree/MergeTreeSettings.h).
The cleanup thread: "Its log pointer is stale: will mark replica as lost"
(R, 'ReplicatedMergeTreeCleanupThread.cpp'). A lost replica clones from a
live peer when it comes back (R).

**Safety.** "All replicas are stale: we won't mark any replica as lost"
(R, cleanup thread). So the system keeps at least one replica as the
reference (I).

**Cost.** Fetch bandwidth: 'max_replicated_fetches_network_bandwidth'
default '0', "Zero means unlimited" (R, MergeTreeSettings.h). "There is no
restriction on network bandwidth during recovery" (R, replication docs).

## 6. Materialize: persist, cluster replicas, hydration

**Mechanism.** A PostgreSQL source makes a slot: "Each source ingests the
raw replication stream data for all tables in the specified publication
using a single replication slot." It does "an initial, snapshot-based sync
of the tables in the publication before it starts ingesting change events"
(R, https://materialize.com/docs/sql/create-source/postgres/). Ingested
data goes to persist. Persist has 'Consensus', "a linearizable, durable,
totally ordered array of binary records", and 'Blob', "a durable key-value
store" (R,
https://raw.githubusercontent.com/MaterializeInc/materialize/main/doc/developer/design/20220330_persist.md).

**Replicas.** Replicas "perform exactly the same work on exactly the same
data". "Increasing the replication factor does not increase the cluster's
work capacity." "As long as one replica of the cluster remains available,
the cluster can continue to maintain dataflows" (R,
https://materialize.com/docs/concepts/clusters/).

**Bootstrap (hydration).** Hydration rebuilds state "by reading from
Materialize's storage layer and existing indexes" and "does not read from
the upstream system" (R, https://materialize.com/docs/concepts/sources/).
"A resize or an added replica hydrates only the new replicas." While it
hydrates, "its hydrated flag reads f and its lag is reported as NULL" (R,
clusters page).

**Restart of the source.** "The source resumes from its committed LSN and
does not re-snapshot already-ingested data." The slot is permanent, and
Materialize tells users to set 'max_slot_wal_keep_size' (R, create-source
page). A system parameter 'pg_source_validate_timeline' checks the
timeline; turning it off "also hides genuine point-in-time restores" (R).

**Zero-downtime resize.** "resizing is graceful and incurs no downtime."
Materialize makes new replicas at the target size, waits for hydration,
then retires the old ones (R,
https://materialize.com/docs/sql/create-cluster/). An optional burst
replica ('AUTO SCALING STRATEGY (ON HYDRATION)') helps a hydration (R).

**Consistency.** Every collection has 'since' and 'upper' frontiers, and
reads happen at a chosen timestamp (R, persist design). Users see one
timestamp across replicas because all replicas compute the same thing at
the same timestamps (I).

**Lesson for Straum.** Ingest once, keep a durable log in the middle, and
let replicas hydrate from it. Straum's middle store would be a leader pod
or object storage. A permanent slot is not allowed for Straum on Azure
(ADR-0027) (I).

## 7. RisingWave

**Mechanism.** "RisingWave adopts the Chandy-Lamport algorithm to create
checkpoints." "checkpoints are persisted to a durable and highly available
remote storage." Default interval: "the default is 1 seconds" (R,
https://docs.risingwave.com/reference/fault-tolerance). Barriers begin at
the sources, and each operator writes "their changes of this epoch into
storage" (R,
https://raw.githubusercontent.com/risingwavelabs/risingwave/main/docs/dev/src/design/checkpoint.md).

**Bootstrap / recovery.** "All the internal stateful operators in
RisingWave will fetch the states from the last checkpoint" (R). State
lives in object storage (Hummock), so a new compute node gets state from
there, not from a peer (U, Hummock not named on the pages read).

**Source position.** The PostgreSQL CDC docs say the server must keep "the
WAL needed by RisingWave's last committed LSN" (R,
https://docs.risingwave.com/ingestion/sources/postgresql/pg-cdc). The
source offset is saved in the checkpoint state (U). One slot for each
source: "Each source needs a unique slot." Backfill reads the table with
'snapshot.batch_size' default '1000' (R).

## 8. Feldera

**Mechanism.** A checkpoint is "a consistent snapshot of the system's
state, including computation and the input and output connectors" (R,
https://docs.feldera.com/pipelines/fault-tolerance). Default
'checkpoint_interval': "Feldera automatically writes a checkpoint every 60
seconds" (R). After a restart the pipeline "replays any data from input
connectors previously processed beyond that checkpoint" (R). The connector
table lists PostgreSQL input as not fault tolerant (R; the consequence is
I).

**Bootstrap from object storage.** 'start_from_checkpoint: latest' makes
the pipeline restore "from the latest checkpoint on startup (downloading
from S3 if not available locally)". 'read_bucket' "lets you seed a new
pipeline from a read-only checkpoint source." Standby mode: a standby
"continuously pulls the latest checkpoint from object store", with
'standby_pull_interval' default '10s', and it becomes active with 'POST
.../activate' (R, https://docs.feldera.com/pipelines/checkpoint-sync).
'fail_if_no_checkpoint' defaults to 'false', so with no checkpoint the
pipeline starts from scratch (R).

**Ownership.** "Do not configure two different pipelines with the same
bucket location." 'take_bucket_ownership' defaults to 'false' (R). This is
a single-writer rule on the shared snapshot store (I).

**Retention.** 'retention_min_count' default '10', 'min_retention' default
'30d' (R).

**Lesson for Straum.** A warm standby that pulls snapshots is cheap, but it
helps only if the source can replay from the snapshot position. For
Straum, that is the WAL window of the server (I).

## 9. ReadySet

**Mechanism.** One logical slot with an exported snapshot:
'"CREATE_REPLICATION_SLOT {name} {} LOGICAL pgoutput EXPORT_SNAPSHOT"'.
The slot is permanent: "TEMPORARY - we only use it for a resnapshotting
slot, otherwise we want the slot to persist when connection to primary is
down" (R,
https://raw.githubusercontent.com/readysettech/readyset/main/replicators/src/postgres_connector/connector.rs).
The fetched copy passes 'false' for 'temporary' at the call site, so the
comment and the code may not agree (R, I).

**Position match.** The snapshot is exported at the slot's
'consistent_point', so COPY under that snapshot plus the stream from the
slot fit with no gap (R for 'consistent_point'; the fit is I from
PostgreSQL semantics).

**Fall behind.** "Our replication slot has become invalidated, so a full
resnapshot is necessary" ('FullResnapshotNeeded') (R, same file).

**Many instances.** Not found in primary sources. Each ReadySet deployment
needs its own slot and snapshot from the source (U). This is the pattern
that Straum uses now, and it is the one with the most load on PostgreSQL
(I).

## 10. Litestream and LiteFS

**Litestream.** It "continuously copies write-ahead log pages from disk to
a replica" in object storage. Each LTX file gets "the next monotonically
incrementing" TXID. A full snapshot is made "every 24 hours by default".
Restore uses "the most recent snapshot that does not overshoot the
requested restore point", then later LTX files in TXID order. "a file that
would overshoot is skipped rather than partially applied." Retention is 24
hours by default, and Litestream "will always ensure there is at least one
snapshot retained" (R, https://litestream.io/how-it-works/). So a new copy
bootstraps from object storage, never from the live primary (R, I).

**LiteFS.** A replica connects over HTTP and gives "their replication
position, which is their transaction ID and a rolling checksum of the
entire database." "If the primary no longer has that transaction position
available, it will resend a snapshot of the current database." After a
split brain, a node "will resnapshot the database from the new primary to
ensure consistency" (R,
https://raw.githubusercontent.com/superfly/litefs/main/docs/ARCHITECTURE.md).
Before it applies an LTX file, the replica checks the pre-apply checksum:
"Verify LTX file pre-apply checksum matches the current database position
unless this is a snapshot" (R,
https://raw.githubusercontent.com/superfly/litefs/main/store.go, line 1557).

**Bounds and lease.** 'DefaultRetention = 10 * time.Minute',
'DefaultRetentionMonitorInterval = 1 * time.Minute',
'DefaultDemoteDelay = 10 * time.Second' (R, store.go lines 34-37). The
primary holds a Consul lease with a TTL: "If the primary dies unexpectedly
then the TTL must expire before a new node will become primary" (R,
ARCHITECTURE.md). Replication is asynchronous: "it does not confirm that
writes are committed to other nodes" (R,
https://docs.fly.io/litefs/how-it-works).

**Lesson for Straum.** The position has two parts: a counter and a
checksum of the state. The checksum finds two histories that have the
same counter. Straum gets the same guard from the system id and the
timeline (I). A checksum of the cells could also find a follower that
diverged because of a bug (I).

## Patterns

- **P1. Positioned snapshot.** The snapshot holds (history id, position).
  The tail starts at exactly that position. Seen in Redis, Raft, LiteFS,
  Flink, Feldera. Straum: (system id, timeline, redo point, LSN) (R, I).
- **P2. Bounded backlog, fall off gives full resync.** Ring by bytes
  (Redis), by entries (etcd, ClickHouse), by time (LiteFS, Litestream).
  Never hold the log for the slowest reader. Straum on PostgreSQL:
  wal_keep_size; in a leader: a ring of decoded commits by bytes (R, I).
- **P3. Peer snapshot on demand, shared by concurrent joiners.** Redis
  makes one BGSAVE for all waiting replicas, with a 5 s delay. etcd pauses
  compaction while a snapshot is in flight. Straum: one fresh save, streamed
  to all new pods (R, I).
- **P4. Diskless and receiver-side buffering.** Stream the snapshot
  straight to the socket. Let the receiver buffer the tail (Valkey
  dual-channel), so the sender holds no memory for each joiner (R).
- **P5. Two-ID history for failover.** A promoted node keeps the old
  history id up to an offset (Redis replid2). Straum does not need it if
  the LSN is the offset, because all leaders read one PostgreSQL history
  (R, I).
- **P6. Non-voting learner, caught-up gate.** A new member takes no load
  until its lag is under a threshold (etcd learner, KIP-441, Materialize
  hydrated flag). Straum: readiness probe false until the pod reaches the
  server LSN of its start, as during a full load (R, I).
- **P7. Make before break.** Make the new replica, wait for hydration,
  retire the old one (Materialize resize, KIP-441 warmups). Straum: surge
  rollout with a hydration gate (R, I).
- **P8. Ingest once, fan out from a durable middle.** Materialize persist,
  Kafka changelog, Litestream bucket. The source sees one reader (R).
- **P9. Lost flag plus clone.** The log owner marks a reader lost, and the
  reader clones from a live peer on return. It never clones from a lost
  peer (ClickHouse) (R).
- **P10. Lease for single writer, TTL bounded.** LiteFS Consul lease,
  Feldera bucket ownership. For Straum the "writer" is the one walsender
  holder, so a duplicate leader costs load and does no harm (R, I).
- **P11. Doubt gives full resync, never a skip.** Redis on ID mismatch,
  LiteFS on checksum mismatch, ReadySet on slot invalidation. The bad
  example is Flink with 'auto.offset.reset', which skips data (R).

## What this means for ideas (a) to (d)

- **(a) Seed from a peer, tail from PostgreSQL.** This is P1 + P3, with the
  log from PostgreSQL. It removes the COPY, but each pod still holds one
  walsender, so (a) alone does not lower the walsender count. The peer must
  save on request with a recent redo point, so the WAL window is the time
  of the transfer, not the save interval (I). The physical stream must be
  allowed on Azure first (ADR-0027 says this is not known).
- **(b) Leader plus followers on a commit ring.** This is Redis PSYNC with
  the LSN as the offset, plus P2, P3, P6. One walsender for N pods.
  Follower fall off gives a fresh snapshot from the leader, never PostgreSQL
  load. Leader loss: a new leader seeds from its own cells and resumes from
  PostgreSQL by the ADR-0027 path, or loads in full. Followers then PSYNC
  at their LSN if the new leader's ring covers it (I).
- **(c) Raw WAL relay.** This is the Litestream/LiteFS shape with WAL pages.
  Each follower would still decode the full WAL. (b) sends only the
  decoded commits for the spec tables, which is smaller (I).
- **(d) Standby or read replica.** Out of scope for this file; see the
  postgres report.

## Open questions

1. Can a peer make a save with a redo point near the current LSN, without a
   PostgreSQL CHECKPOINT? If not, the save is only as fresh as the last
   server checkpoint (I).
2. What ring size in bytes covers a normal pod restart and a deploy at peak
   WAL rate? Measure the decoded commit rate of the spec tables, not the
   full WAL rate.
3. Do the cells of two pods at the same LSN agree bit for bit? If so, a
   checksum of the cells at a LSN (LiteFS style) can detect a diverged
   follower.
4. Should a follower serve while its link to the leader is down, like
   'replica-serve-stale-data yes', or report not ready? The readiness
   rule decides whether HA or freshness wins.
5. Kafka Streams behaviour on an out-of-range local offset, and the
   storage of source offsets in RisingWave checkpoints: not read in a
   primary source here (U).
6. ReadySet with more than one instance on one database: not found.
