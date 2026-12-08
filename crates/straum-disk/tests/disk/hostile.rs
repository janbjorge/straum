//! Files that break one rule each, built with the reference encoder so
//! that each CRC is correct. The reader names each problem, at its byte,
//! and stops at a hostile length before it allocates.

use std::time::{Duration, Instant};

use straum_disk::{
    Corrupt, EndEntry, FRAME_MAX, FileReader, HEADER, HEADER_LENGTH, Problem, ReadError,
    Unsupported,
};

use crate::reference::{RawFile, RawFrame, bitwise_crc, header_bytes};
use crate::{ID, corrupt, header, read};

/// The byte where the section after HEADER starts.
const SECOND_SECTION: u64 = 28 + 20 + 4 + HEADER_LENGTH + 4;
/// The byte where the first frame of that section starts.
const SECOND_FRAME: u64 = SECOND_SECTION + 20;

fn raw() -> RawFile {
    RawFile::new(ID, &header())
}

/// The damage in `raw`, found in less than a second.
fn quick(raw: &RawFile, known: &[u32]) -> Corrupt {
    let started = Instant::now();
    let found = corrupt(&raw.encode(), known);
    assert!(
        started.elapsed() < Duration::from_secs(1),
        "{found:?} took {:?}",
        started.elapsed()
    );
    found
}

/// A section length of `u64::MAX` goes past the end, and a length that
/// overflows when the reader adds it to the offset does too.
#[test]
fn a_huge_section_length_is_damage() {
    for length in [u64::MAX, u64::MAX - 8, 1 << 40] {
        let mut raw = raw().section(5, 1, &[]);
        raw.sections[1].length = length;
        let found = quick(&raw, &[5]);
        assert_eq!(
            (found.problem, found.offset),
            (Problem::PastEnd, SECOND_FRAME),
            "{length}"
        );
    }
}

/// A frame length of 0 or of `FRAME_MAX` + 1 is damage, before the reader
/// reads the payload.
#[test]
fn a_frame_length_outside_the_limits_is_damage() {
    for length in [0, FRAME_MAX + 1, u32::MAX] {
        let mut raw = raw().section(5, 1, &[b"abcd"]);
        raw.sections[1].frames[0].length = length;
        let found = quick(&raw, &[5]);
        assert_eq!(found.problem, Problem::FrameLength(length));
        assert_eq!(
            (found.offset, found.section, found.frame),
            (SECOND_FRAME, Some(1), Some(0))
        );
    }
}

/// After the second section head, 64 bytes are left: one frame of 4
/// bytes and END. A section length of 64 passes, so the frame length is
/// checked against the section, then against the file, before the reader
/// makes the frame buffer.
#[test]
fn a_frame_past_the_end_is_damage() {
    let mut raw = raw().section(5, 1, &[b"abcd"]);
    raw.sections[1].length = 64;
    raw.sections[1].frames[0].length = FRAME_MAX;
    let found = quick(&raw, &[5]);
    assert_eq!(
        found.problem,
        Problem::FrameOverrun {
            frame: FRAME_MAX,
            left: 64
        }
    );
    raw.sections[1].frames[0].length = 60;
    let found = quick(&raw, &[5]);
    assert_eq!(
        (found.problem, found.offset),
        (Problem::PastEnd, SECOND_FRAME + 4)
    );
    raw.sections[1].length = 65;
    assert_eq!(quick(&raw, &[5]).problem, Problem::PastEnd);
}

/// An END count of `u32::MAX` is damage at once.
#[test]
fn a_huge_end_count_is_damage() {
    let mut raw = raw();
    raw.end_count = Some(u32::MAX);
    let found = quick(&raw, &[]);
    assert_eq!(
        found.problem,
        Problem::EndCount {
            found: u32::MAX,
            sections: 1
        }
    );
}

/// Frames that hold more or fewer bytes than the section length are
/// damage; frames that hold exactly that many read.
#[test]
fn frames_must_sum_to_the_section_length() {
    let exact = raw().section(5, 1, &[b"abc", b"de"]);
    assert!(read(&exact.encode(), &[5]).is_ok());
    let mut more = exact.clone();
    more.sections[1].length = 4;
    assert_eq!(
        quick(&more, &[5]).problem,
        Problem::FrameOverrun { frame: 2, left: 1 }
    );
    let mut fewer = exact;
    fewer.sections[1].length = 6;
    // The reader takes the tag of END as the length of a seventh byte.
    assert_eq!(quick(&fewer, &[5]).problem, Problem::FrameLength(0));
}

/// Two sections with one tag are damage, also two HEADERs.
#[test]
fn a_tag_two_times_is_damage() {
    let raw = raw().section(5, 0, &[b"a"]).section(5, 0, &[b"b"]);
    assert_eq!(quick(&raw, &[5]).problem, Problem::DuplicateTag(5));
    let raw = self::raw().section(HEADER, 1, &[&header_bytes(&header())]);
    assert_eq!(quick(&raw, &[]).problem, Problem::DuplicateTag(HEADER));
}

