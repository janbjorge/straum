# Checksums and integrity for the cache file format

Research date: 2026-12-07. Topic: checksums and integrity for a local
cache file of aggregate cells. PostgreSQL stays the source of truth.

Tags: **R** means that I read the text in the fetched primary source.
**U** means that I did not verify the claim. **I** means that the claim
is my inference. Each quote is verbatim from the fetched copy.

Pinned source trees (git HEAD on 2026-12-07):

- LevelDB: `google/leveldb` at `29465588d3dfdc80fba5e198037582b8fdb5dd60`
- RocksDB: `facebook/rocksdb` at `3ac23f9638d4af1b077024fac43f15e9b33a5174`
  (I fetched `main` some seconds before I read the SHA.)
- Parquet format: `apache/parquet-format` at
  `68cd231f6049546839e2a61093968e1d8d652a82`
- PostgreSQL: `REL_17_STABLE` at `24edf3ebe3ec9e1d9278bbd3dd066c167d0c3988`
- xxHash: `Cyan4973/xxHash` branch `dev` at
  `2ec67caeb18ec15ae60c0853174331089acddfc0`

## 1. What each check detects

### 1.1 Terms

A Hamming distance (HD) of m means that the CRC detects all errors with
m-1 or fewer flipped bits. **R**, Koopman, DSN 2002, page 2,
https://users.ece.cmu.edu/~koopman/networks/dsn02/dsn02_koopman.pdf:

> "If all resulting codewords have an inter-codeword Hamming Distance of
> at least m bits, then the CRC is guaranteed to detect all possible
> errors involving (m-1) or fewer bit inversions."

All CRCs detect every burst that is not longer than the CRC. **R**, same
page:

> "all burst errors of size less than or equal to the number of bits in
> the CRC are detected"

A polynomial with the factor (x+1) detects all odd numbers of bit
errors. **R**, same page:

> "For CRC polynomials divisible by (x+1), all odd numbers of bit
> inversions are detected"

For random corruption, the undetected rate approaches 2^-r for an r-bit
CRC. **R**, RFC 3385, section 3, https://www.rfc-editor.org/rfc/rfc3385.txt:

> "With either formula Pud approaches 1/2^r as n approaches infinity"

RFC 3385 also gives the burst result. **R**:

> "the probability of undetected one burst error of length b <= r is 0,
> of length b=r+1 is 2^-(r-1), and of b > r+1, is 2^-r"

### 1.2 CRC-32C (Castagnoli, iSCSI)

Koopman lists CRC-32C as `0x8f6e37a0` in his notation. **R**,
https://users.ece.cmu.edu/~koopman/crc/crc32.html:

> "(0x8f6e37a0; 0x11edc6f41) <=> (0x82f63b78; 0x105ec76f1)
> {2147483615,2147483615,5243,5243,177,177,47,47,20,20,8,8,6,6,1,1}"
> "| gold | (*op) iSCSI; CRC-32C; CRC-32/4"

The list gives the maximum data word length in bits for each HD. The
list starts at HD=3. **R**, https://users.ece.cmu.edu/~koopman/crc/notes.html:

> ""{85,85,2,2}" gives the dataword lengths for Hamming Distance (HD)
> values starting with HD=3."
> "HD=2 lengths are always infinite, and so are always left out of this
> list."

What this means for CRC-32C (the byte values come from `python3`):

| HD | Max data word (bits) | Bytes, approx. |
|---:|---:|---:|
| 6 | 5243 | 655 |
| 4 | 2147483615 | 268435451 (just below 256 MiB) |
| 2 | above 2147483615 | any length |

**R** for the bit lengths. **I** for my conclusion that HD=2 applies above
2147483615 bits. The notes page says that the list stops where HD=2
starts. I also processed the raw weight file
https://users.ece.cmu.edu/~koopman/crc/c32/0x8f6e37a0.txt with a script.
It shows HD=4 at every sampled length up to 524288 bits, which agrees.

"*op" means a primitive polynomial times (x+1). **R**,
https://users.ece.cmu.edu/~koopman/crc/:

> "*op - odd bit errors detected plus primitive. This is a primitive
> polynomial times (x+1). It has optimal length for HD=4, and detects
> all odd bit errors."

