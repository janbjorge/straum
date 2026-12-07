# Binary file format design: pitfalls for a cache file reader

Research date: 2026-12-07. Scope: a reader that must never crash and must
never allocate unbounded memory on a bad file. The file is a cache.
PostgreSQL stays the source of truth.

## Tags and pins

- R: I read the text in the fetched primary source.
- U: I did not verify the text.
- I: my inference. No source states it.

Pinned sources:

- Rust std docs: rustdoc version "1.100.1 (20ddd0171 2026-11-25)", fetched
  2026-12-07 from https://doc.rust-lang.org/std/.
- RustSec advisory-db: commit 3fb8d8a3cefedbe6f98a6ecea0b2af55080e800b
  (2026-12-07T13:59:19Z), tarball from
  https://github.com/rustsec/advisory-db/archive/refs/heads/main.tar.gz.
  Paths below are relative to the tree root.
- libtiff: tag v4.6.0,
  https://gitlab.com/libtiff/libtiff/-/raw/v4.6.0/libtiff/tif_dirread.c.
- ZIP APPNOTE: "Version: 6.3.10", "Revised: Nov 01, 2022",
  https://pkware.cachefly.net/webdocs/casestudies/APPNOTE.TXT.

## 1. Length fields from the file

### 1.1 Real parsers that trusted a length

Many recent Rust advisories have the same root cause. The parser reads a
length from the input and allocates before it reads the payload.

- R. zip crate, RUSTSEC-2026-0429,
  `crates/zip/RUSTSEC-2026-0429.md`: "`Vec::with_capacity()` is
  infallible: when the reservation is refused it calls
  `handle_alloc_error()` and aborts the process. This is not a Rust panic.
  It is not caught by `catch_unwind()`". Also: "A 112-byte archive is
  sufficient." Also: "The declared value only needs to exceed the host's
  address space, not its RAM". Also: "Under a `ulimit -v` cap or a
  memory-constrained container the threshold drops far enough that a plain
  32-bit `uncompressed_size` with no ZIP64 field suffices."
- R. evtx crate, RUSTSEC-2026-0431,
  `crates/evtx/RUSTSEC-2026-0431.md`: "the per-entry payload length is read
  as a `u64` straight from the file". Also: "The only check on `len` is
  that it fits in `usize`; there is no check that it fits within the bytes
  remaining in the file." The reproduction file is "A ~25-byte file".
  This layout is close to our draft: an 8-byte magic, a u32 LE version,
  then a u64 LE length.
- R. thrift crate, RUSTSEC-2026-0435,
  `crates/thrift/RUSTSEC-2026-0435.md`: "size a buffer directly from an
  attacker-controlled 4-byte length read off the wire, before reading any
  payload and with no upper bound". The advisory names "CWE-400 / CWE-789".
- R. protobuf crate, RUSTSEC-2019-0003,
  `crates/protobuf/RUSTSEC-2019-0003.md`: "Affected versions of this crate
  called Vec::reserve() on user-supplied input."
- R. calamine crate, RUSTSEC-2026-0436,
  `crates/calamine/RUSTSEC-2026-0436.md`: "a crafted self-referential DIFAT
  chain drives a multi-gigabyte allocation from a tiny file". The same
  advisory reports a panic: "`Directory::from_slice` reads fixed offsets
  (`buf[..64]`, `buf[116..120]`, `buf[120..128]`) without checking the
  chunk length."
- R. ruzstd crate, RUSTSEC-2026-0344,
  `crates/ruzstd/RUSTSEC-2026-0344.md`: "A crafted `.zst` input under 128 KB
  can force `ruzstd` to allocate several gigabytes at once". This applies
  only if we add compression later.
- R. zlib, CVE-2022-37434,
  https://services.nvd.nist.gov/rest/json/cves/2.0?cveId=CVE-2022-37434:
  "heap-based buffer over-read or buffer overflow in inflate in inflate.c
  via a large gzip header extra field."
- R. libpng, CVE-2015-8126,
  https://services.nvd.nist.gov/rest/json/cves/2.0?cveId=CVE-2015-8126:
  "Multiple buffer overflows in the (1) png_set_PLTE and (2) png_get_PLTE
  functions". The trigger is "a small bit-depth value in an IHDR (aka image
  header) chunk". A valid length is not enough: the parser must check each
  field against the other fields.

