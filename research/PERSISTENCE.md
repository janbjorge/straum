# Persistence: a restart without a full load, and state on disk (2026-12-07)

jb asked for research before any design. This note has two goals and
one rule:

- **G1.** A restart of Straum does not load every table again.
- **G2.** A very large state can keep a part of its cells on disk.
- **R0.** PostgreSQL stays the source of truth. Straum never answers
  from saved state that can differ from PostgreSQL. A doubt gives a
  full load.

[persistence/MODEL.md](persistence/MODEL.md) shows the parts, the
LSNs, the rules and the start on one page. It also gives the results
of a model that checks each rule. This note gives the findings and
what follows from them. It does not make a decision. A decision goes
in an ADR, and it changes ADR-0007, ADR-0009, ADR-0010 and ADR-0012
(section 7). Section 10 places each part in the crates of
ADR-0002, with a test for each layer.

Tags as in [README.md](README.md): **R** read at the source, **U**
unverified, **I** inference. The six reports in
[persistence/](persistence/) hold each quote with its URL. This page
names the report and the section. Parallel research agents wrote the
reports on 2026-12-07. A script fetched ten important quotes again and
found each one in the page text (section 8). Nobody checked the other
quotes again.

## 1. Where Straum is today

- Each start makes a TEMPORARY logical slot or a temporary physical
  slot. It loads each table with binary `COPY` in the exported
  snapshot. Then it streams from the consistent point of the slot
  (ADR-0007, ADR-0008).
- Each failure ends the process with exit 1. The next start loads
  again. "Straum has one recovery path: a new start" (ADR-0009).
- Straum keeps nothing on disk. The root filesystem is read-only
  (ADR-0010, ADR-0012). We built a spill of cold buckets, and removed
  it on 2026-11-16 (`0e9f12cc`) before an adapter shipped.
- The store is one `Arc<RwLock<State>>`
  (`crates/straum-app/src/app.rs:54`). The writer takes the write lock
  for each commit.
- The Deployment rolls with `maxSurge: 1` and `maxUnavailable: 0`
  (`deploy/helm/straum/templates/deployment.yaml`). The new pod loads
  beside the old pod. So a deploy has no gap in answers today. A
  deploy costs a full load on the primary and the time of that load.

**The size of the problem (I, from measured numbers).** Six months of
taxi trips, 20.3 million rows, loaded in about 22 s
([POSTGRESQL.md](POSTGRESQL.md) section 2). That is about 0.92 million
rows a second. At the same rate, `python3` gives 1,084 s (18 minutes)
for 10^9 rows. Nobody measured a table of that size. The rate also
changes with the column count and with the server. Measure the target
size before a design accepts a cost (section 6, item 1).

## 2. G1: a restart without a full load

### 2.1 A resume must have a permanent slot

- **R** "Temporary slots are not saved to disk and are automatically
  dropped on error or when the session has finished"
  (protocol-replication.html, pg.md 1, cdc.md 1).
- **I** Saved cells at LSN L are of no use if PostgreSQL does not keep
  the WAL after L for this consumer. Only a permanent slot keeps it.
- **R** Each system that resumes from PostgreSQL uses a permanent
  slot: Debezium, Materialize, RisingWave, Feldera, ReadySet and
  Electric (cdc.md 1-8). Electric with a temporary slot must do "a full
  resync" (cdc.md).

### 2.2 The cost of a permanent slot is on the primary

A temporary slot ends with Straum. A permanent slot stays when Straum
is down, and the watchdog of ADR-0009 does not run then.

- **R** The slot keeps WAL and `catalog_xmin` with no limit while
  `max_slot_wal_keep_size` is -1, its default. A `catalog_xmin` that
  stays can cause a wraparound stop (pg.md 3).
- **R** A slot can become invalid: `wal_status = lost`, with
  `invalidation_reason` `wal_removed`, `rows_removed`,
  `wal_level_insufficient` or `idle_timeout` (pg.md 3).
- **R** PostgreSQL 18 adds `idle_replication_slot_timeout`. It
  invalidates a slot that "remained inactive ... for longer than this
  duration". Its default is 0, which is off (pg.md 3.5). It applies to
  each slot, logical or physical, that has a `restart_lsn` and is not
  in use. A synced slot on a standby is the exception (9.4).
- **R** Azure Flexible Server: a user cannot change
  `max_slot_wal_keep_size` from -1. Azure drops an unused logical slot
  when the storage goes above a limit that Azure does not give. The
  server becomes read-only at 95% storage or below 5 GiB free (pg.md
  8.1, 8.2).
- **U** We do not know if a user can set
  `idle_replication_slot_timeout` on Azure (pg.md, not checked).
- **R** On Cloud SQL, a user can set `max_slot_wal_keep_size` from
  100 GiB to 10,240 GiB (pg.md 8).
- **I** The worst case: an operator removes Straum (`helm uninstall`),
  or Straum stays in a crash loop, and its slot stays. On Azure the WAL
  grows until the server becomes read-only, or until Azure drops the
  slot. Today a temporary slot makes this case impossible.

