# ADR-0026: The save file is one stream with one check

Status: Accepted 2026-12-07; revised 2026-12-25

## Context

Straum will save its state in a file, so that a restart does not do a
full load (research/PERSISTENCE.md). A disk can change a bit, cut a
file or lose a write. A file from another build can have another
layout. If the reader accepts such a file, Straum gives wrong answers.
A full load from PostgreSQL is always correct, but slow. The research
found 20 pitfalls of binary files and a rule for each one
(research/PERSISTENCE.md, section 11.2).

## Decision

The crate `straum-disk` writes and reads the save file, and makes a
save durable. It does not know the encoding of the store: a save frame
holds opaque bytes. The crate depends on no other crate, and it has no
`unsafe` code. Only the binary depends on it
(`scripts/check-layers.py`).

Each integer is little-endian and has a fixed width:

```text
file    = magic | version | header | frame* | 0 u32 | check u64
magic   = "STRAUM\0\0"
version = u32 at offset 8, now 3
frame   = length u32 | 1 byte to 4 MiB
```

The header has 100 bytes, in this order. The caller computes each field.
The reader does not compare the fields: the start check of ADR-0027 does.

| Field | Offset | Bytes |
| --- | --- | --- |
| LSN | 12 | 8 (u64) |
| Timeline | 20 | 4 (u32) |
| System identifier | 24 | 8 (u64) |
| Spec hash | 32 | 32 |
| Schema hash | 64 | 32 |
| Format fingerprint | 96 | 8 (u64) |
| Snapshot time, in Unix seconds | 104 | 8 (u64) |

The first save frame starts at byte 112. The writer ends each save frame
where the caller tells it, for example at a record. The length 0 comes
after the last save frame, and no byte follows the check.

The check covers the header and each save frame, one part after the other.
One state mixes each word of 8 bytes of a part, with zeros after the last
bytes, and then the length of the part. Each step mixes as splitmix64
does and is a bijection, so a change in one word always changes the check.
The check does not cover the magic and the version, because the reader
compares them with its own.

The reader gives one of three outcomes, and each has its own log text.
An unsupported file has another version. A damaged file breaks any other
rule. An I/O error comes from the disk. In each case, the caller loads in
full. The reader checks the version before the check, so a file of another
version is unsupported, not damaged. It never allocates more than 4 MiB
for a length, and it holds one save frame at a time.

A start reads the file whole and compares the check before it uses the
header. Then it reads the save frames again for the decode. The encoding
of the store has its own check, so the second read is checked too.

A save takes a lock file with `File::try_lock`. Then it writes a temp
file, `straum-save-new.tmp`, and it calls `sync_data` after each 64 MiB.
It calls `sync_all`, renames the temp file over the old file and syncs
the directory. Only the holder of the lock deletes old temp files.

A failure before the rename keeps the old file. After the rename, a
failed directory sync leaves the old file or the new file. Each file
is whole and checked, because the new file had `sync_all` before the
rename. The caller treats a failed save as not durable. It does not
confirm the LSN of that save to the server.

On 2026-12-25, an Apple M2 Pro measured a release build of the check. This
machine is not the target. It took 0.53 to 0.60 s for 1 GiB on one thread.
The CRC-32C of version 2 took 0.28 to 0.29 s in the same program.

Until 2026-12-25 the file was a container: sections with tags and flags, a
CRC-32C for each save frame, a file id and a list of the sections at the
end. Straum wrote only one kind of file, and an older build never had to
skip a section. A problem in a file has one result, a full load, so its
place in the file helps nobody. One check over all the bytes gives the
same protection.

Straum does not take these alternatives:

- SQLite through `rusqlite`: the bundled build compiles C. SQLite has
  no page checksum by default (research/persistence/fmt-checksum.md,
  section 4).
- RocksDB: the Rust binding must have Clang and LLVM. Feldera put
  RocksDB in its code, and then did not use it
  (research/persistence/spill.md, sections 2.2 and 3.5).
- LMDB through `heed`: it must have a C build. It is the `mmap`
  design that CIDR 2022 warns about (spill.md, sections 1 and 3.4).