### 1.2 What Rust std does

- R. `Vec::with_capacity`,
  https://doc.rust-lang.org/std/vec/struct.Vec.html: "Panics if the new
  capacity exceeds isize::MAX bytes." Below that limit, an allocation
  failure aborts. The zip advisory above shows this.
- R. `Vec::try_reserve`, same page: "If the capacity overflows, or the
  allocator reports a failure, then an error is returned." It is stable
  since 1.57.0.
- R. `Vec::try_with_capacity`, same page: "This is a nightly-only
  experimental API. (try_with_capacity #91913)".
- I. `try_reserve` is not a full defence. On Linux with memory overcommit,
  a large reservation can succeed. The process can then die later from the
  out-of-memory killer. The real defence is a bound from the file itself.

### 1.3 Integer width and overflow

- R. usize, https://doc.rust-lang.org/std/primitive.usize.html: "on a 32
  bit target, this is 4 bytes and on a 64 bit target, this is 8 bytes."
- R. Casts, https://doc.rust-lang.org/reference/expressions/operator-expr.html:
  "Casting from a larger integer to a smaller integer (e.g. u32 -> u8) will
  truncate". So `len as usize` silently truncates a u64 on a 32-bit target.
- R. Overflow, same page: "Integer operators will panic when they overflow
  when compiled in debug mode. The -C debug-assertions and -C
  overflow-checks compiler flags can be used to control this more
  directly."
- I. In a release build without `overflow-checks`, `offset + len` can
  wrap. A wrapped sum can pass a bounds check. Use `checked_add` and
  `checked_mul` (same usize page) for each sum from file data.

### 1.4 Slices and panics

- R. `split_at`, https://doc.rust-lang.org/std/primitive.slice.html:
  "Panics if mid > len. For a non-panicking alternative see
  split_at_checked." `split_at_checked` is stable since 1.80.0.
- R. `split_first_chunk`, same page: "If the slice is not at least N in
  length, this will return None." It is stable since 1.77.0.
- R. The std example for `u32::from_le_bytes`,
  https://doc.rust-lang.org/std/primitive.u32.html, uses
  `input.split_at(size_of::<u32>())` and `try_into().unwrap()`. That example
  panics on a short input. Do not copy it into the reader.

### 1.5 Offsets and cycles

- R. libtiff v4.6.0, `libtiff/tif_dirread.c` lines 5419-5423: "This is a
  trick to prevent IFD looping. The one can create TIFF file with looped
  directory pointers. We will maintain a list of already seen directories".
- R. calamine RUSTSEC-2026-0436 (above): a "self-referential DIFAT chain".
- R. PNG 3, https://www.w3.org/TR/png-3/: "decoders should be prepared to
  encounter invalid pointers and to handle them appropriately."
- I. A format with no offsets has no cycles. Our draft has only sequential
  sections. Keep it that way. If we add an index later, each offset must
  point forward and inside the file.

### 1.6 The LangSec view

- R. https://langsec.org/: "LANGSEC posits that the only path to
  trustworthy software that takes untrusted inputs is treating all valid or
  expected inputs as a formal language, and the respective input-handling
  routines as a recognizer for that language."
- R. Same page: "When input handling is done in ad hoc way, the de facto
  recognizer, i.e. the input recognition and validation code ends up
  scattered throughout the program".
- I. For us: validate the full file before any cell goes into the live
  state. Do not mix the parse with the apply step ("shotgun parser").

## 2. Endianness, alignment and padding

- R. Rob Pike, "The byte order fallacy",
  https://commandcenter.blogspot.com/2012/04/byte-order-fallacy.html:
  "the byte order of the computer doing the processing is irrelevant to the
  processing of the data itself." Also: "If you're using a little-endian
  machine when you write this, there's no way to test the big-endian code."
- R. `u32::to_ne_bytes`, https://doc.rust-lang.org/std/primitive.u32.html:
  "portable code should use to_be_bytes or to_le_bytes, as appropriate,
  instead."
- R. `u32::from_le_bytes` takes `[u8; 4]` by value. It has no alignment
  requirement, because it takes an array, not a pointer (signature on the
  same page: "pub const fn from_le_bytes(bytes: [u8; 4]) -> u32").
- R. EA IFF 85,
  https://wiki.amigaos.net/wiki/EA_IFF_85_Standard_for_Interchange_Format_Files:
  "In practice, a filed representation should rarely mirror an in-memory
  representation." Also: "Pad bytes are to be written as zeros, but don't
  count on that when reading."
- R. Protobuf encoding, https://protobuf.dev/programming-guides/encoding/:
  fixed32 is "encoded as 4-byte little-endian". ZIP APPNOTE 4.3.2: "All
  values MUST be stored in little-endian byte order". Parquet,
  https://parquet.apache.org/docs/file-format/: "4-byte length in bytes of
  file metadata (little endian)".
- R. PNG and SQLite use big-endian: PNG 3 7.1 "All integers that require
  more than one byte shall be in network byte order". So the choice of
  order does not matter. One fixed order does.
- I. Do not write a `#[repr(C)]` struct as bytes. Padding bytes then carry
  stale memory, and the layout depends on the compiler. This also makes
  `unsafe` code necessary. Encode each field with `to_le_bytes`.
- I. f64 cells: write `f64::to_bits().to_le_bytes()`. Read with
  `f64::from_bits`. This keeps NaN payloads and -0.0 exact.

## 3. Magic number and version

- R. PNG 1.2 rationale 12.12,
  https://www.libpng.org/pub/png/spec/1.2/PNG-Rationale.html: "The first
  byte is chosen as a non-ASCII value to reduce the probability that a text
  file may be misrecognized as a PNG file; also, it catches bad file
  transfers that clear bit 7. Bytes two through four name the format. The
  CR-LF sequence catches bad file transfers that alter newline sequences.
  The control-Z character stops file display under MS-DOS. The final line
  feed checks for the inverse of the CR-LF translation problem."
- R. Same section: "Note that there is no version number in the signature,
  nor indeed anywhere in the file. This is intentional: the chunk mechanism
  provides a better, more flexible way to handle format extensions".
- R. PNG 3, https://www.w3.org/TR/png-3/: "Decoders should verify that all
  eight bytes of the PNG signature are correct."
- R. SQLite, https://www.sqlite.org/fileformat2.html: "The header string:
  "SQLite format 3\000"". The magic holds the major version.
- R. file(1) magic(5),
  https://man.freebsd.org/cgi/man.cgi?query=magic&sektion=5: "long A
  four-byte value in this machine's native byte order." The `lelong` type
  exists for fixed order. A magic rule for our file must use `lelong`, not
  `long`.
- I. Our draft magic `STRAUM\0\0` is pure ASCII plus NUL. It does not catch
  bit-7 or newline changes. A local cache file does not pass through text
  transfers, so this risk is low. A first byte with bit 7 set costs nothing.
- I. Put the version directly after the magic, at a fixed offset. Never
  move it in a later version. The reader must reject each version that it
  does not know. For a cache, "reject" means "delete and reload".

## 4. Canonical encoding

- R. Protobuf, https://protobuf.dev/programming-guides/serialization-not-canonical/:
  "Unfortunately, Protobuf serialization is not (and cannot be) canonical."
  Also: "Deterministic serialization is not canonical." Also: "hashes of
  serialized protos are fragile and not stable across time or space."
- R. Same page lists hard cases: "string fields with malformed utf8
  content, -0, whether NaNs should be canonicalized".
- R. Protobuf encoding, "Last One Wins": "if the same field appears
  multiple times, the parser accepts the last value it sees." This rule
  makes two byte strings mean one state.
- R. Varints, same page: varints "allow encoding unsigned 64-bit integers
  using anywhere between one and ten bytes".
- I. A varint decoder that accepts a non-minimal form (for example
  `0x80 0x00` for zero) gives two byte strings for one value. Fixed-width
  fields have no such case. For lengths and counts, fixed u64 LE is
  simpler and canonical.
- R. `HashMap`, https://doc.rust-lang.org/std/collections/struct.HashMap.html:
  "each HashMap instance uses a different seed".
- I. So the iteration order of a HashMap can differ between two runs. Sort
  the keys before the write. Then one in-memory state gives one byte
  string. A golden-file test and a round-trip test must have this property.
- I. Define these rules in the reader, and reject each violation. The
  rules forbid: duplicate section tag, sections out of the defined order,
  non-zero reserved bits, non-zero padding, bytes after END.

## 5. Unknown and extension data

- R. PNG 3, https://www.w3.org/TR/png-3/: "Encountering an unknown ancillary
  chunk is never an error. The chunk can simply be ignored. Encountering an
  unknown critical chunk is a fatal condition for any decoder trying to
  extract the image from the datastream."
- R. Same: "Decoders should test the properties of an unknown chunk type by
  numerically testing the specified bits."
- R. Same: "Private critical chunks SHOULD NOT be defined because PNG
  datastreams containing such chunks are not portable".
- R. Same: "it is recommended that unexpected field values be treated as
  fatal errors only in critical chunks." This recommendation "assumes that
  the chunk's CRC has been verified".
- R. ext4 superblock, https://www.kernel.org/doc/html/latest/filesystems/ext4/super.html:
  `s_feature_compat`: "Kernel can still read/write this fs even if it
  doesn't understand a flag". `s_feature_incompat`: "If the kernel or fsck
  doesn't understand one of these bits, it should stop."
  `s_feature_ro_compat`: "If the kernel doesn't understand one of these
  bits, it can still mount read-only."
- R. Same page: "if it doesn't know about a feature in either the
  compatible or incompatible feature set, it must abort and not try to
  meddle with things it doesn't understand".
- R. EA IFF 85 (URL above): "It should skip over all unrecognized chunks."
  Also: "programs must respect every chunk's ckSize as a virtual
  end-of-file for reading its ckData even if that data is malformed".
  Also: "The ckID also serves as a format version number as long as we pick
  new IDs to identify new formats of ckData".
- R. Protobuf proto3 guide, https://protobuf.dev/programming-guides/proto3/:
  "old binaries simply ignore the new field when parsing." Also: "Some
  actions can cause unknown fields to be lost."
- R. Protobuf canonical page (above): "The handling of unknown fields is a
  primary obstacle to canonical serialization."
- I. Our draft critical bit maps to the PNG ancillary bit. An unknown
  critical section means "delete the file". An unknown non-critical
  section means "skip it by its length". A section that the reader skips
  must also pass the bound check of section 1 and a CRC check.
- I. A cache writer never copies unknown sections forward. It writes a new
  file from memory. So the PNG safe-to-copy bit and ext4 ro_compat are
  not necessary for us.
- I. Unknown bits in the u32 flags field: treat each unknown bit as
  critical. Else a later version cannot add a flag that old readers must
  honour.

## 6. Footer and header metadata

- R. Parquet, https://parquet.apache.org/docs/file-format/: the file starts
  and ends with "4-byte magic number "PAR1"". Also: "File metadata is
  written after the data to allow for single pass writing. Readers are
  expected to first read the file metadata to find all the column chunks".
- R. ZIP APPNOTE 4.3.2: "Each "local file header" MUST be accompanied by a
  corresponding "central directory header" record". 4.4.1.3: "The entries
  in the central directory MAY NOT necessarily be in the same order that
  files appear in the .ZIP file." The end record ends with ".ZIP file
  comment (variable size)".
- R. You et al., USENIX Security 2025,
  https://www.usenix.org/conference/usenixsecurity25/presentation/you:
  "the ZIP file format specification is imprecisely specified". Also: "we
  developed a differential fuzzer ZipDiff and systematically identified
  parsing inconsistencies between 50 ZIP parsers". Also: "almost all pairs
  of parsers are vulnerable to certain parsing ambiguities."
- I. The ZIP lesson: a size stored in two places gives two answers.
  Store each fact once. Our END section count is a second copy of the
  section count. The reader must compare it with the count it saw, and
  reject a difference.
- R. SQLite, https://www.sqlite.org/fileformat2.html: "The in-header
  database size is only considered to be valid if it is non-zero and if the
  4-byte change counter at offset 24 exactly matches the 4-byte
  version-valid-for number at offset 92." This detects a header that an
  old writer did not update.
- R. Same page: "All other bytes of the database file header are reserved
  for future expansion and must be set to zero."
- R. PNG 3: "No chunks or other content follow the IEND chunk."
- R. PNG 3: "A PNG signature mismatch, a CRC mismatch, or an unexpected
  end-of-stream indicates a corrupted datastream, and may be regarded as a
  fatal error."
- I. Our END section is a footer. It detects a truncated file. A
  header-only format cannot detect truncation without a footer or a size
  field. The reader can first check that the file size equals the sum of
  all section frames, and then that END is the last frame.

## 7. Tests for a parser

- R. libFuzzer, https://llvm.org/docs/LibFuzzer.html: "-malloc_limit_mb If
  non-zero, the fuzzer will exit if the target tries to allocate this
  number of MB with one malloc call." Also: "-rss_limit_mb Memory usage
  limit in MB, default 2048."
- R. Same page: "This corpus should ideally be seeded with a varied
  collection of valid and invalid inputs". Also: "The corpus can also act
  as a sanity/regression check".
- R. cargo-fuzz setup, https://rust-fuzz.github.io/book/cargo-fuzz/setup.html:
  "This project requires the nightly compiler since it uses the -Z compiler
  flag to provide address sanitization."
- R. cargo-fuzz tutorial,
  https://rust-fuzz.github.io/book/cargo-fuzz/tutorial.html: "libFuzzer is
  going to repeatedly call the body of fuzz_target!() with a slice of
  pseudo-random bytes, until your program hits an error condition
  (segfault, panic, etc)."
- R. OSS-Fuzz README,
  https://raw.githubusercontent.com/google/oss-fuzz/master/README.md (master,
  fetched 2026-12-07): "As of May 2025, OSS-Fuzz has helped identify and
  fix over 13,000 vulnerabilities and 50,000 bugs across [1,000] projects."
  This number is for all projects, not only parsers.