/// Many empty sections, with each CRC correct. A check of each tag
/// against each tag before it took 80 s for them in a debug build.
const MANY: u32 = 200_000;

/// A file of `MANY` empty optional sections after HEADER.
fn many_sections() -> RawFile {
    let mut raw = raw();
    for tag in 2..2 + MANY {
        raw = raw.section(tag, 0, &[]);
    }
    raw
}

/// The reader finds a repeated tag in a time that grows with the
/// section count, not with its square.
#[test]
fn many_sections_read_in_little_time() {
    let bytes = many_sections().encode();
    let started = Instant::now();
    let file = read(&bytes, &[]).expect("reads");
    let elapsed = started.elapsed();
    assert_eq!(file.sections, Vec::new());
    assert!(elapsed < Duration::from_secs(30), "took {elapsed:?}");
}

/// A repeated tag after many sections is damage at the head of the
/// second section with that tag.
#[test]
fn a_tag_two_times_after_many_sections_is_damage() {
    let raw = many_sections().section(2, 0, &[]);
    let found = corrupt(&raw.encode(), &[]);
    let offset = SECOND_SECTION + u64::from(MANY) * 20;
    assert_eq!(
        (found.problem, found.offset, found.section),
        (Problem::DuplicateTag(2), offset, Some(MANY + 1))
    );
}

/// A file whose first section is not HEADER is damage, and a file with
/// END right after the file id is too.
#[test]
fn a_file_without_header_first_is_damage() {
    let mut raw = raw().section(5, 1, &[b"a"]);
    raw.sections.swap(0, 1);
    let found = quick(&raw, &[5]);
    assert_eq!((found.problem, found.offset), (Problem::HeaderMissing, 28));
    let mut raw = self::raw();
    raw.sections.clear();
    assert_eq!(quick(&raw, &[]).problem, Problem::HeaderMissing);
}

/// HEADER must be critical and exactly 100 bytes long. The 76 bytes of
/// the HEADER before the redo point and the schema hash are damage too.
#[test]
fn a_header_of_the_wrong_form_is_damage() {
    let mut raw = raw();
    raw.sections[0].flags = 0;
    assert_eq!(quick(&raw, &[]).problem, Problem::HeaderNotCritical);
    for length in [76, 99, 101] {
        let mut raw = self::raw();
        let mut payload = header_bytes(&header());
        payload.resize(length, 0);
        raw.sections[0].frames = vec![RawFrame::new(&payload)];
        raw.sections[0].length = length as u64;
        assert_eq!(
            quick(&raw, &[]).problem,
            Problem::HeaderLength(length as u64)
        );
    }
}

/// HEADER in two frames reads as in one.
#[test]
fn a_header_in_two_frames_reads() {
    let mut raw = raw();
    let payload = header_bytes(&header());
    raw.sections[0].frames = vec![RawFrame::new(&payload[..30]), RawFrame::new(&payload[30..])];
    assert_eq!(read(&raw.encode(), &[]).expect("reads").header, header());
}

/// An entry of END that differs from its section is damage, even with a
/// correct END CRC.
#[test]
fn an_end_entry_that_differs_is_damage() {
    let base = raw().section(5, 0, &[b"abc"]);
    let right = base.entry(1);
    let wrong = [
        EndEntry { tag: 6, ..right },
        EndEntry { flags: 1, ..right },
        EndEntry { length: 4, ..right },
        EndEntry {
            crc: right.crc ^ 1,
            ..right
        },
    ];
    for entry in wrong {
        let mut raw = base.clone();
        raw.end_entries = Some(vec![base.entry(0), entry]);
        assert_eq!(quick(&raw, &[5]).problem, Problem::EndEntry, "{entry:?}");
    }
}

/// END that counts fewer sections than the file has is damage.
#[test]
fn an_end_with_fewer_sections_is_damage() {
    let mut raw = raw().section(5, 0, &[b"abc"]);
    raw.end_entries = Some(vec![raw.entry(0)]);
    assert_eq!(
        quick(&raw, &[5]).problem,
        Problem::EndCount {
            found: 1,
            sections: 2
        }
    );
}

/// A stored CRC of 0 is checked as any other value: in a section head, a
/// frame and END.
#[test]
fn a_stored_crc_of_zero_is_checked() {
    let mut raw = raw().section(5, 0, &[b"abc"]);
    raw.sections[1].head_crc = Some(0);
    assert_eq!(quick(&raw, &[5]).problem, Problem::HeadCrc);
    let mut raw = self::raw().section(5, 0, &[b"abc"]);
    raw.sections[1].frames[0].crc = Some(0);
    assert_eq!(quick(&raw, &[5]).problem, Problem::FrameCrc);
    let mut raw = self::raw();
    raw.end_crc = Some(0);
    assert_eq!(quick(&raw, &[]).problem, Problem::EndCrc);
}

