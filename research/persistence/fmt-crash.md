# Crash safety of one large cache file: research notes

Date: 2026-12-07. Scope: torn writes, fsync on each filesystem that we
meet, crash test tools, write errors, and two writers on one volume.
The basic recipe (temp file, fsync, rename, fsync directory) is out of
scope. This report cites it only.

Tags: **R** = I read the claim in the fetched primary source.
**U** = not verified. **I** = my inference.

Copies of all sources are in `/tmp/persist-research/src/` (raw) and
`/tmp/persist-research/txt/` (text). The Linux kernel docs come from
tag v6.17. The Rust std source comes from tag 1.91.0. The xnu man
pages come from branch `main` on 2026-12-07. The man7.org pages are the
current versions on that date.

## 1. Torn writes and sector atomicity

**1.1 (R)** A disk can write some sectors of one request and not the
others. Source: PostgreSQL docs, "Reliability",
https://www.postgresql.org/docs/current/wal-reliability.html

> "the process of writing could fail due to power loss at any time,
> meaning some of the 512-byte sectors were written while others were
> not."

**1.2 (R)** PostgreSQL writes a full page image to the WAL for this
reason. Source:
https://www.postgresql.org/docs/current/runtime-config-wal.html
(`full_page_writes`)

> "a page write that is in process during an operating system crash
> might be only partially completed, leading to an on-disk page that
> contains a mix of old and new data."

**1.3 (R)** The same page says that many SSDs do not obey a flush command.
Source: https://www.postgresql.org/docs/current/wal-reliability.html

> "If you use SSDs, be aware that many of these do not honor cache flush
> commands by default."

**1.4 (R)** Linux reports the atomic write limits of a block device in
sysfs. Source: https://raw.githubusercontent.com/torvalds/linux/v6.17/Documentation/ABI/stable/sysfs-block

> "[RO] This parameter defines the largest block which can be written
> atomically with an atomic write operation."
> (`/sys/block/<disk>/atomic_write_unit_max_bytes`)

**1.5 (R)** `RWF_ATOMIC` exists since Linux 6.11. It works only with
`O_DIRECT`, a power-of-2 length and an aligned offset. Source:
https://man7.org/linux/man-pages/man2/pwritev2.2.html

> "RWF_ATOMIC (since Linux 6.11) Requires that writes to regular files
> in block-based filesystems be issued with torn-write protection."

> "Torn-write protection only works with O_DIRECT flag, that is,
> buffered writes are not supported."

**1.6 (R)** On ext4, an atomic write works only with hardware support.
ext4 has no software fallback. Source:
https://raw.githubusercontent.com/torvalds/linux/v6.17/Documentation/filesystems/ext4/atomic_writes.rst

> "NOTE: EXT4 does not support software or COW based atomic write,
> which means atomic writes on ext4 are only supported if underlying
> storage device supports"

**1.7 (R)** `statx` with `STATX_WRITE_ATOMIC` gives the limits for a
file. Support varies. Source:
https://man7.org/linux/man-pages/man2/statx.2.html

> "STATX_WRITE_ATOMIC ... (since Linux 6.11; support varies by
> filesystem)"

**1.8 (I)** `RWF_ATOMIC` does not help us. The unit is one block or
one cluster, at most a few KiB to MiB. Our file is GiB in size. The
container hosts, macOS and network shares often do not give it. A
CRC32C on each section, plus the temp file and rename recipe, detects a
torn write. Detection is sufficient because PostgreSQL is the source of
truth.

**1.9 (U)** NVMe reports AWUN and AWUPF (atomic write unit normal and
power fail). I did not fetch the NVMe base specification. Do not depend
on these fields.

## 2. fsync on the filesystems that we meet

### 2.1 Linux fsync

**2.1.1 (R)** fsync flushes the disk cache, but not the directory
entry. Source: https://man7.org/linux/man-pages/man2/fsync.2.html

> "This includes writing through or flushing a disk cache if present."

> "Calling fsync() does not necessarily ensure that the entry in the
> directory containing the file has also reached disk. For that an
> explicit fsync() on a file descriptor for the directory is also
> needed."

**2.1.2 (R)** fsync can fail with `ENOSPC` and `EIO`. Same source.

> "ENOSPC Disk space was exhausted while synchronizing."

### 2.2 ext4 and xfs

**2.2.1 (R)** ext4 `data=ordered` is the default. It writes data
before the metadata commit. Source:
https://raw.githubusercontent.com/torvalds/linux/v6.17/Documentation/admin-guide/ext4.rst