- R. Ding and Le Goues, "An Empirical Study of OSS-Fuzz Bugs",
  https://arxiv.org/abs/2103.11518: "analyzing 23,907 bugs found in 316
  projects". Also: "flaky bugs, timeouts, and out of memory errors are
  problematic".
- R. LangSec DNP3 work, https://langsec.org/: "to obtain a parser that stood
  up to state-of-the-art fuzzing where other implementations didn't."
- I. A fuzz target for us: `decode(&[u8]) -> Result<State, Error>`. It must
  return `Err` on each input and never panic or abort. Run it with a low
  `-malloc_limit_mb`, below the size of the input bound.
- I. A fuzzer is slow to pass a CRC. Give the fuzz target a flag that
  skips the CRC check, or a second target that fixes the CRCs before the
  parse. If not, the fuzzer tests only the CRC code.
- I. Property tests: `decode(encode(s)) == s` for each generated state, and
  `encode(decode(b)) == b` for each byte string that decodes. The second
  test proves the canonical form. A planted bug (for example, no sort of
  the keys) must make it fail.
- I. Golden files: keep one small file for each format version in the
  repository. The test reads each file and compares the result. When the
  version changes, the old golden file must give a clean rejection.

## Pitfalls for us

1. **Allocation from a file length.** A u64 section length goes into
   `Vec::with_capacity`. The process aborts, and `catch_unwind` cannot stop
   it. Source: RUSTSEC-2026-0429, RUSTSEC-2026-0431 (layout like ours),
   RUSTSEC-2026-0435 (section 1.1). Defence: before any allocation, check
   `len <= file_len - pos` with checked math, and against a per-tag
   maximum. Allocate with `try_reserve`. Read in bounded steps.