### 2.3 Slots and failover

- **R** A slot survives a promotion only if it has `FAILOVER`, on
  PostgreSQL 17 and newer, with `sync_replication_slots` and
  `hot_standby_feedback` on. A temporary slot cannot be a failover
  slot (pg.md 4, 9.2).
- **R** Azure HA also fails over for planned maintenance. Without
  `FAILOVER`, the failover removes the slot, and a full load follows
  (pg.md 8).
- **U** RDS Multi-AZ and Aurora: the documents that we found do not
  tell what a normal failover does to a slot (pg.md 8).
- **I** So a full load stays necessary on each managed service. G1
  removes the usual full load, not every full load.

### 2.4 The one pattern of every system

- **R** The subscriber of PostgreSQL writes the source LSN into the
  local commit record. "That allows to recover the precise replayed
  state after crash recovery; without requiring synchronous commits"
  (`origin.c` at REL_18_STABLE 88c77859, pg.md 2).
- **R** ReadySet writes the offset in the same RocksDB write batch as
  the rows "to maintain atomicity". RisingWave and Feldera keep the
  offset in their checkpoint (cdc.md 2).
- **R** Feldera: "the replication slot advances only past changes that
  a Feldera checkpoint contains". RisingWave, ReadySet, Electric and
  Flink CDC use the same rule (cdc.md 3).
- **R** arXiv 2608.00501, Andreakis 2026, "Machine-Checked Dual-Write
  Recovery from a Commit Log", proves that a recovery from the state of
  the source alone is impossible. An "authoritative, complete, and
  current sink acceptance record" is sufficient (cdc.md 9).
- **R** HyPer, Hekaton, SiloR, CALC and Cao et al. 2011 all recover in
  the same way (ckpt.md 1). They load the last complete checkpoint.
  Then they replay the log from the position in that checkpoint.

**I** For Straum this gives three rules:

1. Write the cells and the LSN of the last applied commit in one
   atomic file.
2. Confirm (flush feedback) no LSN after the LSN of the last durable
   file. Today the stream confirms what it has read (ADR-0009,
   `crates/straum-pg/src/report.rs`). That rule changes.
3. At a resume, send the saved LSN to `START_REPLICATION`. The server
   then sends no commit whose record starts before that LSN (9.1).
   Also skip each commit at or below the saved LSN, as the
   documentation tells a client. That check is one comparison. It
   also covers a change of the server code.

### 2.5 The server moves a start LSN forward with no error

- **R** `START_REPLICATION ... LOGICAL` starts "at either WAL location
  XXX/XXX or the slot's confirmed_flush_lsn ..., whichever is greater"
  (protocol-replication.html, fetched again and matched). The server
  logs one LOG line and nothing more (`logical.c` 651-669, pg.md 1).
  Debezium tells the same for "Postgres 15 and newer" (cdc.md 5).
- **R** "The current position of each slot is persisted only at
  checkpoint, so in the case of a crash the slot might return to an
  earlier LSN, which will then cause recent changes to be sent again"
  (logicaldecoding-explanation.html, fetched again and matched).
- **I** So a `confirmed_flush_lsn` above the saved LSN shows a gap, and
  Straum must load in full. A `confirmed_flush_lsn` at or below the
  saved LSN is normal, and rule 3 removes the repeats.
- **R** The `confirmed_flush` of a logical slot goes to disk at each
  checkpoint (`CheckPointReplicationSlots`, `slot.c:2330-2381` at
  0f3b42ce806). A shutdown checkpoint writes it only when it moved.

## 3. R0: PostgreSQL stays the source of truth

### 3.1 Events that make saved state differ from PostgreSQL

From correctness.md section 1 and pg.md 5. "Seen" tells if a resume
can find the event.

| Event | Seen? | How |
| --- | --- | --- |
| Point-in-time restore, promotion | Yes | A new timeline in `IDENTIFY_SYSTEM` (R). |
| `pg_upgrade` | Yes | A new `systemid`: `pg_upgrade` never sets it, so the new cluster keeps the one of its initdb (R, 9.3). From 17, `pg_upgrade` makes the slots again (R). |
| Slot dropped, made again or invalidated | Yes | `pg_replication_slots`: no row, an `invalidation_reason`, or a `confirmed_flush_lsn` above the saved LSN (R). |
| Table rewrite (`VACUUM FULL`, `CLUSTER`, `ALTER ... TYPE`) | Logical: yes. Physical: only with a check. | PostgreSQL does not decode a rewrite as row changes (R). Compare `pg_class.relfilenode` (I). |
| `SET UNLOGGED` | Only with a check | PostgreSQL never decodes an unlogged table (R, `rel.h` 741-753). Compare `relpersistence` (I). |
| A change of the publication or of `REPLICA IDENTITY` | Only with a check | Compare the publication tables and `relreplident` (I). The start check already reads both. |
| A change of a column or a type | Yes, late | A new Relation message comes before the next DML (R). Compare `pg_attribute` and the type OIDs at the start (I). |
| Restore of a crash-consistent volume or disk snapshot | **No** | The restore keeps the timeline and the slot. Materialize "cannot detect this kind of restore" (R, fetched again and matched). |
| `pg_resetwal` | **No** | It keeps `systemid` when it can read `pg_control`. It makes a new one only when it guesses the control values (R, 9.3). |

