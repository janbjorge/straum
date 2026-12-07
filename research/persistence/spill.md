# Spill to disk and embedded storage: research notes

Date of research: 2026-12-07. This file uses three tags:

- **R**: I read the text in the fetched primary source. I extracted the text
  from the PDF or page, and I copied each quote verbatim.
- **U**: I did not verify the text. A tool that makes summaries, or a third
  party, gave the text.
- **I**: my inference.

Line numbers "L.." refer to the file at the pinned commit.

Pinned commits (from git ls-remote on 2026-12-07). I fetched the READMEs from
the branch head seconds before:

| repo | commit |
|---|---|
| cberner/redb (master) | 5b78ec8227d473b9db7cc85e91befc460df82c98 |
| fjall-rs/fjall (main) | 394db87fd991415d091340bfe2fd92e69cbda82b |
| spacejam/sled (main) | e449d17111f4a097e1c66b6db241962ccb6a4136 |
| meilisearch/heed (main) | b9c2e1f5a86af4be30e54947b32905f2bcbcafd5 |
| rust-rocksdb/rust-rocksdb (master) | 0a002dea37dc70b0c1b3a1084489d253ac82a56e |
| rusqlite/rusqlite (master) | 3a9b2d4e06385e439a06ec0f69206bbed459f27d |

---

## 1. Research papers

### 1.1 Anti-caching (DeBrabant, Pavlo, Tu, Stonebraker, Zdonik, PVLDB 6(14), VLDB 2013)
URL: https://www.vldb.org/pvldb/vol6/p1942-debrabant.pdf

- **R** Idea: "we propose a new technique, called anti-caching, where cold data
  is moved to disk in a transactionally-safe manner as the database grows in
  size. Because data initially resides in memory, an anti-caching architecture
  reverses the traditional storage hierarchy of disk-based systems." (Abstract)
- **R** Headline number: "Our results show that for higher skewed workloads the
  anti-caching architecture has a performance advantage over either of the other
  architectures tested of up to 9⇥ for a data size 8⇥ larger than memory."
  (Abstract. The PDF shows the × glyph as "⇥".) The paper compares it with "an
  open-source, disk-based DBMS optionally fronted by a distributed main memory
  cache" (MySQL in the body).
- **R** Reason 1 not to use OS virtual memory (granularity): "In anti-caching,
  eviction decisions are performed at the tuple-level. ... In virtual memory, OS
  makes eviction decisions at the page-level. ... A single hot tuple on a page
  will cause the entire page to be hot and kept in memory, even if the other
  tuples are cold." (Section 2)
- **R** Reason 2 (blocking): "In a virtual memory system, the OS blocks a process
  when it incurs a page fault from reading a memory address that is on disk. ...
  In an anti-caching DBMS, a transaction that accesses evicted data is simply
  aborted and then restarted at a later point once the data that it needs is
  retrieved from disk." (Section 2)
- **R** Control of the LRU cost: "the DBMS selects a fraction of the
  trans[actions] ... to update data in the LRU Chain. Because hot tuples are, by
  definition, ... more likely to be updated in the LRU Chain." The experiments use
  "a LRU Chain sampling rate of α = 0.01 (aLRU) and α = 1.00 (LRU)". (Sections
  3, 5.4)

### 1.2 Siberia: "Identifying Hot and Cold Data in Main-Memory Databases" (Levandoski, Larson, Stoica, ICDE 2013)
URL: https://www.microsoft.com/en-us/research/publication/identifying-hot-and-cold-data-in-main-memory-databases/
(The PDF returned HTTP 403 to my client. I read only the abstract, through a
fetch tool that returns quotes that a model extracted. The tag **U** applies to
the exact words.)

- **U** "OLTP workloads typically exhibit skewed access patterns where some
  records are hot (frequently accessed) but many records are cold (infrequently
  or never accessed). It is more economical to store the coldest records on
  secondary storage such as flash."
- **U** Method: "We propose to log record accesses – possibly only a sample to
  reduce overhead – and perform offline analysis to estimate record access
  frequencies. We present four estimation algorithms based on exponential
  smoothing".
- **U** Result: "exponential smoothing produces very accurate estimates, leading
  to higher hit rates than the best caching techniques. Our most efficient
  algorithm is able to analyze a log of 1B accesses in sub-second time on a
  workstation-class machine."
- I did not verify the numbers in the body of the paper.

