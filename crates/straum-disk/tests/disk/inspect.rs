//! The report for `straum inspect FILE`: each part of a file up to the
//! first problem, and the problem with its byte.

use straum_disk::{
    CRITICAL, Criticality, FrameReport, HEADER, Problem, ReadError, Unsupported, inspect,
};

use crate::reference::RawFile;
use crate::{ID, SAMPLE_KNOWN, Section, corrupt, cut, header, sample, write};

/// A whole file gives each part and no problem: the version, the file id,
/// the header, each section with its frames and CRC, and END.
#[test]
fn reports_each_part_of_a_whole_file() {
    let bytes = sample();
    let report = inspect(bytes.as_slice(), bytes.len() as u64, SAMPLE_KNOWN);
    assert!(report.problem.is_none(), "{:?}", report.problem);
    assert_eq!(report.length, bytes.len() as u64);
    assert_eq!((report.version, report.file_id), (Some(1), Some(ID)));
    assert_eq!(report.header, Some(header()));
    let tags: Vec<(u32, bool, bool)> = report
        .sections
        .iter()
        .map(|section| (section.tag, section.critical, section.known))
        .collect();
    assert_eq!(
        tags,
        vec![(HEADER, true, true), (77, false, false), (5, true, true)]
    );
    let skipped = &report.sections[1];
    assert_eq!(
        (skipped.index, skipped.offset, skipped.flags, skipped.length),
        (1, 156, 0, 40)
    );
    assert_eq!(skipped.frames, 6);
    assert_eq!(
        skipped.last_frame,
        Some(FrameReport {
            index: 5,
            offset: 176 + 5 * 15,
            length: 5,
            crc_matches: true
        })
    );
    assert_eq!(
        (report.sections[2].frames, report.sections[2].last_frame),
        (0, None)
    );
    assert!(report.sections.iter().all(|section| section.crc.is_some()));
    let end = report.end.expect("END");
    assert_eq!((end.count, end.matches), (3, true));
    assert_eq!(end.offset, bytes.len() as u64 - 72);
}

/// A damaged frame shows as a frame whose CRC does not match, and as the
/// problem, at the byte of that frame. The parts after it are missing.
#[test]
fn reports_the_first_problem_and_where() {
    let mut bytes = sample();
    // A payload byte of frame 1 of section 1, which starts at byte 191.
    bytes[196] ^= 0x01;
    let expected = corrupt(&bytes, SAMPLE_KNOWN);
    let report = inspect(bytes.as_slice(), bytes.len() as u64, SAMPLE_KNOWN);
    let Some(ReadError::Corrupt(found)) = report.problem else {
        panic!("{:?}", report.problem);
    };
    assert_eq!(found, expected);
    assert_eq!(
        (found.problem, found.offset, found.section, found.frame),
        (Problem::FrameCrc, 191, Some(1), Some(1))
    );
    let section = report.sections.last().expect("a section");
    assert_eq!(section.frames, 2);
    assert_eq!(
        section
            .last_frame
            .map(|frame| (frame.index, frame.offset, frame.crc_matches)),
        Some((1, 191, false))
    );
    assert_eq!(section.crc, None);
    assert_eq!(report.sections.len(), 2);
    assert!(report.end.is_none());
}

/// A section of many frames gives the count and the last frame, and no
/// list of each frame. A list took 24 bytes for each frame of the file.
#[test]
fn reports_a_count_of_many_frames() {
    let count = 100_000;
    let section = Section {
        tag: 5,
        criticality: Criticality::Critical,
        frames: cut(&vec![0x5a; count], 1),
    };
    let bytes = write(ID, &header(), &[section]);
    let report = inspect(bytes.as_slice(), bytes.len() as u64, &[5]);
    assert!(report.problem.is_none(), "{:?}", report.problem);
    let section = &report.sections[1];
    assert_eq!(section.frames, count as u64);
    // Each frame of 1 byte takes 9 bytes: length, payload and CRC.
    let last = count as u64 - 1;
    assert_eq!(
        section.last_frame,
        Some(FrameReport {
            index: last,
            offset: 176 + last * 9,
            length: 1,
            crc_matches: true
        })
    );
}

/// A file of another version gives the version, and nothing after it.
#[test]
fn reports_another_version() {
    let mut raw = RawFile::new(ID, &header());
    raw.version = 2;
    let bytes = raw.encode();
    let report = inspect(bytes.as_slice(), bytes.len() as u64, &[]);
    assert_eq!(report.version, Some(2));
    assert_eq!(report.file_id, None);
    assert!(matches!(
        report.problem,
        Some(ReadError::Unsupported(Unsupported::Version { found: 2 }))
    ));
}

/// An empty file gives no version, and damage at byte 0.
#[test]
fn reports_an_empty_file() {
    let report = inspect([].as_slice(), 0, &[]);
    assert_eq!(report.version, None);
    assert!(matches!(report.problem, Some(ReadError::Corrupt(found)) if found.offset == 0));
}

/// END that does not match shows with `matches` false.
#[test]
fn reports_an_end_that_does_not_match() {
    let mut raw = RawFile::new(ID, &header());
    raw.end_crc = Some(7);
    let bytes = raw.encode();
    let report = inspect(bytes.as_slice(), bytes.len() as u64, &[]);
    let end = report.end.expect("END");
    assert_eq!((end.count, end.matches), (1, false));
    assert_eq!(report.sections[0].flags, CRITICAL);
}
