# More than one Straum replica on Kubernetes: patterns from other systems

Research for the question "how to run more than one Straum replica".
Topic of this file: Kubernetes patterns for a stateful, in-memory,
read-mostly service with an expensive warm-up, and read routing when
replicas have different lag. Date: 2026-12-08.

Each claim has a mark:

- **R**: read in a primary source. The source and a short exact quote
  follow.
- **U**: not verified, or from a secondary source.
- **I**: my inference.

Sources that are git repositories were read at a fixed commit (cloned
2026-12-08, `git ls-remote HEAD`). The table at the end gives each
commit. A citation such as [website statefulset.md:286] means that
file and line at that commit.

## Findings for Straum

1. Split brain of two "leaders" is harmless for Straum while each leader reads only PostgreSQL and writes nothing shared. Fencing matters only for a shared writer (a save in a blob, a commit stream). (I, from R in section 1.1)
2. Straum's own PostgreSQL connection is a better lock than a Kubernetes Lease: a session advisory lock (as Electric does) or a fixed temporary slot name. Both need no RBAC, no token and no extra crate, and a lost connection frees them. (R Electric, PostgreSQL; I for the fit)
3. Seed a new pod from a ready peer over HTTP, then resume from PostgreSQL at the snapshot's redo point. This is Elasticsearch peer recovery, Vitess clone and Zero restore-then-subscribe in one shape. A peer can make a fresh snapshot on request, so the WAL window of ADR-0027 starts at the request, not at the last save. (R for the others; I for Straum)
4. Object storage as the seed source (Litestream, Zero, Vitess, ES snapshot-based recovery) adds a bucket, credentials and a lifecycle to run. Peer seed over the headless Service needs none of these. (R; I)
5. Keep the Deployment with `maxSurge: 1, maxUnavailable: 0`. A StatefulSet rolling update deletes a pod before it makes the new one, so each pod update has a gap unless other replicas serve. (R website statefulset.md:286)
6. With 2 or more replicas, add a PDB (`maxUnavailable: 1`, `unhealthyPodEvictionPolicy: AlwaysAllow`) and a zone and host spread with `matchLabelKeys: [pod-template-hash]`. (R; I for the values)
7. A leader-follower commit stream needs a bounded log and a reset rule for a slow follower. Zero resets a slow subscriber after 30 s; ES copies the whole shard when a retention lease (12 h) expires. (R)
8. For read routing, Straum already has the two parts: readiness on `--max-lag` (as Vitess and pgpool-II do) and an LSN per answer. Add one optional request header "answer only at or past this LSN, wait at most T, else 503 + Retry-After". This is the pattern of Cosmos DB session tokens, Vitess `read_after_write_gtid`, Materialize real-time recency and PostgreSQL 19 `WAIT FOR LSN`. (R; I for the design)
9. Readiness on lag has a trap: a stall of PostgreSQL makes all replicas lag at once, so all go not ready and the Service has no endpoints. Vitess keeps `min_number_serving_vttablets` (default 2) serving. Kubernetes has no such rule. (R Vitess; I)
10. Sticky sessions (`sessionAffinity: ClientIP`, default 10800 s) are the cheapest monotonic-read fix, but they break at each pod change. A token is correct across pods. Zero and Electric use stickiness only because their state is per client. (R; I)

## 1. Kubernetes building blocks

### 1.1 Leader election with a coordination.k8s.io Lease (client-go)

Mechanism. client-go `tools/leaderelection` writes holder identity and
renew time to a Lease. Candidates poll and take over when the record did
not change for `LeaseDuration`.

- R: no fencing. "This implementation does not guarantee that only one
  client is acting as a leader (a.k.a. fencing)."
  [clientgo leaderelection.go:19-20]
- R: local clocks only. "A client only acts on timestamps captured
  locally ... the implementation is tolerant to arbitrary clock skew,
  but is not tolerant to arbitrary clock skew rate."
  [clientgo leaderelection.go:22-28]
- R: defaults. `LeaseDuration` "Core clients default this value to 15
  seconds", `RenewDeadline` 10 s, `RetryPeriod` 2 s.
  [clientgo leaderelection.go:137-160]
- R: a takeover waits. "A client needs to wait a full LeaseDuration
  without observing a change to the record before it can attempt to
  take over." [clientgo leaderelection.go:141-142]
- R: `ReleaseOnCancel`: "you must ensure all code guarded by this lease
  has successfully completed prior to cancelling the context, or you
  may have two processes simultaneously acting on the critical path."
  [clientgo leaderelection.go:170-174]