2. **u64 to usize truncation.** `len as usize` truncates on a 32-bit target.
   Source: Rust reference, casts (section 1.3). Defence: use
   `usize::try_from(len)`, and treat the error as a bad file.
3. **Offset sum overflow.** `pos + len` wraps in a release build and passes
   the bounds check. Source: Rust reference, overflow (section 1.3), and my
   inference. Defence: `checked_add` for each sum from file data. Consider
   `overflow-checks = true` in the release profile for the decoder crate.
4. **Panic on a short slice.** `split_at`, `buf[a..b]` and `unwrap()` panic
   on a truncated file. Source: slice docs and calamine RUSTSEC-2026-0436
   (section 1.4). Defence: use `split_first_chunk`, `split_at_checked` and
   `get`. Use a small cursor type that returns `Err` on each short read.
   Deny `clippy::indexing_slicing` and `clippy::unwrap_used` in the decoder
   module (I).
5. **Count fields that drive a loop.** A cell count of 2^60 makes a loop
   run without end, even with no allocation. Source: calamine DIFAT chain
   (section 1.1). Defence: check `count * min_record_size <= section_len`
   with `checked_mul` before the loop.
6. **Cycles through offsets.** Source: libtiff IFD loop check (section 1.5).
   Defence: no offsets in the format. Sections are sequential. If an index
   comes later, each offset must point forward.
