# The save file

A full load reads each row of each spec table, and each restart puts
that load on PostgreSQL again. With `--save-dir`, `straum run
--reload-every` saves its store to a save file after each swap. A start
then serves the saved store when the save is younger than the interval
([ADR-0027](https://github.com/janbjorge/straum/blob/main/docs/adr/0027-a-restart-resumes-from-the-save-file.md)).
Without `--save-dir`, each start loads each table from PostgreSQL.

How does Straum know that the file it reads back is correct? A disk can
change a bit, cut a file or lose a write, and a file from another build
can have another layout. A full load is always correct, so the reader
refuses each file that it cannot prove whole. The format is in
`crates/straum-disk`.
[ADR-0026](https://github.com/janbjorge/straum/blob/main/docs/adr/0026-the-save-file-is-a-container-of-checked-sections.md)
gives the rules, the alternatives and the reasons.
[`straum inspect`](cli.md#straum-inspect) reads a file for a person,
and the [glossary](glossary.md#saved-state) gives each term.

## The parts of a file

A save file is one stream. `FileWriter` in `write.rs` writes it, and
`FileReader` in `read.rs` reads it in the same order:

```text
+---------+---------+----------+-----------+-----+-----------+-----+
| magic   | version | file id  | section 0 | ... | section n | END |
| 8 bytes | u32     | 16 bytes | HEADER    |     |           |     |
+---------+---------+----------+-----------+-----+-----------+-----+
  byte 0    byte 8    byte 12    byte 28
```

The magic is `STRAUM\0\0`. The file id is 16 random bytes, new for each
save. Each integer is little-endian and has a fixed width, so one state
gives one byte string. Section 0 is always HEADER, and END is last.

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

The payload is opaque bytes, except in HEADER. The caller of
`FileWriter::write_frame` tells where each save frame ends, for example
at a record. A save frame holds at most 4 MiB. Flag bit 0 (`CRITICAL`)
marks a critical section. END lists each section again, so the reader
finds a lost or extra section.

HEADER has tag 1, and its payload is 92 bytes in one save frame. The
caller computes each field, and the start check compares them with
PostgreSQL and with this build
([A start from the save file](#a-start-from-the-save-file)). The reader
does not compare them. The offsets are in
[ADR-0026](https://github.com/janbjorge/straum/blob/main/docs/adr/0026-the-save-file-is-a-container-of-checked-sections.md).

| Field | Meaning |
| --- | --- |
| Log sequence number (LSN) | The write-ahead log (WAL) position that the saved state is complete up to |
| Timeline | The timeline of that LSN |
| System identifier | The identifier of the PostgreSQL server |
| Spec hash, schema hash | SHA-256 hashes ([The origin](#the-origin)) |
| Format fingerprint | Changes when the encoding of the store changes |

## The CRCs

Each cyclic redundancy check (CRC) is CRC-32C, from our own safe code
in `crc.rs`. Each CRC starts with a seed, so a correct part from another
file or another position fails its CRC:

| CRC | Covers | Seed | Place |
| --- | --- | --- | --- |
| Head CRC | The tag, the flags and the length | File id, section index | After the head |
| Frame CRC | The frame length and the payload | File id, section index, frame index | After each save frame |
| Section CRC | The payload of all save frames | File id, section index | Only in END |
| END CRC | END up to the CRC | File id | The last 4 bytes |

A CRC-32C finds each error of 3 bits only up to about 256 MiB. So each
save frame has its own CRC, and a section can be larger than that.

## Whole, damaged or unsupported

`FileReader::open` checks the magic, then the version, before any CRC.
Then it checks each section in order. It compares each length with the
bytes that remain before it allocates. It holds one save frame at a time,
so a large file uses little memory.

The reader gives one of four results. A file is whole when END matches
each section and no byte follows. A `ReadError::Corrupt` gives the
byte, the section and the save frame of the problem. A
`ReadError::Unsupported` gives another version, an unknown critical tag
or an unknown flag bit. A `ReadError::Io` comes from the disk.

After each outcome except a whole file, the caller loads in full. The
caller uses the content only after `next_section` gives `None`, because
only then did END match.

`straum inspect` prints each part of a file as the reader checks it, and
its exit code tells the outcomes apart. This is the golden file with
only HEADER, 180 bytes:

```text
$ straum inspect crates/straum-disk/tests/golden/header-only-v2.straum
file:               crates/straum-disk/tests/golden/header-only-v2.straum, 180 bytes
version:            2
file id:            000102030405060708090a0b0c0d0e0f
LSN:                1/6B374D48
timeline:           3
system identifier:  8286643330360056508
spec hash:          404142434445464748494a4b4c4d4e4f505152535455565758595a5b5c5d5e5f
schema hash:        808182838485868788898a8b8c8d8e8f909192939495969798999a9b9c9d9e9f
format fingerprint: 0102030405060708
section 0:          HEADER, critical, flags 0x1, 92 bytes at byte 28
  frames:           1 read, each CRC matches
END:                at byte 148, 1 sections, matches
problem:            none, the file is whole
```

[Command line](cli.md#straum-inspect) gives each line of a damaged file
and the exit code of each outcome.

## A durable save

`save.rs` writes a file to disk so that a crash leaves a whole file:

```text
lock straum.lock
  -> write straum-save-RANDOM.tmp, sync_data after each 64 MiB
  -> sync_all
  -> rename over the old file
  -> sync the directory
```

`Directory::lock` takes `straum.lock` and deletes the temp files that an
earlier process left. A second process gets `LockError::Held`. A
failure before the rename keeps the old file. A failed directory sync
after the rename leaves the old file or the new file, and each one is
whole. The caller treats a failed save as not durable.

Straum makes the lock file and each temp file with mode `0600`, and a
new save directory with mode `0700`. It does not change the mode of a
directory that is there. Only Straum may write the save
directory. A CRC does not stop a user who can write there.

## A later version

A later build can add a section with a new tag. The caller gives a
`Criticality` to `FileWriter::begin_section`. An older build checks the
CRCs of an unknown optional section and skips it. An unknown critical
section makes the file unsupported, so the older build loads in full.
Tag 0 is END and tag 1 is HEADER (`WriteError::ReservedTag`).

Flag bit 1 is for compressed save frames later. Version 2 does not set
it, and a version 2 reader finds a file that sets it unsupported. A
change to the layout of the container changes `VERSION`. Straum has no
reader for another version, so it refuses a version 1 file and loads in
full. A change to the encoding in a section changes the format
fingerprint in HEADER.

## The encoding of the store

`Store::encode` in `store/save.rs` writes the store, and
`Store::decode` makes it again from the bytes and the spec. The binary
puts the bytes in the section with tag 2
([The file of straum run](#the-file-of-straum-run)).

For each fact, the encoding holds the column types, the codes and the
keyed cells. For each dim, it holds the column types, the codes and the
rows. It does not hold the bound cells or the `Touched` marks, so Straum
treats a decoded store as touched whole, as after a load. The encoder
a record, so each piece fits in one save frame.

`Store::decode` checks each value before it uses it, and it never
allocates from a length before the bytes are there. A value that breaks
a rule is a `DecodeError::Invalid`, and the caller loads in full. The
last 8 bytes are a check value over the rest. It does not check that the
levels of a fact agree, because only a person who can write the volume
can make such a file. The layout, each check and the steps to change
the encoding are in
[ADR-0026](https://github.com/janbjorge/straum/blob/main/docs/adr/0026-the-save-file-is-a-container-of-checked-sections.md).

`Store::FORMAT_FINGERPRINT` is the check value of a golden store. A
change of the encoding changes it, so the test
`the_fingerprint_is_the_check_of_the_golden_store` fails until the
constant has the new value. `just cost-bench` gives the bytes of a
store the size of the taxi month, and the time to encode and decode it.

## The file of straum run

`straum run --reload-every SECONDS --save-dir DIRECTORY` keeps one file,
`DIRECTORY/straum.save`. The binary makes the directory if it is not
there, and holds its lock while it runs. A second Straum on the same
directory stops at its start. `saved.rs` in `crates/straum` is the
adapter of the `Saved` port of `straum-app`.

The file holds HEADER, then two critical sections. The first has tag 3:
the snapshot time of the store, in Unix seconds on the clock of the
server. The second has tag 2: the encoding of the store.

The start refuses a file with no tag 3 before the store and loads in full.
The section head needs the length before the first save frame. So a save
encodes the store two times: it counts the bytes, then writes them.
Thus no copy of the store is in memory.

A save holds the lock of the store for reading. Asks go on during a
save, but the writer applies no commit until the save ends.

### The origin

The origin is what the cells agree with. A start reads it first, and
the save of that start writes it. A round reads it again before its
load, and the save of that round writes it. Each later connection of
the start goes to the server that the origin came from. Thus a list of
hosts cannot give the origin of one server to the cells of another:

| Field | From |
| --- | --- |
| System identifier, timeline | One SQL statement on a plain connection ([A start in the reload mode](#a-start-in-the-reload-mode)) |
| Spec hash | SHA-256 of the spec as Straum parsed it, so a change of a comment or of white space keeps it |
| Schema hash | SHA-256 of each spec table in the order of the spec: its OID, its file node, its replica identity, and each column with its number, name and type, dropped columns too |
| Format fingerprint | `Store::FORMAT_FINGERPRINT` of this build |

PostgreSQL computes both hashes with `sha256()` (`origin.rs` in
`straum-pg`). A rewrite of a table, such as `VACUUM FULL`, `CLUSTER` or
`TRUNCATE`, gives it a new file node. So a rewrite changes the schema
hash, and the next start loads in full.

### A start from the save file

A start does these steps (`Writer` in `straum-app`). First it reads the
origin from the server. Then it reads the header of the file, and no
store. A damaged file, a file of another layout and a missing file each
count as no file, and the log says `cannot use the save file:` and the
reason.

Then the start renames `straum.save` to `straum.save.serving` and syncs
the directory. Thus a crash in a decode leaves no `straum.save`. The
next start loads in full, and the lock of the directory deletes
`straum.save.serving`. A failed rename stops the start. If the start
cannot use the header, or the store does not decode, it deletes the file.

Last, the start checks the file as
[A start in the reload mode](#a-start-in-the-reload-mode) tells, and
decodes the store for the spec. A store that does not decode counts as
no file.

### A start in the reload mode

With `--reload-every`, a start serves the saved store in place of the
first load when each check passes (`serve` in `serve.rs`):

| Check | Passes when |
| --- | --- |
| Origin | The file reads whole. The format, the spec hash, the system identifier, the timeline and the schema hash agree. The schema hash includes the database |
| Clock | The snapshot time is not after the clock of the server |
| Age | The clock of the server minus the snapshot time is below the interval |

Both times come from the clock of the server, so the clock of the
host that runs Straum has no effect. The start and each round read the
origin, on a plain connection, with this statement:

```sql
SELECT (pg_control_system()).system_identifier,
       substr(pg_walfile_name(pg_current_wal_insert_lsn()), 1, 8)
```

A role that may not run these functions fails the start with a setup
problem that names the `GRANT` ([Reload
mode](postgresql.md#reload-mode)).

After a serve, Straum is ready at once, and it renames the file back to
`straum.save`. The lag is the age of the save, and the next round falls
due one interval after the saved snapshot. A serve writes no new store,
so that a second restart before the next swap finds the file. The log
says:

```text
straum: served the save file; serving 0/17BE3F8, 12 s old
```

If a check fails, the log says `loads each table in full:` and the reason, for
example `the saved snapshot is as old as the reload interval or older`.
Then the first round loads each table.

The checks have these limits:

| Case | Result |
| --- | --- |
| A restore of PostgreSQL from a disk snapshot, or a clone of the server, keeps the system identifier and the timeline | A start inside the interval serves the save. The next round corrects the store |
| A schema change or a failover during a round | Its save has the old origin, so the next start loads in full |
| A stop during a save | No save is younger than the interval, so the next start loads in full |

### Saves while Straum runs

In the reload mode, the writer saves after each swap, the first load
included, and not at an interval. A save writes the store, the LSN of
the store and its snapshot time. A save that fails keeps the old file,
and Straum goes on. A failed save does not change `ready`, but
`GET /status` shows it in `save_error` and `save_error_at` until a good
save clears them. `last_save` gives the time of the last good save
([endpoints](asks.md#endpoints)). The log says each outcome, and a
failed save says `the save at LSN failed:` and the error:

```text
straum: saved the store at 0/17BE3F8 in 0.0 s
```

A round that cannot read the origin makes no save. The log says
`cannot read the origin, so no save:` and the error. A stop with SIGTERM,
SIGINT or SIGHUP makes no save, and a kill or a crash saves nothing.
In each case the file of the last save stays.

## Test the format

Run `just test straum-disk`. The golden files freeze the bytes of version
2. The tests compare them with a reference encoder, so each change of the
bytes fails until the golden files change. The steps to change
the layout are in
[ADR-0026](https://github.com/janbjorge/straum/blob/main/docs/adr/0026-the-save-file-is-a-container-of-checked-sections.md).
