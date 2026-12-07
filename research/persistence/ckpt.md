# Durable checkpoints of in-memory state, and recovery by replay

This file contains research notes.
Date: 2026-12-07. Scope: topic "durable checkpoints of
in-memory state and recovery by replay" for a Rust aggregate server next to
PostgreSQL 17+.

Tags: **R** = I read this in the primary source that I fetched. The quote is
verbatim from the fetched file. **U** = I did not verify this in a primary
source. **I** = my inference. Page numbers are PDF page indexes of the fetched
file, not the page numbers of the printed proceedings. The directory
`/tmp/persist-research/ckpt-src/` contains the raw copies and text
extractions.

I could not read one source. The Faerber et al. survey "Main Memory
Database Systems" (FnT Databases 8(1-2), 2017, DOI 10.1561/1900000058) has a
paywall (https://www.nowpublishers.com/article/Details/DBS-058). I make no
claim from it.

---

## 0. Decision summary (I, from the R claims below)

1. Each system that I studied uses the same recovery shape (HyPer 1.4,
   Hekaton 1.2, SiloR 1.1, CALC 1.3, Cao 1.5). **It loads the newest complete
   checkpoint, then it replays the log from the position that the checkpoint
   stores**. For this server, the "log" is the PostgreSQL WAL / logical stream.
   The checkpoint must store the LSN at which replay starts. PostgreSQL stays
   the source of truth, and the checkpoint is only a cache of derived state.
   (I)
2. Replay from a stored LSN is possible only if PostgreSQL still keeps that
   WAL for us. A TEMPORARY slot does not survive the session. So a restart
   without a full reload must have a slot that persists across restarts (or
   another retention guarantee). This is outside this topic. The other
   research tracks must confirm it. (I/U)
3. Three families of method make a consistent snapshot without a stop of
   writers. They are fork + OS copy-on-write (HyPer, Redis), multi-version /
   "virtual point of
   consistency" (CALC, Hekaton), and fuzzy checkpoint + idempotent log replay
   (SiloR value logging). For a small aggregate state, the cheapest option is
   a copy of the cells at a known LSN boundary (Cao "Naive
   Snapshot"). Another option builds the checkpoint from the change stream
   (Hekaton style). fork() is a poor fit for a multithreaded Rust (tokio)
   process (man fork 1.6). (I)
4. Incremental / dirty-only checkpoints exist (pCALC, Hekaton data/delta
   files), but they cost merge work and recovery time. SiloR deliberately
   rejected them because uniform updates make every checkpoint full. (R, 1.1,
   1.2, 1.3)
5. The only portable recipe for file durability is: write a temp file, fsync
   the file, rename it over the old file, and fsync the directory. PostgreSQL
   (`durable_rename`) and Redis (RDB save) both do this (R, 3.x). On an fsync
   error, do not retry. Treat the checkpoint as failed (PostgreSQL PANICs, see
   also Rebello et al.). For a cache, the safe reaction is to drop the new
   checkpoint and keep the old one or do a full reload. (I)
6. Format: put a magic, a format version and a CRC in each file. Redis RDB
   (`REDIS%04d` + CRC64 trailer) and PostgreSQL pg_control (version + CRC32C)
   do this. On a version or CRC mismatch, do not use the file and do a full
   reload. (R + I)

---

## 1. Main-memory database checkpoints

### 1.1 SiloR (Zheng, Tu, Liskov, Madden, OSDI 2014)

URL: https://www.usenix.org/system/files/conference/osdi14/osdi14-paper-zheng_wenting.pdf

- **R** Fuzzy checkpoint plus log replay. p.5-6, §4.1: "SiloR checkpoints are
  thus inconsistent or “fuzzy”: the checkpoint is not necessarily a consistent
  snapshot of the database as of a particular point in the serial order. To
  recover a consistent snapshot, it is always necessary both to restore a
  checkpoint and to replay at least a portion of the log."
- **R** The reason not to use consistent snapshots.
  p.6: "checkpoints of large databases take
  a long time to write (multiple tens of seconds), which is enough time for
  all database records to be overwritten. The memory expense associated with
  preserving the snapshot for this period [...] reduces normal-case
  transaction throughput by 10% or so."
- **R** Value logging is necessary for fuzzy checkpoints.
  p.6: "it is impossible to recover
  from an inconsistent checkpoint without either value logging or some sort of
  ARIES-style undo logging."
- **R** SiloR rejected incremental checkpoints. p.6: "We rejected this approach
  because ours is simpler, and also because challenging workloads, such as
  uniform updates, can cause any design to effectively write a complete
  checkpoint every time a checkpoint is required."
- **R** A checkpoint is valid only with a log over an epoch range. A final
  record marks it as "installed". p.6-7: "the checkpoint can’t be recovered
  correctly without complete logs up to and including eh." and "the manager
  installs the checkpoint on disk by writing a ﬁnal record to a special
  checkpoint ﬁle. This ﬁle records el and eh, as well as checkpoint metadata".
- **R** Intermediate syncs. p.6: "Each time a checkpointer’s outstanding writes
  exceed 32 MB, it syncs them to disk."
- **R** Recovery numbers. p.11: "For YCSB-A, SiloR must recover 36 GB of
  checkpoint and 64 GB of log to recreate a 43.2 GB database. Recovery takes
  106 s, or about 1.06 s/GB of recovery data." And TPC-C: "SiloR must recover
  15.7 GB of checkpoint and 180 GB of log [...] Recovery takes 211 s".
- **R** Log replay takes most of the time. p.3: "log recovery accounts for 90% of recovery
  time."
- **I** Relevance: recovery time is proportional to checkpoint size plus log
  length. A frequent checkpoint keeps the WAL span to replay short. For an
  aggregate server, replay of a PostgreSQL change stream must be idempotent or
  start exactly at the checkpoint LSN. SiloR's "value logging" corresponds to
  the full-row values in pgoutput / page images.

### 1.2 Hekaton (Diaconu et al., SIGMOD 2013)

URL (course mirror of the SIGMOD paper, because the Microsoft URL returned HTTP
403):
https://www.cs.cmu.edu/~15721-f24/papers/Hekaton_SQL_Server.pdf

- **R** Checkpoint = compressed log. p.8, §7: "Checkpoints are in effect a
  compressed representation of the log. Checkpoints allow the log to be
  truncated and improve crash recovery performance."
- **R** Checkpoints are continuous and incremental. p.8, §7.2: "Continuous
  checkpointing. Checkpoint related I/O occurs incrementally and continuously
  as transactional activity accumulates. Customers complain that hyper-active
  checkpoint schemes [...] are disruptive to overall system performance."
- **R** The checkpoint task reads the log, not memory. p.8, §7.2.2: "A checkpoint task
  takes a section of the transaction log not covered by a previous checkpoint
  and converts the log contents into one or more data files and updates to
  delta files."
- **R** Data/delta files are append-only. p.8: "Data files are append-only
  while opened and once closed, they are strictly read-only."
- **R** Commit protocol: flush, then harden an inventory, then store its
  location. p.8: "1. Flush all buffered writes to the data and delta files and
  wait for them to complete. 2. Construct a checkpoint inventory that includes
  all files from the previous checkpoint plus any files added by this
  checkpoint. Harden the inventory to durable storage. 3. Store the location
  of the inventory in a durable location available at recovery time."
- **R** A merge is necessary. p.8: "performance of crash recovery degrades as the
  utility of each data file drops. The solution to this problem is to merge
  temporally adjacent data files when their active content [...] drops below a
  threshold."
- **R** Recovery = load + replay tail. p.9, §7.3: "once the checkpoint load
  process completes, the tail of the transaction log is replayed from the
  timestamp of the checkpoint".
- **R** Checkpoint timestamp semantics. p.8: "A checkpoint has a timestamp which
  indicates that the effects of all transactions before the checkpoint
  timestamp are recorded in the checkpoint and thus the transaction log is not
  needed to recover them."
- **I** Relevance: this is the closest design to a server that already
  receives a change stream. The checkpoint writer can consume the same
  change stream (or a copy of the cells at an LSN) and never block the
  apply path. The "inventory" has the function of a manifest file that names the
  segment files and the LSN.

### 1.3 CALC (Ren, Diamond, Abadi, Thomson, SIGMOD 2016)

URL (author copy): http://www.cs.umd.edu/~abadi/papers/fast-checkpoint-sigmod16.pdf

- **R** p.1, abstract: "Checkpointing Asynchronously using Logical Consistency
  (CALC), a lightweight, asynchronous technique for capturing database
  snapshots that does not require a physical point of consistency to create a
  checkpoint, and avoids conspicuous latency spikes incurred by other database
  snapshotting schemes."
- **R** Virtual point of consistency. p.3: "A virtual point of consistency is a
  view of the database that reﬂects all modiﬁcations committed before a
  speciﬁed time and none after—but obtained without quiescing the system.
  Virtual points of consistency are instead created using full or partial
  multi-versioning."
- **R** Two versions per record during a checkpoint. p.3: "track two versions
  of each record: (a) the live version, which represents the most current
  state of the record, and (b) a stable version, which represents the state of
  the record as of the virtual point of consistency."
- **R** Partial checkpoints (pCALC). p.5: "partial checkpoints that contain only
  records that may have been changed since the most recent checkpoint. These
  partial checkpoints can be merged together to create a complete checkpoint
  either at recovery time or as a background process during normal
  operation."
- **R** Trade-off. p.5: "This leads to a recovery time vs. runtime tradeoﬀ.
  Full checkpoints are more expensive to generate than partial checkpoints".
- **R** Recovery. p.5-6: "First, the most recent completed checkpoint is loaded
  to create a temporary database state. Then the commit log is read to see
  which transactions committed after this checkpoint that was loaded. These
  transactions are then replayed".
- **I** Relevance: the live/stable copy idea maps directly to aggregate cells.
  Keep a "stable" copy of a cell only when the apply path changes it while a
  checkpoint runs. With a single apply task per stream, a cheaper
  equivalent is a copy of the cells at a commit boundary.

### 1.4 HyPer fork snapshots (Kemper, Neumann, ICDE 2011)

URL (course mirror, because the TUM URL returned 404):
https://cs.brown.edu/courses/cs227/archives/2012/papers/olap/hyper.pdf

- **R** p.2: "These snapshots are created by forking the OLTP process and
  thereby creating a consistent virtual memory snapshot. This snapshot is kept
  consistent via the implicit OS/processor-controlled lazy copy-on-write
  mechanism."
- **R** Fork only between transactions. p.4: "To guarantee transactional
  consistency, the fork() should only be executed in between two (serial)
  transactions, never in the middle of one".
- **R** A multithreaded process must quiesce. p.6: "OLAP snapshots can
  be forked as before – except that we have to quiesce all threads before this
  can be done in a transaction consistent manner."
- **R** Recovery. p.9, §IV-G: "During recovery we can start out with the
  youngest fully written archive, which is restored into main memory. Then the
  redo log is applied in chronological order – starting with the ﬁrst redo log
  entry after the fork for the snapshot of the archive."
- **R** Numbers (estimate, not a measurement). p.9: "the fail-over time for a
  typical large enterprise (e.g., 100 GB database and thousands of tps) is in
  the order of one to a few minutes only – if backup archives are written on
  an hourly basis."

### 1.5 Cao et al. (SIGMOD 2011) Zigzag / Ping-Pong

URL: https://www.cs.cornell.edu/~wmwhite/papers/2011-SIGMOD-Checkpoint.pdf

- **R** Recovery procedure. p.3, §2.2: "First, the most recent consistent
  checkpoint is read from disk and materialized as the new application state.
  Then, the logical log is replayed from the time of the last checkpoint until
  the state is up-to-date."
- **R** Naive Snapshot. p.3: "Naive-Snapshot synchronously copies the entire
  state of the application to the shadow copy at a point of consistency and
  then writes it out asynchronously to disk. Naive-Snapshot is among the best
  algorithms when the update rate is very high since it does not perform any
  checkpoint-speciﬁc work in the HandleRead or HandleWrite functions."
- **R** Memory factors. p.4, Table 1: "Naive-Snapshot Yes No No ×2 /
  Copy-on-Update No Yes Yes ×2 / Wait-Free Zigzag No No Yes ×2 / Wait-Free
  Ping-Pong No No No ×3" (columns: Bulk Locking, Bulk Memory Copying,
  Bit-Array Usage Reset, Memory).
- **R** Recovery time. p.10: "obtaining an average of 3.9 seconds out of ﬁve
  measurements. [...] The maximum time to reapply those updates is equal to
  our checkpointing interval of 4.2 seconds, resulting in a worst-case
  recovery time of only 8.1 seconds."
- **I** Relevance: an aggregate server has natural points of consistency
  (after each applied transaction / commit LSN). A synchronous copy of a
  small cell map at such a point (Naive Snapshot, x2 memory) is the simplest
  correct option. It costs a pause proportional to state size. Measure this pause before
  you choose a more complex method.

### 1.6 Comparison study and fork costs

- **R** Li et al., "A Comparative Study of Consistent Snapshot Algorithms for
  Main-Memory Database Systems", https://arxiv.org/pdf/1810.04915, p.1
  abstract: "Surprisingly, we observe that the simple fork algorithm indeed
  outperforms the state-of-the-arts in update-intensive workload scenarios."
  p.12 conclusions: "no in-memory snapshot algorithm achieves low latency, high
  throughput, small time complexity, and no latency spikes at the same time".
  p.9: "NS, COU, Fork and ZZ show notable latency spikes because of the O(n)
  time complexity."
- **R** man fork(2), https://man7.org/linux/man-pages/man2/fork.2.html: "The
  child process is created with a single thread—the one that called fork()."
  and "After a fork() in a multithreaded program, the child can safely call
  only async-signal-safe functions (see signal-safety(7)) until such time as it
  calls execve(2)." Also: "Under Linux, fork() is implemented using
  copy-on-write pages, so the only penalty that it incurs is the time and
  memory required to duplicate the parent's page tables".
- **I** A tokio process cannot safely serialize state with allocation and file
  I/O in a forked child (the child can use only async-signal-safe calls). Do not use
  fork for checkpoints in this server.

---

## 2. Redis persistence (practical reference)

Docs: https://redis.io/docs/latest/operate/oss_and_stack/management/persistence/

- **R** RDB flow: "Redis forks. We now have a child and a parent process. The
  child starts to write the dataset to a temporary RDB file. When the child is
  done writing the new RDB file, it replaces the old one. This method allows
  Redis to benefit from copy-on-write semantics."
- **R** RDB data loss window: "you'll usually create an RDB snapshot every five
  minutes or more, so in case of Redis stopping working without a correct
  shutdown for any reason you should be prepared to lose the latest minutes of
  data."
- **R** fork pause: "fork() can be time consuming if the dataset is big, and
  may result in Redis stopping serving clients for some milliseconds or even
  for one second if the dataset is very big and the CPU performance is not
  great."
- **R** AOF fsync policies: "`appendfsync everysec`: `fsync` every second.
  [...] you may lose 1 second of data if there is a disaster."
- **R** Truncated tail: "the last command in the AOF could be truncated. The
  latest major versions of Redis will be able to load the AOF anyway, just
  discarding the last non well formed command in the file."
- **R** AOF manifest swap (7.0+): "Redis will use a temporary manifest file to
  track the newly generated base file and incremental file. When they are
  ready, Redis will perform an atomic replacement operation to make this
  temporary manifest file take effect."
- **R** Copy-on-write memory cost. FAQ,
  https://redis.io/docs/latest/develop/get-started/faq/ : "A page will be
  duplicated only when it changes in the child or in the parent. Since in
  theory all the pages may change while the child process is saving, Linux
  can't tell in advance how much memory the child will take, so if the
  `overcommit_memory` setting is set to zero the fork will fail unless there is
  as much free RAM as required to really duplicate all the parent memory
  pages."
- **R** Page-table cost. Latency doc,
  https://redis.io/docs/latest/operate/oss_and_stack/management/optimization/latency/ :
  "a large 24 GB Redis instance requires a page table of 24 GB / 4 kB * 8 = 48
  MB." Measured examples on the same page: "Linux running on physical machine
  (Xeon @ 2.27Ghz) 6.9GB RSS forked into 62 milliseconds" and "Linux VM on EC2,
  old instance types (Xen) 6.1GB RSS forked in 1460 milliseconds".
- **I** Under a container memory limit (Kubernetes, Fargate), copy-on-write
  growth counts against the cgroup limit. The worst case is 2x. This agrees
  with the x2 memory factor of Naive Snapshot (1.5). I did not fetch a
  container-specific source for this. Treat it as I.

### Redis source (pinned to tag 7.4.1)

- **R** https://raw.githubusercontent.com/redis/redis/7.4.1/src/rdb.c lines
  1557-1559: "/* Make sure data will not remain on the OS's output buffers */
  if (fflush(fp)) [...] if (fsync(fileno(fp)))", line 1598:
  `snprintf(tmpfile,256,"temp-%d.rdb", (int) getpid());`, line 1607:
  `if (rename(tmpfile,filename) == -1) {`, line 1621:
  `if (fsyncFileDir(filename) != 0) {`. So the sequence is: write a temp
  file, fsync the file, rename, and fsync the directory.

---

## 3. File durability on Linux

### 3.1 Pillai et al., "All File Systems Are Not Created Equal" (OSDI 2014)

URL: https://www.usenix.org/system/files/conference/osdi14/osdi14-paper-pillai.pdf

- **R** p.3: "We ﬁnd a total of 60 vulnerabilities across the applications we
  studied; several vulnerabilities have severe consequences such as data loss
  or application unavailability."
- **R** p.3: "for 7 of the 11 applications, durability guarantees users likely
  expect are not met, often due to directory operations not being ﬂushed."
- **R** p.5: "Directory operations such as rename() and link() are seemingly
  atomic on all ﬁle systems that use techniques like journaling or
  copy-on-write for consistency."
- **R** p.5: "On ﬁle systems with the delayed allocation feature, it may be
  persisted after other operations. A special exception to this rule is when a
  ﬁle is appended, and then renamed. Since this idiom is commonly used to
  atomically update ﬁles [14], many ﬁle systems recognize it and allocate
  blocks immediately."
- **I** Do not rely on that special case. Fsync the file before the rename.

### 3.2 Rebello et al., "Can Applications Recover from fsync Failures?" (USENIX ATC 2020)

URL: https://www.usenix.org/system/files/atc20-rebello.pdf

- **R** p.2 abstract: "We ﬁnd commonalities across ﬁle systems (pages are always
  marked clean, certain block writes always lead to unavailability) [...]
  Our ﬁndings show that although applications use many failure-handling
  strategies, none are sufﬁcient: fsync failures can cause catastrophic
  outcomes such as data loss and corruption."