7. **Native byte order or struct dumps.** Source: Pike, `to_ne_bytes` docs
   and EA IFF 85 (section 2). Defence: little-endian for each field, through
   `to_le_bytes` and `from_le_bytes`. No `repr(C)` dumps and no `unsafe`
   transmute. Floats go through `to_bits`.
8. **Weak magic and a version field that moves.** Source: PNG rationale
   and file(1) `long` vs `lelong` (section 3). Defence: 8-byte magic,
   then u32 version at a fixed offset forever. Optionally give the first
   byte bit 7 set.
   Reject each unknown version: delete the file and reload.
9. **Non-canonical bytes.** HashMap order, duplicate tags, non-minimal
   varints and NaN payloads give many byte strings for one state. Source:
   protobuf "not canonical" page and HashMap docs (section 4). Defence: sort
   the keys, use fixed-width integers and one fixed section order, and
   reject duplicates.
   Test `encode(decode(b)) == b`.
10. **Unknown critical data that the reader treats as optional.** Source:
    PNG 3 critical chunk rule and ext4 incompat (section 5). Defence: an
    unknown tag with flag bit 0 set means "delete and reload". An unknown
    flag bit also
    means "delete and reload". Skip an unknown non-critical section only
    after its bound and CRC checks.
11. **Two copies of one fact.** Source: ZIP APPNOTE and the USENIX 2025 ZIP
    paper (section 6). Defence: store each length once. Compare the END
    count with the sections seen. Reject bytes after END. Check that the
    file size equals the end of the END frame.