> "data=ordered (*) All data are forced directly out to the main file
> system prior to its metadata being committed to the journal."

**2.2.2 (R)** ext4 `auto_da_alloc` repairs the rename pattern without
fsync for some apps. Do not depend on it. Same source.

> "Many broken applications don't use fsync() when replacing existing
> files via patterns such as fd = open("foo.new")/write(fd,..)/close(fd)/
> rename("foo.new", "foo")"

**2.2.3 (R)** `data=writeback` can show stale data after a crash.
Same source.

> "running mounted with data=writeback can potentially leave stale data
> exposed in recently written files in case of an unclean shutdown"

**2.2.4 (R)** The 2009 ext4 data loss came from the rename pattern
without fsync. Source: Bornholt et al., ASPLOS 2016,
https://homes.cs.washington.edu/~bornholt/papers/ferrite-asplos16.pdf

> "A common replace-via-rename pattern (a) caused the "ext4 data loss"
> incident of 2009"

**2.2.5 (U)** xfs has no `auto_da_alloc` equivalent. I did not fetch
xfs docs that state this. Assume that, without fsync on xfs, a crash
gives a file with zero length or zero bytes.

### 2.3 overlayfs (container root filesystem)

**2.3.1 (R)** A `volatile` overlay mount skips all sync calls. Source:
https://raw.githubusercontent.com/torvalds/linux/v6.17/Documentation/filesystems/overlayfs.rst

> "Volatile mounts are not guaranteed to survive a crash."

> "all forms of sync calls to the upper filesystem are omitted."

**2.3.2 (R)** rename on a lower directory can fail with `EXDEV`. Same
source.

> "If this feature is disabled, then rename(2) on a lower or merged
> directory will fail with EXDEV ("Invalid cross-device link")."

**2.3.3 (R)** Two overlay mounts that share an upper layer give
undefined behaviour. Same source.

> "If files are accessed from two overlayfs mounts which share or
> overlap the upper layer and/or workdir path, the behavior of the
> overlay is undefined"

**2.3.4 (I)** Do not keep the cache file in the container root
filesystem. A container restart usually gives a new upper layer, so the
container loses the file anyway. Put the file and its temp file in the same
directory on a volume. Then rename never crosses a mount, and
`EXDEV` cannot occur.

### 2.4 tmpfs (emptyDir with `medium: Memory`)

**2.4.1 (R)** An unmount discards the tmpfs content. Source:
https://man7.org/linux/man-pages/man5/tmpfs.5.html

> "If a tmpfs filesystem is unmounted, its contents are discarded
> (lost)."

**2.4.2 (R)** Kubernetes counts a tmpfs emptyDir as container memory.
Source: https://kubernetes.io/docs/concepts/storage/ephemeral-storage/

> "The kubelet tracks tmpfs emptyDir volumes as container memory use,
> rather than as local ephemeral storage."

**2.4.3 (I)** A GiB cache file on a memory emptyDir doubles the memory
use of the pod. It can cause an OOM kill. It also does not survive a
node restart. Reject `medium: Memory` for this file, or document it as
unsupported.

### 2.5 NFS, EFS and SMB (Azure Files)

**2.5.1 (R)** NFS gives close-to-open consistency only. Source:
https://man7.org/linux/man-pages/man5/nfs.5.html

> "The behavior of checking at open time and flushing at close time is
> referred to as close-to-open cache consistency, or CTO."

**2.5.2 (R)** On NFS, a failed rename can be a completed rename.
Source: https://man7.org/linux/man-pages/man2/rename.2.html

> "On NFS filesystems, you can not assume that if the operation failed,
> the file was not renamed."

**2.5.3 (R)** NFS can lose a lock. Then I/O fails with `EIO`.
Source: https://man7.org/linux/man-pages/man2/fcntl_locking.2.html

> "When the filesystem determines that a lock has been lost, future
> read(2) or write(2) requests may fail with the error EIO."

**2.5.4 (R)** Since Linux 5.5, `flock` on SMB (CIFS) is a mandatory
byte-range lock. Source:
https://man7.org/linux/man-pages/man2/flock.2.html

> "the locks are not advisory anymore: any IO on a locked file will
> always fail with EACCES when done from a separate file descriptor."

**2.5.5 (R)** EFS uses NFSv4. Source:
https://docs.aws.amazon.com/efs/latest/ug/how-it-works.html

> "through the Network File System versions 4.0 and 4.1 (NFSv4)
> protocol."

**2.5.6 (U)** Azure Files SMB durability and rename semantics. The
fetched Microsoft page has no statement about fsync or rename. I did not
verify them.