- **R** p.3: "when PostgreSQL retried the fsync a second time, there were no
  dirty pages for the ﬁle system to write, resulting in the second fsync
  succeeding without actually writing data to disk. [...] developers changed
  PostgreSQL to respond to the fsync error by crashing and restarting without
  retrying the fsync."
- **R** p.7: "All the ﬁle systems mark the page clean even after fsync fails
  (Q4)."
- **R** p.12: "application developers appear to be aware that pages are marked
  clean on fsync failure and another fsync will not ﬂush additional data to
  disk."
- **R** p.12, #8: "Applications should read the on-disk" content (sentence
  continues on the next line) after an fsync failure, because "an application
  that recovers state from the wal might read partially valid entries from the
  page cache".

### 3.3 PostgreSQL fsync error change (2018)

- **R** PostgreSQL wiki, https://wiki.postgresql.org/wiki/Fsync_Errors : "As of
  this PostgreSQL 12 commit, PostgreSQL will now PANIC on fsync() failure. It
  was backpatched to PostgreSQL 11, 10, 9.6, 9.5 and 9.4." The commit link is
  https://git.postgresql.org/gitweb/?p=postgresql.git;a=commit;h=9ccdd7f66e3324d2b6d3dec282cfa9ff084083f1
- **R** Same wiki, Linux 4.14 and >= 4.16: "you still only get the error once
  (so retrying fsync() is not OK)".
