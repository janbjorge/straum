# One PostgreSQL change stream, many serving nodes

Research for Straum: how to run more than one replica. Topic: fan-out of
one upstream PostgreSQL change stream to many consumers, so that the
database sees one connection. Date: 2026-12-08.

Tags: **R** = read in a primary source (URL and a short quote given).
**U** = unverified or secondary. **I** = my inference.

Note on quotes: the quotes came through a web fetch tool that extracts
page text. They are verbatim as the tool returned them. Spot-check a
quote before you copy it into an ADR.

## Findings for Straum

1. Only Neon fans out raw WAL, and it built its own Paxos WAL service (safekeepers) for it. Every app-level system (Zero, Electric, PowerSync, Sequin, Debezium, Supabase) has ONE reader that decodes, then fans out decoded, commit-ordered changes keyed by LSN (R).
2. Zero is the closest match: 1 replication-manager owns the slot; view-syncers subscribe to its change-streamer from a commit watermark, restore a SQLite replica from a Litestream backup in S3, then catch up. Too-old watermark => "terminal rejection forces the view-syncer to restore a fresh replica" (R).
3. Bound rule in Zero: purge floor = min(backup watermark, subscriber ACKs, snapshot reservations); upstream ACK = min(change-log, backup). Slow subscribers get a 30 s grace, then are dropped and restart; never an unbounded buffer (R).
4. Single reader is always a lock or lease, never consensus: Electric pg_advisory_lock on the replication connection plus a 10 s lock breaker; PowerSync a lease with write fencing; Zero an owner row locked per stored transaction (R).
5. Several readers with separate state give different histories: PowerSync and Electric need sticky clients across instances (R). Straum cells are a function of (spec, LSN), so two pods at the same LSN answer the same (I). Only monotonic reads need care.
6. Cheapest first step, no new protocol (I): a new pod seeds from a peer's save file and streams from PostgreSQL itself. Physical: as ADR-0027 with a peer's redo point. Logical: create the temporary slot FIRST (point S), then take a peer snapshot at LSN L >= S, skip commits <= L. No COPY; still N walsenders.
7. Step two (I): leader streams per-commit decoded deltas over HTTP from an in-memory ring bounded in bytes; follower resumes with (system id, timeline, LSN); out of ring => re-seed from the leader's snapshot, never from PostgreSQL. Same as Redis PSYNC (replication ID + offset + backlog) (R for Redis).
8. Leader loss (I): followers keep serving with lag-gated readiness (Zero gates at 1000 ms initial, 10 min max wait, R). New leader resumes only by physical resume (ADR-0027); on the logical stream a new leader does a full load, because a new slot has no history and permanent slots are rejected.
9. Read-your-writes in every system is "wait for my LSN/txid": Neon remote_apply note, Electric txid, PowerSync checkpoints, Redis WAIT (R). For Straum (I): an ask carries min_lsn; the pod waits until applied LSN >= min_lsn or answers 503/425.
10. Azure (R): up to 5 read replicas, cascade to 30; PG17+ logical failover slots need sync_replication_slots + failover option. A raw WAL relay (c) and standby decoding (d) stay blocked by the open question of physical/standby access on Azure (ADR-0027 Q6).

## 1. Rocicorp Zero (zero-cache)

### Mechanism

- R. Roles. "One replication-manager: bridge between the Postgres
  replication stream and view-syncers." The replication-manager "Owns
  replication slot"; the view-syncer does not.
  https://zero.rocicorp.dev/docs/deployment
- R. Purpose of the split: "in order to sync multiple view-syncers
  without requiring multiple replication slots on the upstream
  database". https://zero.rocicorp.dev/docs/zero-cache-config
- R. Count: "Running more than one replication-manager is not supported
  yet." and "Expect one slot per running replication-manager in
  Postgres, each holding WAL until it is consumed." (same page). Zero
  uses permanent logical slots (wal_level=logical, pgoutput).
- R. Transport: the replication-manager runs a change-streamer on port
  4849, private; view-syncers use `ZERO_CHANGE_STREAMER_URI:
  ws://replication-manager:4849/` (WebSocket). "This is an internal
  protocol between the replication-manager and view-syncers". Shared
  secret `ZERO_CHANGE_STREAMER_SECRET`; the manager "refuses replication
  connections that do not present the secret." (deployment page).