So CRC-32C detects all odd bit counts at all lengths. **I** from the
quote above. It detects all 2-bit errors only up to about 256 MiB.

### 1.3 CRC-32 (IEEE 802.3, also gzip, zip, Parquet)

**R**, https://users.ece.cmu.edu/~koopman/crc/crc32.html:

> "(0x82608edb; 0x104c11db7) <=> (0xedb88320; 0x1db710641)
> {4294967263,91607,2974,268,171,91,57,34,21,12,10,10,10}"
> "| gold | (*p) IEEE 802.3; CRC-32"

**R**, DSN 2002, page 3:

> "the 802.3 polynomial has a HD greater than or equal to 8 up to a data
> word length of 91 bits, HD=7 to 171 bits, HD=6 to 268 bits, HD=5 to
> 2974 bits, HD=4 to 91607 bits, and HD=3 to at least 128K bits."

So IEEE CRC-32 drops to HD=3 after 91607 bits (about 11450 bytes).
CRC-32C keeps HD=4 to about 256 MiB. **I** from the two lists. The IEEE
polynomial is "*p", so it does not detect all odd bit counts. **R** for
the "*p" tag, **I** for the consequence.

The DSN 2002 paper gives the origin of CRC-32C. **R**, page 5:

> "[Castagnoli93] reports that the best evaluated polynomial of the form
> {1,31}, where the larger factor is primitive, is
> 0x8F6E37A0=(0x1/c2150x7ADA129F)."

I did not read Castagnoli et al. 1993 (IEEE Trans. Commun.) itself.
**U** for any claim that cites it directly.

### 1.4 CRC-64

**R**, https://users.ece.cmu.edu/~koopman/crc/crc64.html (the page says
"UNDER CONSTRUCTION"):

> "(0xa17870f5d4f51b49; 0x142f0e1eba9ea3693) <=> (0xc96c5795d7870f42;
> 0x192d8af2baf0e1e85) {8589606850,8589606850,126701,126701,..."
> "| (*o) CRC-64-ECMA"

> "(0x800000000000000d; 0x1000000000000001b) <=> (0xd800000000000000;
> 0x1b000000000000001) {18446744073709551551,>=500000000,6082497} |
> (*p) FP-64, CRC-64-ISO"

CRC-64-ECMA keeps HD=4 to 8589606850 bits. `python3` gives
0.9999618458095938 GiB. So CRC-64-ECMA also loses HD=4 just below 1 GiB.
**I** from the R numbers. For random corruption, a 64-bit check misses
about 2^-64, which `python3` prints as 5.421010862427522e-20. **I**,
from RFC 3385's 1/2^r result.

### 1.5 xxHash (XXH64, XXH3), BLAKE3, SHA-256

xxHash is a non-cryptographic hash. **R**, xxHash README at the pinned
commit, https://github.com/Cyan4973/xxHash/blob/2ec67caeb18ec15ae60c0853174331089acddfc0/README.md:

> "xxHash is an extremely fast non-cryptographic hash algorithm, working
> at RAM speed limits."
> "**xxHash is not a cryptographic hash function.** Do not use it for
> signatures, password storage, or any other purpose that requires
> resistance to attacks."
> "For new applications, `XXH3_64bits()` is the recommended default."

The README gives speed on an "Intel i7-9700K CPU". **R**:

> "| **XXH3** (SSE2) | 64 | 31.5 GB/s | 133.1 | |"
> "| **XXH64** | 64 | 19.4 GB/s | 71.0 | |"
> "| Blake2 | 256 | 1.1 GB/s | 5.1 | Cryptographic |"

The README tests quality with SMHasher and collision tests. It does not
claim a Hamming distance. **R** for the text, **I** for the absence. A
hash has no HD guarantee. It detects a 2-bit error with the same
probability as any other error, about 2^-64. **I**.

BLAKE3 is a cryptographic hash. **R**,
https://github.com/BLAKE3-team/BLAKE3/blob/master/README.md (branch, not
pinned):

> "BLAKE3 is a cryptographic hash function that is:"
> "**Much faster** than MD5, SHA-1, SHA-2, SHA-3, and BLAKE2."

