//! The rules that the writer holds: no reserved or repeated tag, each
//! frame of 1 to `FRAME_MAX` bytes inside its section, and each section
//! whole before the next one or END. A broken rule is an error, and the
//! writer writes nothing for it.

use std::io::{self, Cursor, Write};
use std::time::Instant;

use straum_disk::{Criticality, FRAME_MAX, FileReader, FileWriter, Problem, ReadError, WriteError};

use crate::{ID, Section, assert_linear, cut, header, read, write};

fn writer() -> FileWriter<Vec<u8>> {
    FileWriter::new(Vec::new(), ID, &header()).expect("writes")
}

/// Tag 0 (END) and tag 1 (HEADER) are reserved; tag 2 is not.
#[test]
fn refuses_a_reserved_tag() {
    let mut writer = writer();
    for tag in [0, 1] {
        let result = writer.begin_section(tag, Criticality::Critical, 0);
        assert!(matches!(result, Err(WriteError::ReservedTag(found)) if found == tag));
    }
    writer
        .begin_section(2, Criticality::Critical, 0)
        .expect("tag 2 is free");
}

/// The writer finds a repeated tag in a time that does not grow with the
/// section count. A refusal writes nothing, so the time of `count`
/// refusals of the last tag after `count` sections holds only the
/// search for the tag.
#[test]
fn writes_many_sections_in_little_time() {
    assert_linear(|count| {
        let mut writer = FileWriter::new(io::sink(), ID, &header()).expect("writes");
        for tag in 2..2 + count {
            writer
                .begin_section(tag, Criticality::Optional, 0)
                .expect("a new tag");
        }
        let last = 1 + count;
        let started = Instant::now();
        for _ in 0..count {
            let result = writer.begin_section(last, Criticality::Optional, 0);
            assert!(matches!(result, Err(WriteError::DuplicateTag(tag)) if tag == last));
        }
        let elapsed = started.elapsed();
        writer.finish().expect("END writes");
        elapsed
    });
}

/// A tag the file already has is refused, and a frame after the refusal
/// has no section.
#[test]
fn refuses_a_tag_two_times() {
    let mut writer = writer();
    writer
        .begin_section(2, Criticality::Optional, 0)
        .expect("first");
    let result = writer.begin_section(2, Criticality::Optional, 0);
    assert!(matches!(result, Err(WriteError::DuplicateTag(2))));
    assert!(matches!(
        writer.write_frame(b"x"),
        Err(WriteError::NoSection)
    ));
    writer
        .begin_section(3, Criticality::Optional, 0)
        .expect("another tag");
}

/// A frame of 0 bytes or of more than `FRAME_MAX` bytes is refused; a
/// frame of `FRAME_MAX` bytes is written.
#[test]
fn refuses_a_frame_outside_the_limits() {
    let mut writer = writer();
    let largest = vec![7; FRAME_MAX as usize + 1];
    writer
        .begin_section(2, Criticality::Critical, u64::from(FRAME_MAX))
        .expect("begins");
    assert!(matches!(
        writer.write_frame(b""),
        Err(WriteError::FrameLength(0))
    ));
    let result = writer.write_frame(&largest);
    assert!(matches!(result, Err(WriteError::FrameLength(length)) if length == largest.len()));
    writer.write_frame(&largest[1..]).expect("FRAME_MAX bytes");
    let bytes = writer.finish().expect("finishes");
    let file = read(&bytes, &[2]).expect("reads");
    assert_eq!(file.sections[0].frames[0].len(), FRAME_MAX as usize);
}

/// A frame longer than the bytes left in its section is refused.
#[test]
fn refuses_a_frame_past_its_section() {
    let mut writer = writer();
    writer
        .begin_section(2, Criticality::Critical, 3)
        .expect("begins");
    let result = writer.write_frame(b"abcd");
    assert!(matches!(
        result,
        Err(WriteError::FrameOverrun { frame: 4, left: 3 })
    ));
    writer.write_frame(b"abc").expect("fits");
}

/// A section that still needs frames is refused at the next section and
/// at END. Once whole, both go on.
#[test]
fn refuses_a_short_section() {
    let mut writer = writer();
    writer
        .begin_section(2, Criticality::Critical, 3)
        .expect("begins");
    writer.write_frame(b"ab").expect("fits");
    let result = writer.begin_section(3, Criticality::Critical, 0);
    assert!(matches!(
        result,
        Err(WriteError::SectionShort { tag: 2, left: 1 })
    ));
    writer.write_frame(b"c").expect("fits");
    writer
        .begin_section(3, Criticality::Critical, 1)
        .expect("begins");
    let mut writer = self::writer();
    writer
        .begin_section(2, Criticality::Critical, 1)
        .expect("begins");
    assert!(matches!(
        writer.finish(),
        Err(WriteError::SectionShort { tag: 2, left: 1 })
    ));
}