- R. What is fanned out: decoded change messages, not raw WAL.
  storer.ts: "For backwards compatibility, only the change message is
  stored"; "Aborted transactions are not stored in the changeLog."
  https://github.com/rocicorp/mono/blob/e8bed526f9e7cdb51bde712b13e512586d94c411/packages/zero-cache/src/services/change-streamer/storer.ts
- R. Offsets: "A `commit` message is assigned to a watermark
  corresponding to its LSN." and "Only commit watermarks are exposed to
  subscribers." https://github.com/rocicorp/mono/blob/e8bed526f9e7cdb51bde712b13e512586d94c411/packages/zero-cache/src/services/change-streamer/change-streamer-service.ts ,
  https://github.com/rocicorp/mono/blob/e8bed526f9e7cdb51bde712b13e512586d94c411/packages/zero-cache/src/services/change-streamer/change-streamer.ts . Resume is exclusive: "Catchup starts from
  *after* the watermark." (storer.ts).
- R. Change log storage: a "Change DB" (PostgreSQL, `ZERO_CHANGE_DB`)
  "Used for storing recent replication log entries", and at this
  commit also a SQLite change log (sqlite-change-log-*.ts).

### Bootstrap of a new view-syncer

- R. Backup: in multi-node mode the replication-manager "Backs up
  replica" (required); view-syncers "Restores from backup" (required).
  `ZERO_LITESTREAM_BACKUP_URL: s3://...`. Defaults:
  `ZERO_LITESTREAM_INCREMENTAL_BACKUP_INTERVAL_SECONDS` 15,
  `ZERO_LITESTREAM_SNAPSHOT_BACKUP_INTERVAL_HOURS` 12,
  `ZERO_LITESTREAM_RESTORE_PARALLELISM` 48. "Zero retains the previous
  generation for six additional hours". (config page)
- R. Handoff protocol: a view-syncer sends `reserve-snapshot {taskID,
  localReplica}`; the reservation "reserves the corresponding entries
  in the change-log" "until the client with that `taskID` subscribes".
  "The VS restores the backup while holding the reservation's
  connection open." "The VS catches up on the change stream from the
  backup's watermark." https://github.com/rocicorp/mono/blob/e8bed526f9e7cdb51bde712b13e512586d94c411/packages/zero-cache/src/services/change-streamer/restore-admission.ts , https://github.com/rocicorp/mono/blob/e8bed526f9e7cdb51bde712b13e512586d94c411/packages/zero-cache/src/services/change-streamer/change-streamer.ts
- R. Admission control: restore-admission "Limits the number of
  view-syncers that replace their replica at the same" time;
  `DEFAULT_PENDING_GRANT_TTL_MS = 90_000`. (restore-admission.ts)
- R. A reservation waits if "The change log cannot catch a restored
  replica up from this backup" (change-streamer-service.ts).
- R. Readiness: `ZERO_REPLICATION_LAG_INITIAL_READINESS_THRESHOLD_MS`
  1000, `ZERO_REPLICATION_LAG_MAX_READINESS_DELAY_MS` 600000. "This
  keeps a server that is starting up from serving stale data." "Once a
  server is ready, it keeps serving even if replication lag later goes
  above this threshold." (config page)

### How far behind, and then what

- R. Too old: `ErrorType.WatermarkTooOld`; "A terminal rejection forces
  the view-syncer to restore a fresh replica." The error names the
  "earliest supported watermark". (change-streamer-service.ts)
- R. Purge floor: "purgeWatermark: min(backupWatermark, ...current),"
  and "The `initial`, backup-derived watermark is the earliest to which
  cleanup" can go. (change-streamer-service.ts). Purge "pauses while
  `taskID` holds a snapshot reservation". A connected subscriber's ACK
  behind the floor stops the purge. (sqlite-change-log-purge-scheduler.ts)
- R. Upstream ACK: `min(this.#pgChangeLogWatermark,
  this.#backupWatermark)`; else an early ACK "would move the replication
  slot past transactions that the" backup lacks, and a restore would
  "resume below the slot, which the upstream moves forward without a
  word." https://github.com/rocicorp/mono/blob/e8bed526f9e7cdb51bde712b13e512586d94c411/packages/zero-cache/src/services/change-streamer/upstream-acker.ts