- **R** PostgreSQL 17 docs,
  https://www.postgresql.org/docs/17/runtime-config-error-handling.html ,
  `data_sync_retry`: "When set to off, which is the default, PostgreSQL will
  raise a PANIC-level error on failure to flush modified data files to the
  file system. This causes the database server to crash."
- **R** LWN, "PostgreSQL's fsync() surprise", April 18, 2018,
  https://lwn.net/Articles/752063/ : "When a buffered I/O write fails due to a
  hardware-level error, filesystems will respond differently, but that
  behavior usually includes discarding the data in the affected pages and
  marking them as being clean."

### 3.4 The atomic-replace recipe

- **R** man fsync(2), https://man7.org/linux/man-pages/man2/fsync.2.html :
  "Calling fsync() does not necessarily ensure that the entry in the directory
  containing the file has also reached disk. For that an explicit fsync() on a
  file descriptor for the directory is also needed."
- **R** man rename(2), https://man7.org/linux/man-pages/man2/rename.2.html :
  "If newpath already exists, it will be atomically replaced, so that there is
  no point at which another process attempting to access newpath will find it
  missing." (Note: this is atomic visibility to other processes. For crash
  durability, the directory fsync above is also necessary.)
- **R** ext4 docs, https://www.kernel.org/doc/html/latest/admin-guide/ext4.html ,
  `auto_da_alloc`: "Many broken applications don’t use `fsync()` when
  replacing existing files via patterns such as fd = open(“foo.new”)/
  write(fd,..)/close(fd)/ rename(“foo.new”, “foo”) [...] If auto_da_alloc is
  enabled, ext4 will detect the replace-via-rename and replace-via-truncate
  patterns".
