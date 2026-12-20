//! Files of a layout that this build does not read: another version, an
//! unknown critical section, an unknown flag bit. Each is unsupported,
//! not damage. An unknown optional section is no problem.

use straum_disk::{HEADER, Problem, ReadError, Unsupported};

use crate::reference::RawFile;
use crate::{ID, Section, corrupt, cut, header, read, write};
use straum_disk::Criticality;

fn unsupported(raw: &RawFile, known: &[u32]) -> Unsupported {
    match read(&raw.encode(), known) {
        Err(ReadError::Unsupported(unsupported)) => unsupported,
        other => panic!("expected unsupported, got {other:?}"),
    }
}

/// Version 1, which had a redo point in HEADER, version 3 and version 0
/// are unsupported. The reader checks the version before any CRC, so
/// the bytes after it do not matter.
#[test]
fn another_version_is_unsupported() {
    for version in [0, 1, 3, u32::MAX] {
        let mut raw = RawFile::new(ID, &header());
        raw.version = version;
        assert_eq!(
            unsupported(&raw, &[]),
            Unsupported::Version { found: version }
        );
        let mut bytes = raw.encode();
        bytes.truncate(12);
        bytes.extend_from_slice(&[0xff; 40]);
        match read(&bytes, &[]) {
            Err(ReadError::Unsupported(Unsupported::Version { found })) => {
                assert_eq!(found, version);
            }
            other => panic!("{other:?}"),
        }
    }
}

/// A critical section with an unknown tag is unsupported. The same
/// section with its tag known reads. An unknown optional section is
/// skipped. Tag `u32::MAX` and a section with no payload are no
/// different. An outcome is the payload that the reader gives, or the
/// tag of the unsupported section.
#[test]
fn an_unknown_critical_section_is_unsupported() {
    use Criticality::{Critical, Optional};
    type Row = (
        u32,
        Criticality,
        &'static [u8],
        bool,
        Result<&'static [u8], u32>,
    );
    let rows: [Row; 7] = [
        (9, Critical, b"cells", true, Ok(b"cells")),
        (9, Critical, b"cells", false, Err(9)),
        (u32::MAX, Critical, b"payload", true, Ok(b"payload")),
        (u32::MAX, Critical, b"payload", false, Err(u32::MAX)),
        (u32::MAX, Optional, b"payload", false, Ok(b"")),
        (9, Critical, b"", false, Err(9)),
        (9, Optional, b"", false, Ok(b"")),
    ];
    for (tag, criticality, payload, known, expected) in rows {
        let frames = cut(payload, 3);
        let bytes = write(
            ID,
            &header(),
            &[Section {
                tag,
                criticality,
                frames,
            }],
        );
        let tags = [tag];
        let found = match read(&bytes, if known { &tags } else { &[] }) {
            Ok(file) => Ok(file
                .sections
                .iter()
                .flat_map(|section| section.frames.concat())
                .collect()),
            Err(ReadError::Unsupported(Unsupported::CriticalSection { index: 1, tag })) => Err(tag),
            Err(error) => panic!("tag {tag}, {criticality:?}, known {known}: {error}"),
        };
        let message = format!("tag {tag}, {criticality:?}, known {known}");
        assert_eq!(found, expected.map(<[u8]>::to_vec), "{message}");
    }
}

/// An optional section with an unknown tag is skipped, and the file reads.
#[test]
fn an_unknown_optional_section_is_skipped() {
    let raw = RawFile::new(ID, &header())
        .section(9, 0, &[b"cells", b"more"])
        .section(4, 0, &[b"x"]);
    let file = read(&raw.encode(), &[4]).expect("reads");
    assert_eq!(file.sections.len(), 1);
    assert_eq!(file.sections[0].tag, 4);
}

/// The reader checks the frames of a section that it skips.
#[test]
fn a_skipped_section_is_still_checked() {
    let mut raw = RawFile::new(ID, &header()).section(9, 0, &[b"cells"]);
    raw.sections[1].frames[0].crc = Some(1);
    assert_eq!(corrupt(&raw.encode(), &[]).problem, Problem::FrameCrc);
}

/// Flag bit 1, the bit for compressed frames, and the reserved bit 31 are
/// unknown to version 2: unsupported on an unknown tag, a known tag and
/// HEADER.
#[test]
fn an_unknown_flag_bit_is_unsupported() {
    for flags in [0b10, 0b11, 1 << 31] {
        let raw = RawFile::new(ID, &header()).section(9, flags, &[b"cells"]);
        let expected = Unsupported::FlagBits {
            index: 1,
            tag: 9,
            flags,
        };
        assert_eq!(unsupported(&raw, &[]), expected);
        assert_eq!(unsupported(&raw, &[9]), expected);
        let mut raw = RawFile::new(ID, &header());
        raw.sections[0].flags = flags | 1;
        let expected = Unsupported::FlagBits {
            index: 0,
            tag: HEADER,
            flags: flags | 1,
        };
        assert_eq!(unsupported(&raw, &[]), expected);
    }
}

/// Each reason has its own words.
#[test]
fn each_reason_has_its_own_words() {
    let reasons = [
        (
            Unsupported::Version { found: 1 },
            "the file has version 1, and this build reads 2",
        ),
        (
            Unsupported::CriticalSection { index: 1, tag: 9 },
            "section 1 is critical, and its tag 9 is unknown",
        ),
        (
            Unsupported::FlagBits {
                index: 1,
                tag: 9,
                flags: 2,
            },
            "section 1 with tag 9 has unknown flags 0x2",
        ),
    ];
    for (reason, words) in reasons {
        assert_eq!(reason.to_string(), words);
    }
}
