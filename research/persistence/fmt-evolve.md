# Binary format evolution: lessons for a disposable cache file

Research date: 2026-12-07. I fetched all sources on this date. Raw
copies are in /tmp/persist-research/src-fmt/.

Tags: **R** = read by me in the fetched primary source. **U** =
unverified. **I** = my inference.

Source pins:

- RocksDB tag v9.7.4. Redis tag 7.2.4. PostgreSQL tag REL_17_2. Cargo
  tag 0.84.0. Line numbers refer to these tags.
- Web pages (sqlite.org, protobuf.dev, capnproto.org, flatbuffers.dev,
  git-scm.com, ccache.dev 4.10, avro.apache.org 1.11.1) have no pin.
  I cite them by URL and section name.

## 1. SQLite: a stable format with read and write version bytes

SQLite promises that the format does not change in incompatible ways.
**R** https://www.sqlite.org/formatchng.html:

> "The underlying file format for SQLite databases does not change in
> incompatible ways. There are literally trillions of SQLite database
> files in circulation"

The promise covers backward compatibility only. Forward compatibility
can break when a file uses a new feature. **R** same page:

> "versions of SQLite prior to version 3.7.0 cannot read nor write
> SQLite database files that make use of WAL mode."

SQLite separates "can read" from "can write". Bytes 18 and 19 of the
header hold two version numbers. **R**
https://www.sqlite.org/fileformat.html, section 1.3.3:

> "If a version of SQLite coded to the current file format
> specification encounters a database file where the read version is 1
> or 2 but the write version is greater than 2, then the database file
> must be treated as read-only. If a database file with a read version
> greater than 2 is encountered, then that database cannot be read or
> written."

A second number, the schema format number at offset 44, versions the
high-level encoding. It went from 1 to 4 between 2004 and 2006. **R**
same page, section 1.3.10:

> "Format 4 causes SQLite to respect the DESC keyword on index
> declarations. (The DESC keyword is ignored in indexes for formats 1,
> 2, and 3.)"

SQLite also detects when an old writer touched the file. Offset 92
holds the change counter value at the time of the last write by a new
library. **R** same page, section 1.3.7:

> "legacy versions of SQLite will also leave the version-valid-for
> number at offset 92 unchanged so it will not match the
> change-counter. Hence, invalid in-header database sizes can be
> detected (and ignored)"

All unused header bytes must be zero. **R** section 1.3.17: "All other
bytes of the database file header are reserved for future expansion
and must be set to zero."

Lesson (**I**): A version field alone is not enough when two kinds of
compatibility exist. For a cache that is always rebuilt from
PostgreSQL, one exact version match is simpler. The SQLite trick of a
"written by" stamp is useful for diagnosis.

## 2. RocksDB and LevelDB: format_version, safe-ignore tags, options

### 2.1 Table format_version history

RocksDB lists each SST format_version with the oldest release that can
read it. **R**
https://raw.githubusercontent.com/facebook/rocksdb/v9.7.4/include/rocksdb/table.h
lines 506 to 542:

> "3 -- Can be read by RocksDB's versions since 5.15. Changes the way
> we encode the keys in index blocks."

> "6 -- Modified the file footer and checksum matching so that SST data
> misplaced within or between files is as likely to fail checksum
> verification as random corruption. Also checksum-protects SST
> footer. Can be read by RocksDB versions >= 8.6.0."

The writer does not adopt a new version at once. The default waits so
that a downgrade stays possible. **R** same file, lines 536 to 541:

> "The default setting will only update to the latest after thorough
> production validation and sufficient time and number of releases
> have elapsed (6 months recommended) to ensure a clean
> downgrade/revert path for users who might only upgrade a few times
> per year."

### 2.2 Misplaced data defeats a plain block checksum

RocksDB states that a per-block CRC does not detect a valid block in
the wrong place. **R** table.h lines 49 to 53:

> "Traditionally, the actual checking power can be far from ideal if
> the corruption is due to misplaced data (e.g. physical blocks out of
> order in a file, or from another file), which is fixed in
> format_version=6"

### 2.3 How an old reader reacts to a newer format_version

The footer stores format_version. A reader rejects an unknown value as
corruption. **R**
https://raw.githubusercontent.com/facebook/rocksdb/v9.7.4/table/format.cc
lines 365 to 367:

