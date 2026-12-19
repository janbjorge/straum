//! The frozen bytes of version 2. A change of the layout without a new
//! version fails here. The files were written by the writer and checked
//! against the reference encoder. The files of version 1, which had a
//! redo point in HEADER, are unsupported now.

use straum_disk::{FileReader, HEADER_LENGTH, ReadError, Unsupported};

use crate::reference::RawFile;
use crate::{ID, SAMPLE_KNOWN, header, read, sample, sample_sections, write};

const HEADER_ONLY: &[u8] = include_bytes!("../golden/header-only-v2.straum");
const SAMPLE: &[u8] = include_bytes!("../golden/sample-v2.straum");
const HEADER_ONLY_V1: &[u8] = include_bytes!("../golden/header-only.straum");
const SAMPLE_V1: &[u8] = include_bytes!("../golden/sample.straum");

/// The writer gives the golden bytes of a file with only HEADER, and the
/// reader reads them.
#[test]
fn a_file_with_only_header_matches_its_golden_file() {
    assert_eq!(write(ID, &header(), &[]), HEADER_ONLY);
    assert_eq!(RawFile::new(ID, &header()).encode(), HEADER_ONLY);
    assert_eq!(
        HEADER_ONLY.len() as u64,
        28 + 24 + HEADER_LENGTH + 4 + 4 + 4 + 20 + 4
    );
    let reader = FileReader::open(HEADER_ONLY, HEADER_ONLY.len() as u64, &[]).expect("reads");
    assert_eq!(reader.header(), &header());
}

/// The writer gives the golden bytes of the sample, and the reader reads
/// them. The start of the file is the magic, version 2 and the file id.
#[test]
fn the_sample_matches_its_golden_file() {
    assert_eq!(sample(), SAMPLE);
    let mut raw = RawFile::new(ID, &header());
    for section in sample_sections() {
        let frames: Vec<&[u8]> = section.frames.iter().map(Vec::as_slice).collect();
        let flags = u32::from(section.criticality == straum_disk::Criticality::Critical);
        raw = raw.section(section.tag, flags, &frames);
    }
    assert_eq!(raw.encode(), SAMPLE);
    assert_eq!(&SAMPLE[..12], b"STRAUM\0\0\x02\0\0\0");
    assert_eq!(&SAMPLE[12..28], &ID.0);
    assert_eq!(read(SAMPLE, SAMPLE_KNOWN).expect("reads").header, header());
}

/// The frozen files of version 1 are unsupported, not damage: the
/// reader stops at the version, before any CRC.
#[test]
fn the_golden_files_of_version_1_are_unsupported() {
    for bytes in [HEADER_ONLY_V1, SAMPLE_V1] {
        assert_eq!(&bytes[8..12], &1u32.to_le_bytes());
        match read(bytes, SAMPLE_KNOWN) {
            Err(ReadError::Unsupported(Unsupported::Version { found: 1 })) => {}
            other => panic!("expected version 1 to be unsupported, got {other:?}"),
        }
    }
}