SHA-256 and BLAKE2b are slow compared with CRC-32C. **R**, Btrfs docs,
https://btrfs.readthedocs.io/en/latest/Checksumming.html, table "measured
against CRC32C using implementations on a 11th gen 3.6GHz intel CPU":

| Digest | Cycles/4KiB | Ratio | Implementation |
|---|---:|---:|---|
| CRC32C | 470 | 1.00 | CPU instruction, PCL combination |
| XXHASH | 870 | 1.9 | reference impl. |
| SHA256 | 7600 | 16 | libgcrypt |
| BLAKE2b | 10000 | 21 | builtin/AVX2 |

### 1.6 Summary of detection power

| Check | Guarantee | Random miss rate | Attack-safe |
|---|---|---|---|
| CRC-32C | HD=4 to ~256 MiB, all odd errors, bursts <= 32 bits | ~2^-32 | no |
| CRC-32 IEEE | HD=4 to 91607 bits, HD=3 to ~512 MiB, bursts <= 32 bits | ~2^-32 | no |
| CRC-64-ECMA | HD=4 to just below 1 GiB, bursts <= 64 bits | ~2^-64 | no |
| XXH3-64, XXH64 | none (hash) | ~2^-64 | no |
| BLAKE3, SHA-256 | none (hash) | ~2^-256 | yes, as a MAC or signed digest |

The CRC rows come from the R items above. The miss rates are **I** from
RFC 3385. The burst row is **R** from DSN 2002. "~512 MiB" is
4294967263 bits, which `python3` gives as 511.99999606609344 MiB.

### 1.7 A per-section CRC over GiB-sized payloads

A single CRC-32C over a 1 GiB payload is past the HD=4 limit. Some 2-bit
errors then go undetected. **I** from section 1.2. Random multi-bit
damage still escapes with a probability near 2^-32. **I**.

The rate of corruption in storage is low (section 3). The real risk is
not a 2-bit pattern. The real risk is stale, misplaced, truncated or
zeroed data that the CRC cannot see (section 2). **I**.

A section in many frames gives two gains. Each frame keeps HD=4 or
better. A failed frame also tells which part is bad. **I**. Btrfs, ext4,
PostgreSQL and RocksDB all checksum blocks of some KiB, not whole files.
**I** from the sources in section 4.

## 2. Known pitfalls

### 2.1 Initial value, final XOR, and all-zero data

CRC-32C has init and xorout of `0xffffffff`. **R**, CRC catalogue,
https://reveng.sourceforge.io/crc-catalogue/17plus.htm:

> "width=32 poly=0x1edc6f41 init=0xffffffff refin=true refout=true
> xorout=0xffffffff check=0xe3069283 residue=0xb798b438
> name="CRC-32/ISCSI""
> "Alias: CRC-32/BASE91-C, CRC-32/CASTAGNOLI, CRC-32/INTERLAKEN, CRC-32C,
> CRC-32/NVME"

I ran a bit-wise CRC-32C in `python3` (script
`/tmp/persist-research/ck-scripts/crcdemo.py`). Output:

    check 123456789 = 0xe3069283
    raw (init0,xorout0) crc of 4096 zero bytes = 0x0
    raw crc of 1 zero byte vs 4096 zero bytes: 0x0 0x0
    std crc32c of 1 vs 2 zero bytes: 0x527d5351 0xf16177d2

With init 0 and xorout 0, any run of zero bytes has CRC 0. A zeroed
region with a zero CRC field then passes. Zero bytes added at the start
also do not change the result. **I** from the output. The standard
parameters give a different CRC for each length of zeros. **I**.

PostgreSQL avoids a stored checksum of zero. **R**,
`src/include/storage/checksum_impl.h` lines 210-213, REL_17_STABLE:

> "Reduce to a uint16 (to fit in the pd_checksum field) with an offset
> of one. That avoids checksums of zero, which seems like a good idea."

### 2.2 The checksum must cover the tag and the length

A checksum that covers only the payload does not protect the header. A
damaged length then sends the reader to a wrong offset. **I**.