**2.5.7 (I)** Do not support a network share for the cache file in the
first version. Azure Disk (a PVC) is a block device with ext4 or xfs.
That case is in 2.2.

### 2.6 macOS (APFS) and Rust std

**2.6.1 (R)** On macOS, fsync does not flush the drive cache. Source:
xnu `bsd/man/man2/fsync.2`,
https://raw.githubusercontent.com/apple-oss-distributions/xnu/main/bsd/man/man2/fsync.2

> "the drive itself may not physically write the data to the platters
> for quite some time and it may be written in an out-of-order
> sequence."

**2.6.2 (R)** `F_FULLFSYNC` asks the drive to flush. Source: xnu
`bsd/man/man2/fcntl.2`,
https://raw.githubusercontent.com/apple-oss-distributions/xnu/main/bsd/man/man2/fcntl.2

> "then asks the drive to flush all buffered data to the permanent
> storage device"

**2.6.3 (R)** Rust `File::sync_all` calls `fcntl(fd, F_FULLFSYNC)`
on Apple targets. `sync_data` does the same. Source: Rust 1.91.0,
`library/std/src/sys/fs/unix.rs` lines 1229-1236 and 1247-1250,
https://raw.githubusercontent.com/rust-lang/rust/1.91.0/library/std/src/sys/fs/unix.rs

```rust
    pub fn fsync(&self) -> io::Result<()> {
        cvt_r(|| unsafe { os_fsync(self.as_raw_fd()) })?;
        return Ok(());

        #[cfg(target_vendor = "apple")]
        unsafe fn os_fsync(fd: c_int) -> c_int {
            libc::fcntl(fd, libc::F_FULLFSYNC)
        }
```

`File::sync_all` calls `self.inner.fsync()` in
`library/std/src/fs.rs` line 662-663 (same tag).

**2.6.4 (I)** Use `sync_all` on macOS. Do not call `libc::fsync`
directly. `F_FULLFSYNC` is slow, but we write at an interval.

**2.6.5 (U)** The fcntl.2 page does not say if `F_FULLFSYNC` on a
directory file descriptor flushes the directory entry on APFS. I did not
verify this.

## 3. Crash-consistency test tools and papers

**3.1 (R)** ALICE found 60 crash vulnerabilities in 11 mature
applications. Source: Pillai et al., OSDI 2014,
https://www.usenix.org/conference/osdi14/technical-sessions/presentation/pillai

> "the correctness of these protocols is highly dependent on subtle
> behaviors of the underlying file system, which we term persistence
> properties."

> "find a total of 60 vulnerabilities, many of which lead to severe
> consequences."

**3.2 (R)** CrashMonkey and ACE simulate a crash after each persistence
point. They found rename atomicity bugs in Linux filesystems. Source:
Mohan et al., OSDI 2018,
https://www.usenix.org/conference/osdi18/presentation/mohan

> "all reported bugs result from crashes after fsync() related system
> calls."

> "The new bugs result in severe consequences like broken rename
> atomicity and loss of persisted files."

**3.3 (R)** POSIX does not define the result of a crash. Source:
Bornholt et al., ASPLOS 2016,
https://homes.cs.washington.edu/~bornholt/papers/ferrite-asplos16.pdf

> "But the POSIX file system interfaces do not define the possible
> outcomes of a crash."

The same paper lists the states of the rename pattern after a crash:
old, empty, partial new and new (Figure 1).

**3.4 (R)** `dm-log-writes` logs each write and flush. A tool replays
the log to a mark and runs a check. Source:
https://raw.githubusercontent.com/torvalds/linux/v6.17/Documentation/admin-guide/device-mapper/log-writes.rst

> "And that will replay the log until it sees a FUA request, run the
> fsck command and if the fsck passes it will replay to the next FUA"

**3.5 (R)** `dm-flakey` drops writes, fails writes or corrupts bytes.
Source:
https://raw.githubusercontent.com/torvalds/linux/v6.17/Documentation/admin-guide/device-mapper/dm-flakey.rst
(features `drop_writes`, `error_writes`, `corrupt_bio_byte`,
`random_write_corrupt`).

**3.6 (I)** A small project does not require a kernel tool. Use these tests:

1. Put a fault hook at each step boundary: after each section write,
   before and after fsync, before and after rename, before the
   directory fsync. At each hook, stop the write. Then load the cache.
   The load must return the old file, the new file or "no file". It
   must never return wrong data.
2. Make a property test that truncates the file at every byte offset
   near a section boundary. The load must reject each truncated file.