- **R** PostgreSQL `durable_rename`,
  https://raw.githubusercontent.com/postgres/postgres/REL_17_0/src/backend/storage/file/fd.c
  (comment above line 782): "This routine ensures that, after returning, the
  effect of renaming file persists in case of a crash. A crash while this
  routine is running will leave you with either the pre-existing or the moved
  file in place of the new file; no mixed state or truncated files are
  possible. It does so by using fsync on the old filename and the possibly
  existing target filename before the rename, and the target file and
  directory after." Code: line 834 `if (rename(oldfile, newfile) < 0)`,
  line 847 `fsync_fname_ext(newfile, ...)`, line 850
  `fsync_parent_path(newfile, elevel)`.
- **R** SQLite, https://www.sqlite.org/atomiccommit.html : "SQLite has
  traditionally assumed that a sector write is _not_ atomic." and "SQLite
  further assumes that write operations will be reordered by the operating
  system. For this reason, SQLite does a "flush" or "fsync" operation at key
  points."
- **I** Recipe for one checkpoint file:

  1. Create `ckpt.tmp` in the same directory.
  2. Write all bytes, with a header (magic, format version) and a checksum
     at the end.
  3. Call `File::sync_all`.
  4. Call `std::fs::rename` to `ckpt`.
  5. Open the directory and call `sync_all` on it.
  6. On any error in 3-5, do not retry fsync. Delete the temp file and keep
     the old checkpoint.

  For a multi-file checkpoint, use a small manifest file as the single commit
  point (Hekaton inventory, Redis AOF manifest, SiloR final record).

