//! The tests of `inspect.rs`: the text of a whole file, and of files
//! that the reader stops in.

use straum_disk::{FileWriter, Header, inspect};

use super::*;

fn whole() -> Vec<u8> {
    let header = Header {
        lsn: 0x0000_0001_6B37_4800,
        timeline: 3,
        system_identifier: 7_312_345_678_901_234_567,
        spec_hash: [0xab; 32],
        schema_hash: [0xcd; 32],
        format_fingerprint: 0x0123_4567_89ab_cdef,
        taken: 1_700_000_000,
    };
    let mut writer = FileWriter::new(Vec::new(), &header).unwrap();
    writer.write_frame(b"0123456789").unwrap();
    writer.finish().unwrap()
}

/// The text of `bytes`, as `straum inspect` prints it.
fn text_of(bytes: &[u8]) -> String {
    text("save", bytes.len() as u64, &inspect(bytes))
}

const WHOLE: &str = "\
file:               save, 138 bytes
version:            3
LSN:                1/6B374800
timeline:           3
system identifier:  7312345678901234567
spec hash:          abababababababababababababababababababababababababababababababab
schema hash:        cdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcd
format fingerprint: 0123456789abcdef
snapshot time:      1700000000, in Unix seconds
problem:            none, the file is whole
";

#[test]
fn a_whole_file_shows_each_field_and_no_problem() {
    assert_eq!(text_of(&whole()), WHOLE);
}

/// A damaged file shows the header that it holds, then the problem.
#[test]
fn a_damaged_file_shows_its_problem() {
    let mut bytes = whole();
    bytes[120] ^= 1;
    let damaged = "damaged file: the check does not match";
    assert_eq!(
        text_of(&bytes),
        WHOLE.replace("none, the file is whole", damaged)
    );
}

#[test]
fn a_file_of_another_version_is_unsupported_and_not_read_further() {
    let mut bytes = whole();
    bytes[8] = 2;
    let expected = "\
file:               save, 138 bytes
version:            2
header:             not read
problem:            unsupported file layout, not damage: the file has version 2, and this build reads 3
";
    assert_eq!(text_of(&bytes), expected);
}

#[test]
fn an_empty_file_reads_nothing() {
    let expected = "\
file:               save, 0 bytes
version:            not read
header:             not read
problem:            damaged file: the file ends too early
";
    assert_eq!(text_of(&[]), expected);
}
