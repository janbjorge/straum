//! Attacks on the reader and the writer, after the first tests: the
//! report of `inspect` against the reader on the same damaged bytes,
//! the corner cases of the layout, and the failures of an output or a
//! formatter.

use std::fmt::{self, Write as _};
use std::io::{self, Write};

use straum_disk::{
    Corrupt, Criticality, FRAME_MAX, FileReader, FileWriter, MAGIC, Problem, ReadError,
    Unsupported, VERSION, inspect,
};

use crate::random::damage;
use crate::{ID, Rng, Section, cut, header, random_header, random_sections, read, sample, write};

/// The report of `inspect` gives the same first problem as the reader.
/// For a whole file, it gives no problem and a matching END.
fn agrees(bytes: &[u8], known: &[u32], name: &str) {
    let report = inspect(bytes, bytes.len() as u64, known);
    let read = read(bytes, known);
    assert_eq!(
        format!("{:?}", report.problem),
        format!("{:?}", read.as_ref().err()),
        "{name}"
    );
    if let Ok(file) = read {
        let end = report.end.expect("END");
        assert!(end.matches, "{name}");
        let reported = report
            .sections
            .iter()
            .filter(|section| section.known)
            .count();
        // HEADER is in the report, and not in the sections of the reader.
        assert_eq!(reported, file.sections.len() + 1, "{name}");
    }
}

/// Each bit flip and each cut of the sample, and random damage of random
/// files: the report and the reader name the same first problem.
#[test]
fn inspect_agrees_with_the_reader() {
    let bytes = sample();
    agrees(&bytes, crate::SAMPLE_KNOWN, "whole");
    for bit in 0..bytes.len() * 8 {
        let mut flipped = bytes.clone();
        flipped[bit / 8] ^= 1 << (bit % 8);
        agrees(&flipped, crate::SAMPLE_KNOWN, &format!("bit {bit}"));
    }
    for cut in 0..bytes.len() {
        agrees(&bytes[..cut], crate::SAMPLE_KNOWN, &format!("cut {cut}"));
    }
    for seed in 0..500 {
        let mut random = Rng(seed);
        let header = random_header(&mut random);
        let sections = random_sections(&mut random);
        let tags: Vec<u32> = sections.iter().map(|section| section.tag).collect();
        let mut bytes = write(ID, &header, &sections);
        agrees(&bytes, &tags, &format!("seed {seed}"));
        agrees(&bytes, &[], &format!("seed {seed}, no tag known"));
        let kind = damage(&mut random, &mut bytes);
        agrees(&bytes, &tags, &format!("seed {seed}, {kind}"));
    }
}

/// A file of only the magic and the version is cut, and damage. With
/// another version, the same bytes are unsupported.
#[test]
fn a_file_of_only_magic_and_version() {
    let mut bytes = MAGIC.to_vec();
    bytes.extend_from_slice(&VERSION.to_le_bytes());
    let found = crate::corrupt(&bytes, &[]);
    let expected = Corrupt {
        problem: Problem::PastEnd,
        offset: 12,
        section: None,
        frame: None,
    };
    assert_eq!(found, expected);
    let report = inspect(bytes.as_slice(), 12, &[]);
    assert_eq!(report.version, Some(VERSION));
    assert_eq!(report.file_id, None);
    bytes[8] = 1;
    assert!(matches!(
        read(&bytes, &[]),
        Err(ReadError::Unsupported(Unsupported::Version { found: 1 }))
    ));
}

/// Tag `u32::MAX` is a tag as any other: known, it reads back; unknown
/// and critical, the file is unsupported; unknown and optional, the
/// reader skips it.
#[test]
fn the_largest_tag_is_a_tag() {
    for (criticality, known, readable) in [
        (Criticality::Critical, true, true),
        (Criticality::Critical, false, false),
        (Criticality::Optional, false, true),
    ] {
        let sections = [Section {
            tag: u32::MAX,
            criticality,
            frames: cut(b"payload", 3),
        }];
        let bytes = write(ID, &header(), &sections);
        let tags: &[u32] = if known { &[u32::MAX] } else { &[] };
        match read(&bytes, tags) {
            Ok(file) => {
                assert!(readable);
                let frames: Vec<Vec<u8>> = file
                    .sections
                    .iter()
                    .flat_map(|section| section.frames.clone())
                    .collect();
                assert_eq!(
                    frames.concat(),
                    if known {
                        b"payload".to_vec()
                    } else {
                        Vec::new()
                    }
                );
            }
            Err(ReadError::Unsupported(Unsupported::CriticalSection { index: 1, tag })) => {
                assert!(!readable);
                assert_eq!(tag, u32::MAX);
            }
            Err(error) => panic!("{error}"),
        }
    }
}