### 3.5 Checksums for torn or corrupt files

- **R** pg_control is CRC-protected and limited to one sector:
  https://raw.githubusercontent.com/postgres/postgres/REL_17_0/src/include/catalog/pg_control.h
  line 231-232: "/* CRC of all above ... MUST BE LAST! */ pg_crc32c crc;" and
  lines 236-241: "For reliability's sake, it's critical that pg_control
  updates be atomic writes. That generally means the active data can't be more
  than one disk sector, which is 512 bytes on common hardware."
- **R** Redis checks the optional CRC64 trailer of an RDB file on load: rdb.c
  (7.4.1) line 3673: `"Wrong RDB checksum expected: (%llx) but "` ... "Aborting
  now."
- **R** Rebello p.12: "LevelDB writes CRC Checksums to detect invalid log
  entries".
- **I** Use a CRC32C (or a stronger hash) over the whole file body and verify
  it before use. A CRC detects torn writes and bit rot. It does not replace
  the rename protocol.

---

## 4. Rust std (docs version 1.100.1, fetched 2026-12-07)

- **R** https://doc.rust-lang.org/std/fs/struct.File.html#method.sync_all :
  "Attempts to sync all OS-internal file content and metadata to disk." and
  "dropping a `File` will ignore all errors."
- **R** Same page, top: "Errors detected on closing are ignored by the
  implementation of `Drop`. Use the method `sync_all` if these errors must be
  manually handled."
