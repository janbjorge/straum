//! The bytes of a file: what a write gives, that a read gives it back,
//! and that a file with any change is refused.

use std::io::{self, ErrorKind, Read};

use straum_disk::{FRAME_MAX, FileWriter, Header, ReadError, VERSION, inspect};

use crate::{header, read, write};

/// Two frames, one of whole words and one not.
const FRAMES: [&[u8]; 2] = [b"01234567", b"abcdefghijklm"];
/// The byte where the length of the first frame starts.
const FRAME_0: usize = 112;

fn sample() -> Vec<u8> {
    write(&header(), &FRAMES)
}

/// The words of the damage in `bytes`.
fn damage(bytes: &[u8]) -> &'static str {
    match read(bytes) {
        Err(ReadError::Corrupt(problem)) => problem,
        other => panic!("expected damage, got {other:?}"),
    }
}

#[test]
fn a_file_reads_back() {
    for frames in [&FRAMES[..], &[]] {
        let (read_header, read_frames) = read(&write(&header(), frames)).unwrap();
        assert_eq!(read_header, header());
        assert_eq!(read_frames, frames);
    }
}

/// The bytes of version 3, part by part. When this test fails, change
/// `VERSION` too.
#[test]
fn the_layout_of_version_3_does_not_change() {
    let mut expected = b"STRAUM\0\0".to_vec();
    expected.extend_from_slice(&3_u32.to_le_bytes());
    expected.extend_from_slice(&0x0000_0001_6b37_4d48_u64.to_le_bytes());
    expected.extend_from_slice(&3_u32.to_le_bytes());
    expected.extend_from_slice(&0x7300_1234_5678_9abc_u64.to_le_bytes());
    expected.extend(0x40..0x60);
    expected.extend(0x80..0xa0);
    expected.extend_from_slice(&0x0102_0304_0506_0708_u64.to_le_bytes());
    expected.extend_from_slice(&1_700_000_000_u64.to_le_bytes());
    assert_eq!(expected.len(), FRAME_0);
    expected.extend_from_slice(&8_u32.to_le_bytes());
    expected.extend_from_slice(b"01234567");
    expected.extend_from_slice(&13_u32.to_le_bytes());
    expected.extend_from_slice(b"abcdefghijklm");
    expected.extend_from_slice(&[0; 4]);
    expected.extend_from_slice(&CHECK.to_le_bytes());
    assert_eq!(VERSION, 3);
    assert_eq!(sample(), expected);
}

/// The check of [`sample`].
const CHECK: u64 = 0x9159_05a2_d689_f563;

/// Each bit of the file changed, the header and the check too, and each
/// cut give an error.
#[test]
fn each_changed_bit_and_each_cut_is_found() {
    let whole = sample();
    assert!(read(&whole).is_ok());
    for bit in 0..whole.len() * 8 {
        let mut flipped = whole.clone();
        flipped[bit / 8] ^= 1 << (bit % 8);
        assert!(read(&flipped).is_err(), "bit {bit}");
    }
    for length in 0..whole.len() {
        assert_eq!(
            damage(&whole[..length]),
            "the file ends too early",
            "{length}"
        );
    }
}

/// Correct parts in the wrong place: the frames of a file in another
/// order, bytes moved between two frames, and the header of another file.
#[test]
fn a_part_in_the_wrong_place_is_found() {
    let whole = sample();
    let other = Header { lsn: 1, ..header() };
    let swapped = write(&header(), &[FRAMES[1], FRAMES[0]]);
    let joined = write(&header(), &[&FRAMES.concat()]);
    for (moved, start) in [
        (swapped, FRAME_0),
        (joined, FRAME_0),
        (write(&other, &FRAMES), 0),
    ] {
        // All of the other file up to its check, then the check of this one.
        let mut mixed = moved[..moved.len() - 8].to_vec();
        mixed.extend_from_slice(&whole[whole.len() - 8..]);
        assert_eq!(damage(&mixed), "the check does not match", "from {start}");
    }
}

#[test]
fn each_kind_of_damage_has_its_words() {
    let whole = sample();
    assert_eq!(damage(b"not a save file"), "the magic is not Straum's");
    let mut long = whole.clone();
    let length = u32::try_from(FRAME_MAX).unwrap() + 1;
    long[FRAME_0..FRAME_0 + 4].copy_from_slice(&length.to_le_bytes());
    assert_eq!(damage(&long), "a save frame is too long");
    let mut after = whole;
    after.push(0);
    assert_eq!(damage(&after), "bytes follow the end");
}

/// A file that v0.30.0 wrote has version 2. It is unsupported and not
/// damaged, and the reader stops before the header.
#[test]
fn a_file_of_v0_30_0_is_unsupported() {
    let report = inspect(&include_bytes!("../golden/header-only-v2.straum")[..]);
    assert_eq!(report.version, Some(2));
    assert_eq!(report.header, None);
    assert_eq!(
        report.problem.unwrap().to_string(),
        "unsupported file layout, not damage: the file has version 2, and this build reads 3"
    );
}

/// An error of the disk is not damage.
#[test]
fn a_disk_error_is_not_damage() {
    struct Broken;
    impl Read for Broken {
        fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
            Err(io::Error::other("planted failure"))
        }
    }
    let whole = sample();
    for length in [0, FRAME_0, FRAME_0 + 6, whole.len()] {
        let problem = inspect(whole[..length].chain(Broken)).problem.unwrap();
        assert!(matches!(problem, ReadError::Io(_)), "{length}: {problem}");
        assert_eq!(problem.to_string(), "cannot read the file: planted failure");
    }
}

#[test]
fn a_frame_is_never_empty_or_too_long() {
    let mut writer = FileWriter::new(Vec::new(), &header()).unwrap();
    for frame in [vec![], vec![0; FRAME_MAX + 1]] {
        let error = writer.write_frame(&frame).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::InvalidInput);
    }
    let longest = vec![7; FRAME_MAX];
    writer.write_frame(&longest).unwrap();
    assert_eq!(read(&writer.finish().unwrap()).unwrap().1, [longest]);
}
