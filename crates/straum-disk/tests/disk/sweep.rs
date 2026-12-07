//! Each change of one kind, at each place of a file: each bit flipped,
//! each cut, a byte or a second END after END, each 4 KiB block zeroed.
//! The reader never panics and never reads such a file as whole.

use straum_disk::{Criticality, Problem, ReadError, Unsupported};

use crate::{ID, Rng, SAMPLE_KNOWN, Section, corrupt, cut, header, read, sample, write};

/// The bytes of the version, at offset 8.
const VERSION_BYTES: std::ops::Range<usize> = 8..12;

/// Each single bit flip of the sample gives damage. A flip in the version
/// gives an unsupported version, because the reader checks the version
/// before any CRC.
#[test]
fn each_bit_flip_is_damage_or_another_version() {
    let bytes = sample();
    assert!(read(&bytes, SAMPLE_KNOWN).is_ok());
    for byte in 0..bytes.len() {
        for bit in 0..8 {
            let mut flipped = bytes.clone();
            flipped[byte] ^= 1 << bit;
            match read(&flipped, SAMPLE_KNOWN) {
                Err(ReadError::Corrupt(_)) if !VERSION_BYTES.contains(&byte) => {}
                Err(ReadError::Unsupported(Unsupported::Version { .. }))
                    if VERSION_BYTES.contains(&byte) => {}
                other => panic!("byte {byte}, bit {bit}: {other:?}"),
            }
        }
    }
}

/// Each cut of the sample, from no bytes to one byte short, gives damage.
#[test]
fn each_cut_is_damage() {
    let bytes = sample();
    for length in 0..bytes.len() {
        corrupt(&bytes[..length], SAMPLE_KNOWN);
    }
}

/// One byte after END gives damage at the end of END.
#[test]
fn a_byte_after_end_is_damage() {
    let mut bytes = sample();
    let end = bytes.len() as u64;
    bytes.push(0);
    let found = corrupt(&bytes, SAMPLE_KNOWN);
    assert_eq!((found.problem, found.offset), (Problem::AfterEnd, end));
}

/// A second, correct END after END gives damage.
#[test]
fn a_second_end_is_damage() {
    let mut bytes = sample();
    // END of the sample: tag, count, three entries and the CRC.
    let end_length = 4 + 4 + 3 * 20 + 4;
    let end = bytes[bytes.len() - end_length..].to_vec();
    bytes.extend_from_slice(&end);
    assert_eq!(corrupt(&bytes, SAMPLE_KNOWN).problem, Problem::AfterEnd);
}

/// In a file of about 20 KiB with random payloads, each aligned 4 KiB
/// block of zeros gives damage, the last, short block too.
#[test]
fn each_zeroed_block_is_damage() {
    let mut random = Rng(7);
    let sections = vec![
        Section {
            tag: 2,
            criticality: Criticality::Critical,
            frames: cut(&random.bytes(5000), 1000),
        },
        Section {
            tag: 3,
            criticality: Criticality::Optional,
            frames: cut(&random.bytes(9000), 1000),
        },
        Section {
            tag: 4,
            criticality: Criticality::Critical,
            frames: cut(&random.bytes(6000), 1000),
        },
    ];
    let bytes = write(ID, &header(), &sections);
    assert!(read(&bytes, &[2, 3, 4]).is_ok());
    for start in (0..bytes.len()).step_by(4096) {
        let mut zeroed = bytes.clone();
        let end = (start + 4096).min(bytes.len());
        zeroed[start..end].fill(0);
        corrupt(&zeroed, &[2, 3, 4]);
    }
}
