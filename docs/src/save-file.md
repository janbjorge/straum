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

A save file is one stream. `FileWriter` in `file.rs` writes it, and
`inspect` in the same file reads it in the same order:

```text
+---------+---------+-----------+--------------+-----+-------+
| magic   | version | header    | save frame 0 | ... | check |
| 8 bytes | u32     | 100 bytes |              |     | u64   |
+---------+---------+-----------+--------------+-----+-------+
  byte 0    byte 8    byte 12     byte 112

save frame:
+--------+-----------------+
| length | bytes           |
| u32    | 1 byte to 4 MiB |
+--------+-----------------+
```

The magic is `STRAUM\0\0`. Each integer is little-endian and has a fixed
width, so one state gives one byte string. The length 0 comes after the
last save frame, and then the check.

The caller computes each field of the header. The start check compares
them with PostgreSQL and with this build
([A start from the save file](#a-start-from-the-save-file)). The offsets
are in
[ADR-0026](https://github.com/janbjorge/straum/blob/main/docs/adr/0026-the-save-file-is-a-container-of-checked-sections.md).

| Field | Meaning |
| --- | --- |
| Log sequence number (LSN) | The write-ahead log (WAL) position that the saved state is complete up to |
| Timeline | The timeline of that LSN |
| System identifier | The identifier of the PostgreSQL server |
| Spec hash, schema hash | SHA-256 hashes ([The origin](#the-origin)) |
| Format fingerprint | Changes when the encoding of the store changes |
| Snapshot time | The time of the saved state, in Unix seconds on the clock of the server |

## The check

The check covers the header and the length and bytes of each save frame.
The reader compares the magic and the version with its own. So a change
of any byte of the file gives an error. The check is 64 bits, from our
own safe code.

## Whole, damaged or unsupported

The reader checks the magic, then the version, and then the check. It
holds one save frame at a time, so a large file uses little memory.

The reader gives one of four results. A file is whole when the check
matches and no byte follows it. A `ReadError::Corrupt` gives the problem
of a damaged file. A `ReadError::Unsupported` gives another version. A
`ReadError::Io` comes from the disk. After each outcome except a whole
file, the caller loads in full.

`straum inspect` prints the header and the first problem, and its exit
code tells the outcomes apart. [Command line](cli.md#straum-inspect)
gives an example.

## A durable save

`save.rs` writes a file to disk so that a crash leaves a whole file:

```text
lock straum.lock
  -> write straum-save-new.tmp, sync_data after each 64 MiB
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
directory. The check does not stop a user who can write there.

## A later version

A change to the layout of the file changes `VERSION`. Straum has no reader
for another version, so it refuses such a file and loads in full. For
example, v0.30.0 wrote version 2, and this build reads version 3. A change
to the encoding of the store changes the format fingerprint in the header.

## The encoding of the store

`Store::encode` in `store/save.rs` writes the store, and
`Store::decode` makes it again from the bytes and the spec. The binary
puts the bytes in the save frames.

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

A save writes the encoding of the store directly into the file, so no copy
of the store is in memory.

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
origin from the server. Then it renames `straum.save` to
`straum.save.serving` and syncs the directory. A failed rename or sync
stops the start.

Next, the start reads the file whole and compares its check. A damaged
file, a file of another layout and a missing file each count as no file,
and the log says `cannot use the save file:` and the reason.

A crash in a decode leaves no `straum.save`, so the next start loads in
full. The next save deletes a `straum.save.serving` that is there, and so
does the next lock of the directory.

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

Run `just test straum-disk`. A test compares a small file with the bytes
of version 3, so each change of the layout fails. The steps to change the
layout are in
[ADR-0026](https://github.com/janbjorge/straum/blob/main/docs/adr/0026-the-save-file-is-a-container-of-checked-sections.md).