- R: the Lease has `leaseTransitions`, a counter that client-go
  increments on each change of holder
  [clientgo resourcelock/leaselock.go:151-157]. It can serve as an
  epoch (a fencing token), but only if the resource that the leader
  writes checks it. (Fencing token, R: "a fencing token is simply a
  number that increases"; "the storage server to take an active role
  in checking tokens", Kleppmann 2016,
  https://martin.kleppmann.com/2016/02/08/how-to-do-distributed-locking.html)
- R: coordinated leader election (`LeaseCandidate`, strategy
  `OldestEmulationVersion`) is for control plane components. "a beta
  feature that allows control plane components to deterministically
  select a leader" [website coordinated-leader-election.md:13-15]. Not
  for a workload.

Split brain. A pod that pauses (GC, CPU throttle, a network split to the
API server) longer than `LeaseDuration` still thinks it leads, while a
new holder starts. Both act until the old one fails its renew for
`RenewDeadline` and exits. (I, from the R quotes above.)

What this means for Straum (I):

- A Straum leader that only reads PostgreSQL and serves asks does no
  harm when two pods both lead. Each one is a correct follower of
  PostgreSQL. The only cost is one more WAL sender for a short time.
- Harm comes only from a shared write: (a) two leaders that write the
  same save blob, (b) a follower that takes commits from two leaders and
  mixes them. Fix (a) with a conditional write: Azure Blob `If-Match`
  with the ETag, or `If-None-Match: *` to create (R: "Specify the
  wildcard character (*) to perform the operation only if the resource
  doesn't exist",
  https://learn.microsoft.com/en-us/rest/api/storageservices/specifying-conditional-headers-for-blob-service-operations).
  Fix (b) in the follower: it takes one leader stream at a time, and
  it refuses a commit whose LSN is not above its applied LSN, or whose
  system identifier or timeline differs.
- A Lease needs a service account token, a Role on `leases` and a
  Kubernetes client crate. The chart sets
  `automountServiceAccountToken: false` today
  (deploy/helm/straum/templates/deployment.yaml). U: the Rust crate
  kube-rs has no leader election in its core; third-party crates such
  as `kube-leader-election` and `kube-lease-manager` exist. Not
  checked.

Alternatives that use PostgreSQL, the source of truth:

- R: Electric holds a session advisory lock on the replication
  connection: "SELECT pg_advisory_lock(hashtext('electric_slot_{stream_id}'))";
  "if the connection drops (e.g., instance shutdown), the lock is
  automatically released". It also has a lock breaker that checks every
  10 s if the slot of the lock holder is inactive, and then terminates
  that backend. [electric website/docs/sync/guides/upgrading.md:50-64]
- R: PostgreSQL releases session advisory locks at session end:
  "This function is implicitly invoked at session end"
  [pg func/func-admin.sgml:2983-2984].
- R: temporary slots "are automatically dropped on error or when the
  session has finished" [pg protocol.sgml:2382-2384]. I: a fixed slot name is a
  lock too: a second `CREATE_REPLICATION_SLOT` with the same name
  fails while the first exists. And only one WAL sender can stream
  from a slot at a time, so the lock fences the reader itself. I have
  not tested this on Azure.
- I: a half-open connection holds the lock until the server sees the
  dead peer. For a WAL sender this is `wal_sender_timeout` (default
  60 s, U). For a plain session it depends on TCP keepalive. Electric
  says this "may take minutes" [upgrading.md:332].

### 1.2 StatefulSet or Deployment for peers

- R: a StatefulSet gives "an ordinal, a stable network identity, and
  stable storage" and needs a headless Service that you create
  [website statefulset.md].
- R: its rolling update "will delete and recreate each Pod ... from the
  largest ordinal to the smallest, updating each Pod one at a time"
  [website statefulset.md:285-288]. There is no `maxSurge`. R:
  `maxUnavailable` for StatefulSet is beta, default on only from 1.37
  (gate `MaxUnavailableStatefulSet`, beta default off in 1.35.4 to
  1.36) [website feature-gates/MaxUnavailableStatefulSet.md:8-21].
- R: `OrderedReady` "it's possible to get into a broken state that
  requires manual intervention to repair" [statefulset.md:321-325].
  `Parallel` starts all pods at once [statefulset.md:246-252].
- R: a Deployment has `maxSurge`: "The value cannot be 0 if
  `maxUnavailable` is 0 ... The default value is 25%."
  [website deployment.md:1215-1218].
- R: `minReadySeconds` exists on both: a pod "should be ready without
  any of its containers crashing, for it to be considered available"
  [deployment.md:1336-1338].

For Straum (I): a Deployment fits independent replicas, peer seed and
a leader chosen by lock. Peer discovery does not need pod names: the
headless Service gives all pod IPs. A StatefulSet is only needed for a
fixed leader (ordinal 0) or a claim per pod. Its update without surge
gives a gap at replicaCount 1, which is the case ADR-0027 already
names for `save.persistent`.

### 1.3 Headless Service for peer discovery

- R: "For headless Services, a cluster IP is not allocated, kube-proxy
  does not handle these Services"; with selectors, DNS returns "A or
  AAAA records ... that point directly to the Pods backing the Service"
  [website service.md:890-912].
- R: `publishNotReadyAddresses`: EndpointSlice `ready` "will also
  always be `true` for Services with
  `spec.publishNotReadyAddresses` set to `true`"
  [website endpoint-slices.md:113-116].

For Straum (I): use a second Service, `straum-peers`, headless, with
the default `publishNotReadyAddresses: false`. DNS then lists only
ready peers, which are exactly the pods that can give a seed. The client
Service stays as it is.

### 1.4 Readiness during warm-up

- R: "If a startup probe is configured, Kubernetes does not execute
  liveness or readiness probes until the startup probe succeeds"; a
  failed readiness probe makes the EndpointSlice controller remove "the
  Pod's IP address from the EndpointSlices of all Services"
  (https://kubernetes.io/docs/concepts/workloads/pods/probes/, fetched
  2026-12-08).
- R: Zero advises a startup grace of about ten minutes: "Ten minutes is
  a good default for most apps." [zerodocs self-host.mdx:747]
- R: Electric reports three states: 200 active, 202 waiting (serves
  existing shapes, read-only), 202 starting
  [electric upgrading.md:66-80].

For Straum (I): `/readyz` already is false until every table is loaded
and lag is within `--max-lag` (docs/src/glossary.md, "Ready"). A seed
from a peer is one more Loading step. Keep liveness separate, so a long
seed or load never restarts the pod.

### 1.5 Surge rollout where the new pod pulls from the old pod

Kubernetes has no hook that hands state from an old pod to its
successor. (I, from R 1.2.) The surge rollout gives the window: with
`maxSurge: 1, maxUnavailable: 0` the old pod stays Ready until the new
pod is Ready. So the new pod can find the old pod through the headless
Service and pull a snapshot from it.

Other systems:

- R: ES primary relocation is this pattern inside one cluster. Peer
  recovery brings the target in sync; then "the finalization stage will
  call `IndexShard.relocate` to complete the handoff" and "the source
  shard moves itself into replica mode"
  [es docs/internal/DistributedArchitectureGuide.md:2269-2273].
- R: Electric with shared storage: the new instance loads metadata,
  serves existing shapes read-only while the old one holds the lock,
  and becomes active when the old one exits [upgrading.md:14-35]. "The
  read-only window is typically brief ... a few seconds to under a
  minute".
- R: Electric without shared storage: "each instance must have its own
  replication slot ... clients **must** use sticky sessions and will
  receive `409` (must-refetch) responses when they switch"
  [upgrading.md:307].

### 1.6 PodDisruptionBudget

- R: "You can specify only one of `maxUnavailable` and
  `minAvailable`"; percentages round up [website configure-pdb.md].
- R: `unhealthyPodEvictionPolicy`. `IfHealthyBudget` (the default)
  lets a running but not ready pod be evicted only if the application is
  not disrupted; "This has negative implications for draining nodes".
  `AlwaysAllow`: such pods "can be evicted regardless of whether the
  criteria in a PDB is met" [configure-pdb.md:249-280].

For Straum (I): at replicaCount 1 a PDB with `minAvailable: 1` blocks
every node drain, so do not set one. At 2 or more set
`maxUnavailable: 1` and `AlwaysAllow`. A pod that loads is not
serving, so to evict it costs only its warm-up.

### 1.7 Topology spread

- R: `maxSkew`, `topologyKey`, `whenUnsatisfiable` (`DoNotSchedule`
  default, or `ScheduleAnyway`), `minDomains` only with
  `DoNotSchedule` (https://kubernetes.io/docs/concepts/scheduling-eviction/topology-spread-constraints/).
- R: `matchLabelKeys: [pod-template-hash]` spreads each revision of a
  Deployment on its own; "beta-level field and enabled by default in
  1.27" [website topology-spread-constraints.md:150-175].

For Straum (I): one constraint on `topology.kubernetes.io/zone` and one
on `kubernetes.io/hostname`, both `maxSkew: 1`, `ScheduleAnyway`, and
`matchLabelKeys: [pod-template-hash]`. Without the hash key, the surge
pod is counted with the old pods and can be placed badly.

## 2. Systems

### 2.1 Elasticsearch: peer recovery, retention leases, snapshot-based recovery

- Mechanism. R: "Peer recovery syncs data from a primary shard to a new
  or existing shard copy." [es index-recovery-settings.md:11]
- Bootstrap. R: two phases. First copy files: "transmitting any missing
  files to the target shard. ... if a snapshot of the shard is available
  that has some subset of the files ... recovery will fetch them from
  the snapshot in order to reduce load on the source shard". Then
  operations: "the source shard adds the target to the shard's
  replication group *before* completing the operation transfer phase",
  so no operation is lost [DistributedArchitectureGuide.md:2254-2265].
- R: `indices.recovery.use_snapshots` (default `true`): "will attempt
  to copy the index data from a recent snapshot first, and will only
  copy data from the primary if it cannot identify a suitable
  snapshot". "It also reduces the amount of work that the primary must
  do during a recovery." [index-recovery-settings.md:59-66]
- R: throttle `indices.recovery.max_bytes_per_sec`, "Defaults to
  `40mb`" [index-recovery-settings.md:24].
- How far behind. R: "Each shard copy that might need operations to be
  replayed must first create a shard history retention lease"; "The
  expiry time of a retention lease defaults to 12h"; "If a shard copy
  recovers after its retention lease has expired then Elasticsearch
  will fall back to copying the whole index"
  (https://www.elastic.co/docs/reference/elasticsearch/index-settings/history-retention).
- Consistency. R: a shard is searchable only after "recovery
  finalization marks the shard as `STARTED`" [Guide:2203-2204].
- Cost: the primary does the work, unless a snapshot helps.
- Lesson (I): the retention lease is the bound. The source keeps
  history for a follower only for a fixed time, and then the follower
  copies everything. ES keeps the history on the primary. ADR-0027
  keeps it on PostgreSQL through checkpoint and `wal_keep_size`.

### 2.2 OpenSearch: segment replication, remote-backed storage

- R: segment replication "Copy segment files from primary shards to
  replicas instead of indexing each document on every shard copy"
  [osdocs _tuning-your-cluster/index.md:35].
- U: replicas lag the primary by up to a refresh and a copy; segment
  replication backpressure rejects writes when replicas fall too far
  behind. The body of the docs page did not load; not verified.
- U: with remote-backed storage, a new replica downloads segments from
  the object store, not from the primary.
- Lesson (I): ship the built state, not the input log. For Straum,
  ship cells, not rows (ADR-0003 already says the save holds cells).

### 2.3 Cassandra: bootstrap by streaming

- R: streaming is used for "Bootstrapping", "Host Replacement",
  "Rebuild" [cassandra doc/.../architecture/streaming.adoc:7-13].
- R: "the joining node will pick current replicas of the token ranges
  it will become responsible for to stream data from. By default it
  will stream from the primary replica"
  [cassandra .../operating/topo_changes.adoc:37-40].
- R: "Zero Copy Streaming is 5x faster than partitions based streaming"
  [streaming.adoc:47]; `stream_entire_sstables` default `true`.
- R: `auto_bootstrap: false` "may be useful when restoring a node from
  a backup" [topo_changes.adoc:96-98].
- Lesson (I): a joining node streams whole immutable files from peers.
  Straum's save file is such a unit.

### 2.4 Vitess: restore from backup, MySQL CLONE, lag-aware routing

- Bootstrap from object storage. R: "When a tablet starts, Vitess
  checks the value of the `--restore-from-backup` command-line flag";
  then it will "Restore from the most recent backup" and "Start mysqld
  and catch up on replication from the primary"
  [vitessio .../backup-and-restore/bootstrap-and-restore.md:10,
  creating-a-backup.md:237-238].
- Bootstrap from a peer. R: "MySQL CLONE ... transfer data directly
  from a running MySQL server (the \"donor\") ... without staging in
  object storage. ... lets the recipient start replicating from a
  position close to the donor's current state."
  [mysql-clone.md:6]. `--restore-with-clone` is "Mutually exclusive
  with `--restore-from-backup`" [mysql-clone.md:93].
- Routing by lag. R: vtgate `--discovery-low-replication-lag` "default
  30s" and `--discovery-high-replication-lag-minimum-serving` "default
  2h0m0s"; `--min-number-serving-vttablets` "default 2"
  [vtgate/_index.md:73-74,143]. "if too many replicas exceed this
  threshold, then vtgate will send queries to the ones that have the
  least lag" [configuration-basic/vtgate.md:79].
- Consistency. R: replica reads "can be stale depending on replica
  lag"; read-after-write needs the primary
  [overview/scalability-philosophy.md:40-45]. R: session variables
  `read_after_write_gtid` and `read_after_write_timeout` exist
  [concepts/query-rewriting.md:101-102]. U: vtgate makes the replica
  wait for that GTID before the read.
- Lesson (I): two bootstrap sources behind one switch, a lag rule that
  never removes the last replicas, and a position token with a timeout.

### 2.5 Zero (Rocicorp): one replication manager, many view-syncers

- Mechanism. R: "One _replication-manager_: bridge between the Postgres
  replication stream and view-syncers"; only it "Owns replication slot";
  view-syncers "Restores from backup: Required"; "Number deployed: 1"
  manager, "N" view-syncers [zerodocs self-host.mdx:9-21].
- Change log. R: `ZERO_CHANGE_DB` stores "recent replication log
  entries, in order to sync multiple view-syncers without requiring
  multiple replication slots on the upstream database"
  [zero-cache-config.mdx:161]. The log is purged up to a watermark that
  the Litestream backup has reached ("watermark up to which it is safe
  to purge change log records", [zero-cache-config.mdx:483-484]).
- Bootstrap. R: `ZERO_LITESTREAM_BACKUP_URL` is required on the manager
  "so view-syncers can reserve snapshots" [zero-cache-config.mdx:350].
  A view-syncer restores the SQLite replica from the bucket and then
  subscribes to the manager at the backup's position. (I, from the
  table and "reserve snapshots".)
- Slow followers. R: `ZERO_CHANGE_STREAMER_FLOW_CONTROL_SLOW_SUBSCRIBER_GRACE_PERIOD_SECONDS`,
  default `30`: the time a subscriber "may continuously miss the
  consensus timeout ... before Zero disconnects it and instructs it to
  restart" [zero-cache-config.mdx:192-202]. Back pressure buffer
  `ZERO_CHANGE_STREAMER_BACK_PRESSURE_LIMIT_HEAP_PROPORTION`, default
  `0.04` of the heap [zero-cache-config.mdx:166-180].
- Failure. R: "If the replica is missing or a litestream restore fails,
  the replication-manager will resync the replica from upstream on the
  next start." [self-host.mdx:754-757]
- Deploy order. R: "1. Upgrade replication-manager and wait for it to
  start up. 2. Upgrade view-syncers" [self-host.mdx:814-817].
- Routing. R: the Kubernetes example uses `sessionAffinity: ClientIP`
  on the view-syncer Service [self-host.mdx:734]. "Two instances can
  end up doing redundant hydration/advancement work for the same
  `clientGroupID`" [self-host.mdx:810].
- Cost: one slot; a bucket; a change DB in PostgreSQL; a second
  Deployment.
- Lesson (I): the closest match to idea (b) of Straum. Note that Zero
  keeps its bounded change log in a database and its snapshot in a
  bucket. Straum would keep both in the leader's memory.

### 2.6 Electric: one active instance, advisory lock, offsets

- R: "Electric is designed to run as a **single active instance** per
  replication stream" and uses the advisory lock of 1.1
  [upgrading.md:14-16].
- R: clients page with an `electric-offset` header and send it back as
  `offset` [electric website/docs/sync/api/http.md:80].
- R: after a crash with a temporary slot, "clients connected to old
  shapes will receive `409` (must-refetch) responses, requiring a full
  resync" [electric website/docs/sync/api/config.md:191].
- Lesson (I): an offset is only valid against one log. When the log
  changes (new slot, new instance), the server must say so (409) and
  the client starts again. Straum LSNs come from PostgreSQL, so they
  stay valid across replicas and restarts while the system identifier
  and timeline stay the same.

### 2.7 Litestream: restore in an init container

- R: "`-if-db-not-exists` Returns exit code of 0 if the database
  already exists"; "`-if-replica-exists` Returns exit code of 0 if no
  backups are found" [litestreamio content/reference/restore.md:53-57].
- R: since 0.5.6, `replicate -restore-if-db-not-exists` restores
  before replication starts [reference/replicate.md:239-240].
- R: the Kubernetes guide uses a StatefulSet with one replica:
  "Litestream does not currently support multiple live replicas"
  [guides/kubernetes/index.md:99-106].
- Lesson (I): the init container pattern is "restore if absent, else
  go on, and never fail the pod for a missing backup". Straum has the
  same rule: doubt gives a full load.

### 2.8 Prometheus and Thanos: no state transfer at all

- R: Thanos Querier "pulls the data from both replicas, and deduplicate
  those signals, filling the gaps"; "A fixed single or multiple replica
  labels must be chosen" [thanos docs/components/query.md:46,58].
- U: each Prometheus of an HA pair scrapes on its own. A new one starts
  empty and has no history until it scrapes.
- Lesson (I): "N independent replicas, merge at read" is a valid
  design when each replica can rebuild alone. For Straum it is the
  baseline: N pods, N slots, N full loads.

### 2.9 CockroachDB: follower reads and closed timestamps

- R: "a closed timestamp is a promise by the range's leaseholder to its
  follower replicas that it will not accept writes below that
  timestamp" [crdbdocs v26.2/architecture/transaction-layer.md:126].
- R: `kv.closed_timestamp.target_duration` "with the default value of
  `3s`" [v26.2/advanced-changefeed-configuration.md:64].
- R: exact staleness reads "at least 4.2 seconds in the past"; bounded
  staleness reads use "a dynamic, system-determined timestamp"
  [v26.2/follower-reads.md:27-28,45].
- Lesson (I): a follower answers only at a time it knows is closed.
  Straum's "closed time" is `caught_up`: every commit up to it is
  applied.

### 2.10 Aurora: shared storage replicas

- R: "This lag is usually much less than 100 milliseconds"; "up to 15
  Aurora Replicas"
  (https://docs.aws.amazon.com/AmazonRDS/latest/AuroraUserGuide/Aurora.Replication.html).
- R: local write forwarding with `apg_write_forward.consistency_mode`
  `SESSION` (default), `EVENTUAL`, `GLOBAL`, `OFF`; "As you increase
  the consistency level, your application spends more time waiting for
  changes to be propagated to read replicas"
  (https://docs.aws.amazon.com/AmazonRDS/latest/AuroraUserGuide/aurora-postgresql-write-forwarding-configuring.html).
- Lesson (I): the reader waits for a position. The client chooses the
  level per session.

### 2.11 Materialize: real-time recency and bounded staleness

- R: default isolation `strict serializable`; `real_time_recency`
  default `false`; `real_time_recency_timeout` default `10s`
  [materialize doc/user/content/headless/configuration-parameters.md:12,60-61].
- R: with real-time recency, a query includes "at least all data
  visible to Materialize in any external source"; e.g. after an INSERT
  into PostgreSQL "all of your real-time recency queries will include
  the just-written data" [serve-results/isolation-level.md:109-120].
- R: bounded staleness: "If sufficiently fresh data is unavailable, the
  query immediately returns an error (`SQLSTATE 40001`) rather than
  blocking" [releases/_index.md:1454].
- Lesson (I): two client choices: "wait for fresh, with a timeout" and
  "fail fast if staler than X". Both fit a header on `POST /ask`.

### 2.12 Neon: replicas at an LSN

- R: "the read replica maintains a \"replay LSN\" ... The replica can
  lag behind the primary"; "the safekeepers must be able to regurgitate
  the original WAL as far back as the replay LSN of any running read
  replica" [neon docs/rfcs/036-physical-replication.md:118-130].
- U: the pageserver answers GetPage@LSN and waits until it has the WAL
  up to that LSN, with a timeout.
- Lesson (I): a WAL relay (idea (c)) must keep WAL back to the slowest
  reader. That is the unbounded growth that the maintainer forbids,
  unless the relay drops a reader past a bound.

### 2.13 Read-position tokens elsewhere

- R, Cosmos DB: "After every write operation, the client receives an
  updated Session Token ... If the replica against which the read
  operation is issued contains data for the specified token (or a more
  recent token), the requested data is returned. If the replica doesn't
  contain data for that session, the client retries the request against
  another replica" (https://learn.microsoft.com/en-us/azure/cosmos-db/consistency-levels).
- R, PostgreSQL 19 (tag `REL_19_0` has `doc/src/sgml/ref/wait.sgml`;
  `REL_18_0` does not): "WAIT FOR LSN 'lsn' [ WITH ( option [, ...] ) ]"
  with `MODE` `standby_replay` (default), `standby_write`,
  `standby_flush`, `primary_flush`, and `TIMEOUT`, `NO_THROW`;
  "On timeout, an error is emitted unless NO_THROW is specified"
  [pg doc/src/sgml/ref/wait.sgml:24-60]. Azure Flexible Server 18 does
  not have it (I).
- R, pgpool-II `delay_threshold`: "If the delay exceeds this configured
  level, Pgpool-II stops sending the SELECT queries to the standby
  server and starts routing everything to the primary server ... until
  the standby catches-up" [pgpool doc/src/sgml/stream-check.sgml:203-212].

## 3. Read routing when replicas have different lag

Straum today (R, docs/src/asks.md:257-290): a client that wants its own
write reads `pg_current_wal_lsn()` after its commit, polls `GET /status`
until `caught_up` is at or past it, then asks. "Send the status read and
the ask to the same Straum. Each Straum follows its own replication slot,
so one Straum can be behind another." Each answer carries `Straum-LSN`,
"The LSN the answer reflects" (crates/straum-http/openapi.json:313).

Behind a Service with N replicas, the status read and the ask can go to
two pods. Options, from cheapest (I):

1. **Sticky by client IP.** `sessionAffinity: ClientIP`, R: default
   timeout "10800, which works out to be 3 hours"
   [website reference/networking/virtual-ips.md:413-415]. No code. It
   gives monotonic reads while the pod lives. It breaks at a deploy and
   behind a NAT or a proxy that hides the client IP (U for the proxy
   case on AKS).
2. **Server-side wait on a token.** The ask carries an optional header,
   for example `Straum-After: 0/1A2B3C8`. The pod waits until its
   `caught_up` is at or past it, at most a bound (Materialize uses 10 s;
   PostgreSQL 19 a client `TIMEOUT`). Past the bound it answers 503
   with `Retry-After`, as Electric does for new shapes. The client or
   the load balancer retries, maybe on another pod. This removes the
   "same Straum" rule. It is correct across pods because LSNs come from
   one PostgreSQL. A wait holds no lock and no slot, but it must count
   in the ask limits so that waits cannot use all turns.
3. **Monotonic reads with the same header.** The client sends the
   `Straum-LSN` of its last answer. A pod whose applied LSN is below it
   waits. Note the two meanings (I): for "my write", compare
   `caught_up` (WAL position) with `pg_current_wal_lsn()`; for "not
   older than my last answer", compare the applied LSN with the last
   `Straum-LSN`. `Straum-LSN` can stay below a WAL position on a quiet
   database (asks.md:283-285), so the first case must use `caught_up`.
4. **Fail fast on staleness.** A header such as `Straum-Max-Lag: 2s`
   gives 503 at once when the pod is staler (Materialize bounded
   staleness). Optional; `--max-lag` readiness covers most of it.
5. **Lag-aware load balancing.** vtgate and pgpool-II drop lagging
   replicas. In Kubernetes the readiness probe does this. Keep the
   Vitess rule in mind: do not drop the last replicas. Straum could keep
   `/readyz` true while lag is under a hard bound, and use the soft
   bound only in a header.

## Patterns

Each pattern has a name, the systems that use it and the fit for a
single Rust binary with no extra infrastructure (fit: yes, partly, no).

| Pattern | Seen in | Fit | Why (I) |
| --- | --- | --- | --- |
| P1 Independent replicas | Prometheus HA, Electric "separate storage" | yes | Zero code. N slots, N WAL senders, N full loads. Baseline. |
| P2 Seed from peer, then catch up from source | ES peer recovery, Vitess CLONE, Cassandra bootstrap | yes | Headless Service plus one HTTP route. Physical stream only (ADR-0027 Q8). |
| P3 Seed from object store, then catch up | Litestream, Zero, Vitess backup, ES `use_snapshots` | partly | Needs a bucket and credentials. Useful when no peer is up. |
| P4 Fresh snapshot on request | ES (source flushes a commit), Vitess CLONE | yes | Peer serializes cells now. The WAL window starts at the request. |
| P5 Retention bound with fallback to full copy | ES lease 12 h, Zero slow-subscriber reset 30 s, PostgreSQL `wal_keep_size` | yes | Every log for followers has a size or time bound. Past it: reseed. |
| P6 Single active reader, many followers | Zero replication-manager, Electric lock | partly | One WAL sender. Needs a commit stream and a bounded ring in Straum. |
| P7 Lock in the source of truth | Electric advisory lock | yes | No RBAC, no token. Released with the connection. |
| P8 Kubernetes Lease election | client-go, controllers | partly | Needs RBAC, token, crate. No fencing. |
| P9 Fencing by epoch or conditional write | Kleppmann token, Blob `If-Match` | yes | Only for a shared write. Followers check LSN order and system id. |
| P10 Surge handoff | ES relocation, Electric read-only window | yes | `maxSurge: 1, maxUnavailable: 0` and P2 from the old pod. |
| P11 Readiness on lag | Vitess, pgpool-II, Straum `--max-lag` | yes | Exists. Add the "do not drop the last replicas" rule. |
| P12 Consistency token with wait | Cosmos session token, Vitess GTID, Materialize, PG 19 `WAIT FOR LSN` | yes | One request header and a bounded wait. |
| P13 Sticky sessions | Zero, Electric (separate storage) | yes | Config only. Weak; breaks at each deploy. |
| P14 Must-refetch on log change | Electric 409 | yes | If system id or timeline changes, tokens are void: answer 409. |
| P15 Disruption and spread | PDB `AlwaysAllow`, spread with `pod-template-hash` | yes | Chart values only. |

A shape for Straum that uses only "yes" rows (I):

1. Now: P1 plus P11, P12, P15 in the chart and HTTP. This gives read
   capacity and HA at the cost of N slots and N full loads.
2. Next: P2 plus P4 for the physical stream. A new pod asks a ready
   peer from `straum-peers` for a fresh snapshot, runs the ADR-0027
   checks, and resumes with its own temporary slot. No COPY. Each pod
   still holds one WAL sender. On Azure this waits for the open
   question on physical streams from outside (ADR-0027, Q6).
3. Later, only if WAL senders or decode load are the limit: P6 with P7,
   P5 and P9. One pod holds the lock and the slot; peers seed (P2) and
   then follow its commit stream from a bounded ring. A follower past
   the ring reseeds. If the leader goes, a follower takes the lock and
   resumes from its own redo point, or loads in full.

## Open questions

1. Can a temporary physical slot be the lock (fixed name) on Azure
   Flexible Server, and how fast does the server drop it after a
   half-open connection? Not tested.
2. Does a pgBouncer or Azure built-in pooler sit between AKS and the
   server? A session advisory lock needs a direct connection (I).
3. How large is a fresh snapshot of cells, and how long does it take to
   make and send while the peer still answers asks? This sets the seed
   time against the WAL window of 29 to 39 min (ADR-0027 Q5).
4. Does a follower need the checkpoint redo point from the leader, so
   that it can take over the stream later without a full load? In
   physical mode the leader can see each checkpoint record (I).
5. What bound for a server-side wait, and does a wait count as a turn
   of the ask limits?
6. Should `/readyz` drop on soft lag at all with N replicas, given the
   "all lag at once" outage (finding 9)?
7. U: does the AKS ingress or load balancer in use keep the client IP,
   so that `ClientIP` affinity works?
8. U: kube-rs leader election crates: maturity and fencing. Not checked,
   because P7 looks better.

## Sources (commits read)

| Key | Repository | Commit |
| --- | --- | --- |
| website | https://github.com/kubernetes/website | `91e8a7cbcdccfc9139b4fcd967b16710e3fb7f50` |
| clientgo | https://github.com/kubernetes/client-go | `f4fb76c425de18668ddabaf38d41fb598a0c3334` |
| es | https://github.com/elastic/elasticsearch | `8524ff79a7e4d6da6b092cfd5f567eaa0e6a5764` |
| osdocs | https://github.com/opensearch-project/documentation-website | `b9948f2de283d87520c739fbc235e5036f389fc2` |
| litestreamio | https://github.com/benbjohnson/litestream.io | `2869a56bccea5bed53729865c41b7d0f32072fcb` |
| cassandra | https://github.com/apache/cassandra | `51b08ca49eb852130daf691146ecada169d0fef2` |
| electric | https://github.com/electric-sql/electric | `3f9809fb0bd894cb74470d434749673492ad7acf` |
| zerodocs | https://github.com/rocicorp/zero-docs | `b8e0d5c15b4f5a9e571a36633af672cb2b313346` |
| thanos | https://github.com/thanos-io/thanos | `a260a9bb741ef9c01e25be085fc6813cce99f3a4` |
| materialize | https://github.com/MaterializeInc/materialize | `eb11034fc89d49cb7072659bcc4ebc375b9b4178` |
| neon | https://github.com/neondatabase/neon | `fa504217c61bbcaf5c512d75830564541f917f8f` |
| pg | https://github.com/postgres/postgres | `1badb997dd37fde56b07138ac4f9479978a3c2d9` |
| pgpool | https://github.com/pgpool/pgpool2 | `fd0d75192a087de520a1dbdef5be4b0c60a17035` |
| crdbdocs | https://github.com/cockroachdb/docs | `27e64c5d4481a3c888f8f1f61c540fcba37e0594` |
| vitessio | https://github.com/vitessio/website | `cfc7a2aa468f2a123b1afbabeb5221344419d076` |

A citation [KEY path:line] means `<repository>/blob/<commit>/path`.
Examples:
- https://github.com/kubernetes/client-go/blob/f4fb76c425de18668ddabaf38d41fb598a0c3334/tools/leaderelection/leaderelection.go
- https://github.com/elastic/elasticsearch/blob/8524ff79a7e4d6da6b092cfd5f567eaa0e6a5764/docs/internal/DistributedArchitectureGuide.md
- https://github.com/rocicorp/zero-docs/blob/b8e0d5c15b4f5a9e571a36633af672cb2b313346/contents/docs/self-host.mdx
- https://github.com/electric-sql/electric/blob/3f9809fb0bd894cb74470d434749673492ad7acf/website/docs/sync/guides/upgrading.md

Not read in full: the OpenSearch segment replication body (the page did
not load), the AWS pages beyond the parts quoted, kube-rs.