LevelDB's log record checksum covers the type and the data, but not the
length. **R**, `doc/log_format.md` lines 10-13 at the pinned commit,
https://github.com/google/leveldb/blob/29465588d3dfdc80fba5e198037582b8fdb5dd60/doc/log_format.md:

> "checksum: uint32     // crc32c of type and data[] ; little-endian"
> "length: uint16       // little-endian"

In LevelDB, a wrong length makes the CRC read different bytes, so it
probably fails. **I**. With a u64 length, a wrong length can also ask for
a huge allocation before the CRC check. **I**.

Parquet's page CRC excludes the page header. **R**,
`src/main/thrift/parquet.thrift` lines 854-871 at the pinned commit:

> "The CRC is computed on the serialization binary representation of the
> page (as written to disk), excluding the page header."
> "4: optional i32 crc"

ext4 covers the header fields and adds identity. **R**,
https://docs.kernel.org/filesystems/ext4/checksums.html:

> "Superblock __le32 The entire superblock up to the checksum field."
> "Inodes __le32 UUID + inode number + inode generation + the entire
> inode. The checksum field is set to zero."

### 2.3 Checksum inside the checksummed range

Two rules exist. Put the CRC after the range, or zero the field during
the calculation. PostgreSQL uses both rules in different places. **R**,
`src/include/catalog/pg_control.h` lines 231-232:

> "/* CRC of all above ... MUST BE LAST! */"
> "pg_crc32c	crc;"

**R**, `checksum_impl.h` lines 197-199:

> "Save pd_checksum and temporarily set it to zero, so that the checksum
> calculation isn't affected by the old checksum stored on the page."

### 2.4 Embedded CRCs and the CRC mask (LevelDB)

**R**, `util/crc32c.h` lines 24-33 at the pinned commit,
https://github.com/google/leveldb/blob/29465588d3dfdc80fba5e198037582b8fdb5dd60/util/crc32c.h:

> "// Return a masked representation of crc.
> //
> // Motivation: it is problematic to compute the CRC of a string that
> // contains embedded CRCs.  Therefore we recommend that CRCs stored
> // somewhere (e.g., in files) should be masked before being stored.
> inline uint32_t Mask(uint32_t crc) {
>   // Rotate right by 15 bits and add a constant.
>   return ((crc >> 15) | (crc << 17)) + kMaskDelta;
> }"

The reason is the CRC residue. The CRC of data followed by its own CRC
is a constant. My `python3` run with three random 64-byte inputs:

    crc32c(data||le(crc32c(data))) = 0x48674bc7
    crc32c(data||le(crc32c(data))) = 0x48674bc7
    crc32c(data||le(crc32c(data))) = 0x48674bc7

`0xb798b438` XOR `0xffffffff` is `0x48674bc7` in `python3`. That
agrees with the catalogue residue. **I** from R and the output.

For our draft: the END CRC covers each section and its CRC. Each
"payload + CRC" pair then adds a fixed value to the outer CRC. The
outer CRC still detects damage, but its result depends less on the
payloads. **I**. A whole-file CRC also reads each GiB a second time. **I**.

### 2.5 Stale but self-consistent data, and misplaced data

A block checksum does not detect a lost write or a misdirected write.
**R**, Bonwick, "ZFS End-to-End Data Integrity", Dec 08 2005, archive
copy
http://web.archive.org/web/20121031100129/https://blogs.oracle.com/bonwick/entry/zfs_end_to_end_data:

> "It doesn't detect common firmware bugs such as phantom writes (the
> previous write never made it to disk) because the data and checksum
> are stored as a unit -- so they're self-consistent even when the disk
> returns stale data."
> "A block-level checksum only proves that a block is self-consistent;
> it doesn't prove that it's the right block."

ZFS stores the checksum in the parent. **R**, same page:

> "ZFS provides fault isolation between data and checksum by storing the
> checksum of each block in its parent block pointer -- not in the block
> itself."

**R**, OpenZFS docs,
https://openzfs.github.io/openzfs-docs/Basic%20Concepts/Data%20Storage/Checksums.html:

> "The checksum algorithm used for each block is stored in the block
> pointer (metadata)."

FAST 2008 names the same failure. **R**, page 3:

> "Identity discrepancies (IDs): This corruption class refers to a
> mismatch detected when a disk block identity check is performed during
> a file system read. The cause could be (i) a lost write, which
> typically occurs because a write destined for disk is not written but
> thought of as written, or (ii) a misdirected write, where the original
> disk location is not updated. We are aware of actual cases when the
> disk firmware replied successfully to a write that was never written
> to stable media."

A magic number alone does not help. **R**, FAST 2008, related work:

> "lost or misdirected writes still cause corruption if the block's new
> type matched its previous type."

RocksDB fixed misplaced blocks in format_version 6. **R**,
`include/rocksdb/table.h` lines 122-127 and 836-839 at the pinned
commit:

> "All checksums currently use 32 bits of checking power (1 in 4B chance
> of failing to detect random corruption). Traditionally, the actual
> checking power can be far from ideal if the corruption is due to
> misplaced data (e.g. physical blocks out of order in a file, or from
> another file), which is fixed in format_version=6 (see below)."
> "6 -- Modified the file footer and checksum matching so that SST data
> misplaced within or between files is as likely to fail checksum
> verification as random corruption. Also checksum-protects SST footer."

PostgreSQL mixes in the block number. **R**, `checksum_impl.h` lines
182-184 and 207:

> "The checksum includes the block number (to detect the case where a
> page is somehow moved to a different location)"
> "/* Mix in the block number to detect transposed pages */"

For a whole-file cache: a rename that is not durable can leave the old
file in place after a crash. The old file is complete and its CRCs are
correct. **I**. Only an identity check against PostgreSQL can find this.
**I**.

### 2.6 Checksum versus cryptographic hash

CRC and xxHash do not resist attack. **R** for xxHash (quote in 1.5).
A CRC is linear, so an attacker can make any data match any CRC. **I**,
not backed by a fetched source.

A plain SHA-256 or BLAKE3 digest in the same file also does not stop an
attacker who can write the file. The attacker computes a new digest.
**I**. Only a keyed MAC or a digest stored out of reach stops that. **I**.

ZFS uses the tree root for this. **R**, Bonwick:

> "When using a cryptographic hash like SHA-256, the uberblock checksum
> provides a constantly up-to-date digital signature for the entire
> storage pool."

### 2.7 A buffer that changes after the checksum

**R**, Btrfs docs, Checksumming:

> "Since a data checksum is calculated just before submitting to the
> block device, btrfs has a strong requirement that the corresponding
> data block must not be modified until the writeback is finished."

For us: if a thread changes a cell after the CRC and before the write,
the file holds a CRC mismatch. **I**.

The reverse case is worse. A CRC over memory that is already wrong
gives a valid file with wrong data. **I**. FAST 2008 lists "in-memory
corruptions" among the causes of parity inconsistencies. **R**, page 3.

## 3. How much silent corruption happens

Source: Bairavasundaram et al., "An Analysis of Data Corruption in the
Storage Stack", FAST 2008,
https://www.usenix.org/legacy/event/fast08/tech/full_papers/bairavasundaram/bairavasundaram.pdf.

**R**, abstract:

> "We analyze corruption instances recorded in production storage
> systems containing a total of 1.53 million disk drives, over a period
> of 41 months."
> "We find more than 400,000 instances of checksum mismatches over the
> 41-month period."

**R**, section 4.1:

> "Of the total sample of 1.53 million disks, 3855 disks developed
> checksum mismatches – 3088 of the 358, 000 nearline disks (0.86%) and
> 767 of the 1.17 million enterprise class disks (0.065%)."

**R**, Observation 1:

> "0.66% of nearline disks develop at least one mismatch during the
> first 17 months in the field (P (X17 ≥ 1) = 0.0066), while Figure 3(b)
> (line 'ES') indicates that only 0.06% of enterprise class disks
> develop a mismatch during that time (P (X17 ≥ 1) = 0.0006)."

**R**, Lessons Learned:

> "For some drive models as many as 4% of drives develop checksum
> mismatches during the 17 months examined."
> "Strong spatial locality suggests that redundant data structures
> should be stored distant from each other."

**R**, section 5.1, identity discrepancies (lost and misdirected
writes):

> "These errors were detected in a total 365 disks out of the 1.53
> million disks."