/// `write_section` cuts the payload in frames of the size given, as a
/// caller that cuts them by hand. A frame size of 0 is refused.
#[test]
fn writes_a_section_in_frames_of_one_size() {
    let payload: Vec<u8> = (0u8..=200).collect();
    let mut writer = writer();
    writer
        .write_section(2, Criticality::Optional, &payload, 64)
        .expect("writes");
    let by_hand = [Section {
        tag: 2,
        criticality: Criticality::Optional,
        frames: cut(&payload, 64),
    }];
    assert_eq!(
        writer.finish().expect("finishes"),
        write(ID, &header(), &by_hand)
    );
    let mut writer = self::writer();
    let result = writer.write_section(2, Criticality::Optional, &payload, 0);
    assert!(matches!(result, Err(WriteError::FrameLength(0))));
}

/// A writer that fails gives an I/O error, at the start, in a frame and
/// at END.
#[test]
fn gives_the_error_of_its_output() {
    let failing = Failing {
        written: Vec::new(),
        budget: 3,
    };
    assert!(matches!(
        FileWriter::new(failing, ID, &header()),
        Err(WriteError::Io(_))
    ));
    let frames = cut(&[9; 100], 10);
    let full = write(
        ID,
        &header(),
        &[Section {
            tag: 2,
            criticality: Criticality::Optional,
            frames,
        }],
    )
    .len();
    for budget in [200, full - 1] {
        let failing = Failing {
            written: Vec::new(),
            budget,
        };
        let result = FileWriter::new(failing, ID, &header()).and_then(|mut writer| {
            writer.write_section(2, Criticality::Optional, &[9; 100], 10)?;
            writer.finish()
        });
        assert!(matches!(result, Err(WriteError::Io(_))), "budget {budget}");
    }
}

/// Each error has its own words.
#[test]
fn each_error_has_its_own_words() {
    let errors = [
        (
            WriteError::Io(io::Error::other("disk full")),
            "cannot write the file: disk full",
        ),
        (WriteError::ReservedTag(0), "tag 0 is reserved"),
        (WriteError::DuplicateTag(2), "the file already has tag 2"),
        (
            WriteError::FrameLength(0),
            "a frame of 0 bytes is not in 1 to 4194304",
        ),
        (
            WriteError::FrameOverrun { frame: 4, left: 3 },
            "a frame of 4 bytes is longer than the 3 bytes left",
        ),
        (
            WriteError::SectionShort { tag: 2, left: 1 },
            "section 2 needs 1 more bytes of frames",
        ),
        (
            WriteError::SeekableSectionOpen { tag: 2 },
            "seekable section 2 is still open",
        ),
        (
            WriteError::SectionNotSeekable { tag: 2 },
            "section 2 is not seekable",
        ),
        (WriteError::NoSection, "a frame has no section"),
        (
            WriteError::TooManySections,
            "the file has too many sections",
        ),
    ];
    for (error, words) in errors {
        assert_eq!(error.to_string(), words);
    }
}

/// Multi-section, multi-frame files written with `begin_section_seekable`
/// and `end_section_seekable` match `begin_section` byte for byte and read
/// back through `FileReader`.
#[test]
fn seekable_sections_match_fixed_sections_byte_for_byte() {
    let sections = [
        Section {
            tag: 2,
            criticality: Criticality::Critical,
            frames: vec![],
        },
        Section {
            tag: 3,
            criticality: Criticality::Optional,
            frames: vec![vec![0x11; 17], vec![0x22; 600], vec![0x33; 1_024]],
        },
        Section {
            tag: 7,
            criticality: Criticality::Critical,
            frames: vec![vec![0xab; 513], vec![0xcd; 1]],
        },
    ];
    let mut writer =
        FileWriter::new(Cursor::new(Vec::new()), ID, &header()).expect("writes header");
    for section in &sections {
        writer
            .begin_section_seekable(section.tag, section.criticality)
            .expect("begins seekable");
        for frame in &section.frames {
            writer.write_frame(frame).expect("writes frame");
        }
        writer.end_section_seekable().expect("ends seekable");
    }
    let seekable_bytes = writer.finish().expect("finishes").into_inner();
    let fixed_bytes = write(ID, &header(), &sections);
    assert_eq!(seekable_bytes, fixed_bytes);
    let parsed = read(&seekable_bytes, &[2, 3, 7]).expect("reads back");
    assert_eq!(parsed.sections.len(), 3);
    for (found, expected) in parsed.sections.iter().zip(&sections) {
        assert_eq!(found.tag, expected.tag);
        assert_eq!(found.frames, expected.frames);
    }
}

