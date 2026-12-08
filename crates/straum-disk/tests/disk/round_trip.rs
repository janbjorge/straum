//! A file that the writer writes reads back as written, and the writer
//! writes the same bytes as the reference encoder.

use straum_disk::{CRITICAL, FileReader, Header, ReadError, Unsupported};

use crate::reference::RawFile;
use crate::{ID, ReadSection, Rng, header, random_header, random_sections, read, sample, write};

/// A file with only HEADER gives back its file id and header, and no
/// section. A second call after END also gives no section.
#[test]
fn a_file_with_only_header_reads_back() {
    let bytes = write(ID, &header(), &[]);
    let mut reader = FileReader::open(bytes.as_slice(), bytes.len() as u64, &[]).expect("reads");
    assert_eq!(reader.file_id(), ID);
    assert_eq!(reader.header(), &header());
    assert!(reader.next_section().expect("END matches").is_none());
    assert!(reader.next_section().expect("still at END").is_none());
    assert!(reader.next_frame().expect("no section").is_none());
}

/// The redo point and the schema hash read back from their bytes. A redo
/// point after the LSN is not damage: the start check refuses it, not the
/// reader.
#[test]
fn the_redo_point_and_the_schema_hash_read_back() {
    let after = Header {
        redo: header().lsn + 1,
        ..header()
    };
    for header in [header(), after] {
        let bytes = write(ID, &header, &[]);
        assert_eq!(&bytes[60..68], &header.redo.to_le_bytes());
        assert_eq!(&bytes[112..144], &header.schema_hash);
        let reader = FileReader::open(bytes.as_slice(), bytes.len() as u64, &[]).expect("reads");
        assert_eq!(reader.header(), &header);
    }
}

/// The sample gives back its empty known section, and skips the optional
/// section with an unknown tag. Read with both tags known, it gives both.
#[test]
fn the_sample_skips_an_unknown_optional_section() {
    let bytes = sample();
    let file = read(&bytes, &[5]).expect("reads");
    assert_eq!(
        file.sections,
        vec![ReadSection {
            tag: 5,
            flags: CRITICAL,
            frames: Vec::new()
        }]
    );
    let file = read(&bytes, &[5, 77]).expect("reads");
    assert_eq!(file.sections.len(), 2);
    assert_eq!(file.sections[0].frames.len(), 6);
    assert_eq!(file.sections[0].frames.concat().len(), 40);
}

/// Random files read back exactly: each section, its flags and each frame
/// as the caller cut it. The writer gives the same bytes two times, and
/// the same bytes as the reference encoder.
#[test]
fn random_files_read_back_as_written() {
    for seed in 0..300 {
        let mut random = Rng(seed);
        let header = random_header(&mut random);
        let sections = random_sections(&mut random);
        let bytes = write(ID, &header, &sections);
        assert_eq!(
            bytes,
            write(ID, &header, &sections),
            "seed {seed}: not the same bytes"
        );
        let mut raw = RawFile::new(ID, &header);
        for section in &sections {
            let frames: Vec<&[u8]> = section.frames.iter().map(Vec::as_slice).collect();
            let flags = u32::from(section.criticality == straum_disk::Criticality::Critical);
            raw = raw.section(section.tag, flags, &frames);
        }
        assert_eq!(bytes, raw.encode(), "seed {seed}: the reference differs");
        let tags: Vec<u32> = sections.iter().map(|section| section.tag).collect();
        let file = read(&bytes, &tags).unwrap_or_else(|error| panic!("seed {seed}: {error}"));
        assert_eq!(file.header, header, "seed {seed}");
        assert_eq!(file.sections.len(), sections.len(), "seed {seed}");
        for (found, written) in file.sections.iter().zip(&sections) {
            assert_eq!(found.tag, written.tag, "seed {seed}");
            assert_eq!(
                found.frames, written.frames,
                "seed {seed}, tag {}",
                written.tag
            );
        }
    }
}

/// Random files read with no tag known: the optional sections go, and the
/// first critical section makes the file unsupported.
#[test]
fn random_files_with_unknown_tags_skip_or_stop() {
    for seed in 0..300 {
        let mut random = Rng(seed);
        let sections = random_sections(&mut random);
        let bytes = write(ID, &header(), &sections);
        let critical = sections
            .iter()
            .position(|section| section.criticality == straum_disk::Criticality::Critical);
        match (read(&bytes, &[]), critical) {
            (Ok(file), None) => assert!(file.sections.is_empty(), "seed {seed}"),
            (
                Err(ReadError::Unsupported(Unsupported::CriticalSection { index, tag })),
                Some(position),
            ) => {
                assert_eq!(index as usize, position + 1, "seed {seed}");
                assert_eq!(tag, sections[position].tag, "seed {seed}");
            }
            (other, _) => panic!("seed {seed}: {other:?}"),
        }
    }
}
