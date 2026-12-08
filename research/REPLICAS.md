# Replicas: more than one Straum (2026-12-08)

Research for the question "how do we run more than one Straum pod".
No decision. This page is the synthesis.

Status: parked on 2026-12-08 (ROADMAP.md, "More than one Straum"). No
measurement shows a need yet. One pod has no measured ask limit, and
one load for each deploy is a small load on PostgreSQL. Without
replicas, a deploy loads in full and asks get no answer until the new
pod is ready. Build step 1 (section 4) first when the need comes. Two
cheap checks come before that: `straum check --wal physical` on the
Azure test server, and the ask rate of one pod. The reports in
`research/replicas/` hold the sources, quotes and URLs:

- `bootstrap.md`: a new replica from a snapshot plus a log tail (Redis,
  Raft, Kafka Streams, Flink, ClickHouse, Materialize, RisingWave,
  Feldera, ReadySet, Litestream, LiteFS).
- `fanout.md`: one PostgreSQL change stream to many nodes (Zero,
  Electric, PowerSync, Supabase Realtime, Debezium, Sequin, Neon).
- `postgres.md`: the PostgreSQL side of N readers, at REL_18_STABLE
  `36e2211`, and Azure Flexible Server.
- `k8s.md`: Kubernetes patterns, leases, peer seeding, read routing.
- `ivm.md`: how IVM and streaming engines ingest once and serve many.

Marks: R = read in a primary source, U = not verified, I = inference.
Sub-agents wrote the reports. The Azure numbers in section 1 were
fetched again and checked for this page. Check other quotes on their
page before you copy them into an ADR.

## 1. What N pods cost PostgreSQL today

- Each pod does a full COPY of each spec table, with a snapshot held
  for the load. This is the largest cost.
- Each pod holds one WAL sender and one temporary slot. A full pool
  fails the connection with 53300, "number of requested standby
  connections exceeds max_wal_senders" (R, postgres.md section 3).
- Azure PG 18: `max_wal_senders` default 10, allowed 5-100, static.
  "If you enable high availability, you need a minimum of 4
  `max_wal_senders`" (R,
  [Azure](https://learn.microsoft.com/en-us/azure/postgresql/parameters/parameters-replication-sending-servers)).
  The same page also says "2 (if HA is enabled)" for the floor of the
  setting. So HA takes 2 or 4 WAL senders; the page does not agree with
  itself (R).
- Azure PG 18: `wal_keep_size` is 400 (MB), allowed 400, read-only (R,
  same page). `max_slot_wal_keep_size` is -1, read-only (R).
- A logical WAL sender decodes all WAL itself. Azure: "Each worker has
  to decode the entire WAL". A physical one is "bounded by network
  bandwidth first" (R, same page; R, postgres.md section 1-2).

So the COPY per pod is the first problem, and WAL senders the second.
The connection count itself does not matter much.

## 2. What other systems do

- Every system that reads PostgreSQL uses one slot per source and fans
  out inside the system: Materialize, RisingWave, ReadySet, Epsio,
  Zero, Electric, PowerSync, Supabase Realtime, Sequin (R, ivm.md,
  fanout.md). None gives each serving node its own slot.
- They fan out decoded, commit-ordered changes keyed by LSN, not raw
  WAL. Only Neon fans out raw WAL, with its own Paxos WAL service
  (safekeepers) (R, fanout.md finding 1).
- A new replica starts from a snapshot tagged with one exact log
  position, then reads the log after it. Redis (replid, offset), Raft
  (lastIncludedIndex, term) and LiteFS (TXID) do this (R, bootstrap.md).
  The save file already holds (system id, timeline, redo, LSN).
- The log tail is bounded by size, count or time, never by the
  slowest reader. A reader that falls off gets a full resync from a
  peer or from storage, not from the source: Redis `repl-backlog-size`,
  etcd 5000 entries, ClickHouse `max_replicated_logs_to_keep`, Zero
  drops a slow subscriber after 30 s (R, bootstrap.md, fanout.md).
- Zero is the closest match. One replication-manager owns the slot.
  It exists "in order to sync multiple view-syncers without requiring
  multiple replication slots on the upstream database". View-syncers
  restore a backup, then subscribe from its watermark. A watermark that
  is too old gives a "terminal rejection" and a fresh restore (R,
  fanout.md section 1).
- The single reader is a lock or a lease, never consensus. Electric
  takes `pg_advisory_lock` on its replication connection (R,
  fanout.md finding 4).
- Read-your-writes is always "wait until my LSN or offset": Redis
  WAIT, Electric txid, Vitess `read_after_write_gtid`, Cosmos DB session
  tokens, PostgreSQL 19 `WAIT FOR LSN` (R, fanout.md, k8s.md).

## 3. Why this fits Straum

- Cells are a function of the spec and an LSN. Two pods at the same LSN
  give the same answer (I). PowerSync and Electric need sticky clients
  because their state is per client. Straum does not.
- Straum writes nothing shared. Two pods that both think they lead
  cost one extra WAL sender, and give no wrong answer (I, k8s.md
  finding 1). So a loose lock is enough, and fencing is not necessary.
- LSNs are one offset space for all pods on one system id and timeline.
  A follower can resume at its LSN from any leader that holds it (I).

## 4. Options in order

### Step 1: a new pod seeds from a peer

A new pod gets a save from a ready peer over HTTP, on the health port.
Then it streams from PostgreSQL itself. This is Elasticsearch peer
recovery, Vitess clone and Zero's restore-then-subscribe (R, k8s.md
finding 3).

