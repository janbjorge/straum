# ADR-0026: The save file is a container of checked sections

Status: Accepted 2026-12-07; revised 2026-12-21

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
save durable. It does not know the encoding of the store. Each section
holds opaque bytes, except the HEADER section. The crate depends on no
other crate, and it has no `unsafe` code. Only the binary depends on it
(`scripts/check-layers.py`).

Each integer is little-endian and has a fixed width:

```text
file    = magic | version | file id | section* | END
magic   = "STRAUM\0\0"
version = u32 at offset 8, now 2
file id = 16 random bytes, new for each save
section = tag u32 | flags u32 | length u64 | head CRC u32 | frame*
frame   = length u32 | payload of 1 byte to 4 MiB | frame CRC u32
END     = tag 0 | count u32 | (tag, flags, length, section CRC)* | CRC u32
```

A section holds its payload in save frames (`frame` above). The writer
ends each save frame where the caller tells it, for example at a record.
The lengths of the save frames add up to the length of the section.

Each cyclic redundancy check (CRC) is CRC-32C. Each CRC starts with a
seed: the file id, the section index and, for a save frame, the frame
index.

The head CRC
covers the tag, the flags and the length. The frame CRC covers the
frame length and the payload. The section CRC covers the payload, and
only END holds it. The END CRC covers END. No CRC value turns off the
check.

HEADER is section 0, with tag 1. It is critical and has exactly 92
bytes, in this order. The caller computes each field. The reader does
not compare the fields: the start check of ADR-0027 does.

| Field | Bytes |
| --- | --- |
| LSN | 8 (u64) |
| Timeline | 4 (u32) |
| System identifier | 8 (u64) |
| Spec hash | 32 |
| Schema hash | 32 |
| Format fingerprint | 8 (u64) |

The reader checks the magic, then the version, before any CRC. Flag
bit 0 marks a critical section. Bit 1 is for compressed save frames
later, and version 2 does not set it. Each other bit is zero. Each tag
occurs one time. END lists each section, and no byte follows END.

The reader gives one of three outcomes, and each has its own log text.
An unsupported file has another version, an unknown critical tag or an
unknown flag bit. A damaged file breaks any other rule, and the error
gives the byte, the section and the save frame. An I/O error comes from
the disk. In each case, the caller loads in full. A report gives each
part of a file up to the first problem, for `straum inspect FILE`.

The reader skips an unknown optional section after it checks the CRCs.
It compares each length with the bytes that remain before it
allocates memory. It holds one save frame at a time.

A save takes a lock file with `File::try_lock`. Then it writes a temp
file with a random name, and it calls `sync_data` after each 64 MiB.
It calls `sync_all`, renames the temp file over the old file and syncs
the directory. Only the holder of the lock deletes old temp files.

A failure before the rename keeps the old file. After the rename, a
failed directory sync leaves the old file or the new file. Each file
is whole and checked, because the new file had `sync_all` before the
rename. The caller treats a failed save as not durable. It does not
confirm the LSN of that save to the server.

The CRC-32C is our own safe code: eight tables, eight bytes in each
step. The `crc` crate gave 3.222 GB/s, and our code gave 0.696 GB/s on
one thread (research/PERSISTENCE.md, section 11.4). Four parallel
lanes process large buffers. Each payload byte goes through the CRC
one time for the frame CRC, and GF(2) matrix shifts combine that
result into the section CRC. So the CRC does not limit a save, and the
crate does not use a dependency.

On 2026-12-08, an Apple M2 Pro measured a release build. This machine
is not the target. One CRC pass gave 1.396 GB/s. `FileWriter` wrote a
section of 1 GiB in save frames of 4 MiB to `io::sink` at 0.698 GB/s,
half the CRC speed. To a file, before `sync_all`, it wrote 0.522 GB/s.

Straum has its own format. The research supports these gains
(research/PERSISTENCE.md, sections 5 and 11.2):