> "return Status::Corruption("Corrupt or unsupported format_version: "
> +"

Version 6 adds an extended magic and a footer checksum. It also
reserves bytes that must be zero. **R** same file, lines 204 to 215:

> "(Helps ensure a corrupted format_version doesn't get us far with no
> footer checksum.)"

> "Checked that last eight bytes == 0, so reserved for a future
> incompatible feature (but under format_version=6)"

### 2.4 MANIFEST: a bit that says "safe to ignore"

The MANIFEST uses tagged records. One bit in the tag tells an old
reader if it may skip an unknown record. **R**
https://raw.githubusercontent.com/facebook/rocksdb/v9.7.4/db/version_edit.h
lines 32 to 35 and 62 to 63:

> "Tag numbers for serialized VersionEdit. These numbers are written to
> disk and should not be changed. The number should be forward
> compatible so users can down-grade RocksDB safely. A future Tag is
> ignored by doing '&' between Tag and kTagSafeIgnoreMask field."

> "kTagSafeIgnoreMask = 1 << 13,"

Custom fields use the opposite polarity: the bit marks "must
understand". **R** same file, lines 98 to 100:

> "If this bit for the custom tag is set, opening DB should fail if we
> don't know this field."

The wiki says that nobody used this mechanism for some time after
RocksDB added it. **R** https://github.com/facebook/rocksdb/wiki/MANIFEST:

> "This is introduced in 6.0 and no customized ignorable record created
> yet."

### 2.5 The OPTIONS file broke downgrades

RocksDB keeps an OPTIONS file. Its compatibility promise did not cover
that file at first. **R**
https://github.com/facebook/rocksdb/wiki/RocksDB-Compatibility-Between-Different-Releases:

> "if a newer version of RocksDB has a new feature of partitioning
> metadata blocks, there will be a new record "meta block size = ..."
> in the option file. Even if users use the default value, which is to
> turn the feature on, this record cannot be understood by previous
> RocksDB version"

I fetched LevelDB table_format.md, but I do not quote it here.

## 3. Redis RDB and PostgreSQL pg_control

### 3.1 Redis RDB

RDB has one version number. It changes only for an incompatible
change. **R**
https://raw.githubusercontent.com/redis/redis/7.2.4/src/rdb.h lines
39 to 41:

> "When the format changes in a way that is no longer backward
> compatible this number gets incremented. */ #define RDB_VERSION 11"

A loader rejects a newer version. **R**
https://raw.githubusercontent.com/redis/redis/7.2.4/src/rdb.c lines
3040 to 3041:

> "if (rdbver < 1 || rdbver > RDB_VERSION) { serverLog(LL_WARNING,"Can't
> handle RDB format version %d",rdbver);"

AUX fields are string pairs that old readers must skip. **R** same
file, lines 3110 to 3112:

> "AUX: generic string-string fields. Use to add state to RDB which is
> backward compatible. Implementations of RDB loading are required to
> skip AUX fields they don't understand."

Module AUX data is not skippable. An unknown module stops the load.
**R** same file, line 3189: "The RDB file contains AUX module data I
can't load: no matching module '%s'".

A checksum of zero disables the check. **R** same file, lines 1404 to
1405 and 3334 to 3335:

> "CRC64 checksum. It will be zero if checksum computation is disabled,
> the loading code skips the check in this case."

> "RDB file was saved with checksum disabled: no check performed."

The save path uses a temp file, fsync, rename and a directory fsync.
**R** same file, lines 1528 to 1529 and the call
"fsyncFileDir(filename)" after rename in rdbSave():

> "Use RENAME to make sure the DB file is changed atomically only if
> the generate DB file is ok."

The temp name is "temp-%d.rdb" with the process ID. **R** rdbSave() in
the same file.

### 3.2 PostgreSQL pg_control and catversion

pg_control has two version numbers at a fixed offset. **R**
https://raw.githubusercontent.com/postgres/postgres/REL_17_2/src/include/catalog/pg_control.h
lines 113 to 119:

> "Keep these fields at the same offset, especially pg_control_version;
> they won't be real useful if they move around."

> "pg_control_version identifies the format of pg_control itself.
> catalog_version_no identifies the format of the system catalogs."

The file size stays constant so that a mismatch gives a clear message.
**R** same file, lines 244 to 250:

> "The idea is to keep the physical size constant independent of format
> changes, so that ReadControlFile will deliver a suitable
> wrong-version message instead of a read error if it's looking at an
> incompatible file."

PostgreSQL checks the version before the CRC. **R**
https://raw.githubusercontent.com/postgres/postgres/REL_17_2/src/backend/access/transam/xlog.c
lines 4354 to 4358:

> "Check for expected pg_control format version. If this is wrong, the
> CRC check will likely fail because we'll be checking the wrong number
> of bytes. Complaining about wrong version will probably be more
> enlightening than complaining about wrong CRC."

It also detects a byte-order mismatch from the version value (line
4360 and 4368): "This could be a problem of mismatched byte ordering."

After the CRC, it compares build parameters that change the layout.
**R** same file, lines 4404 to 4490. Examples: "MAXALIGN", "a
different floating-point number format", "BLCKSZ", "USE_FLOAT8_BYVAL".

catversion catches changes that the major version does not show. **R**
https://raw.githubusercontent.com/postgres/postgres/REL_17_2/src/include/catalog/catversion.h
header comment:

> "The version number stored in pg_control by initdb is checked against
> the version number compiled into the backend at startup time, so that
> a backend can refuse to run in an incompatible database."

> "This should save some grief for developers who might otherwise waste
> time tracking down "bugs" that are really just code-vs-database
> incompatibilities."

### 3.3 pg_upgrade: rebuild, do not read old formats

PostgreSQL does not make the server read old catalogs. pg_upgrade makes
new catalogs and keeps the data files. **R**
https://www.postgresql.org/docs/17/pgupgrade.html:

> "Major PostgreSQL releases regularly add new features that often
> change the layout of the system tables, but the internal data
> storage format rarely changes. pg_upgrade uses this fact to perform
> rapid upgrades by creating new system tables and simply reusing the
> old user data files."

Lesson (**I**): Our cache has a stronger option. It can always rebuild
from PostgreSQL. So a converter for old versions is never necessary.

## 4. Formats that describe themselves and formats with a schema

### 4.1 Avro

Binary Avro has no field names. The reader must have the writer schema.
**R** https://avro.apache.org/docs/1.11.1/specification/, section
"Data Serialization and Deserialization":

> "files or systems that store Avro data should always include the
> writer's schema for that data."

Rules for record changes. **R** same page, section "Schema Resolution":

> "if the writer's record contains a field with a name not present in
> the reader's record, the writer's value for that field is ignored."

> "if the reader's record schema has a field with no default value, and
> writer's schema does not have a field with the same name, an error is
> signalled."

Avro gives a fingerprint size advice. **R** section "Schema
Fingerprints":

> "with 32-bit fingerprints, a cache with as few as 100,000 schemas has
> a 50% chance of having a collision"

### 4.2 Protobuf

Field numbers identify fields on the wire. They must not change or
return. **R** https://protobuf.dev/programming-guides/proto3/, section
"Consequences of Reusing Field Numbers":

> "Reusing a field number makes decoding wire-format messages
> ambiguous. The Protobuf wire format is lean and doesn't provide a way
> to detect fields encoded using one definition and decoded using
> another."

The "reserved" statement blocks reuse at compile time. **R** same page,
"Reserved Field Numbers": "add your deleted field number to the
reserved list."

Old readers keep unknown fields. **R** same page, "Unknown Fields":
"old binaries simply ignore the new field when parsing."

Best practices: **R** https://protobuf.dev/best-practices/dos-donts/:

> "Never re-use a tag number. It messes up deserialization."

> "Almost never change the type of a field; it'll mess up
> deserialization, same as re-using a tag number."

> "Required fields are considered harmful by so many they were removed
> from proto3 completely."

### 4.3 Cap'n Proto

Field positions depend only on lower-numbered fields. **R**
https://capnproto.org/encoding.html, section "Structs":

> "The position of each field depends only on its definition and the
> definitions of lower-numbered fields, never on the definitions of
> higher-numbered fields. This ensures backwards-compatibility when new
> fields are added."

Cap'n Proto stores defaults as XOR. So a new field in old padding
reads as its default. **R** same page, "Default Values":

> "If a newly-added field is placed in space that was previously
> padding, messages written by old binaries that do not know about
> this field will still have its default value set correctly"