/// An unknown critical section with no payload still makes the file
/// unsupported; an optional one is skipped.
#[test]
fn an_empty_unknown_section_counts() {
    for (criticality, readable) in [
        (Criticality::Critical, false),
        (Criticality::Optional, true),
    ] {
        let sections = [Section {
            tag: 9,
            criticality,
            frames: Vec::new(),
        }];
        let bytes = write(ID, &header(), &sections);
        assert_eq!(read(&bytes, &[]).is_ok(), readable, "{criticality:?}");
    }
}

/// Frames of exactly `FRAME_MAX` bytes, then a frame of one byte, read
/// back in the cuts of the writer.
#[test]
fn frames_of_frame_max_read_back() {
    let largest = FRAME_MAX as usize;
    let mut random = Rng(7);
    let payload = random.bytes(2 * largest + 1);
    let sections = [Section {
        tag: 2,
        criticality: Criticality::Critical,
        frames: cut(&payload, largest),
    }];
    let bytes = write(ID, &header(), &sections);
    let file = read(&bytes, &[2]).expect("reads");
    let lengths: Vec<usize> = file.sections[0].frames.iter().map(Vec::len).collect();
    assert_eq!(lengths, vec![largest, largest, 1]);
    assert_eq!(file.sections[0].frames.concat(), payload);
}

/// A formatter that takes `budget` writes, then fails.
struct Failing {
    budget: usize,
}

impl fmt::Write for Failing {
    fn write_str(&mut self, _: &str) -> fmt::Result {
        if self.budget == 0 {
            return Err(fmt::Error);
        }
        self.budget -= 1;
        Ok(())
    }
}

/// The words of a damage stop at a formatter that fails, at each part,
/// and come whole with enough room.
#[test]
fn the_words_of_damage_pass_on_a_formatter_failure() {
    let error = ReadError::Corrupt(Corrupt {
        problem: Problem::FrameCrc,
        offset: 9,
        section: Some(1),
        frame: Some(2),
    });
    let mut counted = Failing { budget: usize::MAX };
    write!(counted, "{error}").expect("fits");
    let writes = usize::MAX - counted.budget;
    assert!(writes > 3, "{writes}");
    for budget in 0..writes {
        assert!(write!(Failing { budget }, "{error}").is_err(), "{budget}");
    }
    assert!(write!(Failing { budget: writes }, "{error}").is_ok());
}

/// An output whose flush fails, after each write works.
struct NoFlush(Vec<u8>);

impl Write for NoFlush {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0.write(bytes)
    }

    fn flush(&mut self) -> io::Result<()> {
        Err(io::Error::other("planted flush failure"))
    }
}

/// A flush that fails at END is an I/O error of the writer. An output
/// whose flush works gives the file.
#[test]
fn a_flush_failure_at_end_is_an_io_error() {
    let writer = FileWriter::new(NoFlush(Vec::new()), ID, &header()).expect("writes");
    assert!(matches!(
        writer.finish(),
        Err(straum_disk::WriteError::Io(_))
    ));
    let writer = FileWriter::new(Vec::new(), ID, &header()).expect("writes");
    assert!(read(&writer.finish().expect("finishes"), &[]).is_ok());
}

/// Reads `bytes` as a caller that goes on after each error. It gives
/// true if the reader names damage and then says that END matched.
fn end_after_damage(bytes: &[u8], known: &[u32]) -> bool {
    let Ok(mut reader) = FileReader::open(bytes, bytes.len() as u64, known) else {
        return false;
    };
    let mut damaged = false;
    for _ in 0..10_000 {
        match reader.next_section() {
            Ok(None) => return damaged,
            Ok(Some(_)) => loop {
                match reader.next_frame() {
                    Ok(Some(_)) => {}
                    Ok(None) => break,
                    Err(error) => {
                        damaged |= matches!(error, ReadError::Corrupt(_));
                        break;
                    }
                }
            },
            Err(error) => damaged |= matches!(error, ReadError::Corrupt(_)),
        }
    }
    false
}