- **R** After a crash, a base backup or a point-in-time restore,
  PostgreSQL sets the `pg_stat_user_tables` counters to zero. Version
  18 does the same: "all statistics counters are reset" (monitoring-stats.html, fetched
  again and matched). So these counters cannot show that saved state
  is equal to PostgreSQL.
- **I** A resume cannot see two of the events. We found two options
  for them:
  - A witness row. Straum writes it into PostgreSQL and reads it at
    the start. Straum must then have a grant to write.
  - An operator rule: after a restore, delete the saved state.
- **I** Neither option is free. A third option compares a digest of
  each table at the start. That reads all the tables, which is the
  cost that G1 removes.

### 3.2 A start check, in order (I)

A resume occurs only if each item is true. Any other result deletes
the file, drops the slot and loads in full:

1. The file reads whole: magic, format version, checksum.
2. The spec hash and the Straum format version are equal.
3. `IDENTIFY_SYSTEM` gives the saved `systemid` and timeline.
4. The slot exists, is logical, is in the same database and is valid.
   Its `confirmed_flush_lsn` is at or below the saved LSN.
5. Each spec table has the saved relation OID, `relfilenode`,
   `relpersistence`, `relreplident`, column names and type OIDs. Each
   spec table is still in the publication.
6. Optional: the witness row (3.1).

**I** With this list, the full load is the one path of truth, and the
saved file is a cache that can only skip work. That keeps R0. The list
cannot see the two "No" rows above.

## 4. How to save the state

### 4.1 A consistent copy while the writer runs

- **R** Cao et al. 2011: "Naive-Snapshot synchronously copies the
  entire" state at a point of consistency, and writes it to disk later.
  It costs 2x memory and nothing for each update (ckpt.md 5).
- **R** SiloR did not use incremental checkpoints. With uniform
  updates, "any design ... write a complete checkpoint every time".
  Hekaton and pCALC write deltas. They pay with merge work and a slower
  recovery (ckpt.md 4).
- **R** In SiloR, "log recovery accounts for 90% of recovery time"
  (ckpt.md 2). **I** Frequent files keep the WAL to replay short. They
  also keep the WAL of the slot on the primary short.
- **R** `fork(2)`: the child has one thread and "can safely call only
  async-signal-safe functions" (ckpt.md 6). Redis pays up to 2x memory
  for its snapshot from a fork. **I** Do not use a fork in a tokio
  process with many threads.
- **I** The store is behind one `RwLock`. A write of 2 GiB under the
  read lock stops the writer for that time.
- **I** Buckets are time ranges. ADR-0010 says that most commits touch
  recent buckets, but nobody measured it. If that is true, a file for
  each bucket range is cheap: Straum writes it again only when its
  buckets change.
- **I** SiloR did not use that incremental design for uniform updates.
  We do not know if the updates of Straum are uniform. Measure first.

### 4.2 The durable write

- **R** Write a temp file and `fsync` it. Rename it over the old file.
  Then `fsync` the directory. The `durable_rename` of PostgreSQL and
  the RDB save of Redis both do these steps (ckpt.md 7).
- **R** Pillai et al., OSDI 2014: durability failed in 7 of 11
  applications, "often due to directory operations not being flushed"
  (ckpt.md 8).
- **R** Rebello et al., ATC 2020: after an `fsync` fails, the file
  systems mark the page clean. So a second `fsync` can succeed with
  nothing written. Since 2018, PostgreSQL stops with a PANIC when an
  `fsync` fails (ckpt.md 9).
- **I** On a write error, Straum keeps the old file or deletes all
  files. It never tries the `fsync` again.
- **R** Rust: `File::sync_all` reports errors. The `Drop` of a `File`
  does not report them. The doc of `std::fs::rename` does not say
  "atomic". The atomic rename comes from POSIX `rename(2)` (ckpt.md
  10).
- **R** Redis and `pg_control` keep a version and a CRC. They do not
  read a newer version (ckpt.md 11). **I** If Straum cannot read a
  file, it deletes the file and loads in full.

### 4.3 Where the file lives

- **R** An `emptyDir` "is safe across container crashes". Kubernetes
  deletes it when the pod leaves the node (k8s.md 1.2, matched at
  kubernetes/website 1a529eb0).
- **I** Straum restarts with exit 1 after each failure (ADR-0009).
  Kubernetes restarts that container in the same pod. So an `emptyDir`
  gives G1 for each crash restart, with no change to the Deployment.