- R. Flow control: "Wait for more than half of the subscribers to
  finish." `this.#majority = Math.floor(this.#pending.size / 2) + 1;`
  https://github.com/rocicorp/mono/blob/e8bed526f9e7cdb51bde712b13e512586d94c411/packages/zero-cache/src/services/change-streamer/broadcast.ts . Slow subscriber: grace
  `ZERO_CHANGE_STREAMER_FLOW_CONTROL_SLOW_SUBSCRIBER_GRACE_PERIOD_SECONDS`
  30, "before Zero disconnects it and instructs it to restart"; "back
  pressure is applied to the replication stream, delaying downstream
  sync as a result." (config page). Per-subscriber catchup backlog has a
  high-water and low-water mark (subscriber.ts:
  "The returned promise applies backpressure if the buffered bytes
  cross").
- I. So the buffer is bounded twice: the in-flight broadcast waits on a
  majority, and the stored log is bounded by the slowest ACK, but a
  subscriber that stays slow past 30 s is cut and must restore.

### Failure and failover

- R. Single owner: "Acquire a lock on the replicationState row to
  detect and/or prevent ... a concurrent ownership change."; `UPDATE
  replicationState SET owner, ownerAddress`; "Ownership is assumed in
  the transaction that stores the first" change past the head.
  (storer.ts)
- R. Handover: a new replication-manager "restores its replica from the
  backup, creates its own slot, and catches up" and "takes over once it
  has caught up." `dedicated` mode "shuts down when another
  change-streamer takes over the replication slot."
  `ZERO_UPSTREAM_PG_REPLICATION_SLOT_PER_REPLICA` default true;
  `ZERO_CHANGE_STREAMER_STARTUP_DELAY_MS` 15000. "This is the first step
  towards a high-availability mode in which several
  replication-managers run at the same time." (config page)
- R. Drain: "Signals (drainable) serving subscribers to switch over to
  another replication-manager, and resolves when they have all
  disconnected." (change-streamer.ts)
- R. "View syncers are designed to be disposable". (deployment page)
- R. Failover slots: an option exists "so they can be synchronized to a
  standby and survive a failover"; "Has no effect on Postgres versions
  before 17." (config page)

### Consistency to clients

- R. "the view-syncer can only advance when the replicator commits and
  emits version-ready." (deployment page)
- U. Clients see their own writes through mutation IDs that come back
  in the replicated stream (last mutation ID per client). I did not
  find a primary page for this at the time of writing.

### Cost

- R. 1 slot per replication-manager; Change DB and CVR DB on
  PostgreSQL ("Use a pooler in production"); S3 for Litestream.
- I. Zero puts its change log in the upstream PostgreSQL (or a
  separate one). For Straum that adds writes to the source of truth;
  an in-memory ring or local file avoids that.

## 2. ElectricSQL

### Mechanism

- R. "Electric is designed to run as a single active instance per
  replication stream." "Each replication stream ID creates its own
  replication slot and publication."
  https://electric.ax/docs/sync/guides/upgrading
- R. Fan-out unit is the shape log over HTTP: "The Shape Log is similar
  conceptually to the logical replication stream from Postgres." "instead
  of getting all the database operations, you're getting the ones that
  affect the data in your Shape." https://electric.ax/docs/sync/api/http
- R. Offsets: "When you make an initial sync request, with `offset=-1`,
  you're telling the server that you want the whole log"; then "continue
  to make requests setting the `offset` parameter to this header value."
  Headers `electric-handle`, `electric-offset`. U: the offset form is
  `{lsn}_{op_offset}` (secondary: DeepWiki; example value `26800584_4`).
- R. Read scale by HTTP caching, not by more Electric nodes: "HTTP API
  responses contain cache headers, including `cache-control` with
  `max-age` and `stale-age` and `etag`." "Most caching proxies and CDNs
  support a feature called request collapsing". "Instead of Electric
  holding open a connection per client, this is handled at the CDN
  level". (HTTP API page)
- R. Numbers: "a single Electric server using this technique to handle
  between 100k and 1 million concurrent users" "with a write workload of
  960 transactions per minute". https://electric.ax/docs/sync/reference/benchmarks

### Bootstrap

- R. "When a shape is first requested, Electric queries Postgres for the
  data" and "populates the log by turning the query results into insert
  operations". (HTTP API page)
- R. Storage: "Electric persists shape data to disk by default (under
  `ELECTRIC_STORAGE_DIR`...)". Shapes survive a restart "As long as the
  storage directory is on persistent volume and the replication slot is
  preserved". https://electric.ax/docs/sync/guides/shapes
- R. Two ways to run more than one instance: shared storage
  (`ELECTRIC_STORAGE_DIR` on a shared filesystem, SQLite in single
  read-write connection mode on NFS/EFS), or separate storage where
  "each instance must have its own replication slot" and "each instance
  has different shape handles for the same shape definitions".
  (upgrading page)

### Falling behind

- R. "If a slot exceeds this limit, Postgres will invalidate it at the
  next checkpoint." Electric "will detect this, drop all shapes, and
  recreate the slot." "Clients will receive `409` (must-refetch)
  responses and must perform a full resync of their shapes."
  https://electric.ax/docs/sync/guides/troubleshooting
- R. Other resets: timeline change, schema change ("Electric
  automatically invalidates all shapes on that table"), LRU eviction
  with `ELECTRIC_MAX_SHAPES`. (shapes page)

### Failure and failover

- R. "It uses a PostgreSQL advisory lock" "to ensure only one instance
  actively replicates from Postgres at a time." `SELECT
  pg_advisory_lock(hashtext('electric_slot_{stream_id}'))`. "the lock is
  automatically released" when the connection drops. A breaker "checks
  every 10 seconds whether the replication slot associated with the lock
  is inactive"; "If the slot is inactive but a backend still holds the
  advisory lock, Electric terminates that backend". (upgrading page)
- R. During handover "existing shapes continue to be served"; "Requests
  for new shapes return 503 with a Retry-After header"; "typically brief
  — a few seconds to under a minute". Health: `/v1/health` 200 active,
  202 waiting. (upgrading and deployment pages)
- R. Temporary slot option: "Electric creates a TEMPORARY replication
  slot on the database connection"; `CLEANUP_REPLICATION_SLOTS_ON_SHUTDOWN=true`,
  `ELECTRIC_TEMPORARY_REPLICATION_SLOT_USE_RANDOM_NAME=true`. After an
  unexpected connection loss with new slots, "all existing shapes are
  invalidated". (upgrading page)

### Consistency

- R. Writes go through your API; "If it succeeds, return the `txid` of
  the write"; the client matches the write "until the local write syncs
  back through" the shape stream. https://electric.ax/docs/sync/guides/writes
- I. Read-your-writes is "wait until the stream shows my txid".

## 3. PowerSync

- R. "Only one process can replicate from the source database at a
  time." "Running multiple replication containers provides failover, not
  more throughput." Suggested: 1 replication container and 2+ API
  containers. https://docs.powersync.com/maintenance-ops/self-hosting/deployment-architecture
- R. Storage: "MongoDB and Postgres are currently supported as *bucket
  storage* databases." "The Service accumulates changes in memory and
  periodically flushes them to bucket storage." "to avoid an
  ever-growing operation history, the buckets can be compacted".
  https://docs.powersync.com/architecture/powersync-service
- R. Fan-out is via the bucket store: API processes read bucket storage,
  not PostgreSQL. "deduplicates data that is shared between different
  users." (same page)
- R. Lock: `PSYNC_S1003` "Replication stream has been locked by another
  process for replication." "if a process was forcefully terminated, this
  error may occur for up to a minute."
  https://docs.powersync.com/debugging/error-codes
- R. Lease and fencing: the job "takes a lease before starting a job,
  and periodically refreshes it"; the old flaw: "A job could continue
  writing after its lease expired"; the fix "replaces the lock on op_id
  sequence with "fencing" on the replication stream lease."
  https://github.com/powersync-ja/powersync-service/pull/796
- R. Slot lost: `PSYNC_S1146` "Replication slot invalidated."
  "PowerSync creates a new slot and restarts replication automatically."
  (error codes page)
- R. Multiple instances: "Each instance needs its own bucket storage
  database"; "the exact list of operations and associated checksum will
  be different between them"; "the same client must connect to the same
  endpoint every time"; route by "hash(user_id) % n".
  https://docs.powersync.com/maintenance-ops/self-hosting/multiple-instances
- R. Bootstrap: "Whenever a new Sync Config is deployed, initial
  replication takes a snapshot of all tables"; "Clients continue using
  the current copy of the data until the new one is ready." (service page)
- R. Consistency: "A checkpoint is a single point-in-time on the server";
  "The client only updates its local state when it has all the data
  matching a checkpoint"; "While mutations are present in the upload
  queue, the client does not advance to a new checkpoint."
  "PowerSync is designed to have causal+ consistency."
  https://docs.powersync.com/architecture/consistency
- I. Cost: one slot per instance, one extra database (bucket store).
  The blue-green pattern (keep the old copy until the new one is
  ready) matches Straum's "spec change => full load" well.

## 4. Supabase Realtime (postgres_changes, WALRUS)

- R. "Realtime acquires a Postgres logical replication slot when it
  connects to your database." "It polls the replication slot and appends
  channel subscription IDs to each WAL record."
  https://supabase.com/docs/guides/realtime/architecture
- R. "Realtime also uses, at maximum, 2 replication slots."
  https://supabase.com/docs/guides/realtime/concepts
- R. WALRUS: "It processes the output of a `wal2json` decoded logical
  replication slot"; filtering and RLS run inside PostgreSQL; it
  "impersonates each subscribed user". `max_record_bytes` default 1 MiB.
  https://github.com/supabase/walrus
- R. Fan-out: "Realtime is a globally distributed Elixir cluster." with
  Phoenix PubSub between nodes. Failover: "Every Realtime region has at
  least two nodes, so if one node goes offline, the other node should
  reconnect and start streaming changes again." (architecture page)
- R. Throughput limit: "Changes are also processed on a single thread to
  preserve their order"; "throughput scales with the number of
  subscribers, not the write rate". https://supabase.com/docs/guides/realtime/postgres-changes
- I. No offsets to clients and no replay: a client that disconnects
  misses changes. Pattern is "one decoder, pub/sub fan-out, at-most-once".
  Not a fit for Straum's correctness bar.

## 5. Debezium (Kafka Connect, Debezium Server)

- R. Decoded, not raw: "The Debezium connector interprets the raw
  replication event stream directly into change events."
  "For the PostgreSQL connector, the LSN recorded in each change event is
  the offset." https://debezium.io/documentation/reference/stable/connectors/postgresql.html
- R. Fan-out: "sends change event records for each table in a separate
  Kafka topic"; "Client applications read the Kafka topics". (same page)
- R. Offsets without Kafka (Debezium Server):
  `FileOffsetBackingStore`, `RedisOffsetBackingStore`,
  `JdbcOffsetBackingStore`; "each instance of Debezium Server runs
  exactly one connector".
  https://debezium.io/documentation/reference/stable/operations/debezium-server.html
- R. Lost history: `snapshot.mode` `when_needed` snapshots when "A
  previously recorded offset specifies a log position that is not
  available on the server." (connector page)
- U. Kafka Connect runs the PostgreSQL connector as one task; HA is by
  Connect's group rebalancing; `slot.failover` (PG17+) and
  `heartbeat.interval.ms` exist to survive failover and to move the
  slot when captured tables are quiet. Secondary sources only; the
  fetch did not reach these sections.
- U. Kafka bounds the buffer by time or size per topic
  (`retention.ms`, `retention.bytes`); a consumer whose offset is gone
  follows `auto.offset.reset`. Compacted topics keep the last value per
  key, so a new consumer can bootstrap from the topic. (Kafka docs page
  did not render through the fetch tool.)
- I. Kafka is the reference "durable decoded log between one reader and
  N readers". It is a heavy dependency for Straum; the same idea fits in
  a bounded in-memory ring plus snapshot.

## 6. Sequin

- R. "Only one client can be connected to a replication slot at a
  time." "There's a single process that manages the TCP connection with
  Postgres." "Sequin parses these messages and routes them to buffers
  for each sink."
  https://blog.sequinstream.com/streaming-changes-from-postgres-the-architecture-behind-sequin/
- R. "while Sequin reads from the replication slot in serial, it
  delivers to sinks in parallel." "Sequin saves its cursor position in
  Redis". "Every row-level event ... is delivered downstream at least
  once." "Events arrive in the exact order Postgres committed them."
  https://sequinstream.com/docs/concepts/consistency-model
- R. Bounded buffer: "Sequin will only store so many failed messages in
  its internal persistent buffer before it pauses replication." "The Redis
  ledger is trimmed whenever acknowledgments are sent to Postgres".
  (consistency page). I.e. the bound pushes back onto the slot, so WAL
  grows on the server instead.
- R. Bootstrap of a sink is a backfill: "A fast, batched SELECT crawl that
  copies rows that already exist in the table." (consistency page)
- I. No leader election is documented; one process per slot.

## 7. Neon (safekeepers, pageserver, compute replicas)

- R. Raw WAL fan-out through a custom service: "The WAL service consists
  of multiple WAL safekeepers that all store a copy of the WAL." "A WAL
  record is considered durable when the majority of safekeepers have
  received and stored" it. "The Paxos and crash recovery algorithm
  ensures that only one primary node can be actively streaming WAL to
  the quorum". https://github.com/neondatabase/neon/blob/main/docs/walservice.md
- R. Retention: "The WAL service acts as a temporary fault-tolerant
  storage for recent data"; "Whenever WALs and pages are committed to
  S3, WAL's storage can be trimmed." (same page)
- R. Replicas: "Replica Postgres instance connects to the safekeepers,
  to stream the WAL"; "the safekeepers must be able to regurgitate the
  original WAL" back to "the replay LSN of any running read replica";
  "the replica is initialized from a slim "base backup" from the
  pageserver"; "the lag can in principle grow indefinitely."
  https://github.com/neondatabase/neon/blob/main/docs/rfcs/036-physical-replication.md
- R. Read-your-writes: the RFC names `synchronous_commit=remote_apply`:
  "That ensures that after commit, you can see the commit in the replica
  too (aka. read-your-write consistency)." "We haven't put any effort into
  synchronous replication yet." (RFC). Neon's blog: "Writes, and any read
  that needs to see a write it just made, stay on the primary."
  https://neon.com/blog/rethinking-read-replicas-for-the-lakebase-architecture
- I. Neon shows the price of option (c): a raw WAL relay is only worth
  it when the relay is also your durable storage. For Straum it would
  mean a WAL parser per pod plus relay state; the decoded commit stream
  is smaller and Straum already makes it.

## 8. PostgreSQL itself: cascading, pg_receivewal, decoding on standby

- R. Cascading: "The cascading replication feature allows a standby
  server to accept replication connections and stream WAL records to
  other standbys, acting as a relay." "Cascading replication does not
  place limits on the number or arrangement of downstream servers".
  https://www.postgresql.org/docs/18/warm-standby.html
- R. Bootstrap: "Take a base backup ... to bootstrap the standby server."
  "the standby tries to connect to the primary server and start
  streaming WAL from the last valid record found in archive or
  `pg_wal`." (same page)
- R. pg_receivewal is a raw WAL sink, not a server: "The write-ahead log
  is streamed using the streaming replication protocol, and is written
  to a local directory of files." Without a slot "the server is free to
  recycle or remove write-ahead log files before they are backed up"; a
  slot "will fill up the server's disk space if the receiver does not
  keep up". https://www.postgresql.org/docs/18/app-pgreceivewal.html
  I: it cannot serve a walsender to peers; a relay would need its own
  server for the replication protocol.
- R. Logical slots: "Only one receiver may consume changes from a slot
  at any given time." "For most applications, a separate slot will be
  required for each consumer." "When a new replication slot is created
  using the streaming replication interface ... a snapshot is exported".
  "Clients may wish to record the last LSN they saw when decoding and
  skip over any repeated data". https://www.postgresql.org/docs/18/logicaldecoding-explanation.html
- R. Failover slots (PG17+): "The logical replication slots on the
  primary can be synchronized to the hot standby by using the `failover`
  parameter"; needs `primary_slot_name`, `hot_standby_feedback`,
  `sync_replication_slots`; "Only persistent slots that have attained
  synced state as true on the standby before failover can be used". (same
  page). I: temporary slots never sync, so Straum's temporary slots never
  survive a failover; that already gives a full load (ADR-0027).
- R. Defaults: `max_wal_senders` 10, `max_replication_slots` 10,
  `wal_keep_size` 0, `max_slot_wal_keep_size` -1,
  `idle_replication_slot_timeout` 0, `wal_sender_timeout` 60 s.
  "When cascading replication ... is used, standby servers can also be
  senders". https://www.postgresql.org/docs/18/runtime-config-replication.html
- U. Logical decoding on a standby exists since PostgreSQL 16 and needs
  `hot_standby_feedback` and `wal_level=logical` on the primary. The
  docs page above names standby slot invalidation ("Existing logical
  slots on standby also get invalidated if `wal_level` on the primary is
  reduced"), which confirms the feature; I did not read its setup page.

### Azure Database for PostgreSQL Flexible Server

- R. "You can replicate from the primary server to up to five replicas."
  Cascade: "supporting up to 30 read replica servers"; "Cascading read
  replicas are supported on intermediate replicas with PostgreSQL version
  14 and above." Replica lag "typically ranges from a few seconds to
  minutes". https://learn.microsoft.com/en-us/azure/postgresql/read-replica/concepts-read-replicas
- R. Bound: "If the storage usage reaches 95% or the available capacity
  falls below 5 GiB, the server automatically switches to read-only
  mode"; "the server might drop the replication slot" and replication
  "switches to file-based log shipping mode". (same page)
- R. PG17+: "If you enable the correct PostgreSQL configurations
  (`sync_replication_slots`, `hot_standby_feedback`), logical replication
  slots are preserved automatically after failover"; "only logical
  replication slots created with the failover option enabled are
  synchronized". https://learn.microsoft.com/en-us/azure/postgresql/configure-maintain/concepts-logical
- I. Neither page says that a client outside Azure may open a physical
  replication connection, or a logical slot on a read replica. Option
  (d) on Azure needs a test, as Q6 of ADR-0027 does for physical.

## 9. Reference: Redis PSYNC (the shape of option b)

- R. "Every Redis master has a replication ID: it is a large pseudo
  random string that marks a given history of the dataset." Replicas
  "use the `PSYNC` command to send their old master replication ID and
  the offsets they processed so far." If there is not "enough *backlog*
  in the master buffers, or if the replica is referring to an history
  (replication ID) which is no longer known, then a full
  resynchronization" follows, where "the master needs to create a
  snapshot of all its data, send it to the replica". After failover the
  promoted replica keeps the old ID as a second ID, so peers can still
  partial-sync, but "the new replication ID of the promoted replica will
  be different, since it constitutes a different history".
  https://redis.io/docs/latest/operate/oss_and_stack/management/replication/
- U. `repl-backlog-size` default 1 MB, a fixed ring.
- I. Map to Straum: replication ID = (system identifier, timeline, spec
  hash, format); offset = commit LSN; backlog = byte-bounded ring of
  per-commit cell deltas; full resync = the leader's save file.

## Patterns

**P1. Single decoder, decoded fan-out.** One process owns the slot and
decodes; peers get commit-ordered, LSN-tagged changes (Zero, Electric,
PowerSync, Sequin, Debezium, Supabase). Raw WAL fan-out (Neon) only
pays when the relay is also the durable store. (R, I)

**P2. Commit watermark = LSN.** Expose only commit LSNs; resume is
exclusive ("after the watermark"). Same as Straum's skip rule (ADR-0027
Q4). (R)

**P3. Snapshot + tail.** A new node loads a snapshot at LSN L, then the
tail from > L (Zero Litestream + change log, Redis RDB + backlog, PG base
backup + WAL, Debezium snapshot + slot). (R)

**P4. Bounded log, explicit too-old.** The log has a floor; a request
below it gets a named error (Zero `WatermarkTooOld`, Electric 409
must-refetch, Redis full resync), never a gap. (R)

**P5. Purge floor = min(snapshot watermark, live ACKs, reservations),
with a grace for dead subscribers.** Never purge what the newest
snapshot cannot replace. (R, Zero)

**P6. Never ACK upstream past what you can restore from.** Zero:
upstream ACK = min(change log, backup). For Straum with temporary
slots and no permanent slot, this is moot for logical; for physical,
the "ACK" is the redo point in the save file. (R, I)

**P7. Snapshot reservation.** A new node reserves a log range by task
ID before it downloads the snapshot, so the purge cannot cut its tail
during the download. Restores have an admission limit. (R, Zero)

**P8. Majority flow control with laggard eviction.** Advance when more
than half of subscribers ACK; cut a subscriber slow for more than a
grace (30 s) and make it re-seed. The leader buffer stays bounded. (R,
Zero)

**P9. Single reader by lock on the source, with fencing.**
`pg_advisory_lock` on the replication connection (released when the
connection drops) plus a breaker for a stale holder (Electric); lease
plus fencing on each write (PowerSync). (R). I: for Straum,
an advisory lock on the plain SQL connection or a Kubernetes Lease both
work; a fencing token (leader epoch) must go on each streamed commit so
that followers drop a stale leader.

**P10. Lag-gated readiness.** Do not serve until lag < threshold, with a
maximum wait; once ready, keep serving (Zero 1000 ms / 10 min; Electric
202 "waiting"). (R)

**P11. History ID.** A replication ID changes when history forks
(failover, restore, spec change); a follower with another ID does a
full resync. (R, Redis; I for Straum's tuple)

**P12. Read-your-writes = wait for LSN.** The writer gets the commit
LSN or txid; the reader waits until applied >= it (Neon remote_apply,
Electric txid, PowerSync checkpoint, Redis WAIT). (R). I: Straum ask
parameter `min_lsn` with a timeout and 503; monotonic reads by sending
back the LSN of the last answer.

**P13. Slot first, snapshot later (Straum-specific, I).** For logical
streams, create the temporary slot at S, then take a peer's snapshot
at L >= S, then skip commits <= L. Logical decoding gives every commit
after S, so nothing is lost. This removes COPY without a permanent slot.
Needs: same system id, timeline, publication and spec on both pods.

**P14. Keep the old copy until the new one is ready.** PowerSync on a
config change, Electric's read-only window during deploys. (R)

## What this means for options (a)-(d) (I)

- (a) Peer seed, own stream: lowest risk. Uses P3, P11, P13. Removes
  COPY; keeps one walsender and one slot per pod. Logical decoding
  cost on the server is N times. Fits HA and deploys without a gap
  (the new pod seeds from the old pod over HTTP while the old one
  serves).
- (b) Leader commit log: one walsender. Uses P1, P2, P4, P5, P7-P12.
  New risk: the leader is a single point for freshness; followers go
  stale (lag-gated) until a new leader is ready. A new leader on the
  logical stream must full-load. Buffer bounded by bytes; out of range
  => re-seed from the leader's snapshot.
- (c) Raw WAL relay: only Neon does it, with Paxos and a custom
  protocol. Not pragmatic for Straum.
- (d) Standby / read replica: moves load off the primary, but each pod
  still holds a walsender on the replica. On Azure, unknown if allowed
  from outside.

## Open questions

1. Can an AKS client open a physical replication connection, or a
   logical slot, on an Azure read replica (PG 18)? Same 28000 risk as
   ADR-0027 Q6.
2. Is P13 safe under all pgoutput cases: streamed in-progress
   transactions (`streaming` on), two-phase commits, and a commit whose
   LSN equals L? Test it with a property test against a full load.
3. Is a Straum snapshot deterministic in bytes for (spec, LSN)? If yes,
   a hash in the snapshot header lets peers compare state (anti-entropy).
4. How large is a per-commit cell delta compared to the decoded rows?
   This sets the ring size in bytes for a given lag budget.
5. Leader election: advisory lock on the source (Electric) versus a
   Kubernetes Lease. The lock ties leadership to PostgreSQL reachability,
   which may be wanted.
6. Zero RYW: confirm the mutation-ID mechanism in a primary source.
7. Debezium: confirm `slot.failover` and `heartbeat.interval.ms` text in
   the current connector page (fetch did not reach those sections).