Forbidden changes. **R** https://capnproto.org/language.html, section
"Evolving Your Protocol":

> "Any change not listed above should be assumed NOT to be safe."

> "You cannot change a field or method parameter's type or default
> value."

### 4.4 FlatBuffers

**R** https://flatbuffers.dev/evolution/:

> "New fields MUST be added to the end of the table definition."

> "You MUST not remove a field from the schema, even if you don't use
> it anymore. You simply stop writing them to the buffer."

A changed default changes the meaning of old data. **R** same page,
"Changing Defaults": "This is NOT OK. Any V1 data that did not have a
value written to the buffer relied on generated code to provide the
default value."

Lesson (**I**): All four formats agree on four rules. Never reuse an
identifier. Never change the type of an identifier. Never change a
default. A new item must have a defined meaning when it is absent.

### 4.5 PNG and Git index: criticality in the chunk name

PNG puts a "critical" bit in the case of the first letter. **R**
https://www.w3.org/TR/2003/REC-PNG-20031110/, section 5.4:

> "A decoder trying to extract the image, upon encountering an unknown
> chunk type in which the ancillary bit is 0, shall indicate to the
> user that the image contains information it cannot safely
> interpret."

PNG discourages new critical chunks. **R** section 11.2.1: "Extension
chunks may be defined as critical chunks (see clause 14: Editors and
extensions), though this practice is strongly discouraged."

PNG reserves a bit that must be zero. **R** section 5.4: "If the
reserved bit is 1, the datastream does not conform to this version of
PNG."

Git index extensions follow the same rule. **R**
https://git-scm.com/docs/index-format:

> "4-byte extension signature. If the first byte is 'A'..'Z' the
> extension is optional and can be ignored."

The Git index ends with a hash over all bytes before it. **R** same
page: "Hash checksum over the content of the index file before this
checksum."

## 5. Postel's law and its criticism

RFC 9413 says that a tolerant reader makes errors permanent. **R**
https://www.rfc-editor.org/rfc/rfc9413.txt, section 4.1:

> "A flaw can become entrenched as a de facto standard. Any
> implementation of the protocol is required to replicate the aberrant
> behavior, or it is not interoperable."

The RFC gives a TLS case of harm. **R** same section:

> "some server implementations terminated connections if they
> encountered a TLS ClientHello message that ends with an empty
> extension. To maintain interoperability with these servers, which
> were widely deployed, client implementations were required to be
> aware of this bug"

It recommends fatal errors. **R** section 5.1 "Virtuous Intolerance":

> "Choosing to generate fatal errors for unspecified conditions instead
> of attempting error recovery can ensure that faults receive
> attention."

It separates extensibility from tolerance. **R** section 2.2:

> "A well-designed extensibility mechanism establishes clear rules for
> the handling of elements like new messages or parameters."

> "relying on implementations to consistently handle unexpected input
> is not a good strategy for extensibility."

Security note. **R** section 6: "Hiding the consequences of protocol
variations encourages the hiding of issues, which can conceal bugs and
make them difficult to discover."

An extension point that nobody uses fails over time. **R**
https://www.rfc-editor.org/rfc/rfc9170.txt, abstract:

> "The ability to change protocols depends on exercising the extension
> and version-negotiation mechanisms that support change."

TLS version negotiation failed in practice. **R** RFC 9170 appendix
A.6: "Intolerance to new TLS versions is so severe [INTOLERANCE] that
TLS 1.3 [TLS13] abandoned HMSV version negotiation for a new
mechanism."

GREASE sends unknown values on purpose. **R**
https://www.rfc-editor.org/rfc/rfc8701.txt, abstract: "It reserves a
set of TLS protocol values that may be advertised to ensure peers
correctly handle unknown values."

## 6. Disposable caches with a version check

### 6.1 Python .pyc

The magic number versions the bytecode. A mismatch causes a recompile.
**R** https://peps.python.org/pep-3147/, section "Background":

> "The magic number changes whenever Python changes the byte code
> format"

> "When either the magic number or timestamp do not match, the py file
> is recompiled and a new pyc file is written."

PEP 3147 also puts the version tag in the file name, so that versions
do not overwrite each other. **R** same PEP: "a new magic tag must be
defined. An example pyc file for Python 3.2 is thus
foo.cpython-32.pyc."