12. **A CRC as the validity check.** A CRC detects accidental damage,
    not a crafted or buggy-writer file. Source: PNG 3 "robust defence
    against accidentally corrupted data" (section 6, I for the threat
    model). Defence: check the section CRC before the payload parse, and
    still run each bound check of items 1 to 5 on the payload.
13. **Partial apply.** The reader puts half the cells into live state, then
    finds an error. Source: LangSec "scattered" validation (section 1.6).
    Defence: decode the whole file into a new structure. Swap it in only
    after END and the whole-file CRC pass. On any error, drop it all and
    reload from PostgreSQL.
14. **Untested failure paths.** Source: libFuzzer docs and OSS-Fuzz study
    (section 7). Defence: a cargo-fuzz target on `decode` with a low
    `-malloc_limit_mb` and a CRC-bypass mode. Seed its corpus from golden
    files. Add round-trip property tests. cargo-fuzz must have nightly, so
    the fuzz crate stays out of the stable build.
15. **Compression added later.** A small section expands to GiB. Source:
    RUSTSEC-2026-0344, CVE-2022-37434 (section 1.1). Defence: store the
    decompressed length, bound it like item 1, and stop the decoder at that
    length.

## Not verified

- The CRC-32C error detection power for GiB sections. I fetched
  https://users.ece.cmu.edu/~koopman/crc/c32/0x8f6e37a0.txt but did not
  interpret the table. The file header confirms that Koopman notation
  0x8f6e37a0 equals 0x82f63b78 (reflected) for CRC-32C. A separate checksum
  study must give the Hamming distance numbers.
- The claim that Linux overcommit can make a large `try_reserve` succeed,
  and that the OOM killer then stops the process. I did not fetch the kernel
  overcommit docs.
- The default of `overflow-checks` in the release profile. The reference
  text I read names only debug mode. I did not fetch the Cargo profile
  docs.
- The clippy lint names `indexing_slicing` and `unwrap_used`. I did not
  fetch the clippy lint list.
- TIFF 6.0 specification text. I used libtiff source only.
- The EA IFF 85 text comes from the AmigaOS wiki copy, not an original
  1985 print.
- RIFF: I did not fetch a primary RIFF specification.
- LangSec papers (Sassaman et al., "The Halting Problems of Network Stack
  Insecurity"): I quote only the langsec.org front page, not the paper.