- **R** `sync_data`: "This function is similar to `sync_all`, except that it
  might not synchronize file metadata to the filesystem." and "Note that some
  platforms may simply implement this in terms of `sync_all`."
- **R** https://doc.rust-lang.org/std/fs/fn.rename.html : "Renames a file or
  directory to a new name, replacing the original file if `to` already
  exists." and "This will not work if the new name is on a different mount
  point." "This function currently corresponds to the rename function on
  Unix".
- **R (negative)** The `std::fs::rename` doc page does not contain the word
  "atomic" (I checked this with a text search). Atomicity comes from POSIX/Linux
  rename(2) (3.4), not from a Rust guarantee.
- **U** Rust std has no directory-fsync helper. The common method is
  `File::open(dir)?.sync_all()` on Unix. I did not find a primary Rust doc
  that states this.

---

## 5. Snapshot format versioning

- **R** Redis: https://raw.githubusercontent.com/redis/redis/7.4.1/src/rdb.h
  lines 17-20: "The current RDB version. When the format changes in a way that
  is no longer backward compatible this number gets incremented. */ #define
  RDB_VERSION 12". Writer, rdb.c line 1460:
  `snprintf(magic,sizeof(magic),"REDIS%04d",RDB_VERSION);`. Reader, rdb.c
  lines 3346-3347: `if (rdbver < 1 || rdbver > RDB_VERSION) {` ...
  `"Can't handle RDB format version %d"`. So a reader accepts older
  versions and does not accept newer ones.