PEP 552 adds hash-based invalidation. **R**
https://peps.python.org/pep-0552/, "Rationale":

> "The presence of a source timestamp means that a pyc is not a
> deterministic function of the input file's contents—it also depends
> on volatile metadata, the mtime of the source."

PEP 552 added a flags word to the header.
**R** "Specification": "The second word,
conceptually the new word, will be a bit field. The interpretation of
the rest of the header and invalidation behavior of the pyc depends on
the contents of the bit field."

The "unchecked" mode trusts the file with no check. **R**
https://docs.python.org/3/reference/import.html, section 5.4.6: "For
unchecked hash-based .pyc files, Python simply assumes the cache file
is valid if it exists."

### 6.2 Git: the racy-git problem with mtime

**R** https://git-scm.com/docs/racy-git:

> "If the modification that follows it happens very fast so that the
> file's st_mtime timestamp does not change, after this sequence, the
> cached stat information the index entry records still exactly match
> what you would see in the filesystem, even though the file foo is
> now different."

### 6.3 ccache

ccache puts the compiler identity into the hash. The default uses
mtime and size, which can miss a change. **R**
https://ccache.dev/manual/4.10.html, "compiler_check":

> "the default mtime method will hash the mtime and size of the other
> compiler wrapper, which means that ccache won't be able to detect a
> compiler upgrade."

Relaxed modes can give stale results. **R** "sloppiness", "system_headers":
"You can get stale cache hits if the system headers do change in
incompatible ways."

### 6.4 Cargo fingerprints

**R**
https://raw.githubusercontent.com/rust-lang/cargo/0.84.0/src/cargo/core/compiler/fingerprint/mod.rs
lines 42 to 43:

> "Filesystem mtime tracking is notoriously imprecise and problematic."

Docker changes mtimes. **R** same file, lines 279 to 281:

> "Docker, after a layer is built, will zero out the nanosecond part of
> all filesystem modification times."

macOS HFS has 1 second resolution. **R** line 336: "HFS on macOS only
supports 1 second timestamps."

The Cargo fingerprint includes the rustc identity. **R** table in lines
66 to 90: "rustc | ✓ | ✓".

I did not examine Bazel. See "Not verified".

## Pitfalls for us

1. **Unknown newer version read as data.** An old binary meets a file
   from a newer binary after a rollback. Source: Redis rejects
   "rdbver > RDB_VERSION" (rdb.c 3040). RocksDB rejects an unsupported
   format_version (format.cc 365). Defence: accept only a version equal
   to the build's version. On any other value, delete the file and
   reload from PostgreSQL. Do not try forward compatibility.

2. **The reader checks the version after the CRC.** The error then says
   "corrupt" for a normal upgrade. Source: PostgreSQL xlog.c 4354 to
   4358. Defence: read magic and version from a fixed offset first.
   Then check CRC. Log "version mismatch" and "corrupt" as different
   reasons and count each in a metric.

3. **A checksum value that means "no check".** Source: Redis treats a
   CRC64 of zero as "checksum disabled" (rdb.c 1404, 3334). Defence:
   always verify. No CRC value has a special meaning. Add a test that
   plants a zero CRC and expects rejection.

4. **Valid section in the wrong place.** A per-section CRC passes for
   a section from an older file or another offset. Source: RocksDB
   table.h 49 to 53, fixed in format_version 6. Defence (**I**): put a
   random file nonce in the header. Feed the nonce, the section index
   and the section offset into each section CRC. Keep the whole-file
   CRC in END.

5. **An unknown "ignorable" section that changes meaning.** A reader
   skips a section that in fact changes how other sections read.
   Source: PNG section 5.4, RocksDB kTagSafeIgnoreMask, Git index
   uppercase rule. PNG says new critical chunks are "strongly
   discouraged". Defence: mark a section non-critical only if the cells
   are correct without it. For a cache with exact version match, an
   unknown critical section means "delete and reload".

6. **The critical flag rusts.** A skip path that no file uses is never
   tested and fails on first use. Source: RFC 9170 abstract, RFC 8701
   GREASE, RocksDB "no customized ignorable record created yet".
   Defence: tests write a file with an unknown non-critical section
   (expect load) and an unknown critical section (expect delete).