- **I** A deploy makes a new pod with an empty volume. That pod loads
  in full, as today, beside the old pod.
- **R** An `emptyDir` with `medium: Memory` counts against the memory
  limit (k8s.md). It does not help G2.
- **R** A file that stays after a deploy must be on a
  PersistentVolumeClaim. Azure Disk is `ReadWriteOnce`. A pod on
  another node stops with the `Multi-Attach error` (k8s.md 2.5).
- **I** With `maxSurge: 1`, the new pod waits for the disk of the old
  pod, or writes the same files. So a disk that stays after a deploy
  must have a StatefulSet or `strategy: Recreate`. Both stop the
  rollout with no gap of today (k8s.md 2.8, 6).
- **R** The Restricted Pod Security Standard allows `emptyDir`,
  ephemeral volumes and PVCs (k8s.md 8). A read-only root with a
  writable volume is usual.
- **R** Compose: a named volume stays after `docker compose down`.
  Only `down -v` removes it (k8s.md 9).
- **R** Fargate: the task storage goes when the task stops. EFS is the
  only volume that we found that stays after a task (k8s.md 10).
- **U** We do not know if the task storage stays after an ECS container
  restart.
- **R** A shared volume does not keep out a second writer. EFS locks
  are advisory (k8s.md 12). Electric uses a PostgreSQL advisory lock
  for this (cdc.md 8).

## 5. G2: keep a part of the state on disk

- **R** Do not use `mmap` or swap as the spill. Crotty, Leis and Pavlo
  (CIDR 2022) measured `mmap` at "2-20x worse than fio" after eviction
  starts (spill.md 1).
- **R** They advise `mmap` only for a read-only data set that fits in
  memory: "Otherwise, never." LeanStore found swap "highly unstable"
  (spill.md 1, 2).
- **R** Anti-caching (VLDB 2013) moves cold records, not pages. The
  database controls the move, not the OS. It reported "up to 9x"
  against the OS for data 8x larger than memory (spill.md 2).
- **R, vendor** Materialize moved from `mmap` files to Kubernetes swap:
  "30% reduction in hydration time", "3x more memory". It runs only on
  EKS, and its state does not stay after a restart (spill.md 3).
- **R, vendor** Feldera wrote its own LSM store. It did not use RocksDB
  or Rust crates that it found too new. It gives "25% to 75% less
  memory", and usually "2% up to 56%" slower (spill.md 4).
- **R** Retention and rollup limit memory with no disk: Thanos,
  TimescaleDB, ClickHouse TTL (spill.md 6). Straum already has
  `keep('<width>', '<duration>')` (ADR-0010).
- **R** Embedded stores (spill.md 7-10):
  - `redb` 5.0.1 (2026-12-02): pure Rust, copy-on-write B+tree, ACID,
    "Crash-safe by default". Its file format "is stable".
  - `fjall` 3.1.13 (2026-10-25): pure Rust LSM. A write is durable
    only after `persist`. Two processes cannot open one database.
  - `sled`: "sled is beta". The format "is going to change". Do not
    use it.
  - LMDB (`heed`), RocksDB and SQLite (`rusqlite` bundled): each one
    must have a C or C++ build. LMDB is the `mmap` design that CIDR
    2022 warns about.
- **I** The removed spill (Arrow IPC for each cold narrow bucket) is
  the same as anti-caching: Straum selects cold units by time, not the
  OS.
- **I** ADR-0010 tells why the spill went: "a port, a second cell form,
  unseal-on-write and a 500 path for a cost nobody had yet hit". No
  result of this research changes that reason. A user with a state
  larger than memory can change it.
- **I** G1 and G2 can use one format: the files for each bucket range
  of 4.1 are also the unit of the spill. A key-value store adds a
  dependency (AGENTS.md rule) for what a set of files and a manifest
  can do.

## 6. Open points, to measure before an ADR

1. Measure the load time at the target size: rows, bytes and minutes.
   Also measure the WAL and the `xmin` that the load keeps on the
   primary. Run `just taxi load` once at 10x and once at 100x the
   trips.
2. Measure the time to write the store to a file and to read it back,
   at the 2,378 MiB of the warehouse copy (ADR-0010). Compare it with
   item 1 to see if G1 gives a gain.
3. Measure which buckets a commit touches in a real workload. This
   tells if files for each bucket range (4.1) cost less than one file.
4. Azure: find out if a user can set `idle_replication_slot_timeout`.
   Find the storage limit at which Azure drops a slot. Find out if a
   `FAILOVER` slot stays after a planned maintenance failover.
5. RDS Multi-AZ, Aurora and Cloud SQL: find out what a failover does to
   a slot.
6. The physical stream (ADR-0008): a resume must also save the page
   state (pg.md 7, I). It is not in the scope of a first step.
7. ECS: find out if the task storage stays after a container restart.

## 7. Records that this changes