Source: Bairavasundaram et al., "An Analysis of Latent Sector Errors in
Disk Drives", SIGMETRICS 2007,
https://research.cs.wisc.edu/wind/Publications/latent-sigmetrics07.pdf.

**R**, section 1:

> "A total of 3.45% of 1.53 million disks developed latent sector errors
> over a period of 32 months."
> "Latent sector errors exhibit a significant amount of spatial and
> temporal locality."

Both studies use disks in NetApp-style arrays from about 2004-2007. Our
targets are cloud block storage and container volumes. The rates may
not transfer. **I**.

Corruption also clusters: Observation 10 says
"Checksum mismatches have very high spatial locality." **R**, FAST 2008.
One bad region can damage many consecutive frames. **I**.

## 4. What real formats use

| Format | Algorithm | Scope | Source |
|---|---|---|---|
| PostgreSQL data pages | FNV-1a variant, 16-bit, plus block number | each page | R |
| PostgreSQL `pg_control` | CRC-32C, last field | whole struct, max 512 bytes | R |
| SQLite | none by default. `cksumvfs` adds 8 bytes per page | each page | R |
| RocksDB | `kCRC32c`, `kxxHash`, `kxxHash64`, `kXXH3` (default) | each block | R |
| LevelDB log | masked CRC-32C of type and data | each record | R |
| Parquet | CRC-32 IEEE, optional, excludes header | each page | R |
| Btrfs | crc32c is the default. xxhash, sha256, blake2 since 5.5 | each block | R |
| ext4 `metadata_csum` | crc32c, seeded with UUID and inode | metadata only | R |
| ZFS | fletcher4 default, sha256, blake3 and more | each block, in parent | R |

### 4.1 PostgreSQL

**R**, https://www.postgresql.org/docs/current/checksums.html (the page
is for version 19):

> "By default, data pages are protected by checksums, but this can
> optionally be disabled for a cluster."
> "Only data pages are protected by checksums; internal data structures
> and temporary files are not."

**R**, `checksum_impl.h` lines 20-25:

> "The algorithm used to checksum pages is chosen for very fast
> calculation."
> "The checksum algorithm itself is based on the FNV-1a hash"

**R**, `pg_control.h` lines 236-241:

> "For reliability's sake, it's critical that pg_control updates be
> atomic writes.  That generally means the active data can't be more than
> one disk sector, which is 512 bytes on common hardware."

### 4.2 SQLite

**R**, https://www.sqlite.org/cksumvfs.html:

> "The checksum VFS extension is a VFS shim that adds an 8-byte checksum
> to the end of every page in an SQLite database."
> "The default value for reserve-bytes is 0. Hence, newly created
> database files will omit the checksum by default."
> "The checksum VFS module is a loadable extension. It is not included
> in the amalgamation."

### 4.3 RocksDB and XXH3

**R**, `table.h` lines 128-134 and 385:

> "kCRC32c = 0x1,"
> "kXXH3 = 0x4,  // Supported since RocksDB 6.27"
> "ChecksumType checksum = kXXH3;"

**R**, `HISTORY.md` line 1925, under "## 6.27.0 (2021-11-19)":

> "Added new ChecksumType kXXH3 which is faster than kCRC32c on almost
> all x86_64 hardware."

**R**, `HISTORY.md` line 1473, under "## 7.8.0 (10/22/2022)":

