//! CRC-32C (Castagnoli), the CRC of iSCSI and ext4: the reflected
//! polynomial 0x82F63B78, with 0xFFFFFFFF as the start value and the final
//! XOR. It is our own safe code (ADR-0026). Each step reads eight bytes
//! through eight tables ("slicing-by-8"). The compiler builds the tables
//! from the polynomial.

/// The reflected polynomial of CRC-32C.
const POLYNOMIAL: u32 = 0x82F6_3B78;

/// Table 0 gives the CRC step of one byte. Table k gives the step of one
/// byte that k zero bytes follow.
const TABLES: [[u32; 256]; 8] = tables();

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

fn lookup(table: usize, byte: u8) -> u32 {
    TABLES[table][usize::from(byte)]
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
        for block in blocks {
            let low = (state ^ u32::from_le_bytes([block[0], block[1], block[2], block[3]]))
                .to_le_bytes();
            state = lookup(7, low[0])
                ^ lookup(6, low[1])
                ^ lookup(5, low[2])
                ^ lookup(4, low[3])
                ^ lookup(3, block[4])
                ^ lookup(2, block[5])
                ^ lookup(1, block[6])
                ^ lookup(0, block[7]);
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
    use super::{TABLES, tables};

    /// The compiler builds `TABLES` before any test runs. This call builds
    /// them again at run time, so that a coverage run sees each line.
    #[test]
    fn the_tables_build_the_same_at_run_time() {
        assert_eq!(tables(), TABLES);
    }
}