/// A caller that goes on after damage never gets a matched END, for each
/// bit flip of the sample and random damage of random files. A whole
/// file gets a matched END.
#[test]
fn no_end_matches_after_damage() {
    let bytes = sample();
    assert!(!end_after_damage(&bytes, crate::SAMPLE_KNOWN));
    for bit in 0..bytes.len() * 8 {
        let mut flipped = bytes.clone();
        flipped[bit / 8] ^= 1 << (bit % 8);
        assert!(
            !end_after_damage(&flipped, crate::SAMPLE_KNOWN),
            "bit {bit}"
        );
    }
    for seed in 0..500 {
        let mut random = Rng(seed);
        let header = random_header(&mut random);
        let sections = random_sections(&mut random);
        let tags: Vec<u32> = sections.iter().map(|section| section.tag).collect();
        let mut bytes = write(ID, &header, &sections);
        let kind = damage(&mut random, &mut bytes);
        assert!(!end_after_damage(&bytes, &tags), "seed {seed}, {kind}");
    }
}

/// Calls the reader again after its first error. Each call gives the
/// same error again, and never a frame, a section or a matched END.
fn repeats(reader: &mut FileReader<&[u8]>, first: &ReadError) {
    for _ in 0..3 {
        let section = reader.next_section().expect_err("stopped");
        assert!(same(&section, first), "{section:?}, first {first:?}");
        let frame = reader.next_frame().map(|_| ()).expect_err("stopped");
        assert!(same(&frame, first), "{frame:?}, first {first:?}");
    }
}

/// Whether two errors are of one kind and problem. An I/O error compares
/// its kind and its words.
fn same(error: &ReadError, other: &ReadError) -> bool {
    match (error, other) {
        (ReadError::Io(error), ReadError::Io(other)) => {
            error.kind() == other.kind() && error.to_string() == other.to_string()
        }
        _ => format!("{error:?}") == format!("{other:?}"),
    }
}

/// After an unsupported section, damage or an I/O error, the reader
/// stops: each later call gives the first error again.
#[test]
fn the_reader_stops_at_its_first_error() {
    let bytes = sample();
    // Unsupported: no tag is known, so critical section 2 stops the read.
    let mut reader = FileReader::open(bytes.as_slice(), bytes.len() as u64, &[]).expect("opens");
    let first = reader.next_section().expect_err("unsupported");
    assert!(matches!(first, ReadError::Unsupported(_)), "{first:?}");
    repeats(&mut reader, &first);
    // Corrupt: a bit flip in the first frame of section 1.
    let mut flipped = bytes.clone();
    let frame = 12 + 16 + 20 + 4 + 92 + 4 + 20 + 4;
    flipped[frame] ^= 1;
    let mut reader =
        FileReader::open(flipped.as_slice(), bytes.len() as u64, &[77, 5]).expect("opens");
    reader.next_section().expect("section 1");
    let first = reader.next_frame().map(|_| ()).expect_err("damage");
    assert!(matches!(first, ReadError::Corrupt(_)), "{first:?}");
    repeats(&mut reader, &first);
    // Io: the input ends before the length that the caller gave.
    let short = &bytes[..bytes.len() - 30];
    let mut reader = FileReader::open(short, bytes.len() as u64, &[77, 5]).expect("opens");
    let first = loop {
        match reader.next_section() {
            Ok(Some(_)) => while reader.next_frame().expect("a frame").is_some() {},
            Ok(None) => panic!("a short input read whole"),
            Err(error) => break error,
        }
    };
    assert!(matches!(first, ReadError::Io(_)), "{first:?}");
    repeats(&mut reader, &first);
}

/// A whole file reads to END, and each call after END gives `None`.
#[test]
fn a_whole_file_reads_to_end_and_stays_there() {
    let bytes = sample();
    let mut reader =
        FileReader::open(bytes.as_slice(), bytes.len() as u64, &[77, 5]).expect("opens");
    let mut tags = Vec::new();
    while let Some(info) = reader.next_section().expect("reads") {
        tags.push(info.tag);
        while reader.next_frame().expect("reads").is_some() {}
    }
    assert_eq!(tags, vec![77, 5]);
    for _ in 0..3 {
        assert!(reader.next_section().expect("stays at END").is_none());
        assert!(reader.next_frame().expect("stays at END").is_none());
    }
}