- Physical stream: as ADR-0027, at the peer's redo point. The peer
  makes a fresh save on request, so the WAL window starts at the
  request, not at the last `--save-every` (I).
- Logical stream (I, fanout.md finding 6): make the temporary slot
  first, at its consistent point S. Then ask the peer for a save at
  LSN L, with L >= S. Load the cells and skip each commit at or below L.
  This needs no permanent slot and no old WAL, so it also works where
  a logical resume cannot. ivm.md finding 6 says step 1 cannot work on
  a logical stream. That holds for an old save file, not for a save
  made after the slot.
- It removes the COPY of each new pod. It keeps one WAL sender per pod.
- A surge deploy seeds the new pod from the old pod. Then a deploy has
  no full load and no answer gap, without `save.persistent` (I).
- If no peer answers, or a check fails, the pod loads in full as today.

### Step 2: one leader, followers stream its commits

The leader holds the only slot. It keeps a ring of decoded `Commit`s,
bounded in bytes, keyed by LSN. A follower seeds as in step 1, but from
the leader, then streams commits after its LSN from the leader, not
from PostgreSQL. A follower past the ring end takes a fresh save from
the leader again. This is Redis PSYNC and Zero's change-streamer (R
for those; I for Straum).

- One WAL sender for N pods. PostgreSQL sees one Straum.
- A follower is a `Source` adapter (`open`, `resume`, `next_commit`).
  The writer and the store do not change (I). The adapter is
  synchronous, so its place needs an `ALLOWED` change and an ADR.
- The leader is a lock on Straum's own connection, for example
  `pg_advisory_lock` as Electric does. No Kubernetes RBAC, no Lease
  (k8s.md finding 2).
- Leader loss: followers keep serving and their lag grows. A new
  leader resumes the physical stream from its own save (ADR-0027). On
  the logical stream it seeds as in step 1 from a follower after its
  slot is made, so no pod loads from PostgreSQL (I).

### Not recommended

- A raw WAL relay (c). It needs the server side of the replication
  protocol in Straum, works only for the physical stream, and keeps
  the COPY per pod. Step 2 removes the WAL senders at a smaller cost.
- Reading from a standby (d). PostgreSQL allows a physical stream from
  a cascading standby, and logical decoding on a standby since 16 (R,
  postgres.md findings 6, 9). But `pg_current_wal_lsn()`,
  `pg_log_standby_snapshot()` and `CHECKPOINT` act differently there,
  so the physical path needs changes (R, postgres.md finding 7). It
  moves load off the primary but keeps N loads and N WAL senders.
- A Lease from `coordination.k8s.io`. client-go says "This
  implementation does not guarantee that only one client is acting as a
  leader" (R, k8s.md section 1.1), and the PostgreSQL lock is simpler.

## 5. Kubernetes and read routing

- Keep the Deployment with `maxSurge: 1, maxUnavailable: 0`. A
  StatefulSet deletes a pod before it makes the new one (R, k8s.md
  finding 5).
- With 2 or more pods, add a PodDisruptionBudget and a topology spread
  (k8s.md finding 6).
- Readiness on lag has a trap: a stall of PostgreSQL makes every pod
  not ready at once, and the Service has no endpoints. Vitess keeps
  `min_number_serving_vttablets` serving (R, k8s.md finding 9).
- An ask with an optional minimum LSN, which waits up to a time and
  then gives 503 with `Retry-After`, gives read-your-writes on any pod.
  This is the "after" item of ROADMAP.md (I).

## 6. Open questions

1. What is the goal: read capacity, high availability, or deploys
   without a gap? Step 1 serves deploys and less load. Step 2 serves
   WAL senders and decode cost.
2. Does Azure allow `--wal physical`? postgres.md finding 8 says the
   28000 refusal came from `replication=true`, and Straum connects with
   `replication=database`, which `pg_hba` matches by database name (R
   for PostgreSQL, I for Azure). Run `straum check --wal physical`
   against the Azure test server.
3. How long does a save of the real store take to send and decode?
   The decode baseline is 0.24 GB/s on the cost store (rekal, 2026-12-07,
   `just cost-bench`). A seed is useful only if it is faster for
   PostgreSQL than a COPY, which ADR-0027 already says it is.
4. How large is the commit stream in bytes for each second of WAL? This
   sizes the ring of step 2. Not measured.
5. When the leader is gone, do followers keep serving with a lag
   header, or stop (ADR-0009)?