- A CRC for each save frame of at most 4 MiB keeps the guarantee of
  CRC-32C for 3 bits (pitfall 1).
- The seed makes a correct section from another file or offset fail
  (pitfall 5).
- The head CRC covers the tag, the flags and the length. LevelDB and
  Parquet do not cover them (pitfall 3).
- The reader checks the version before any CRC. So a file of another
  version is unsupported, not damaged (pitfall 12).
- Critical and optional sections let a later build add a section, as
  PNG chunks do (research/persistence/fmt-evolve.md, section 4.5).
- The crate has no dependency and no `unsafe` code.
- The reader checks each length before it allocates, and it holds one
  save frame at a time (pitfall 8).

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
- One CRC for each section: CRC-32C finds each error of 3 bits only up
  to about 256 MiB (pitfall 1).
- CRCs with no seed: a correct section from another file passes
  (pitfall 5).
- A reader for older or newer versions: a version mismatch costs one
  full load only.
- A CRC crate with `unsafe` code, such as `crc32c`: it gives no speed
  that a save can use. `mmap` also uses `unsafe` code.

### The encoding of the store

The binary puts the store in the section with tag 2. `Store::encode` in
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
its asks disagree. Damage on disk cannot make such a file, because the
CRCs and the check value find each changed bit. Only a person who can
write the volume can make it. A check would cost a rebuild of each
wider level, and decode stays fast without it.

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
5. Change this layout.

To change the layout of the container, do these steps in one commit:

1. Increase `VERSION` in `format.rs`.
2. Write the new golden files by hand from the bytes of the new writer.
   No command writes them.
3. Check each new golden file against the reference encoder in
   `tests/disk/reference.rs`.
4. Change the layout in this record.

The golden files in `crates/straum-disk/tests/golden` freeze the bytes
of version 2. `tests/disk/golden.rs` writes `header-only-v2.straum` and
`sample-v2.straum` again and compares each byte. A test in
`tests/disk/unsupported.rs` checks that the reader finds a file of
version 1 unsupported.

In the file `header-only-v2.straum`, HEADER starts at byte 28 and has
the offsets below. END starts at byte 148 and the file has 180 bytes:

```text
offset  size  part
     0     8  magic "STRAUM\0\0"
     8     4  version, 2
    12    16  file id
    28     4  section head: tag, 1 (HEADER)
    32     4  section head: flags, 0x1 (critical)
    36     8  section head: length, 92
    44     4  section head: head CRC
    48     4  save frame 0: length, 92
    52     8    log sequence number (LSN), u64
    60     4    timeline, u32
    64     8    system identifier, u64
    72    32    spec hash
   104    32    schema hash
   136     8    format fingerprint, u64
   144     4  save frame 0: frame CRC
   148     4  END: tag, 0
   152     4  END: count of sections, 1
   156     4  END entry 0: tag, 1
   160     4  END entry 0: flags, 0x1
   164     8  END entry 0: length, 92
   172     4  END entry 0: section CRC
   176     4  END CRC
   180        the end of the file
```


## Consequences

- In the tests, each bit flip, cut and moved part of a file gives an
  error, and never a wrong file.
- A change of the layout must change the version. The golden files in
  `crates/straum-disk/tests/golden` fail until it does.
- On 2026-12-08, HEADER of version 1 got the redo point and the schema
  hash of ADR-0027, and lost the witness. No program wrote a save file
  before that change, so the version stayed at 1.
- On 2026-12-19, version 2 removed the redo point from HEADER, with
  the physical stream (ADR-0008). A reader of version 2 finds a file
  of version 1 unsupported, so the start loads in full.
- A CRC does not stop an attacker. Only Straum may write the directory
  (pitfall 20).
- A whole file can be old. The start check compares HEADER with
  PostgreSQL (pitfall 6).
- Straum does not support a save on a network share (pitfall 19).
- The reader keeps one END entry for each section. A file of many
  empty sections uses memory in proportion to its length.
