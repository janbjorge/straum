//! UUIDs as PostgreSQL keeps them: sixteen bytes, ordered byte by byte.
//! Text comes in and goes out as PostgreSQL prints a `uuid`: lowercase
//! hex in groups of 8, 4, 4, 4 and 12 digits joined by hyphens. The
//! stream reads a uuid's text with [`parse_uuid`], an ask's parameter is
//! read the same way, and an answer prints a uuid with [`format_uuid`].

const UUID_BYTES: usize = 16;
const UUID_TEXT_LENGTH: usize = 36;
const BITS_PER_DIGIT: u32 = 4;
const LOW_DIGIT: u8 = 0x0f;
const HEX: &[u8; 16] = b"0123456789abcdef";
const INVALID_HEX: u8 = 0xff;

/// Value of each lowercase hex byte, or [`INVALID_HEX`] for any other byte.
const HEX_LUT: [u8; 256] = {
    let mut table = [INVALID_HEX; 256];
    let mut digit = b'0';
    while digit <= b'9' {
        table[digit as usize] = digit - b'0';
        digit += 1;
    }
    let mut letter = b'a';
    while letter <= b'f' {
        table[letter as usize] = letter - b'a' + 10;
        letter += 1;
    }
    table
};

/// Start offset of each of the 16 hex byte pairs in canonical UUID text.
const BYTE_OFFSETS: [usize; UUID_BYTES] =
    [0, 2, 4, 6, 9, 11, 14, 16, 19, 21, 24, 26, 28, 30, 32, 34];

/// A uuid's text as PostgreSQL prints it, as its sixteen bytes. `None`
/// for any other spelling PostgreSQL would read, such as uppercase,
/// braces or no hyphens: one spelling per uuid, so a filter's value finds
/// the uuids an answer prints so.
pub fn parse_uuid(text: &str) -> Option<[u8; UUID_BYTES]> {
    let bytes = text.as_bytes();
    if bytes.len() != UUID_TEXT_LENGTH
        || bytes[8] != b'-'
        || bytes[13] != b'-'
        || bytes[18] != b'-'
        || bytes[23] != b'-'
    {
        return None;
    }
    let mut decoded = [0_u8; UUID_BYTES];
    let mut invalid = 0_u8;
    for (index, &offset) in BYTE_OFFSETS.iter().enumerate() {
        let high = HEX_LUT[usize::from(bytes[offset])];
        let low = HEX_LUT[usize::from(bytes[offset + 1])];
        invalid |= high | low;
        decoded[index] = (high << BITS_PER_DIGIT) | low;
    }
    if invalid & 0xf0 != 0 {
        return None;
    }
    Some(decoded)
}

/// Appends a uuid's sixteen bytes as PostgreSQL prints them.
pub fn push_uuid(out: &mut String, bytes: &[u8; UUID_BYTES]) {
    let mut buffer = [b'-'; UUID_TEXT_LENGTH];
    for (index, &offset) in BYTE_OFFSETS.iter().enumerate() {
        let byte = bytes[index];
        buffer[offset] = HEX[usize::from(byte >> BITS_PER_DIGIT)];
        buffer[offset + 1] = HEX[usize::from(byte & LOW_DIGIT)];
    }
    let text = std::str::from_utf8(&buffer).expect("uuid bytes are ASCII");
    out.push_str(text);
}

/// A uuid's sixteen bytes as PostgreSQL prints them.
pub fn format_uuid(bytes: &[u8; UUID_BYTES]) -> String {
    let mut text = String::with_capacity(UUID_TEXT_LENGTH);
    push_uuid(&mut text, bytes);
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_uuids_as_postgresql_prints_them() {
        let cases = [
            ("00000000-0000-0000-0000-000000000000", [0; 16]),
            ("ffffffff-ffff-ffff-ffff-ffffffffffff", [0xff; 16]),
            (
                "a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11",
                [
                    0xa0, 0xee, 0xbc, 0x99, 0x9c, 0x0b, 0x4e, 0xf8, 0xbb, 0x6d, 0x6b, 0xb9, 0xbd,
                    0x38, 0x0a, 0x11,
                ],
            ),
        ];
        for (text, bytes) in cases {
            assert_eq!(parse_uuid(text), Some(bytes), "{text}");
            assert_eq!(format_uuid(&bytes), text);
        }
    }

    #[test]
    fn refuses_other_spellings() {
        let cases = [
            "",
            "A0EEBC99-9C0B-4EF8-BB6D-6BB9BD380A11",
            "a0eebc99-9c0b-4ef8-bb6d-6bb9bd380A11",
            "{a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11}",
            "a0eebc999c0b4ef8bb6d6bb9bd380a11",
            "a0eebc99-9c0b4ef8-bb6d-6bb9bd380a11",
            "a0eebc99x9c0b-4ef8-bb6d-6bb9bd380a11",
            "a0eebc99-9c0bx4ef8-bb6d-6bb9bd380a11",
            "a0eebc99-9c0b-4ef8xbb6d-6bb9bd380a11",
            "a0eebc99-9c0b-4ef8-bb6dx6bb9bd380a11",
            "a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a1",
            "a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a111",
            "a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11-",
            "a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a1g",
            "a0eebc99-9c0b-4ef8-bb6d-6bb9bd380/11",
            "+0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11",
            "a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a1é",
        ];
        for text in cases {
            assert_eq!(parse_uuid(text), None, "{text}");
        }
    }

    #[test]
    fn push_uuid_appends_what_format_uuid_returns() {
        let cases = [
            [0_u8; 16],
            [0xff_u8; 16],
            [
                0x01, 0x23, 0x45, 0x67, 0x89, 0xab, 0xcd, 0xef, 0xfe, 0xdc, 0xba, 0x98, 0x76, 0x54,
                0x32, 0x10,
            ],
        ];
        for bytes in cases {
            let mut out = String::from("u=");
            push_uuid(&mut out, &bytes);
            let formatted = format_uuid(&bytes);
            assert_eq!(out, format!("u={formatted}"));
            assert_eq!(parse_uuid(&formatted), Some(bytes));
        }
    }
}