3. Make a property test that flips one bit at a random offset. The load
   must reject the file.
4. Make a test that writes zeros over a 4 KiB block. This simulates a
   lost sector after a crash. The load must reject the file.
5. Optional, Linux CI only: run one test in a VM on `dm-flakey` with
   `drop_writes`. Do not add this to the first version.

## 4. Disk full, EIO and short writes

**4.1 (R)** `write` can write fewer bytes than requested. Source:
https://man7.org/linux/man-pages/man2/write.2.html

> "Note that a successful write() may transfer fewer than count bytes."

**4.2 (R)** A write-back error can show only at fsync. Same source.

> "errors from write-back come with a promise that they may be reported
> by subsequent. write() requests, and will be reported by a subsequent
> fsync(2)"

**4.3 (R)** Rust `write_all` loops on short writes and retries only
`Interrupted`. A write of 0 bytes is an error. Source: Rust 1.91.0
`library/std/src/io/mod.rs` lines 1835-1847,
https://raw.githubusercontent.com/rust-lang/rust/1.91.0/library/std/src/io/mod.rs

```rust
                Ok(0) => {
                    return Err(Error::WRITE_ALL_EOF);
                }
                Ok(n) => buf = &buf[n..],
                Err(ref e) if e.is_interrupted() => {}
```

**4.4 (R)** A retry of fsync after a failure is not safe on Linux.
Source: https://wiki.postgresql.org/wiki/Fsync_Errors

> "you still only get the error once (so retrying fsync() is not OK)"

**4.5 (I)** On any error in the write path, stop the write. Delete the
temp file. Keep the old cache file. Do not retry fsync on the same file.
The next interval makes a new temp file. Log the error.

On `ENOSPC`, note that the old file plus the temp file use twice the
space. Check free space before the write. Or document that the volume
must have twice the file size.

## 5. Two writers on one volume

**5.1 (R)** `flock` locks belong to the open file description. Source:
https://man7.org/linux/man-pages/man2/flock.2.html

> "Locks created by flock() are associated with an open file
> description (see open(2))."

**5.2 (R)** The kernel releases a POSIX `fcntl` record lock when the
process closes any descriptor of the file. Source:
https://man7.org/linux/man-pages/man2/fcntl_locking.2.html

> "If a process closes any file descriptor referring to a file, then
> all of the process's locks on that file are released"

**5.3 (R)** Open file description locks (`F_OFD_SETLK`) do not have
this problem. Same source.

> "are only automatically released on the last close of the open file
> description, instead of being released on any close of the file."

**5.4 (R)** `O_CREAT | O_EXCL` fails if the name exists. Source:
https://man7.org/linux/man-pages/man2/open.2.html

> "EEXIST path already exists and O_CREAT and O_EXCL were used."

**5.5 (R)** `O_TMPFILE` makes a file without a name. Only some
filesystems support it. Same source.

> "O_TMPFILE requires support by the underlying filesystem; only a
> subset of Linux filesystems provide that support."

**5.6 (R)** rename replaces the target atomically for readers. Source:
https://man7.org/linux/man-pages/man2/rename.2.html

> "If newpath already exists, it will be atomically replaced, so that
> there is no point at which another process attempting to access
> newpath will find it missing."

**5.7 (I)** Two writers with unique temp names do not corrupt the file,
because each rename is atomic. The file of the last rename stays. The risk is
different: pod B can load the file that pod A wrote, from a different
database or a different config.

**5.8 (I)** A crash leaves the temp file on disk. At start, delete each
file that matches the temp name pattern in the cache directory. Do this
only after you take the lock. Otherwise you can delete the temp file of
a live writer.

**5.9 (R)** Rust std has `File::lock` and `File::try_lock` since
1.89.0. On Linux and Apple targets they call `flock`. No own `unsafe`
is necessary. Source: Rust 1.91.0 `library/std/src/fs.rs` lines 746-747
and 862-863, and `library/std/src/sys/fs/unix.rs` line 1366,
https://raw.githubusercontent.com/rust-lang/rust/1.91.0/library/std/src/fs.rs

> `#[stable(feature = "file_lock", since = "1.89.0")]`

> `let result = cvt(unsafe { libc::flock(self.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) });`

## Pitfalls for us

1. **Torn write inside the file.** What goes wrong: a crash writes some
   sectors and not others. Source: 1.1, 1.2. Defence: a CRC32C on each
   section and on the whole file. Verify all CRCs before you use any
   byte. Any mismatch deletes the file.