- ADR-0007: "The slot is temporary."
- ADR-0009: one recovery path. The stream confirms what it has read.
- ADR-0010: "Straum keeps nothing on disk."
- ADR-0012: a read-only root, and a Deployment with a surge rollout.
- ADR-0003: "no log of changes". **I** A file of cells is not a log.

## 8. Quotes fetched again on 2026-12-07

A script fetched each page with `curl` and removed the tags. Then it
found each quote below as a substring:

- `whichever is greater` (protocol-replication.html).
- `persisted only at checkpoint` (logicaldecoding-explanation.html).
- `Temporary slots are not saved to disk` (protocol-replication.html).
  The reports also cite it from the logical decoding pages.
- `idle_replication_slot_timeout` (runtime-config-replication.html).
- `cannot detect` (the Materialize PostgreSQL page).
- The title of arXiv 2608.00501, and the title of arXiv 2010.12597
  (DBLog).
- `safe across container crashes` (kubernetes/website `volume-types.md`
  at 1a529eb0).
- The reset of the counters (monitoring-stats.html).
- `persist in a crash safe manner` (replication-origins.html), and the
  comment of `origin.c` at 88c77859.

## 9. Read in the local PostgreSQL tree (2026-12-07)

We read upstream master `0f3b42ce806` (20devel, 2026-10-19) with `git
show` in `~/src/postgres`. [README.md](README.md) uses the same
commit. The reports cite REL_18_STABLE `88c77859`. That commit is not
in the local tree. The line numbers below are from master.

### 9.1 The server skips commits before the LSN of the start

- **R** `CreateDecodingContext` (`logical/logical.c:631-660`) takes
  the requested LSN, or `confirmed_flush` if that is greater. It logs
  `"%X/%08X has been already streamed, forwarding to %X/%08X"` at LOG
  and gives the result to `StartupDecodingContext`.
- **R** The comment says: "the client may wish to check that
  confirmed_flush_lsn matches its expectations".
- **R** That LSN becomes `builder->start_decoding_at`
  (`logical/snapbuild.c:223`). `SnapBuildXactNeedsSkip` is `ptr <
  builder->start_decoding_at` (`snapbuild.c:308-311`).
- **R** `DecodeTXNNeedSkip` calls it with the start of the commit
  record (`decode.c:1341-1348`). So the server does not send such a
  transaction.
- **R** Straum keeps the pgoutput `end_lsn` of a commit as its LSN
  (`crates/straum-pg/src/decode.rs:87-93`).
- **I** So a start at the saved `end_lsn` skips the saved commit and
  each commit before it, on the server. After a server crash (2.5),
  repeats come only from a start that PostgreSQL moved forward. The
  start check does not resume in that case.
- **I** The client check of rule 3 stays as a guard. We did not run
  this against a server. A test with a crash of the server between two
  checkpoints can prove it.

### 9.2 A temporary slot cannot fail over

- **R** `slot.c:417-420` and `slot.c:1001-1004`: `"cannot enable
  failover for a temporary replication slot"`.

### 9.3 System identifier

- **R** `pg_upgrade` runs `pg_resetwal` only with `-o`, `-f -u` and
  `--char-signedness` (`pg_upgrade.c:208-212`, `:463-467`,
  `:791-795`).
- **R** No file under `src/bin/pg_upgrade` names the system identifier
  (`git grep`, no match). So the new cluster keeps the identifier
  that its own initdb made.
- **R** `pg_resetwal` makes a new identifier only in
  `GuessControlValues` (`pg_resetwal.c:676-699`). It uses that
  function when it cannot read `pg_control`. It has no option to set
  an identifier.

### 9.4 Other claims

- **R** `idle_replication_slot_timeout`: `CanInvalidateIdleSlot`
  (`slot.c:1877-1884`) is true only for a timeout that is not 0, a
  valid `restart_lsn` and `inactive_since > 0`. A synced slot during
  recovery is the exception.
- **R** The four reasons of an invalid slot are `wal_removed`,
  `rows_removed`, `wal_level_insufficient` and `idle_timeout`
  (`slot.c:117-120`).
- **R** A base backup does not copy the contents of `pg_replslot`
  (`backup/basebackup.c:169-172`). A server from that backup has no
  slot.
- **R** PostgreSQL does not write logical WAL for unlogged tables,
  foreign tables and system catalogs (`RelationIsLogicallyLogged`,
  `include/utils/rel.h:741-753`).
- **R** Logical decoding does nothing for `XLOG_HEAP2_REWRITE`
  (`decode.c:458-464`). It skips an insert without
  `XLH_INSERT_CONTAINS_NEW_TUPLE` (`decode.c:938-939`, `:1174-1175`).
  The rows of a rewrite are such inserts.
- **R** pgoutput sends a Relation message before the first change of a
  table in each session. `schema_sent` starts false for each new
  entry (`pgoutput/pgoutput.c:2075-2078`). An invalidation sets it to
  false again (`:2125-2128`).