> "Make kXXH3 checksum the new default, because it is faster on common
> hardware, especially with kCRC32c affected by a performance bug in
> some versions of clang (https://github.com/meta/rocksdb/issues/9891)."

RocksDB says that all its types give 32 bits of detection power (quote in
2.5). So RocksDB chose XXH3 for speed, not for strength. **I** from R.

### 4.4 Btrfs and ext4

**R**, Btrfs docs:

> "The default and backward compatible algorithm is crc32c. Since kernel
> 5.5 there are three more with different characteristics and trade-offs
> regarding speed and strength."
> "CRC32C (32 bits digest)Default, best backward compatibility. Very
> fast, modern CPUs have instruction-level support, not
> collision-resistant but still good error detection capabilities."

The page names the fourth algorithm "BLAKE2b". **R**.

**R**, ext4 docs:

> "Starting in early 2012, metadata checksums were added to all major
> ext4 and jbd2 data structures. The associated feature flag is
> metadata_csum."
> "as of October 2012 the only supported algorithm is crc32c."
> "Some data structures did not have space to fit a full 32-bit
> checksum, so only the lower 16 bits are stored."

### 4.5 CRC-32C speed with and without the instruction

**R**, Intel white paper 323405, "Fast CRC Computation for iSCSI
Polynomial Using CRC32 Instruction", April 2011, archive copy
http://web.archive.org/web/2020/https://www.intel.com/content/dam/www/public/us/en/documents/white-papers/crc-iscsi-polynomial-crc32-instruction-paper.pdf
(the Intel URL returned HTTP 403):

> "a single core of an Intel® Core™ i5 processor 650 can compute the CRC
> of a 1024-byte buffer at the rate of 0.145 cycles/byte with a single
> thread!"
> "the performance for the variable-size version tends to about 1.2
> cycles/Qword, as compared to 3.0 cycles/Qword when using the
> baseline/linear CRC32 implementation."

The "baseline" in that paper is the CRC32 instruction in one serial
chain. It is not a table-driven software CRC. **I** from the paper text.

Btrfs measured 470 cycles per 4 KiB with "CPU instruction, PCL
combination". **R**. `python3` gives 0.11474609375 cycles per byte.
For 1 GiB at 3.6 GHz, `python3` gives 0.03422435555555556 s. **I**,
this assumes the 4 KiB rate holds for 1 GiB.

I did not find a primary source for table-driven software CRC-32C speed.
See "Not verified".

Rust `std` has the CRC-32C instructions. **R**,
https://doc.rust-lang.org/core/arch/x86_64/fn._mm_crc32_u64.html:

> "pub fn _mm_crc32_u64(crc: u64, v: u64) -> u64Available on x86-64 and
> target feature sse4.2 only."
> "Starting with the initial value in crc, return the accumulated
> CRC32-C value for unsigned 64-bit integer v."

**R**, https://doc.rust-lang.org/core/arch/aarch64/fn.__crc32cd.html:

> "pub fn __crc32cd(crc: u32, data: u64) -> u32Available on target
> feature crc and (AArch64 or ARM64EC) only."
> "CRC32-C single round checksum for quad words (64 bits)."

A call from code that does not enable the target feature must have a
runtime check and an `unsafe` call. **I**. That call is a candidate for
a named `unsafe` place. **I**.

The intrinsics do not include the PCLMULQDQ fold step. A simple loop
gives the serial rate, not the 0.145 cycles/byte rate. **I** from the
Intel paper.

## Pitfalls for us

1. **Zero data passes.** A CRC with init 0 and xorout 0 gives 0 for any
   run of zeros. A zeroed or sparse region with a zero CRC field then
   passes. Source: section 2.1 (catalogue, `python3` output),
   PostgreSQL `checksum_impl.h` lines 210-213. Defence: use the standard
   CRC-32C parameters. Test against `check=0xe3069283` for "123456789".
   Add a test that a file of zeros and a file with a zeroed section both
   fail.

2. **Header not covered.** A CRC over the payload only does not protect
   the tag, the flags or the length. Source: LevelDB `log_format.md`
   lines 10-13, Parquet `parquet.thrift` lines 854-871. Defence: make
   each section CRC cover tag, flags, length and payload. Write the
   range in the format spec.

3. **Huge allocation from a bad length.** A damaged u64 length can ask
   for many GiB before the CRC check runs. Source: inference (2.2).
   Defence: before you allocate, check length <= bytes left in the file.
   Also check it against a fixed maximum for the tag.

4. **GiB payload under one CRC-32C.** CRC-32C keeps HD=4 only to
   2147483615 bits (about 256 MiB). Above that, some 2-bit errors pass.
   Source: Koopman CRC zoo and notes (1.2). Defence: split each payload
   into frames with one CRC-32C each. A frame of some MiB keeps HD=4.

   Alternative: one 64-bit check (XXH3-64) per section. That has no HD
   guarantee but a ~2^-64 random miss rate.

5. **Embedded CRCs in the END CRC.** The CRC of data followed by its CRC
   is a constant (`0x48674bc7`). Source: LevelDB `util/crc32c.h`
   lines 24-33, catalogue residue, `python3` output (2.4). Defence:
   drop the whole-file CRC over the payloads. Make END hold a CRC of the
   header and of the list of (tag, length, section CRC). Or mask each
   stored CRC as LevelDB does.

6. **Stale but valid file.** A lost write, or a rename that is not
   durable, leaves an older file that is fully self-consistent. Source:
   Bonwick blog, FAST 2008 section on identity discrepancies, OpenZFS
   docs (2.5). Defence: write an identity into the header. Examples are
   a random file ID, a generation counter, the PostgreSQL system
   identifier, and the WAL position that the cache represents. At start,
   compare them with PostgreSQL. Reject on any doubt.

7. **Misplaced section.** A section copied from another file, or at the
   wrong offset, has a valid CRC. Source: RocksDB `table.h` format 6
   text, PostgreSQL block number mix, ext4 UUID seeds (2.2, 2.5).
   Defence: seed each section CRC with the file ID and the section
   index. Check that sections come in the expected order and count.

8. **Unknown section skipped without a check.** A reader that skips an
   unknown non-critical section may skip its CRC too. Source: inference.
   Defence: verify the CRC of every section, also of skipped ones.
   Reject the file on an unknown section with the critical bit.

9. **Memory changes between CRC and write.** A cell that changes after
   the CRC and before the write gives a mismatch. Bad memory before the
   CRC gives a valid file with wrong data. Source: Btrfs Checksumming
   docs, FAST 2008 "in-memory corruptions" (2.7). Defence: compute the
   CRC from the same immutable snapshot buffer that the writer sends.
   Accept that the CRC cannot catch corruption from before the CRC.
   PostgreSQL stays the source of truth for that case.

10. **The CRC as a security control.** CRC and xxHash do not resist an
    attacker. A digest in the same file also does not. Source: xxHash
    README, Bonwick on the uberblock (2.6).

    Defence: state the threat
    model. Make the cache directory writable only by the server. If the
    file can cross a trust boundary, use a keyed MAC. `std` has no MAC,
    so a MAC requires an ADR and a dependency.

11. **Slow software CRC on GiB data.** A byte-wise CRC is much slower
    than the instruction. Source: Intel white paper, Btrfs table (4.5).
    Defence: use `core::arch` CRC-32C intrinsics behind a runtime
    feature check, in a named `unsafe` place. Keep a software fallback.
    Test that both paths give the same result. Measure on the target
    machines.

12. **Clustered damage.** Corruption has strong spatial and temporal
    locality. Source: FAST 2008 Observation 10, SIGMETRICS 2007 (3).
    Defence: on any CRC failure, delete the whole file and reload from
    PostgreSQL. Do not try to keep the good sections.

13. **Rates from old disk studies.** The 0.86%, 0.065% and 3.45% figures
    are for 2004-2007 array disks. Source: FAST 2008, SIGMETRICS 2007
    (3). Defence: do not use these rates to skip checks. Count CRC
    failures in a metric, so that real rates become visible.

## Not verified

- Castagnoli, Braeuer, Herrmann, IEEE Trans. Commun. 1993. I did not
  read it. All facts about it come from Koopman DSN 2002.
- The speed of table-driven or slicing-by-8 software CRC-32C. I found no
  primary source. The Intel "baseline" is the serial CRC32 instruction.
- That a CRC is linear, so that an attacker can forge it. This is
  standard theory, but I did not fetch a source for it.
- That Apple silicon (macOS developer machines) has the AArch64 `crc`
  feature. I did not check this.
- The CRC-64 zoo page says "UNDER CONSTRUCTION". Its CRC-64-ECMA lengths
  may change.
- BLAKE3 README is from the `master` branch, not a pinned commit.
- The PostgreSQL docs page is "current" (version 19). I did not check
  in which version data checksums became the default.
- Silent corruption rates on Azure Disk, emptyDir, Docker volumes or
  Fargate storage. I found no source.
- I do not know if the residue effect (pitfall 5) has a measurable cost
  to the detection power of an outer CRC. The LevelDB comment says only
  "problematic".