- A key-value store in Rust, such as `redb` or `fjall`: it adds a
  dependency for what one file can do (research/PERSISTENCE.md,
  section 5).
- Parquet: its page CRC is optional, and it does not cover the page
  header (pitfall 3).
- Protobuf: its encoding is not canonical, so one state can have two
  byte strings (fmt-design.md, section 4, and pitfall 10).
- `serde` with an encoding crate: AGENTS.md does not allow a
  convenience crate (research/PERSISTENCE.md, section 10.1).
- Arrow IPC: it adds a dependency, and the research found no measured
  cost for this use (spill.md, section 4). ADR-0010 removed the spill
  that used it.
- A CRC-32C over the whole file: it finds each error of 3 bits only up to
  about 256 MiB (pitfall 1). The check has 64 bits.
- A CRC-32C for each save frame: the reader must then also find a lost or
  moved save frame, with a seed and a list.
- No check of the file, only the check in the encoding of the store: it
  does not cover the header.
- A decode with the file in place: a decode that crashes would then crash
  each start (ADR-0027).
- No lock: two processes would then write the same temp file and move the
  file of each other aside.
- A reader for older or newer versions: a version mismatch costs one
  full load only.

### The encoding of the store

The binary puts the store in the save frames. `Store::encode` in
`store/save.rs` writes it, and `Store::decode` makes it again from the
bytes and the spec. The encoding holds the column types, the codes and
the keyed cells of each fact, then the column types, the codes and the
rows of each dim. It does not hold the bound cells. `Store::decode`
pours the keyed cells into them, as a dim truncate does. It does not
hold the `Touched` marks, so a decoded store is touched whole, as after
a load.

`Store::encode` gives the bytes in pieces of at most `piece_max` bytes.
Each piece ends where a record ends, so the caller can give each piece
to `FileWriter::write_frame` with `piece_max` set to `FRAME_MAX`. A long
text or a long list continues in the next records. `Store::decode` takes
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

The check is the last 8 bytes. It reads the bytes before it in blocks of
64 bytes, and pads the last block with zeros. Word `i` of 8 bytes in
each block goes to lane `i` of 8 lanes. Each lane mixes its words as
splitmix64 mixes its state. Then one state mixes each lane in order, and
then the length in bytes. Each step is a bijection, so a change in one
word always changes the check. The lanes do not wait for each other, so
one thread computes the check fast.

`Store::decode` checks each value before it uses it. It never allocates
from a length or a count before the bytes are there. A code must be one
that its column gave. A code that a narrow level holds must be a code
of the widest level too. A count of values or nulls must not be more
than the rows of its cell. Keys, values and bucket starts must be in
ascending order, and a bucket must be on an edge of its width. A shape
of other views is an error too. Each error is a `DecodeError::Invalid`
with the byte and the `Problem`. Then the caller loads in full.

`Store::decode` does not check that the levels of a fact agree. A file
with a daily cell that is not the sum of its hourly cells decodes, and
its asks disagree. Damage on disk does not make such a file, because the
check of the file and the check of the encoding find it. Only a person who can
write the volume can make it. A check would cost a rebuild of each
wider level, and decode stays fast without it.

`Store::FORMAT_FINGERPRINT` is the check of the encoding of the golden
store in `crates/straum-domain/src/store/save/tests.rs`. The binary
writes it in the format fingerprint of the header. A change of the encoding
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
5. Change this layout.

To change the layout of the file, do these steps in one commit:

1. Increase `VERSION` in `file.rs`.
2. Change the bytes in the test `the_layout_of_version_3_does_not_change`
   and the version in its name.
3. Change the layout in this record.

## Consequences

- In the tests, each bit flip, cut and moved part of a file gives an
  error, and never a wrong file.
- A file of v0.30.0 has version 2. This build finds it unsupported, so the
  first start after the upgrade loads in full. The file
  `crates/straum-disk/tests/golden/header-only-v2.straum` is such a file,
  and a test reads it.
- The check does not stop an attacker. Only Straum may write the directory
  (pitfall 20).
- A whole file can be old. The start check compares the header with
  PostgreSQL (pitfall 6).
- Straum does not support a save on a network share (pitfall 19).