- **R** The background writer writes a `RUNNING_XACTS` record at most
  each `LOG_SNAPSHOT_INTERVAL_MS`, 15000 ms
  (`postmaster/bgwriter.c:67-71`).
- **I** The `restart_lsn` of a logical slot moves at such records
  (POSTGRESQL.md section 2). So the WAL of a slot moves in steps of
  about 15 s of WAL at the smallest.

## 10. Where it fits in the crates (I)

This is a proposal, not a decision. It keeps the layers of ADR-0002.
`straum-domain` and `straum-app` do no I/O. A trait exists only at a
port in `straum-app` (`scripts/check-layers.py`, `PURE` and
`PORTS`). Only the last test below must have PostgreSQL.

```mermaid
flowchart LR
  subgraph domain[straum-domain: pure]
    E[Store::encode / Store::decode<br/>cells to bytes and back]
  end
  subgraph app[straum-app: pure, the ports]
    D[decide: header + server facts<br/>gives Resume or Load]
    W[Writer: save, confirm, start]
    P1[[port Source:<br/>open, resume, durable]]
    P2[[port Saved:<br/>read, write, delete]]
  end
  subgraph adapters
    PG[straum-pg: slot, IDENTIFY_SYSTEM,<br/>catalog, witness row]
    FS[file adapter: temp, fsync,<br/>rename, fsync of the directory]
  end
  W --> D
  W --> E
  W --> P1 & P2
  PG -. implements .-> P1
  FS -. implements .-> P2
```

### 10.1 The parts

1. **Encode and decode in the domain.** `Store::encode` writes the
   cells as bytes, and `Store::decode` reads them back. Both are pure
   functions on `Vec<u8>`, so the domain stays free of I/O. They use
   `std` only, with no serde (AGENTS.md: no convenience crate).
2. **A new port `Saved` in `straum-app`.** It has three methods, in
   the style of `Source`. `read` gives the last whole save or none.
   `write` replaces the save and returns only when it is durable.
   `delete` removes the save. A file that does not read whole gives none,
   not an error. Then the start does a full load (rule D).
3. **A header type in `straum-app`.** It holds the LSN, the timeline,
   the `systemid`, the nonce, the spec hash, the format version and
   the schema of each table. The header goes before the cells.
4. **A pure function `decide` in `straum-app`.** It takes the header
   and the facts that the server gave at the start. It returns
   `Resume` or `Load` with the reason. It holds rules C1 to C4 of
   [MODEL.md](persistence/MODEL.md).
5. **Changes to the port `Source`.** A start must give the server
   facts: `systemid`, timeline, the slot and its `confirmed_flush_lsn`,
   the witness and the schema of each table. A resume starts the stream
   at the saved LSN. A new method gives the stream the last durable LSN,
   and the stream confirms that LSN and nothing after it (rule B). Today
   `crates/straum-pg/src/report.rs` confirms what the stream read.
6. **The writer.** It reads the save at the start, calls `decide`,
   and then resumes or loads. It writes a save at an interval. It tells
   the source the LSN of each durable save.
7. **The file adapter.** It does the durable write of 4.2. It can live
   in the `straum` binary, the composition root, with no change to
   `ALLOWED`. A crate of its own, for example `straum-disk`, changes
   `ALLOWED` in `scripts/check-layers.py`. AGENTS.md says to ask jb
   before that change.

### 10.2 The tests, layer by layer

| Layer | Test | What a planted bug shows |
| --- | --- | --- |
| Domain | Property test: `decode(encode(store))` gives the same answer to each ask as `store`. Use the naive reference that the domain tests already have. | A field that `encode` does not write. |
| Domain | Property test: a save at L1, then the commits from L1 to L2, gives the same cells as a fresh load at L2. | A commit applied two times, or not at all. |
| App | Table test of `decide`: one row for each event of 3.1 and each rule of [MODEL.md](persistence/MODEL.md). | Remove C1, C2 or C3: the row from the model trace fails. |
| App | Seeded property test: the `Writer` with a fake `Saved` in memory and the fake `Source` of `crates/straum-app/tests/app/fake.rs`. The fake source copies the server of MODEL.md: slot, checkpoint, crash, failover, restore. Each step checks R0. | The counterexamples of MODEL.md, section 5, now on the real writer. |
| Adapter | One contract test that runs on the fake `Saved` and on the file adapter: write, read, delete, a file cut short, a bad checksum. | This test cannot see an `fsync` of the directory that does not occur. Only a crash test of the disk can see it, and Straum has no such test today. |
| `straum-pg` | Against PostgreSQL with `docker compose`: a resume at the saved `end_lsn` receives no commit at or before it (9.1). A slot made again with the same name gives `Load`. | A resume that starts at `confirmed_flush`. |

**I** The last row is the only test that must have PostgreSQL. It must not
wait on a clock. A `CHECKPOINT` and a stop of the server with
`-m immediate` give the crash between two checkpoints in a fixed
order.

### 10.3 The spill of G2 later