- **R** PostgreSQL: pg_control.h line 25 `#define PG_CONTROL_VERSION 1700`,
  line 33: "Changing this struct requires a PG_CONTROL_VERSION bump.", line
  113-115: "Keep these fields at the same offset, especially
  pg_control_version; they won't be real useful if they move around."
- **R** The PostgreSQL reader stops on a mismatch, xlog.c (REL_17_0)
  https://raw.githubusercontent.com/postgres/postgres/REL_17_0/src/backend/access/transam/xlog.c
  lines 4369-4372: `if (ControlFile->pg_control_version != PG_CONTROL_VERSION)`
  -> FATAL "database files are incompatible with server", line 4388:
  "incorrect checksum in control file". Lines 4396-4400 also check
  CATALOG_VERSION_NO, and later lines check BLCKSZ, MAXALIGN, float format and
  other build constants.
- **I** For this server, the header has these parts: magic, format version
  at a fixed offset, a fingerprint, and the resume LSN. The fingerprint covers
  each item that changes the meaning of the cells (spec hash, PostgreSQL
  system identifier, timeline, table OIDs/relfilenodes, bucket width). On any
  mismatch, do not use the file and do a full reload. Because PostgreSQL is the source of truth, the safe failure
  mode is always "discard and reload", never "repair".

---

## 6. Open points for the other research tracks (I)

- How to keep WAL for replay across a restart with a persistent slot.
- What `max_slot_wal_keep_size` does when the server is down for a long time.
- If the exported snapshot / COPY start LSN and the logical stream confirmed
  LSN give an exact "checkpoint LSN" for cells. Exactly-once replay of sums
  and counts must have this LSN, because sums and counts are not idempotent.
- Where to put the file on Kubernetes with a read-only root fs (a PVC or
  emptyDir).
- What a RollingUpdate with maxSurge 1 means when two pods could share one
  volume. ECS Fargate ephemeral storage does not survive a
  task restart (U, not checked).