/// CRCs with no seed are damage: the seed of the file id and the indexes
/// is part of the layout.
#[test]
fn a_crc_without_its_seed_is_damage() {
    let mut raw = raw();
    raw.seeded = false;
    assert_eq!(quick(&raw, &[]).problem, Problem::HeadCrc);
}

/// A head CRC that does not cover the length, and a frame CRC that does
/// not cover the frame length, are damage.
#[test]
fn each_crc_covers_its_length() {
    let mut raw = raw().section(5, 0, &[b"abc"]);
    let mut covered = ID.0.to_vec();
    covered.extend_from_slice(&1u32.to_le_bytes());
    covered.extend_from_slice(&5u32.to_le_bytes());
    covered.extend_from_slice(&0u32.to_le_bytes());
    raw.sections[1].head_crc = Some(bitwise_crc(&covered));
    assert_eq!(quick(&raw, &[5]).problem, Problem::HeadCrc);
    let mut raw = self::raw().section(5, 0, &[b"abc"]);
    let mut covered = ID.0.to_vec();
    covered.extend_from_slice(&1u32.to_le_bytes());
    covered.extend_from_slice(&0u64.to_le_bytes());
    covered.extend_from_slice(b"abc");
    raw.sections[1].frames[0].crc = Some(bitwise_crc(&covered));
    assert_eq!(quick(&raw, &[5]).problem, Problem::FrameCrc);
}

/// A file that does not start with the magic is damage at byte 0.
#[test]
fn a_wrong_magic_is_damage() {
    let mut raw = raw();
    raw.magic = *b"STRAUM\0\x01";
    let found = quick(&raw, &[]);
    assert_eq!(
        (found.problem, found.offset, found.section),
        (Problem::Magic, 0, None)
    );
}

/// A reader that gives fewer bytes than the length is an I/O error, not
/// damage, at each byte where it stops.
#[test]
fn a_short_reader_is_an_io_error() {
    let bytes = raw().section(5, 0, &[b"abc", b"de"]).encode();
    for length in 0..bytes.len() {
        let result = read_short(&bytes[..length], bytes.len() as u64);
        assert!(
            matches!(result, Err(ReadError::Io(_))),
            "{length}: {result:?}"
        );
    }
}

/// Reads all of a file from `input`, whose length the caller gives.
fn read_short(input: &[u8], length: u64) -> Result<(), ReadError> {
    let mut reader = FileReader::open(input, length, &[5])?;
    while reader.next_section()?.is_some() {}
    Ok(())
}

/// Each kind of outcome has its own words, so a log tells them apart. The
/// place of damage names its section and frame where it has them.
#[test]
fn each_outcome_has_its_own_words() {
    let mut raw = raw().section(5, 0, &[b"abc"]);
    raw.sections[1].frames[0].crc = Some(0);
    let damaged = read(&raw.encode(), &[5]).expect_err("damaged");
    assert_eq!(
        damaged.to_string(),
        format!(
            "damaged file: the CRC of the frame does not match at byte {SECOND_FRAME}, section 1, frame 0"
        )
    );
    let unsupported = ReadError::Unsupported(Unsupported::Version { found: 2 });
    assert_eq!(
        unsupported.to_string(),
        "unsupported file layout, not damage: the file has version 2, and this build reads 1"
    );
    let io = ReadError::Io(std::io::Error::other("disk gone"));
    assert_eq!(io.to_string(), "cannot read the file: disk gone");
}

/// Each problem has its own words.
#[test]
fn each_problem_has_its_own_words() {
    let problems = [
        (Problem::Magic, "the magic is not Straum's"),
        (Problem::PastEnd, "a length goes past the end of the file"),
        (
            Problem::HeadCrc,
            "the CRC of the section head does not match",
        ),
        (Problem::FrameCrc, "the CRC of the frame does not match"),
        (Problem::EndCrc, "the CRC of END does not match"),
        (
            Problem::FrameLength(0),
            "the frame length 0 is not in 1 to 4194304",
        ),
        (
            Problem::FrameOverrun { frame: 9, left: 2 },
            "the frame of 9 bytes is longer than the 2 bytes left",
        ),
        (Problem::DuplicateTag(5), "tag 5 occurs two times"),
        (Problem::HeaderMissing, "the first section is not HEADER"),
        (Problem::HeaderNotCritical, "HEADER is not critical"),
        (Problem::HeaderLength(75), "HEADER has 75 bytes, not 100"),
        (
            Problem::EndCount {
                found: 1,
                sections: 2,
            },
            "END counts 1 sections, and the file has 2",
        ),
        (
            Problem::EndEntry,
            "an entry of END does not match its section",
        ),
        (Problem::AfterEnd, "bytes follow END"),
    ];
    for (problem, words) in problems {
        let corrupt = Corrupt {
            problem,
            offset: 3,
            section: None,
            frame: None,
        };
        assert_eq!(corrupt.to_string(), format!("{words} at byte 3"));
    }
}
