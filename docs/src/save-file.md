# The save file

A full load reads each row of each spec table, and each restart puts
that load on PostgreSQL again. With `--save-dir`, `straum run --wal
physical` saves its cells to a save file, at an interval and at a clean
stop. A start resumes from that file when each check passes, and skips
the full load
([ADR-0027](https://github.com/janbjorge/straum/blob/main/docs/adr/0027-a-restart-resumes-from-the-save-file.md)).
In the reload mode, `straum run --reload-every` saves after each swap.
A start then serves the saved store when the save is younger than the
interval ([A start in the reload mode](#a-start-in-the-reload-mode)).
Without `--save-dir`, each start loads each table from PostgreSQL.

This page tells how Straum writes the file, and how it knows that the
file it reads back is correct. Then it tells how `straum run` uses the
file. The format is in `crates/straum-disk`, and
[ADR-0026](https://github.com/janbjorge/straum/blob/main/docs/adr/0026-the-save-file-is-a-container-of-checked-sections.md)
gives the rules and the reasons.
[`straum inspect`](cli.md#straum-inspect) reads a file for a person.
The [glossary](glossary.md#saved-state) gives each term.

## Why Straum has its own format

A disk can change a bit, cut a file or lose a write. A file from
another build can have another layout. If Straum accepts such a file,
it gives wrong answers. A full load is always correct, so the reader
must refuse each file that it cannot prove whole.

The research examined SQLite, RocksDB, LMDB, `redb`, `fjall`,
Parquet, Protobuf, `serde` and Arrow IPC. Each one adds a dependency,
a C build or `unsafe` code. Some of them also leave a part of the file
without a check. SQLite has no page checksum by default. The page CRC
of Parquet is optional and does not cover the page header. Protobuf
can give two byte strings for one state.

Our own format gives these gains:

- Each save frame of at most 4 MiB has its own cyclic redundancy check
  (CRC). So the CRC finds each error of 3 bits.
- Each CRC starts with a seed. A correct part from another file or
  another position fails its CRC.
- The head CRC covers the tag, the flags and the length of a section.
- The reader checks the version before any CRC. So a file of another
  version is unsupported, not damaged.
- A later build can add a section, and an older build can skip it.
- The crate has no dependency and no `unsafe` code.

ADR-0026 gives each alternative and the research behind each gain.

## The parts of a file

A save file is one stream. `FileWriter` in `write.rs` writes it from
the first byte to the last. `FileReader` in `read.rs` reads it in
the same order:

```text
+---------+---------+----------+-----------+-----+-----------+-----+
| magic   | version | file id  | section 0 | ... | section n | END |
| 8 bytes | u32     | 16 bytes | HEADER    |     |           |     |
+---------+---------+----------+-----------+-----+-----------+-----+
  byte 0    byte 8    byte 12    byte 28
```

The magic `STRAUM\0\0` never changes. The version stays at byte 8
in each version. The file id is 16 random bytes, new for each save
(`FileId::random`). Each integer is little-endian and has a fixed
width, so one state gives one byte string. Section 0 is always HEADER
(`Header`). END is the last part, and no byte follows it.

## A section and its save frames

A section is a head and save frames:

```text
section head: 20 bytes
+-----+-------+--------+----------+
| tag | flags | length | head CRC |
| u32 | u32   | u64    | u32      |
+-----+-------+--------+----------+
save frame 0, save frame 1, ... each one:
+--------+-------------------------+-----------+
| length | payload                 | frame CRC |
| u32    | 1 byte to 4 MiB         | u32       |
+--------+-------------------------+-----------+
```

The payload is opaque bytes. The container does not know their
encoding, except in HEADER. The caller tells `FileWriter::write_frame`
where each save frame ends, for example at a record. A save frame holds
at most `FRAME_MAX`, 4 MiB. The lengths of the save frames add up to
the length in the head. Flag bit 0 (`CRITICAL`) marks a critical
section.

END lists each section again, so the reader can find a lost or extra
section:

```text
+-------+-------+--------------------------------+---------+
| tag 0 | count | one entry for each section:    | END CRC |
| u32   | u32   | tag, flags, length, section    | u32     |
|       |       | CRC (20 bytes)                 |         |
+-------+-------+--------------------------------+---------+
```

## The bytes of HEADER and END

HEADER is section 0, with tag 1 and flags `0x1` (critical). Its
payload is `HEADER_LENGTH`, 100 bytes, in one save frame. The caller
computes each field. The start check compares them with PostgreSQL and
with this build
([A start from the save file](#a-start-from-the-save-file)). This map
gives the offsets in a file with only HEADER:

```text
offset  size  part
     0     8  magic "STRAUM\0\0"
     8     4  version, 1
    12    16  file id
    28     4  section head: tag, 1 (HEADER)
    32     4  section head: flags, 0x1 (critical)
    36     8  section head: length, 100
    44     4  section head: head CRC
    48     4  save frame 0: length, 100
    52     8    log sequence number (LSN), u64
    60     8    redo point, u64
    68     4    timeline, u32
    72     8    system identifier, u64
    80    32    spec hash
   112    32    schema hash
   144     8    format fingerprint, u64
   152     4  save frame 0: frame CRC
```

The LSN is the write-ahead log (WAL) position that the saved state is
complete up to. The redo point is a checkpoint redo point that a resume
streams from. A save of the reload mode writes 0 there. The timeline
is the timeline of that LSN. The spec hash and the schema hash are
SHA-256 hashes
([The origin](#the-origin)). The format fingerprint changes when the
encoding of the store changes.

The reader does not compare the fields. A redo point after the LSN
reads whole, and the start check refuses it (ADR-0027).

END follows the last section. In the same file it starts at byte 156:

```text
offset  size  part
   156     4  tag, 0 (END)
   160     4  count of sections, 1
   164     4  entry 0: tag, 1
   168     4  entry 0: flags, 0x1
   172     8  entry 0: length, 100
   180     4  entry 0: section CRC
   184     4  END CRC
   188        the end of the file
```

Each END entry has `END_ENTRY_LENGTH`, 20 bytes. So END has 12 bytes
and 20 bytes for each section.

## The CRCs

Each CRC is CRC-32C, from our own safe code in `crc.rs`. Each CRC
starts with a seed from `format.rs`:

| CRC | Covers | Seed | Place |
| --- | --- | --- | --- |
| Head CRC | The tag, the flags and the length | File id, section index (`section_seed`) | After the head |
| Frame CRC | The frame length and the payload | File id, section index, frame index (`frame_seed`) | After each save frame |
| Section CRC | The payload of all save frames | File id, section index (`section_seed`) | Only in END |
| END CRC | END up to the CRC | File id (`end_seed`) | The last 4 bytes |

A CRC-32C finds each error of 3 bits only up to about 256 MiB. So
each save frame has its own CRC, and a section can be larger than
that. The writer computes each CRC while it writes, so it does not
read the file again.

## Whole, damaged or unsupported

`FileReader::open` reads the magic, then the version, before it checks
any CRC. A wrong magic makes the file damaged. A version that is not
`VERSION` makes it unsupported. Then the reader checks each section in
order: the head CRC, the flag bits, the tag and each save frame. It
compares each length with the bytes that remain before it allocates. It
holds one save frame at a time, so a large file uses little memory.

The reader gives one of three outcomes. A file is whole when END
matches each section and no byte follows. A `ReadError::Corrupt` gives
the `Problem`, the byte, the section and the save frame. A
`ReadError::Unsupported` gives another version, an unknown critical
tag or an unknown flag bit. A `ReadError::Io` comes from the disk. In
each case except a whole file, the caller loads in full.

The caller uses the content only after `next_section` gives `None`,
because only then did END match. `inspect` in `inspect.rs` records
each part as the reader checks it. `straum inspect` prints that
`Report`, and its exit code tells the three outcomes apart.

## An example: a file with only HEADER

The golden file `header-only.straum` has the 188 bytes of the maps
above. `straum inspect` prints each part of it:

```text
$ straum inspect crates/straum-disk/tests/golden/header-only.straum
file:               crates/straum-disk/tests/golden/header-only.straum, 188 bytes
version:            1
file id:            000102030405060708090a0b0c0d0e0f
LSN:                1/6B374D48
redo point:         1/6B371C20
timeline:           3
system identifier:  8286643330360056508
spec hash:          404142434445464748494a4b4c4d4e4f505152535455565758595a5b5c5d5e5f
schema hash:        808182838485868788898a8b8c8d8e8f909192939495969798999a9b9c9d9e9f
format fingerprint: 0102030405060708
section 0:          HEADER, critical, flags 0x1, 100 bytes at byte 28
  frames:           1 read, each CRC matches
END:                at byte 156, 1 sections, matches
problem:            none, the file is whole
```

The lines tell this:

- `file`: the path and the length of the file, 188 bytes.
- `version` and `file id`: bytes 8 to 27. The test writes the file id
  `00` to `0f` so that the bytes never change.
- `LSN` to `format fingerprint`: the seven fields of HEADER, from the
  payload at byte 52. The LSN and the redo point show in the form that
  PostgreSQL uses.
- `section 0`: the head at byte 28, with tag 1, flags `0x1` and the
  length 100.
- `frames`: the reader read one save frame, and its frame CRC matches.
- `END`: END starts at byte 156, counts one section and matches it.
- `problem`: the reader found no problem, so the file is whole.

[Command line](cli.md#straum-inspect) gives each line of a damaged
file and the exit code of each outcome.

## A durable save

`save.rs` writes a file to disk so that a crash leaves a whole file:

```text
lock straum.lock
  -> write straum-save-RANDOM.tmp, sync_data after each 64 MiB
  -> sync_all
  -> rename over the old file
  -> sync the directory
```

`Directory::lock` takes `straum.lock` with `File::try_lock`. Then it
deletes the temp files that an earlier process left. A second process
gets `LockError::Held`. `Directory::create_temp` gives a `TempFile`
with a new random name. The `TempFile` calls `sync_data` after each
`SYNC_STEP` of 64 MiB, so the dirty pages do not grow without a limit.
`Directory::publish` calls `sync_all`, renames the temp file and syncs
the directory.

A failure before the rename keeps the old file, and the `TempFile`
deletes itself when it drops. A failed directory sync after the rename
leaves the old file or the new file, and each one is whole. The caller
treats a failed save as not durable.

`Directory::lock` makes the lock file and `Directory::create_temp`
makes each temp file with mode `0600`. Straum makes a new save
directory with mode `0700`, and it does not change the mode of a
directory that is there. Only Straum may write the save directory.
A CRC does not stop a user who can write there (ADR-0026).

## A later version

A later build can add a section with a new tag. The caller gives a
`Criticality` to `FileWriter::begin_section`. An older build checks
the CRCs of an unknown optional section and skips it. An unknown
critical section makes the file unsupported, so the older build loads
in full. Tag 0 is END and tag 1 is HEADER, so no other section takes
them (`WriteError::ReservedTag`).

Flag bit 1 is for compressed save frames later. Version 1 does not set
it. A version 1 reader finds the file unsupported if a section sets it.
A change to the layout of the container changes `VERSION`. Straum has
no reader for an older or a newer version. Version 1 changed its HEADER
one time, before any program wrote a save file (ADR-0026). A change to
the encoding in a section changes the format fingerprint in HEADER,
which the caller computes.

## The encoding of the store

`straum-domain` gives the bytes of the store for a section, and reads
them back. `Store::encode` in `store/save.rs` writes the store, and
`Store::decode` makes it again from the bytes and the spec. The binary
puts them in the section with tag 2
([The file of straum run](#the-file-of-straum-run)).

The encoding holds the column types, the codes and the keyed cells of
each fact, then the column types, the codes and the rows of each dim.
It does not hold the bound cells. `Store::decode` pours the keyed cells
into them, as a dim truncate does. It does not hold the `Touched`
marks, so a decoded store is touched whole, as after a load.

`Store::encode` gives the bytes in pieces of at most `piece_max`
bytes, one piece at a time. Each piece ends where a record ends, so the
caller can give each piece to `FileWriter::write_frame` with
`piece_max` set to `FRAME_MAX`. A long text or a long list continues
in the next records, so a record is never long. `Store::decode` takes
the pieces in the same order. A record that continues past the end of
its piece is an error.

Each integer is little-endian and has a fixed width. The encoding sorts
each hash map, so one state gives one byte string. This is the layout,
in order:

```text
store   header, each fact, each dim, check
header  facts u64, dims u64
fact    types, shape, the codes of each key part, each level
types   count u64, then for each column a tag u8, and a scale u32
        or a zone flag u8
shape   columns u64, key parts u64, inputs u64, a kind u8 for each
        input, levels u64, then for each level the width u32 and a
        horizon flag u8, and the horizon i64 when it is set
codes   count u64, then each value in its own record
level   buckets u64, then each bucket in time order
bucket  a time flag u8 and the start i64, cells u64, a flag u8 for
        each count of distinct values, then each cell in its own record
cell    a code u32 for each key part, rows u64, an entry for each state
dim     types, key columns u64, attributes u64, the codes of each
        attribute, keys u64, then for each key in ascending order: the
        key values, rows u64, a code u32 for each attribute of each row
value   a tag u8, then nothing (null), a u8 (bool), an i64 (int),
        length u64 and UTF-8 (text), an i32 (date) or 16 bytes (uuid)
check   u64
```

| State | Entry of a cell |
| --- | --- |
| `Count` | Nulls u64 |
| `Sum` | Sum i128, nulls u64, and for a variance the sum of squares as two u128 |
| `Extent`, `Distinct` of numbers | Count u64, then each value i64 and its count u64, ascending |
| `Distinct` of values | Count u64, then each value and its count u64, sorted |
| `Bools` | Trues u64, falses u64 |

The check is the last 8 bytes. It reads the bytes before it in blocks
of 64 bytes, and pads the last block with zeros. Word `i` of 8 bytes in
each block goes to lane `i` of 8 lanes. Each lane mixes its words as
splitmix64 mixes its state. Then one state mixes each lane in order, and
then the length in bytes. Each step is a bijection, so a change in one
word always changes the check. The lanes do not wait for each other, so
one thread computes the check fast.

`Store::decode` checks each value before it uses it. It never
allocates from a length or a count before the bytes are there. A code
must be one that its column gave, and a count of values or nulls must
not be more than the rows of its cell. Keys, values and bucket starts
must be in ascending order, and a bucket must be on an edge of its
width. A shape of other views is an error too. Each error is a
`DecodeError::Invalid` with the byte and the `Problem`. Then the caller
loads in full.

`Store::decode` does not check that the levels of a fact agree. A file
with a daily cell that is not the sum of its hourly cells decodes, and
its asks disagree. Damage on disk cannot make such a file, because the
CRCs and the check value find each changed bit. Only a person who can
write the volume can make it (ADR-0026). A check would cost a rebuild
of each wider level, and decode stays fast without it.

### The format fingerprint

`Store::FORMAT_FINGERPRINT` is the check of the encoding of the golden
store in `crates/straum-domain/src/store/save/tests.rs`. The binary
writes it in the format fingerprint of HEADER. A change of the encoding
changes the check of the golden store, so the test
`the_fingerprint_is_the_check_of_the_golden_store` fails.

To change the encoding, do these steps in one commit:

1. Change the encode and the decode of the part together:
   `encoding.rs`, `codes.rs`, `projection.rs`, `rollup/save.rs` or
   `store/save.rs`.
2. Add a test for each new check of the decode, with a broken value
   that the decode refuses.
3. Run `just test straum-domain`. The fingerprint test fails and gives
   the new value.
4. Set `FORMAT_FINGERPRINT` to that value.
5. Change the layout on this page.

`just cost-bench` gives the bytes of a store the size of the taxi month,
the bytes for each row, and the time to encode and decode it.

## The file of straum run

`straum run --save-dir DIRECTORY`, with `--wal physical` or
`--reload-every`, keeps one file, `DIRECTORY/straum.save`. The binary
makes the directory if it is not there, and holds its lock while it
runs. A second Straum on the same directory stops at its start.
`saved.rs` in `crates/straum` is the adapter of the `Saved` port of
`straum-app`.

The file holds HEADER, then one critical section with tag 2, the
encoding of the store. A save of the reload mode puts one more
critical section with tag 3 before the store: the snapshot time of the
store, in Unix seconds on the clock of the server, a u64 in 8 bytes.
An older build finds that file unsupported, and loads in full. The
version stays 1. Each save frame of the store holds one piece of
`Store::encode`. The section head needs the length before the first
save frame, so a save encodes the store two times. The first time
counts the bytes, and the second time writes them. Thus no copy of the
store is in memory.

A save holds the lock of the store for reading. Asks go on during a
save, but the writer applies no commit until the save ends. The encode
of a store the size of the taxi month takes about 7 ms
(`just cost-bench`), and a save encodes two times and syncs the file.

### The origin

The origin is what the cells agree with. A start reads it before it
opens a stream, and each save of that run writes it. The stream of the
start then connects to the server that the origin came from. Thus a
list of hosts cannot give the origin of one server to the cells of
another:

| Field | From |
| --- | --- |
| System identifier, timeline | `IDENTIFY_SYSTEM` on a replication connection. In the reload mode, one SQL statement on a plain connection ([A start in the reload mode](#a-start-in-the-reload-mode)) |
| Spec hash | SHA-256 of the spec as Straum parsed it, so a change of a comment or of white space keeps it |
| Schema hash | SHA-256 of each spec table in the order of the spec: its OID, its file node, its replica identity, and each column with its number, name and type, dropped columns too |
| Format fingerprint | `Store::FORMAT_FINGERPRINT` of this build |

PostgreSQL computes both hashes, with `sha256()`, so the binary needs
no hash code (`origin.rs` in `straum-pg`). A rewrite of a table, such
as `VACUUM FULL`, `CLUSTER` or `TRUNCATE`, gives it a new file node.
So a rewrite changes the schema hash, and the next start loads in full.

### A start from the save file

A start does these steps (`Writer` in `straum-app`):

1. Read the origin from the server.
2. Read the header of the file. This reads no store. A damaged file,
   a file of another layout and a missing file each count as no
   file. The log says `cannot use the save file:` and the reason.
3. Delete the file. The read in step 2 already deleted it: it unlinks
   the file after it opens the file and before it decodes anything.
   Thus a crash in a decode does not repeat at each start. A resume
   that fails is never tried again, and the next start loads in full.
4. Call `decide` on the header. A full load says its reason in the
   log, for example `loads each table in full: the server is on
   another timeline than the save file`.
   Only the physical stream resumes, and each doubt gives a full load.
   A header that `decide` refuses never causes a decode of the store.
5. For a resume, decode the store for the spec. A store that does not
   decode counts as no file, and the log says `cannot use the save
   file:` and the reason.
6. For a resume, `Postgres::resume` in `straum-pg` makes a new
   temporary physical slot and streams from the saved redo point. A
   status update with that redo point goes to the server at once, so
   the slot holds the WAL of the catch-up. Skip each commit at or below
   the saved LSN. Apply the commits after it to the saved store,
   outside the lock of the store, until the stream reaches where the
   server stood when the resume began. Then swap the store in, as after a
   load, and `Step::Resumed` says so. No table loads.

Until step 6 ends, Straum is in the loading state, as during a full
load. `/readyz` says `not ready: loading`, and asks get 503
([States](deploy.md#states)).

A resume can fail in two ways. A server that no longer holds the WAL
sends `58P01`, and the source gives a `WalRemoved` error with the LSN
that the stream reached. Before the saved LSN, `refused` gives a full
load in the same start. A `WalRemoved` at or after the saved LSN fails
the writer, as does a commit after the saved LSN that is not whole in
the WAL read. Then Straum stops, and the next start loads in full,
because the file is gone. Each other failure stops Straum too.

### A start in the reload mode

With `--reload-every`, a start serves the saved store in place of the
first load when each check passes (`serve` in `resume.rs`):

1. The file reads whole. The format, the spec hash, the system
   identifier, the timeline and the schema hash agree, as for a resume.
2. A reload wrote the file. A save of a stream gives a full load, and
   a stream gives a full load for the save of a reload.
3. The snapshot time is not after the clock of the server.
4. The age of the save is below the interval. The age is the clock of
   the server minus the snapshot time.

Both times come from the clock of the server, so the clock of the
host that runs Straum has no effect. The start reads the origin one
time, on a plain connection, with this statement:

```sql
SELECT (pg_control_system()).system_identifier,
       substr(pg_walfile_name(pg_current_wal_insert_lsn()), 1, 8)
```

A role that may not run these functions fails the start with a setup
problem that names the `GRANT` ([Reload
mode](postgresql.md#reload-mode)).

The start reads the file, then deletes it, as for a resume. After a
serve, Straum is ready at once. The lag is the age of the save, and
the next round falls due one interval after the saved snapshot.
Straum then writes the save again, so that a second restart before
the next swap finds it. The log says:

```text
straum: served the save file; serving 0/17BE3F8, 12 s old
```

Else the log says `loads each table in full:` and the reason, for
example `the saved snapshot is as old as the reload interval or
older`. Then the first round loads each table.

The checks have these limits:

- A restore of PostgreSQL from a disk snapshot, or a clone, keeps the
  system identifier and the timeline. A start inside the interval does
  not find it, and serves the save. The next round corrects the store.
- Each save of a run writes the origin of its start. So a schema
  change or a failover during the run makes the next start load in
  full.
- A stop during a save leaves no save that is younger than the
  interval, so the next start loads in full.

### Saves while Straum runs

On a stream, the writer saves each `--save-every` seconds, 300 by
default. The interval counts from the end of the last save, or from
the start. A
save writes the store, the LSN of the last commit that the writer
applied, and the newest safe redo point that the stream gives for that
LSN (`Source::redo`). Without a safe redo point, the writer skips the
save and tries again after the interval. A save that fails keeps the
old file, and Straum goes on. The log says each outcome, and a failed
save says `the save at LSN failed:` and the error:

```text
straum: saved the store at 0/17BE3F8 with the redo point 0/17BDC80 in 0.0 s
straum: skipped a save at 0/17BE3F8: the stream knows no safe redo point yet
```

A save needs a safe redo point, which the stream finds in
`wal/redo.rs`. The first `RUNNING_XACTS` after a checkpoint record
gives `next_xid`. A later one with an oldest running xid at or past it
makes the redo point safe from that record on. Each transaction that
runs then got its xid after the redo point, so a resume reads it whole.
`Postgres::redo` gives the newest safe redo point for an applied LSN,
or `None`.

In the reload mode, the writer saves after each swap, the first load
included, and not at an interval. The save holds the snapshot time in
place of a redo point, and its log line names no redo point.
`--save-every` with `--reload-every` on the command line is an error.

On a stream, a stop with SIGTERM, SIGINT or SIGHUP saves one more
time, after the
asks in flight end. `run` sets the flag of `Writer::stopper`. The next step of
the writer reads the server's WAL, saves as above, gives
`Step::Stopped` and applies no more commits. Thus a restart catches up
only on the WAL written after the stop. A WAL reading that fails gives
no save, and the
process exits 1 as on each other failure. Straum waits 10 seconds at
most for this save. A signal during it ends Straum at once with exit 0,
and the save file of the save before stays valid. A save that does not
end in time keeps the file of the last save, and the log says:

```text
straum: the last save did not end in time: the next start uses the save before it
```

The same 10 seconds also cover a load or a resume that is in
progress at the stop. The writer saves only after it ends, so a long
load or resume saves nothing. A kill or a crash saves nothing, and the
file of the last save stays. The reload mode makes no save at a stop:
the save of the last swap stays.

## Test the format

Run the tests of the crate:

```text
just test straum-disk
```

The golden files in `crates/straum-disk/tests/golden` freeze the bytes
of version 1. `tests/disk/golden.rs` writes `header-only.straum` and
`sample.straum` again and compares each byte. It also compares them
with the reference encoder in `tests/disk/reference.rs`. Each change of
the bytes makes these tests fail. A new `VERSION` also changes the
bytes, so the tests fail until the golden files have the new bytes.

To change the layout, do these steps in one commit:

1. Increase `VERSION` in `format.rs`.
2. Write the new golden files by hand from the bytes of the new writer.
   No command writes them.
3. Check each new golden file against the reference encoder.
4. Change the layout on this page and in ADR-0026.