2. **A stale but valid file.** What goes wrong: a CRC proves integrity,
   not freshness. An old file with good CRCs loads old aggregates.
   Source: 5.7 (I). Defence: put the PostgreSQL system identifier, the
   database OID, the spec hash and the WAL position (LSN) in the header.
   On load, compare them with PostgreSQL. Resume from that LSN, or
   reload.
3. **No fsync before rename.** What goes wrong: after a crash, the
   new name points to an empty or partial file. Source: 2.2.2, 2.2.4,
   3.3. Defence: `sync_all` on the temp file before rename. Do not
   depend on ext4 `auto_da_alloc`.
4. **No directory fsync.** What goes wrong: after a crash, the rename
   is not on disk. Source: 2.1.1. Defence: open the directory and call
   `sync_all` on it after rename.
5. **macOS fsync does not flush the drive.** What goes wrong: tests on
   developer machines pass, but the data is not durable. Source: 2.6.1,
   2.6.3. Defence: use `File::sync_all` only. It uses `F_FULLFSYNC`
   on Apple targets.
6. **SSD does not obey flush.** What goes wrong: fsync returns, but
   the SSD loses data. Source: 1.3. Defence: none in software. The CRC detects the
   loss, and the server reloads from PostgreSQL.
7. **Short write.** What goes wrong: `write` writes part of the buffer.
   Source: 4.1. Defence: use `write_all`, never `write`. Source: 4.3.
8. **fsync error, then retry.** What goes wrong: the second fsync
   returns success, but the data is not on disk. Source: 4.4. Defence: on an
   fsync error, delete the temp file and do not rename. Make a new temp
   file at the next interval.
9. **ENOSPC.** What goes wrong: the disk is full in the middle of the
   write or at fsync. Source: 4.1, 2.1.2. Defence: treat it as 8. Keep
   the old file. Document that the volume must have twice the file size.
10. **Cache file on the container root.** What goes wrong: overlayfs
    with `volatile` skips sync, and a restart drops the upper layer.
    Source: 2.3.1. Defence: require a configured directory on a volume.
11. **Cache file on a memory emptyDir.** What goes wrong: the file
    counts as pod memory and can cause an OOM kill. Source: 2.4.2.
    Defence: document that Straum does not support `medium: Memory`
    for the cache.
12. **rename across mounts.** What goes wrong: `EXDEV`. Source:
    2.3.2, rename(2). Defence: make the temp file in the same directory
    as the target.
13. **Network share.** What goes wrong: rename can report failure after
    success, and the share can lose a lock. Source: 2.5.2, 2.5.3. Defence: do
    not support NFS, EFS or SMB in the first version. Document it.
14. **Two pods write one file.** What goes wrong: pod B overwrites the
    file of pod A, or deletes its temp file. Source: 5.7, 5.8 (I).
    Defence: take an exclusive lock with `File::try_lock` (flock) on
    a separate lock file in the cache directory. If another process
    holds the lock, do not write. Use a unique temp name with `O_CREAT | O_EXCL`.
15. **POSIX lock lost on close.** What goes wrong: the kernel releases an
    `fcntl` lock when any descriptor of the file closes. Source: 5.2.
    Defence: use `flock` or `F_OFD_SETLK`, never `F_SETLK`.
16. **Stale temp files.** What goes wrong: each crash leaves a GiB temp
    file. The disk fills. Source: 5.8 (I). Defence: delete files that
    match the temp pattern at start, after you take the lock.
17. **Test only the happy path.** What goes wrong: the bugs are at crash
    points between steps. Source: 3.1, 3.2. Defence: fault hooks at
    each step boundary, plus truncate and bit-flip property tests (3.6).
18. **RWF_ATOMIC as a fix.** What goes wrong: it works only with `O_DIRECT`,
    small aligned units and hardware support. Source: 1.5, 1.6.
    Defence: do not use it. Rely on CRC detection and reload.

## Not verified

- NVMe AWUN and AWUPF fields. I did not fetch the NVMe specification.
- xfs behaviour without fsync. I did not fetch xfs docs.
- Azure Files (SMB) fsync and rename semantics.
- EFS consistency beyond "NFSv4". The fetched page does not describe it.
- `F_FULLFSYNC` on a directory file descriptor on APFS.
- Docker Desktop on macOS: the fsync path through the VM file share for
  bind mounts and volumes.
- ECS Fargate ephemeral storage: the filesystem type and its fsync
  behaviour.
- The ALICE and CrashMonkey PDF bodies. I quote only the abstracts on
  the USENIX pages and one CrashMonkey PDF sentence for 3.2.
