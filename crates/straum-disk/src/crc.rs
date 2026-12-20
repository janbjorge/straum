//! CRC-32C (Castagnoli), the CRC of iSCSI and ext4: the reflected
//! polynomial 0x82F63B78, with 0xFFFFFFFF as the start value and the final
//! XOR. It is our own safe code (ADR-0026). Each step reads eight bytes
//! through eight tables ("slicing-by-8"), and large inputs run four lanes
//! at a time and combine them with precomputed GF(2) shift matrices. The
//! compiler builds the tables and matrices from the polynomial.

/// The reflected polynomial of CRC-32C.
const POLYNOMIAL: u32 = 0x82F6_3B78;

/// The fewest eight-byte blocks that run across four independent lanes.
const LANE_BLOCKS: usize = 32;

/// Table 0 gives the CRC step of one byte. Table k gives the step of one
/// byte that k zero bytes follow.
const TABLES: [[u32; 256]; 8] = tables();

/// Matrix k gives the linear shift of a CRC state across 2^k zero bytes.
const SHIFT_MATRICES: [[u32; 32]; 64] = shift_matrices();

const fn tables() -> [[u32; 256]; 8] {
    let mut tables = [[0; 256]; 8];
    let mut byte: u32 = 0;
    while byte < 256 {
        let mut crc = byte;
        let mut bit = 0;
        while bit < 8 {
            crc = if crc & 1 == 1 {
                (crc >> 1) ^ POLYNOMIAL
            } else {
                crc >> 1
            };
            bit += 1;
        }
        tables[0][byte as usize] = crc;
        byte += 1;
    }
    let mut table = 1;
    while table < 8 {
        let mut index = 0;
        while index < 256 {
            let previous = tables[table - 1][index];
            tables[table][index] = (previous >> 8) ^ tables[0][(previous & 0xff) as usize];
            index += 1;
        }
        table += 1;
    }
    tables
}

const fn matrix_times_vector(matrix: &[u32; 32], mut vector: u32) -> u32 {
    let mut sum = 0;
    let mut bit = 0;
    while vector != 0 {
        if vector & 1 != 0 {
            sum ^= matrix[bit];
        }
        vector >>= 1;
        bit += 1;
    }
    sum
}

const fn matrix_square(matrix: &[u32; 32]) -> [u32; 32] {
    let mut squared = [0; 32];
    let mut column = 0;
    while column < 32 {
        squared[column] = matrix_times_vector(matrix, matrix[column]);
        column += 1;
    }
    squared
}

const fn shift_matrices() -> [[u32; 32]; 64] {
    let mut one_bit = [0u32; 32];
    one_bit[0] = POLYNOMIAL;
    let mut column = 1;
    while column < 32 {
        one_bit[column] = 1 << (column - 1);
        column += 1;
    }
    let two_bits = matrix_square(&one_bit);
    let four_bits = matrix_square(&two_bits);
    let mut matrices = [[0; 32]; 64];
    matrices[0] = matrix_square(&four_bits);
    let mut power = 1;
    while power < 64 {
        matrices[power] = matrix_square(&matrices[power - 1]);
        power += 1;
    }
    matrices
}

fn lookup(table: usize, byte: u8) -> u32 {
    TABLES[table][usize::from(byte)]
}

fn step_block(state: u32, block: [u8; 8]) -> u32 {
    let low = (state ^ u32::from_le_bytes([block[0], block[1], block[2], block[3]])).to_le_bytes();
    lookup(7, low[0])
        ^ lookup(6, low[1])
        ^ lookup(5, low[2])
        ^ lookup(4, low[3])
        ^ lookup(3, block[4])
        ^ lookup(2, block[5])
        ^ lookup(1, block[6])
        ^ lookup(0, block[7])
}

/// Shifts a raw CRC-32C state across `zero_bytes` zero bytes in GF(2).
pub(crate) fn shift_zeros(mut state: u32, mut zero_bytes: usize) -> u32 {
    if state == 0 {
        return 0;
    }
    let mut bit = 0;
    while zero_bytes != 0 {
        if zero_bytes & 1 != 0 {
            state = matrix_times_vector(&SHIFT_MATRICES[bit], state);
        }
        zero_bytes >>= 1;
        bit += 1;
    }
    state
}

/// Derives the updated section CRC from a frame CRC that covered the same
/// payload of `payload_len` bytes, without scanning the payload again.
pub(crate) fn combine_payload(
    open_pre: &Crc32c,
    frame_pre: &Crc32c,
    frame_post: &Crc32c,
    payload_len: usize,
) -> Crc32c {
    let diff = open_pre.state ^ frame_pre.state;
    let shifted = shift_zeros(diff, payload_len);
    Crc32c {
        state: frame_post.state ^ shifted,
    }
}

/// A CRC-32C over bytes that arrive in parts: the CRC of the parts equals
/// the CRC of the parts joined.
#[derive(Debug, Clone)]
pub struct Crc32c {
    state: u32,
}

impl Crc32c {
    /// The CRC of no bytes yet.
    pub const fn new() -> Crc32c {
        Crc32c { state: !0 }
    }