The removed port `Spill` (`git show 0e9f12cc^:crates/straum-app/src/spill.rs`)
had `put`, `get`, `remove` and `clear` for each sealed bucket, and
took `&self` because asks read from many threads. `Saved` takes one
whole save from the writer only. **I** Keep two ports if G2 comes
back: their callers, their threads and their errors are different.

## 11. The file format: pitfalls and the design that answers them (2026-12-07)

Five more reports hold the quotes: [fmt-checksum.md](persistence/fmt-checksum.md),
[fmt-design.md](persistence/fmt-design.md),
[fmt-crash.md](persistence/fmt-crash.md),
[fmt-evolve.md](persistence/fmt-evolve.md) and
[fmt-k8s.md](persistence/fmt-k8s.md). Research agents wrote them with
Opus on 2026-12-07. A script fetched nine important claims again and
found each one in its source (11.5).

### 11.1 The layout, changed by the findings

```text
 file    = magic | version | file id | section* | END
 magic   = "STRAUM\0\0"                 8 B, never changes
 version = u32, at offset 8 forever     exact match, or full load
 file id = 16 random bytes              new for each save
 section = tag u32 | flags u32 | length u64 | frame* | section CRC
 frame   = up to 4 MiB of payload | CRC32C(seed, frame bytes)
 seed    = file id + section index + frame index
 END     = section count | list of (tag, length, section CRC) | CRC
 nothing may follow END
```

### 11.2 Pitfalls, and the rule that answers each one

| # | Pitfall | Source | Rule |
| --- | --- | --- | --- |
| 1 | CRC-32C detects each error of up to 3 bits only up to 2,147,483,615 bits (about 256 MiB). A section of GiB size loses that guarantee. | Koopman, crc32.html (R, matched) | A CRC for each frame of at most 4 MiB. |
| 2 | With init 0 and xorout 0, a run of zero bytes has CRC 0. | fmt-checksum.md | Use the standard CRC-32C parameters. Test the check value `0xe3069283`. |
| 3 | If a CRC does not cover the tag and the length, a bad length can pass. LevelDB and Parquet have this gap. | fmt-checksum.md | Each CRC covers the tag, the flags and the length. |
| 4 | The CRC of data followed by its own CRC is a constant. LevelDB masks stored CRCs: "it is problematic to compute the CRC of a string that contains embedded CRCs". | `leveldb/util/crc32c.h` at 29465588 (R, matched) | END covers the list of (tag, length, section CRC), not the CRCs inside the file. |
| 5 | A whole, correct section from another file or another offset passes its CRC. RocksDB fixed this in format_version 6. | fmt-checksum.md, fmt-evolve.md | Seed each CRC with the file id and the indexes. |
| 6 | A file can be whole but stale: a lost write, or a rename that did not reach the disk. FAST'08 found lost and misdirected writes. | fmt-checksum.md | The start check of 3.2 compares the header with PostgreSQL. A CRC cannot catch this. |
| 7 | In Redis, a CRC of 0 means "no check performed". | `redis/src/rdb.c:3334` at 7.2.4 (R, matched) | No value of a CRC turns off the check. A test plants a CRC of 0. |
| 8 | A length from the file goes to `Vec::with_capacity`. A failed allocation aborts the process. Four Rust advisories of 2026 show this, for example RUSTSEC-2026-0429 (zip). | fmt-design.md (R, advisory matched) | Check `length <= bytes left` with `checked_add` before each allocation. Never use `as usize`. Use no offsets. |
| 9 | Short input panics in `split_at`. | fmt-design.md | Use `split_first_chunk`, `split_at_checked` or `get`. |
| 10 | Two encodings of one state hide bugs, and `HashMap` order is random. | fmt-design.md | Sort keys. Fixed-width little-endian. Test `encode(decode(b)) == b`. |
| 11 | A reader that accepts too much makes bugs permanent (RFC 9413). | fmt-evolve.md | Reserved bits are zero. An unknown flag bit counts as critical. Duplicate tags fail. The END count must match. |
| 12 | A version mismatch can look like corruption. | PostgreSQL `xlog.c`, fmt-evolve.md | Read the version before any CRC. Log the two reasons apart. |
| 13 | An extension point that nobody uses becomes unusable (RFC 9170). | fmt-evolve.md | Tests write an unknown optional section and an unknown critical section. |
| 14 | A layout change without a version change. | fmt-evolve.md | Golden files. The header holds a fingerprint of the cell format and of the aggregate definitions. |
| 15 | The file modification time does not show if a cache is fresh. | PEP 552, Cargo, Git (fmt-evolve.md) | Never read the mtime. The header holds the LSN and the spec hash. |
| 16 | On macOS, `fsync` does not flush the drive cache. | Apple man page, fmt-crash.md | Use `File::sync_all`. In Rust 1.91 it calls `F_FULLFSYNC` on Apple targets (`std/src/sys/fs/unix.rs:1235`, R, matched). |
| 17 | `auto_da_alloc` on ext4 hides an `fsync` that the code does not do. A test on ext4 can pass with a bug. | Bornholt et al. ASPLOS 2016 (fmt-crash.md) | Fault hooks at each step of the write. Do not trust a test on one filesystem. |
| 18 | A second writer on the same volume. POSIX `fcntl` locks go when any descriptor of the file closes. | fmt-crash.md | `File::try_lock` (`flock`, stable since 1.89.0, R, matched). Temp file with a random name and `create_new`. Delete old temp files only after the lock. |
| 19 | A network filesystem: a rename can report failure and still succeed (NFS). SMB makes `flock` mandatory. | fmt-crash.md | A first version does not support a network share. |
| 20 | A CRC does not stop an attacker. | fmt-checksum.md | The file is local and a cache. If this changes, a keyed MAC must have a dependency and an ADR. |

