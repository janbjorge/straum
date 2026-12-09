//! The CRC-32C against its check value, the examples of RFC 3720 and a
//! CRC that takes one bit at a time.

use straum_disk::{Crc32c, crc32c};

use crate::Rng;
use crate::reference::bitwise_crc;

/// The check value of CRC-32C: the CRC of "123456789" is 0xE3069283.
#[test]
fn gives_the_check_value() {
    assert_eq!(crc32c(b"123456789"), 0xE306_9283);
    assert_ne!(crc32c(b"123456780"), 0xE306_9283);
    assert_eq!(
        bitwise_crc(b"123456789"),
        0xE306_9283,
        "the reference is right too"
    );
}

/// The examples of RFC 3720, appendix B.4, fetched from rfc-editor.org on
/// 2026-12-07. The RFC prints the CRC bytes in the order they go on the
/// wire, low byte first. A changed byte gives another CRC.
#[test]
fn gives_the_examples_of_rfc_3720() {
    let incrementing: Vec<u8> = (0x00..=0x1f).collect();
    let decrementing: Vec<u8> = (0x00..=0x1f).rev().collect();
    let read_command = [
        0x01, 0xc0, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x14, 0x00, 0x00, 0x00, 0x00, 0x00, 0x04, 0x00, 0x00, 0x00, 0x00, 0x14, 0x00, 0x00,
        0x00, 0x18, 0x28, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x02, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00,
    ];
    let examples: [(&[u8], [u8; 4]); 5] = [
        (&[0x00; 32], [0xaa, 0x36, 0x91, 0x8a]),
        (&[0xff; 32], [0x43, 0xab, 0xa8, 0x62]),
        (&incrementing, [0x4e, 0x79, 0xdd, 0x46]),
        (&decrementing, [0x5c, 0xdb, 0x3f, 0x11]),
        (&read_command, [0x56, 0x3a, 0x96, 0xd9]),
    ];
    for (bytes, wire) in examples {
        assert_eq!(crc32c(bytes).to_le_bytes(), wire, "{bytes:02x?}");
        let mut changed = bytes.to_vec();
        changed[5] ^= 0x10;
        assert_ne!(crc32c(&changed).to_le_bytes(), wire, "{bytes:02x?} changed");
    }
}

/// The CRC of no bytes is 0, and `Default` starts as `new` does.
#[test]
fn starts_from_the_standard_value() {
    assert_eq!(crc32c(b""), 0);
    let mut crc = Crc32c::default();
    assert_eq!(crc.finish(), 0);
    crc.update(b"123456789");
    assert_eq!(crc.finish(), 0xE306_9283);
}

/// At random lengths up to 300 bytes, the CRC of eight bytes a step
/// equals the CRC of one bit a step. The same bytes, given in random
/// parts, give the same CRC. A wrong entry in any table fails this test.
#[test]
fn equals_a_bitwise_crc_at_random() {
    for seed in 0..500 {
        let mut random = Rng(seed);
        let length = random.below(300);
        let bytes = random.bytes(length);
        let expected = bitwise_crc(&bytes);
        assert_eq!(crc32c(&bytes), expected, "seed {seed}");
        let mut crc = Crc32c::new();
        let mut rest = bytes.as_slice();
        for _ in 0..random.below(5) {
            let (part, tail) = rest.split_at(random.below(rest.len() + 1));
            crc.update(part);
            rest = tail;
        }
        crc.update(rest);
        assert_eq!(crc.finish(), expected, "seed {seed}, in parts");
    }
}

/// Across lengths below and above the four-lane threshold, and with
/// arbitrary initial seeds, the multi-lane CRC equals the bitwise CRC.
#[test]
fn multi_lane_equals_bitwise_across_lengths_and_seeds() {
    let lengths = [
        0, 1, 7, 8, 15, 64, 255, 256, 257, 511, 512, 513, 1_023, 4_096, 65_537,
    ];
    let mut random = Rng(42);
    for length in lengths {
        let bytes = random.bytes(length);
        let expected = bitwise_crc(&bytes);
        assert_eq!(crc32c(&bytes), expected, "length {length}");
        let prefix = random.bytes(13);
        let mut joined = prefix.clone();
        joined.extend_from_slice(&bytes);
        let mut crc = Crc32c::new();
        crc.update(&prefix);
        crc.update(&bytes);
        assert_eq!(crc.finish(), bitwise_crc(&joined), "seeded length {length}");
    }
}