    /// Adds `bytes` after the bytes that the CRC already covers.
    pub fn update(&mut self, bytes: &[u8]) {
        let (blocks, rest) = bytes.as_chunks::<8>();
        let mut state = self.state;
        let remaining_blocks = if blocks.len() >= LANE_BLOCKS {
            let per_lane = blocks.len() / 4;
            let (lane_zero, after_zero) = blocks.split_at(per_lane);
            let (lane_one, after_one) = after_zero.split_at(per_lane);
            let (lane_two, after_two) = after_one.split_at(per_lane);
            let (lane_three, tail_blocks) = after_two.split_at(per_lane);
            let mut state_zero = state;
            let mut state_one = 0;
            let mut state_two = 0;
            let mut state_three = 0;
            for index in 0..per_lane {
                state_zero = step_block(state_zero, lane_zero[index]);
                state_one = step_block(state_one, lane_one[index]);
                state_two = step_block(state_two, lane_two[index]);
                state_three = step_block(state_three, lane_three[index]);
            }
            let chunk_bytes = per_lane * 8;
            state = shift_zeros(state_zero, chunk_bytes) ^ state_one;
            state = shift_zeros(state, chunk_bytes) ^ state_two;
            state = shift_zeros(state, chunk_bytes) ^ state_three;
            tail_blocks
        } else {
            blocks
        };
        for &block in remaining_blocks {
            state = step_block(state, block);
        }
        for byte in rest {
            state = lookup(0, state.to_le_bytes()[0] ^ byte) ^ (state >> 8);
        }
        self.state = state;
    }

    /// The CRC of all the bytes so far.
    pub fn finish(&self) -> u32 {
        !self.state
    }
}

impl Default for Crc32c {
    fn default() -> Crc32c {
        Crc32c::new()
    }
}

/// The CRC-32C of `bytes`.
pub fn crc32c(bytes: &[u8]) -> u32 {
    let mut crc = Crc32c::new();
    crc.update(bytes);
    crc.finish()
}

#[cfg(test)]
mod tests {
    use super::{
        Crc32c, SHIFT_MATRICES, TABLES, combine_payload, shift_matrices, shift_zeros, tables,
    };

    const LENGTHS: [usize; 16] = [
        0, 1, 7, 8, 15, 63, 64, 255, 256, 257, 511, 512, 513, 1_023, 4_096, 65_537,
    ];

    fn pattern(length: usize, seed: u8) -> Vec<u8> {
        let mut bytes = Vec::with_capacity(length);
        let mut value = seed;
        for index in 0..length {
            let low_byte = index.to_le_bytes()[0] ^ 0x5a;
            value = value.wrapping_mul(37).wrapping_add(low_byte);
            bytes.push(value);
        }
        bytes
    }

    /// The compiler builds `TABLES` and `SHIFT_MATRICES` before any test
    /// runs. This call builds them again at run time, so that a coverage
    /// run sees each line. It also checks the first and last entries of
    /// table 0 against the published CRC-32C table.
    #[test]
    fn the_tables_build_the_same_at_run_time() {
        assert_eq!(tables(), TABLES);
        assert_eq!(shift_matrices(), SHIFT_MATRICES);
        assert_eq!(tables()[0][1], 0xF26B_8303);
        assert_eq!(tables()[0][255], 0xAD7D_5351);
    }

    /// Shifting a state across zero bytes equals updating with that many
    /// zero bytes, including at zero state and at four megabytes.
    #[test]
    fn shift_zeros_matches_zero_byte_updates() {
        let states = [0u32, !0u32, 0x1234_5678, 0x8000_0001, 0xdead_beef];
        for state in states {
            for length in LENGTHS {
                let mut direct = Crc32c { state };
                direct.update(&vec![0u8; length]);
                assert_eq!(
                    shift_zeros(state, length),
                    direct.state,
                    "state {state:#x}, length {length}"
                );
            }
        }
        let four_mib = 4 * 1024 * 1024;
        let zero_block = vec![0u8; 64 * 1024];
        let mut direct = Crc32c { state: 0xfeed_face };
        for _ in 0..(four_mib / zero_block.len()) {
            direct.update(&zero_block);
        }
        assert_eq!(shift_zeros(0xfeed_face, four_mib), direct.state);
    }

    /// Combining a frame CRC into a section CRC matches updating both
    /// directly, whether their start states match or differ.
    #[test]
    fn combine_payload_matches_direct_update() {
        let pairs = [
            (0x1111_2222u32, 0x1111_2222u32),
            (!0u32, !0u32),
            (0x1111_2222u32, 0x3333_4444u32),
            (0u32, 0x89ab_cdefu32),
            (0xfedc_ba98u32, 0u32),
        ];
        for (open_state, frame_state) in pairs {
            for length in LENGTHS {
                let payload = pattern(length, length.to_le_bytes()[0]);
                let open_pre = Crc32c { state: open_state };
                let frame_pre = Crc32c { state: frame_state };
                let mut frame_post = frame_pre.clone();
                frame_post.update(&payload);
                let mut expected = open_pre.clone();
                expected.update(&payload);
                let combined = combine_payload(&open_pre, &frame_pre, &frame_post, payload.len());
                assert_eq!(
                    combined.finish(),
                    expected.finish(),
                    "open {open_state:#x}, frame {frame_state:#x}, length {length}"
                );
            }
        }
    }
}