### 1.3 LeanStore (Leis, Haubenschild, Kemper, Neumann, ICDE 2018)
URL: https://db.in.tum.de/~leis/papers/leanstore.pdf

- **R** Problem: "This traditional approach is effective at minimizing the
  number of I/O operations, but is also the major source of overhead in
  comparison with in-memory systems. To avoid this overhead, in-memory database
  systems therefore abandon buffer management altogether, which makes handling
  data sets larger than main memory very difficult." (Abstract)
- **R** Result: "our approach has little overhead in comparison with a pure
  in-memory system when all data resides in main memory. At the same time, like
  a traditional buffer manager, it is fully transparent and can manage very
  large data sets effectively." (Abstract) Key technique: pointer swizzling.
- **R** Swap is not a buffer manager. In the TPC-C test, the data grows from
  10 GB to 50 GB, and the pool is 20 GB: "the performance of LeanStore stays close to the in-memory performance
  although around 500 MB/sec are written out to the SSD in the background. ...
  With swapping the situation looks very different; performance drops severely
  and is highly unstable, which shows that current implementations of swapping
  are not a viable alternative. ... WiredTiger performs much better than
  BerkeleyDB, but is still slower by more than 2x compared to LeanStore."
  (Text about Fig. 9. I did not check the section number.)

### 1.4 Umbra (Neumann, Freitag, CIDR 2020)
URL: https://db.in.tum.de/~freitag/papers/p29-neumann-cidr20.pdf

- **R** "We show that by introducing a novel low-overhead buffer manager with
  variable-size pages we can achieve comparable performance to an in-memory
  database system for the cached working set, while handling accesses to
  uncached data gracefully." (Abstract)
- **R** Motivation: pure in-memory systems "tend to fail or degrade heavily if
  the data does not fit into memory." (Section 1)
- **R** Mechanism: the pages are in size classes, with one reserved virtual
  memory region for each class. Umbra reads data with "pread" and releases it
  with "the MADV_DONTNEED flag to the the
  madvise system call" (Section 2). Note: Umbra reserves virtual memory, but the
  DBMS (not the OS) decides which data to load and evict.

### 1.5 "Are You Sure You Want to Use MMAP in Your DBMS?" (Crotty, Leis, Pavlo, CIDR 2022)
URL: https://db.cs.cmu.edu/papers/2022/cidr2022-p13-crotty.pdf

- **R** Thesis: "There are, however, severe correctness and performance issues
  with mmap that are not immediately apparent. ... several popular DBMSs
  initially used mmap to support larger-than-memory databases but soon
  encountered these hidden perils, forcing them to switch to managing file I/O
  themselves after significant engineering costs." (Abstract)
- **R** The four problems (section titles): "3.1 Problem #1: Transactional
  Safety", "3.2 Problem #2: I/O Stalls", "3.3 Problem #3: Error Handling",
  "3.4 Problem #4: Performance Issues".
- **R** OS bottlenecks: "(1) page table contention, (2) single-threaded page
  eviction, and (3) TLB shootdowns. Relatively straightforward adjustments to
  the OS could partially mitigate the first two issues, but TLB shootdowns
  present a much trickier problem." (Section 3.4)
- **R** Numbers: "We observed a roughly 20× performance difference between fio
  and mmap" and "Once page eviction begins or when using multiple SSDs, mmap is
  2–20× worse than fio." (Section 4)
- **R** Advice: "When you should not use mmap in your DBMS: • You need to perform
  updates in a transactionally safe fashion. • You want to handle page faults
  without blocking on slow I/O or need explicit control over what data is in
  memory. • You care about error handling and need to return correct results.
  • You require high throughput on fast persistent storage devices. When you
  should maybe use mmap in your DBMS: • Your working set (or the entire
  database) fits in memory and the workload is read-only." (Section 6)
- **R** The paper names LMDB: "LMDB relies on mmap exclusively" and "LMDB solves this
  problem by allowing only a single writer." (Sections 2, 3.1). This is relevant to heed.

---

## 2. Practice in production systems

### 2.1 Materialize (blog, datePublished 2025-09-18)
URL: https://materialize.com/blog/scaling-beyond-memory/

- **R** Phase 1 was lgalloc: "a custom memory allocator backed by memory-mapped
  files. This gave Linux the option to move data to disk when needed. The
  approach served us well for about two years".
- **R** Problems with phase 1: "we frequently write data to disk that will never
  be accessed again, wasting CPU time and I/O bandwidth." and "Linux also
  reserves disk space for memory-mapped files, even when it's not immediately
  needed." and "Previously, Materialize could only spill about twice the amount
  of physical memory to disk."