7. **Reserved bits that nobody checks.** A writer sets a flag bit
   that old readers do not examine. Source: PNG reserved bit, RocksDB "Checked
   that last eight bytes == 0", SQLite "must be set to zero". Defence:
   reject a file with any flag bit other than bit 0 set. Reject
   non-zero reserved header bytes.

8. **Reuse of a section tag or a change of its payload.** A reader decodes
   old bytes with a new meaning. The result is wrong aggregates, not an
   error.
   Source: Protobuf "Consequences of Reusing Field Numbers",
   Cap'n Proto "You cannot change a field ... type or default value",
   FlatBuffers "Changing Defaults ... NOT OK". Defence: never reuse a
   tag, and keep a list of retired tags in code. Any payload change bumps
   the format version. A golden-file test fails when the encoder output
   changes and the version does not.

9. **A tolerant parser.** The reader accepts bytes after the end, a
   length past end of file, duplicate tags, or a wrong section count. Source:
   RFC 9413 sections 4.1 and 5.1. Defence: be strict. A length must fit
   in the bytes that remain, before allocation. END must be last, its count
   must match, and no bytes may follow it. Each failure means delete.

10. **Hidden build parameters in the layout.** Endianness, alignment,
    float format or struct size differ between builds. Source:
    PostgreSQL compares MAXALIGN, float format, BLCKSZ and
    USE_FLOAT8_BYVAL (xlog.c 4404 to 4490). Defence: encode every
    integer as fixed-width little-endian. Never write a Rust struct
    as raw memory. Store a fingerprint of the cell encoding and of the
    aggregate definitions, and require an exact match (**I**).

11. **File is valid, but its data is stale.** The file passes all
    checks but no longer agrees with PostgreSQL or with the current
    specs. Source: catversion.h, PEP 552 (pyc source hash), Cargo
    fingerprint of rustc. Defence (**I**): store the PostgreSQL position
    that the cells reflect, a fingerprint of the specs, and the binary
    version. On start, resume from that position or reload if the
    position is no longer available.

12. **Validity from file mtime.** mtime has 1 s resolution on HFS,
    loses nanoseconds in Docker layers, and has the racy-git problem.
    Source: Cargo fingerprint/mod.rs 279 to 281 and 336, git racy-git
    page, PEP 552 rationale. Defence: never use mtime or file size to
    decide freshness. Use only content in the file.

13. **Unchecked trust.** A fast path skips verification. Source:
    unchecked hash-based pyc "simply assumes the cache file is valid if
    it exists". Defence: no option to skip the CRC on load. If a CRC is
    too slow, measure first.

14. **Temp file name collision.** Redis names the temp file with the
    process ID. In a container the server is often PID 1 (**I**). Two
    pods on one shared volume, or two processes in one directory, can
    write the same temp name. Source: rdb.c rdbSave() "temp-%d.rdb".
    Defence (**I**): use a random suffix and O_EXCL. Hold a lock file so
    that only one writer uses the directory.

15. **No "written by" stamp.** After a bad file, nobody knows which
    build wrote it. Source: SQLite offsets 92 and 96 store the writer
    library version. Defence: store the writer build version and a
    write timestamp in the header for logs only. Never use them for
    validity.

16. **Downgrade path depends on the default version.** RocksDB waits
    "6 months recommended" before a new format becomes the default.
    Source: table.h 536 to 541. Defence (**I**): this wait is not
    necessary for us, because a mismatch costs only one reload. Measure the
    reload time, so that each rollback has a known cost.

## Not verified

- I fetched LevelDB doc/table_format.md, but I quote nothing from it.
- I did not examine Bazel action cache metadata.
- I did not examine ccache's own on-disk version or result format.
- I did not verify which Git index versions old Git releases can read.
- The TLS version intolerance details are as stated in RFC 9170 only.
  I did not read the [INTOLERANCE] reference.
- The PID 1 temp name collision (pitfall 14) is my inference. I did not
  find a report of it.
- The nonce and offset in the section CRC (pitfall 4) is my design
  inference from the RocksDB comment. I did not read the RocksDB v6
  context checksum code in detail.
- This page does not cover CRC32C strength for GiB-sized payloads. Other
  research must check it against primary CRC sources.
- protobuf.dev, flatbuffers.dev and capnproto.org pages have no version
  pin. Their text can change after 2026-12-07.
