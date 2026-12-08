//! The tests of `inspect.rs`: the text of a whole file, and of files
//! that the reader stops in, each with the part that it stops at.

use straum_disk::{Criticality, FileId, FileWriter, Header, inspect};

use super::*;

/// The byte where the first save frame of section 1 starts in `whole`.
const FRAME_0: usize = 176;
/// The byte where END starts in `whole`.
const END_AT: usize = 210;

/// A file of `criticality`: HEADER, then a section of tag 7 in three save
/// frames.
fn file(criticality: Criticality) -> Vec<u8> {
    let header = Header {
        lsn: 0x0000_0001_6B37_4800,
        redo: 0x0000_0001_6B37_1000,
        timeline: 3,
        system_identifier: 7_312_345_678_901_234_567,
        spec_hash: [0xab; 32],
        schema_hash: [0xcd; 32],
        format_fingerprint: 0x0123_4567_89ab_cdef,
    };
    let mut writer = FileWriter::new(Vec::new(), FileId([0x11; 16]), &header).unwrap();
    writer
        .write_section(7, criticality, b"0123456789", 4)
        .unwrap();
    writer.finish().unwrap()
}

fn whole() -> Vec<u8> {
    file(Criticality::Optional)
}

/// The text of `bytes`, as `straum inspect` prints it.
fn text_of(bytes: &[u8]) -> String {
    let report = inspect(bytes, bytes.len() as u64, KNOWN_TAGS);
    text("save", &report)
}

/// Whether `text` has `line` as a whole line.
fn has_line(text: &str, line: &str) -> bool {
    text.lines().any(|each| each == line)
}

const WHOLE: &str = "\
file:               save, 262 bytes
version:            1
file id:            11111111111111111111111111111111
LSN:                1/6B374800
redo point:         1/6B371000
timeline:           3
system identifier:  7312345678901234567
spec hash:          abababababababababababababababababababababababababababababababab
schema hash:        cdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcd
format fingerprint: 0123456789abcdef
section 0:          HEADER, critical, flags 0x1, 100 bytes at byte 28
  frames:           1 read, each CRC matches
section 1:          tag 7, unknown, optional, flags 0x0, 10 bytes at byte 156
  frames:           3 read, each CRC matches
END:                at byte 210, 2 sections, matches
problem:            none, the file is whole
";

#[test]
fn a_whole_file_shows_each_part_and_no_problem() {
    let bytes = whole();
    assert_eq!(&bytes[END_AT..END_AT + 4], &[0; 4], "END has tag 0");
    assert_eq!(text_of(&bytes), WHOLE);
}

#[test]
fn a_frame_that_fails_its_crc_is_named_with_its_byte() {
    let mut bytes = whole();
    // The payload of frame 0 starts after its length.
    bytes[FRAME_0 + 5] ^= 1;
    let text = text_of(&bytes);
    let frames = "  frames:           1 read, the CRC of frame 0 at byte 176 does not match";
    assert!(has_line(&text, frames), "{text}");
    let problem = "problem:            damaged file: the CRC of the frame does not match \
                   at byte 176, section 1, frame 0";
    assert!(has_line(&text, problem), "{text}");
    assert!(has_line(&text, "END:                not read"), "{text}");
}

#[test]
fn a_damaged_end_does_not_match() {
    let mut bytes = whole();
    let last = bytes.len() - 1;
    bytes[last] ^= 0x80;
    let text = text_of(&bytes);
    let end = "END:                at byte 210, 2 sections, does not match";
    assert!(has_line(&text, end), "{text}");
    let problem = "problem:            damaged file: the CRC of END does not match at byte 210";
    assert!(has_line(&text, problem), "{text}");
}

#[test]
fn a_file_cut_in_a_section_shows_the_frames_before_the_cut() {
    let bytes = whole();
    let text = text_of(&bytes[..194]);
    let frames = "  frames:           1 read, each CRC matches, the section is not whole";
    assert!(has_line(&text, frames), "{text}");
    assert!(
        text.contains("problem:            damaged file: "),
        "{text}"
    );
    assert!(text.contains(", section 1, frame 1"), "{text}");
    assert!(has_line(&text, "END:                not read"), "{text}");
}

#[test]
fn a_file_of_another_version_is_unsupported_and_not_read_further() {
    let mut bytes = whole();
    bytes[8] = 2;
    let text = text_of(&bytes);
    for line in [
        "version:            2",
        "file id:            not read",
        "header:             not read",
        "END:                not read",
        "problem:            unsupported file layout, not damage: the file has version 2, \
         and this build reads 1",
    ] {
        assert!(has_line(&text, line), "{line}\n{text}");
    }
    assert!(!text.contains("section 0:"), "{text}");
}

#[test]
fn an_unknown_critical_section_is_unsupported() {
    let text = text_of(&file(Criticality::Critical));
    let section = "section 1:          tag 7, unknown, critical, flags 0x1, 10 bytes at byte 156";
    assert!(has_line(&text, section), "{text}");
    let problem = "problem:            unsupported file layout, not damage: section 1 is \
                   critical, and its tag 7 is unknown";
    assert!(has_line(&text, problem), "{text}");
}

/// A tag that the caller knows shows without `unknown`.
#[test]
fn a_known_tag_is_not_unknown() {
    let bytes = whole();
    let report = inspect(&bytes[..], bytes.len() as u64, &[7]);
    let text = text("save", &report);
    let section = "section 1:          tag 7, optional, flags 0x0, 10 bytes at byte 156";
    assert!(has_line(&text, section), "{text}");
}

#[test]
fn an_empty_file_reads_nothing() {
    let text = text_of(&[]);
    for line in [
        "file:               save, 0 bytes",
        "version:            not read",
        "file id:            not read",
        "header:             not read",
        "END:                not read",
    ] {
        assert!(has_line(&text, line), "{line}\n{text}");
    }
    assert!(
        text.contains("problem:            damaged file: "),
        "{text}"
    );
}
