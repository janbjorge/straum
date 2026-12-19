# ADR-0026: The save file is a container of checked sections

Status: Accepted 2026-12-07; revised 2026-12-19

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