- **R** Phase 2 is Linux swap through Kubernetes: "Kubernetes graduated Linux swap
  support to beta". Caveat in the same post: "Swap is not effective for all
  applications. ... Our Phase 1 approach already required us to pack memory
  allocations into consecutive regions of data, which makes swap highly
  effective."
- **R** Numbers (vendor-provided): "we've seen a 30% reduction in hydration time,
  and tests show that we can offer 3x more memory at negligible freshness costs
  for most workloads."
- **R** Portability limit: "At the moment, we support swap in Amazon's EKS (both
  with Bottlerocket and Amazon Linux), and we're planning on supporting in GCP
  and Azure later."
- **R** Materialize's state is ephemeral: "all data is ephemeral (or persisted to
  blob storage.)" Swap gives larger-than-memory state. It does not give a restart
  without a reload.
- lgalloc README: I did not fetch it. The raw.githubusercontent paths return 404
  on main and master. I did not verify it.

### 2.2 Feldera
Blog "Meet the Feldera storage engine" (datePublished 2024-08-06):
https://www.feldera.com/blog/feldera-storage
Docs: https://docs.feldera.com/operations/memory/

- **R** Why: "In many cases, that state can grow beyond the amount of memory that
  users can affordably populate in their cloud deployments."
- **R** Feldera rejected embedded KV stores: "RocksDB. We experimented extensively
  with RocksDB, integrating it into our code base, but we rejected it for reasons
  already explained in a prior blog post." and "Other solutions, including some
  Rust crates that we decided were not mature or performant enough." (I did not
  fetch the prior post.)
- **R** Design: "we adopted a design based on log-structured merge-trees (LSM
  trees)" and "Because batches are never modified in-place, the file format and
  the code that implements it does not need to make allowances for adding or
  removing or modifying data."
- **R** Early cost: "Our storage layer initially had poor performance, with some
  queries running 100× slower when storage was enabled."
- **R** Numbers (vendor-provided, Nexmark, 100 million events): "Feldera can now
  run queries that store data using 25% to 75% less memory, for the queries that
  use the most memory. Queries that use substantial storage do run up to 2× to 3×
  slower." and "Enabling storage typically has a performance cost, from 2% up to
  56%."
- **R** Docs: "Feldera pipelines store most of their state in persistent storage
  (enabled by default)." and "a pipeline can have a 1 TB storage footprint, but
  only use a few GB or RAM." Bloom filters "use approximately 19 bits of memory
  per key on storage".
- **R** Checkpoint was a design requirement: "Fast checkpointing. For fault
  tolerance, Feldera needs to be able to quickly persist all of the tables in a
  pipeline."

### 2.3 DuckDB
- External aggregation blog (2024-03-29): https://duckdb.org/2024/03/29/external-aggregation.html
- Memory management blog (2024-07-09): https://duckdb.org/2024/07/09/memory-management

- **R** Single buffer manager for persistent and temporary data: "Because
  DuckDB's buffer manager manages all memory, both persistent and temporary
  data, it is much better at choosing when to write temporary data to storage
  than operators like aggregation could ever be."
- **R** Pointer problem when DuckDB spills data: "Temporary data usually cannot be written
  to storage as-is because it often contains pointers."
- **R** Partitioned hash aggregate: "If we make more partitions than threads, for
  example, 32 partitions, the size of the partitions will be smaller, and the 8
  threads will combine only 8 out of the 32 partitions simultaneously".
- **R** Numbers (vendor-provided): "DuckDB could complete all 50 GB queries on a
  laptop with only 16 GB of memory." Measured "using DuckDB 0.10.1".