### 11.3 Kubernetes

| # | Fact | Source | Rule |
| --- | --- | --- | --- |
| K1 | cgroup v2 counts the "page cache" as memory of the cgroup. Dirty pages stay until writeback. | `cgroup-v2.rst` at Linux v6.12 (R, matched) | Call `sync_data` after each 64 to 256 MiB. Do not read the new file back to check it. Compute the CRC while it writes. |
| K2 | The VM caps the disk: Standard_D8s_v5 has 290 MBps. | learn.microsoft.com Dsv5 (R, matched) | Size the save and the resume from the lower of the disk and the VM limits. Measure on the node (6, item 2). |
| K3 | An `emptyDir` on AKS sits on the OS disk, which images and logs also use. | fmt-k8s.md | Put a large file on its own disk, or accept the shared speed. |
| K4 | A save uses 2S of disk. The kubelet evicts at `nodefs.available<10%` by default, with no grace period. | kubernetes.io node-pressure eviction (R, matched) | The `ephemeral-storage` limit and the volume size are at least 2S. Check the free space before a save. |
| K5 | A failed startup probe kills the container. A failed readiness probe only stops traffic. | fmt-k8s.md | The startup probe checks that the process lives. `/readyz` waits for the resume or the load. |
| K6 | A save at `SIGTERM` rarely fits in the default 30 s grace period. | fmt-k8s.md | Save at an interval. Save at `SIGTERM` only if the measured time fits. Delete the temp file if it does not. |
| K7 | Premium SSD v2 is LRS only, so the pod stays in one zone. Local NVMe (Lsv3) loses its data at deallocation. | fmt-k8s.md | The chart documents the trade. Any disk loss gives a full load, never a wrong answer. |

### 11.4 Decisions for jb

1. **A CRC-32C with no `unsafe`.** jb wants no `unsafe` code. The
   `crc` crate 3.4.0 has `#![forbid(unsafe_code)]` and no `unsafe` in
   its source. It depends only on `crc-catalog`, and it has CRC-32C as
   `CRC_32_ISCSI`. Measured on 2026-12-07 on one Apple M2 Pro, with
   Rust 1.100.0, over 1 GiB, best of 5 runs:
   - `crc` with `Table<16>`: 3.222 GB/s on one thread.
   - `crc` with `Table<1>`: 0.298 GB/s on one thread.
   - Our own safe slicing-by-8, 30 lines and no crate: 0.696 GB/s on
     one thread. In frames of 4 MiB on 1, 2, 4 and 8 threads: 1.714,
     3.436, 6.894 and 13.799 GB/s. Nobody explained why the frames are
     faster on one thread.

   Each result is faster than the 290 MBps cap of a Standard_D8s_v5
   (K2). The frames of 11.1 are independent, so threads add more speed.
   **I** The CRC is not the limit, so a crate with `unsafe` inside, such
   as `crc32c` or `crc-fast`, gives no gain that we can use. Nobody
   measured on Linux x86.
2. **`cargo-fuzz` must have a nightly compiler.** A seeded property
   test that flips bits, cuts the file and zeroes 4 KiB blocks works on
   the stable compiler. Start with the property test.
3. **The frame size.** 4 MiB is a proposal. It must stay below 256 MiB
   for pitfall 1, and it sets the step of `sync_data` for K1.

### 11.5 Claims fetched again on 2026-12-07

A script fetched each source and found this text:

- Koopman's CRC-32C entry `{2147483615, 2147483615 ,5243, ...}`
  (crc32.html).
- The LevelDB comment on embedded CRCs.
- Redis `if (cksum == 0)` and "no check performed" (`rdb.c` 7.2.4).
- `libc::fcntl(fd, libc::F_FULLFSYNC)` (Rust 1.91.0, `unix.rs:1235`).
- `try_lock` since 1.89.0 (std docs).
- RUSTSEC-2026-0429 (rustsec.org).
- Standard_D8s_v5 at 290 MBps (the Dsv5 page).
- `nodefs.available<10%` (the node-pressure eviction page).
- "page cache" in the memory of a cgroup (`cgroup-v2.rst` v6.12).