/// Misusing seekable sections returns errors without corrupting writer state.
#[test]
fn seekable_section_misuse_returns_errors() {
    let mut writer =
        FileWriter::new(Cursor::new(Vec::new()), ID, &header()).expect("writes header");
    assert!(matches!(
        writer.end_section_seekable(),
        Err(WriteError::SectionNotSeekable { tag: 1 })
    ));
    assert!(matches!(
        writer.begin_section_seekable(0, Criticality::Critical),
        Err(WriteError::ReservedTag(0))
    ));
    writer
        .begin_section(2, Criticality::Critical, 4)
        .expect("begins fixed");
    assert!(matches!(
        writer.end_section_seekable(),
        Err(WriteError::SectionNotSeekable { tag: 2 })
    ));
    writer.write_frame(b"abcd").expect("fills fixed");
    writer
        .begin_section_seekable(3, Criticality::Critical)
        .expect("begins seekable");
    writer.write_frame(b"payload").expect("writes frame");
    assert!(matches!(
        writer.begin_section(4, Criticality::Critical, 0),
        Err(WriteError::SeekableSectionOpen { tag: 3 })
    ));
    assert!(matches!(
        writer.begin_section_seekable(4, Criticality::Critical),
        Err(WriteError::SeekableSectionOpen { tag: 3 })
    ));
    writer.end_section_seekable().expect("closes seekable");
    assert!(matches!(
        writer.end_section_seekable(),
        Err(WriteError::NoSection)
    ));
    assert!(matches!(
        writer.begin_section_seekable(3, Criticality::Critical),
        Err(WriteError::DuplicateTag(3))
    ));
    let mut unfinished =
        FileWriter::new(Cursor::new(Vec::new()), ID, &header()).expect("writes header");
    unfinished
        .begin_section_seekable(5, Criticality::Critical)
        .expect("begins seekable");
    assert!(matches!(
        unfinished.finish(),
        Err(WriteError::SeekableSectionOpen { tag: 5 })
    ));
}

/// Corrupting a frame or patched section head in a seekably-written file
/// still fails CRC checks.
#[test]
fn seekable_section_corruption_fails_crc_checks() {
    let mut writer =
        FileWriter::new(Cursor::new(Vec::new()), ID, &header()).expect("writes header");
    writer
        .begin_section_seekable(3, Criticality::Critical)
        .expect("begins seekable");
    writer.write_frame(b"payload").expect("writes frame");
    writer.end_section_seekable().expect("closes seekable");
    let bytes = writer.finish().expect("finishes").into_inner();
    let payload_offset = bytes
        .windows(7)
        .position(|window| window == b"payload")
        .expect("payload bytes");
    let mut damaged_frame = bytes.clone();
    damaged_frame[payload_offset + 2] ^= 1;
    assert!(matches!(
        read(&damaged_frame, &[3]),
        Err(ReadError::Corrupt(corrupt)) if corrupt.problem == Problem::FrameCrc
    ));
    let mut damaged_head = bytes.clone();
    let head_offset = payload_offset - 24;
    damaged_head[head_offset + 8] ^= 1;
    assert!(matches!(
        read(&damaged_head, &[3]),
        Err(ReadError::Corrupt(corrupt)) if corrupt.problem == Problem::HeadCrc
    ));
}

/// `FileReader` reuses its frame buffer across large, small, and larger
/// frames without exposing stale trailing bytes.
#[test]
fn reader_reuses_frame_buffer_without_stale_trailing_bytes() {
    let frames = vec![
        vec![0xaa; 2_000],
        vec![0x55; 13],
        vec![0xbb; 5_000],
        vec![0x42; 1],
    ];
    let bytes = write(
        ID,
        &header(),
        &[Section {
            tag: 2,
            criticality: Criticality::Critical,
            frames: frames.clone(),
        }],
    );
    let mut reader = FileReader::open(bytes.as_slice(), bytes.len() as u64, &[2]).expect("opens");
    assert!(reader.next_section().expect("section").is_some());
    for expected in &frames {
        let frame = reader.next_frame().expect("frame").expect("present");
        assert_eq!(frame.len(), expected.len());
        assert_eq!(frame, expected.as_slice());
    }
    assert!(reader.next_frame().expect("done").is_none());
    assert!(reader.next_section().expect("END").is_none());
}

/// An output that takes `budget` bytes, then fails.
pub(crate) struct Failing<W> {
    pub(crate) written: W,
    pub(crate) budget: usize,
}

impl<W: Write> Write for Failing<W> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if self.budget == 0 {
            return Err(io::Error::other("planted failure"));
        }
        let take = bytes.len().min(self.budget);
        let written = self.written.write(&bytes[..take])?;
        self.budget -= written;
        Ok(written)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.written.flush()
    }
}