- Note: DuckDB spill is for one query. DuckDB does not keep temporary data
  across restarts ("persistent data should be persisted, and temporary data should
  not." **R**).

### 2.4 Retention and downsampling as an alternative to spill
Prometheus storage docs: https://prometheus.io/docs/prometheus/latest/storage/
- **R** "The current block for incoming samples is kept in memory and is not
  fully persisted. It is secured against crashes by a write-ahead log (WAL) that
  can be replayed when the Prometheus server restarts."
- **R** "Ingested samples are grouped into two-hour blocks."
- **R** Retention default: "the retention time defaults to 15d."
- **R** "a limitation of local storage is that it is not clustered or replicated.
  Thus, it is not arbitrarily scalable or durable in the face of drive or node
  outages and should be managed like any other single node database."

Thanos compactor docs: https://thanos.io/tip/components/compact.md/
- **R** "All raw resolution metrics that are older than 40 hours are downsampled
  at a 5m resolution" and "All 5m resolution metrics older than 10 days are
  downsampled at a 1h resolution".
- **R** Downsampled chunks keep several aggregates per interval: "for each series
  we collect various aggregations with a given interval: 5m or 1h".
- **R** Downsampling does not save space: "downsampling doesn't save you any
  space but instead, it adds 2 more blocks for each raw block" and "can increase
  the size of your storage a bit (~3x), if you choose to store all resolutions".
  Its goal is "fast results for range queries of big time intervals".

TimescaleDB continuous aggregates (I requested the page on docs.timescale.com.
The server now gives it at
https://www.tigerdata.com/docs/build/continuous-aggregates/refresh-policies ):
- **R** Refresh window: "start_offset: the start of the refresh window relative
  to when the policy runs" and "If you set end_offset within the current time
  bucket, this bucket is excluded from materialization."
- **R** Retention interaction: "If you want to keep data in the continuous
  aggregate even if it is removed from the underlying hypertable, you can set
  the start_offset to match the data retention policy on the source hypertable."
- **R** Manual refresh is incremental: "This recomputes the data within the
  window that has changed in the underlying hypertable since the last refresh."

ClickHouse TTL: https://clickhouse.com/docs/concepts/features/operations/delete/ttl
- **R** "TTL (time-to-live) refers to the capability of having rows or columns
  moved, deleted, or rolled up after a certain interval of time has passed."
- **R** Tiering: "you can move data between storage volumes - useful for
  deploying a hot/warm/cold architecture". Rollup: "rollup your older data into
  various useful aggregations and computations before deleting it".
- Druid: I did not research it.

---

## 3. Embedded key-value stores for Rust

The release dates come from the crates.io API
(https://crates.io/api/v1/crates/NAME). I read them on 2026-12-07 (**R**).

| crate | latest release (date) | structure | C/C++ toolchain | format promise |
|---|---|---|---|---|
| redb | 5.0.1 (2026-12-02) | copy-on-write B+tree | no (deps: log, uuid, both optional) | "stable" |
| fjall | 3.1.13 (2026-10-25) | LSM tree | no ("100% safe & stable Rust") | new major version + migration path |
| sled | 0.34.7 stable (2021-09-12), 1.0.0-alpha.124 (2024-10-11) | log-structured B-tree | no | will change before 1.0 |
| heed (LMDB) | 0.23.1 (2026-10-26) | mmap CoW B+tree | yes: cc builds LMDB C | LMDB format (not checked) |
| rocksdb | 0.25.0 (2026-08-16) | LSM tree | yes: "Clang and LLVM", cc, bindgen | not checked |
| rusqlite | 0.43.0 (2026-11-15) | B-tree + journal/WAL | yes with bundled (C source) | SQLite: stable to 2050 |

### 3.1 redb
README: https://github.com/cberner/redb/blob/5b78ec8227d473b9db7cc85e91befc460df82c98/README.md
Design: https://github.com/cberner/redb/blob/5b78ec8227d473b9db7cc85e91befc460df82c98/docs/design.md
- **R** "A simple, portable, high-performance, ACID, embedded key-value store."
  "redb is written in pure Rust and is loosely inspired by lmdb. Data is stored
  in a collection of copy-on-write B+trees."
- **R** Status: "Stable and maintained. The file format is stable, and a
  reasonable effort will be made to provide an upgrade path if there are any
  future changes to it."
- **R** Features: "Fully ACID-compliant transactions", "Crash-safe by default",
  "Savepoints and rollbacks", "Multi-process access to one database, with a
  single or several writer processes".
- **R** Commit (design.md L339-340): "A reduced latency commit strategy is used by
  default. A commit is performed with a single fsync." 2PC option (L359-360):
  "First, data is written to a new copy of the B+tree, second an fsync is
  performed, finally the byte controlling which copy of the B+tree is the primary
  is flipped and a second fsync is performed."
- **R** Torn commits (L321-322): "All data is checksumed when written, using a
  non-cryptographic Merkle tree with XXH3_128. This allows a partially committed
  transaction to be detected and rolled back, after a crash."
- **R** Non-durable commits (L327-328): "in the event of a crash the database is
  still guaranteed to be consistent, and will return to either the last
  non-durable commit or the last [durable commit]".
- **R** Write path (L439-441): "All modifications to commited pages are performed
  copy-on-write. That is a new page is allocated, modifications are made in the
  new page, and a new B+tree is constructed to reference the new page."
- **I** CoW B+tree: each commit rewrites the leaf-to-root path. Put many cell
  updates in one commit to amortise this cost.
- **R** Vendor benchmark (README, "Ryzen 9950X3D with Samsung 9100 PRO NVMe"):
  individual writes (txn/s): redb 1.11K, lmdb 620, rocksdb 408, fjall 414,
  sqlite 142. Small batch writes (key/s): redb 79.2K, fjall 254K, rocksdb 205K.
  Random reads (key/s): redb 1.18M, lmdb 1.59M, rocksdb 423K, fjall 360K,
  sqlite 370K. Uncompacted size: redb 4.00 GiB, rocksdb 558.01 MiB,
  fjall 1.85 GiB, sqlite 1.10 GiB. The vendor provided these numbers, and the
  vendor is redb.

### 3.2 fjall
README: https://github.com/fjall-rs/fjall/blob/394db87fd991415d091340bfe2fd92e69cbda82b/README.md
- **R** "a log-structured, embeddable key-value storage engine written in Rust",
  "LSM-tree-based storage similar to RocksDB", "100% safe & stable Rust",
  "Multiple keyspaces (a.k.a. column families) with cross-keyspace atomic
  semantics", "Serializable transactions (optional)".
- **R** Durability is opt-in: "By default, any operation will flush to OS
  buffers, but **not** to disk. This matches RocksDB's default durability." Call
  "Database::persist" with a "PersistMode".
- **R** Single process: "A single database may **not** be loaded in parallel from
  separate *processes*."
- **R** Errors: "It's best to let the application crash and restart".
- **R** Format: "Future breaking changes will result in a major version bump and
  a migration path."
- **R** Memory: "It is recommended to configure the block cache capacity to be
  ~20-25% of the available memory".

### 3.3 sled
README: https://github.com/spacejam/sled/blob/e449d17111f4a097e1c66b6db241962ccb6a4136/README.md
- **R** L62: "This README is out of sync with the main branch which contains a
  large in-progress rewrite".
- **R** L182: "if reliability is your primary constraint, use SQLite. sled is
  beta."
- **R** L185-186: "quite young, should be considered unstable for the time being."
  and "the on-disk format is going to change in ways that require manual
  migrations before the 1.0.0 release!"
- **R** Durability: "sled automatically fsyncs every 500ms by default".
- **R** crates.io: last stable 0.34.7 on 2021-09-12, and last release
  1.0.0-alpha.124 on 2024-10-11.
- **I** sled is not a candidate. It is beta, its format will change, and it has
  no release in more than two years.

### 3.4 heed (LMDB)
README: https://github.com/meilisearch/heed/blob/b9c2e1f5a86af4be30e54947b32905f2bcbcafd5/README.md
LMDB docs: http://www.lmdb.tech/doc/
- **R** heed: "Rust-centric LMDB abstractions with minimal overhead."
- **R** LMDB: "The entire database is exposed in a memory map" and "fully
  transactional with full ACID semantics". "Data pages use a copy-on-write
  strategy so no active data pages are ever overwritten, which also provides
  resistance to corruption and eliminates the need of any special recovery
  procedures after a system crash. Writes are fully serialized; only one write
  transaction may be active at a time".
- **R** LMDB: "Do not use LMDB databases on remote filesystems, even between
  processes on the same host." and "Stale reader transactions left behind by an
  aborted program cause further writes to grow the database quickly".
- **R** Toolchain: lmdb-master-sys/Cargo.toml at the pinned commit has
  "[build-dependencies] ... cc = "1.2.37"".
- **I** LMDB is the mmap design that Crotty et al. warn about for
  larger-than-memory use with writes (1.5).

### 3.5 rust-rocksdb (RocksDB)
README: https://github.com/rust-rocksdb/rust-rocksdb/blob/0a002dea37dc70b0c1b3a1084489d253ac82a56e/README.md
- **R** "## Requirements - Clang and LLVM". "This binding is statically linked
  with a specific version of RocksDB." librocksdb-sys build-dependencies: "cc",
  "bindgen".
- **R** Write amplification definition (RocksDB Tuning Guide,
  https://github.com/facebook/rocksdb/wiki/RocksDB-Tuning-Guide): "Write
  amplification is the ratio of bytes written to storage versus bytes written to
  the database." and "if write amplification is 50 and max disk throughput is
  500 MB/s, your database can sustain a 10 MB/s write rate."
- **R** Feldera rejected RocksDB after integration (2.2).

### 3.6 rusqlite (SQLite)
README: https://github.com/rusqlite/rusqlite/blob/3a9b2d4e06385e439a06ec0f69206bbed459f27d/README.md
- **R** "bundled causes us to automatically compile and link in an up to date"
  SQLite (L21). The bundled source "is currently SQLite 3.54.1 (as of rusqlite 0.43.0
  / libsqlite3-sys" (L164).
- **R** SQLite LTS (https://www.sqlite.org/lts.html): "The intent of the
  developers is to support SQLite through the year 2050." and "the file format
  is well documented and stable. Database files created today will be readable
  and writable by future versions of SQLite decades in the future."
- **R** Atomic commit (https://www.sqlite.org/atomiccommit.html): commits are
  atomic "even if the transaction is interrupted by an operating system crash or
  power failure", but "We are told that the flush and fsync primitives are
  broken on some versions of Windows and Linux. ... It opens SQLite up to the
  possibility of database corruption following a power loss in the middle of a
  commit."

---

## 4. Serialisation format stability

Apache Arrow (https://arrow.apache.org/docs/format/Versioning.html, page title
"Apache Arrow v26.0.1"):
- **R** "A newer versioned client library will be able to read any data and
  metadata produced by an older client library."
- **R** "An older client library must be able to either read data generated from
  a new client library or detect that it cannot properly read the data."
- **R** "A change in the format major version (e.g. from 1.0.0 to 2.0.0)
  indicates a disruption to these compatibility guarantees in some way. We do not
  expect this to be a frequent occurrence."
- **R** arrow-ipc crate latest 60.2.0 (2026-11-21, crates.io).
- I found no primary source with a measured serialisation cost for this use
  case. I did not research this further.

---

## 5. Inferences for the aggregate server (all I)

1. **Do not use mmap or swap as the spill mechanism.** Crotty et al., LeanStore
   (swap "not a viable alternative") and anti-caching all give this advice. The
   Materialize swap result is the one contrary data point. It depends on packed
   allocations and on Kubernetes node swap. Materialize supports node swap only
   on EKS (2.1). Fargate and Compose give no such control (not verified).
2. **The natural spill unit is the time bucket.** Anti-caching evicts at the
   access granularity. The server accesses aggregate cells by bucket. Old
   buckets are cold by construction. A Siberia-style frequency estimate is
   probably not necessary. Bucket age is a good proxy (not measured).
3. **With retention or rollup, a spill may not be necessary.** Thanos,
   TimescaleDB and ClickHouse all bound state with resolution tiers or TTL. Note
   about Thanos: if you keep all tiers, they use more space, not less.
4. **A restart without a reload must have a consistent pair: the cells and a
   resume LSN in one atomic commit.** redb (ACID), SQLite (ACID) and fjall
   (cross-keyspace atomic batch) can do this. fjall must have an explicit
   persist call for durability. A temporary slot ends with the session. For this
   reason, a resume must also have a permanent slot (outside this topic).
5. **Deployment constraints.** With a read-only root fs, the store must be on a
   mounted volume. With RollingUpdate maxSurge 1, two pods can run at the same
   time. fjall forbids two processes on one database, and LMDB warns against
   remote filesystems. Each pod must have its own volume, or the new pod must
   wait for the old lock. A disk that does not survive the pod gives
   larger-than-memory state, but not goal 1.
6. **The pure-Rust candidates that avoid a C toolchain are redb and fjall.**
   redb is a B-tree with a stable format and 1 fsync per commit. fjall is an LSM
   with a lower write cost for small writes in the redb vendor benchmark. sled
   is not a candidate. heed, rocksdb and bundled rusqlite must have a C/C++
   compiler. Feldera chose a custom LSM because its in-memory spine was already
   LSM-like, but a cell map has no such structure today.
7. **Expect a cost.** Vendor numbers: Feldera is 2% to 56% slower for most
   queries, and up to 2× to 3× slower for heavy storage use. DuckDB fits a 50 GB
   aggregation in 16 GB.

## Not verified / gaps
- Siberia body and numbers (PDF blocked). lgalloc README (404). Feldera prior
  post on RocksDB. Druid tiering. RocksDB and LMDB format stability promises.
  Fargate ephemeral storage and swap support. GitHub release pages (I used the crates.io
  dates instead).
