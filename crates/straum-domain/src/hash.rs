//! The hash function behind Straum's maps: the codes a row's values get
//! on their way into a rollup, a bucket's cell index, and the physical
//! stream's pages and transactions. Each word of a key is folded into the
//! hash by one multiply, as the `foldhash` crate does; std's `SipHash`
//! was a fifth of a load. Each map takes a seed from std's random keys,
//! so values from the source can't be picked to collide without knowing
//! it.

use std::cell::Cell;
use std::collections::{HashMap, HashSet};
use std::hash::{BuildHasher, Hash, Hasher, RandomState};

/// From the fractional digits of pi, as `foldhash` takes them.
const MULTIPLE: u64 = 0x243f_6a88_85a3_08d3;
/// Odd step that advances a thread's seed for each new map.
const SEED_STEP: u64 = 0x9e37_79b9_7f4a_7c15;

thread_local! {
    static NEXT_SEED: Cell<u64> = Cell::new(RandomState::new().hash_one(MULTIPLE));
}

/// A `HashMap` hashed with [`Folded`].
pub type FastMap<Key, Value> = HashMap<Key, Value, Seeded>;
/// A `HashSet` hashed with [`Folded`].
pub type FastSet<Item> = HashSet<Item, Seeded>;

/// The room a map keeps however few entries it holds.
const KEPT_ROOM: usize = 128;

/// Gives back the room of `map` once it holds under a quarter of it. Half
/// the room stays free, so a map that comes and goes near the edge does
/// not shrink and grow each time.
pub(crate) fn give_back_room<Key: Eq + Hash, Value>(map: &mut FastMap<Key, Value>) {
    if map.capacity() > KEPT_ROOM && map.len() * 4 < map.capacity() {
        map.shrink_to(map.len() * 2);
    }
}

/// Whether `map` keeps no more room than [`give_back_room`] leaves it.
#[cfg(test)]
pub(crate) fn keeps_its_room<Key, Value>(map: &FastMap<Key, Value>) -> bool {
    map.capacity() <= KEPT_ROOM || map.len() * 4 >= map.capacity()
}

/// The seed of one map, from which each of its hashes starts.
#[derive(Debug)]
pub struct Seeded(u64);

impl Default for Seeded {
    fn default() -> Seeded {
        NEXT_SEED.with(|cell| {
            let seed = cell.get();
            cell.set(seed.wrapping_add(SEED_STEP));
            Seeded(seed)
        })
    }
}

impl BuildHasher for Seeded {
    type Hasher = Folded;

    fn build_hasher(&self) -> Folded {
        Folded(self.0)
    }
}

/// One hash being worked out: the seed with each word folded in.
pub struct Folded(u64);

/// The low and high halves of `left` times `right`, folded together.
#[expect(
    clippy::cast_possible_truncation,
    reason = "the product's low and high halves are each wanted"
)]
fn fold(left: u64, right: u64) -> u64 {
    let product = u128::from(left) * u128::from(right);
    (product as u64) ^ ((product >> 64) as u64)
}

impl Hasher for Folded {
    fn write(&mut self, bytes: &[u8]) {
        let (words, rest) = bytes.as_chunks::<8>();
        for &word in words {
            self.write_u64(u64::from_le_bytes(word));
        }
        if !rest.is_empty() {
            let mut last = [0; 8];
            last[..rest.len()].copy_from_slice(rest);
            // The length keeps "a" and "a\0" apart.
            self.write_u64(u64::from_le_bytes(last) ^ (rest.len() as u64) << 56);
        }
    }

    fn write_u8(&mut self, byte: u8) {
        self.write_u64(byte.into());
    }

    fn write_u16(&mut self, word: u16) {
        self.write_u64(word.into());
    }

    fn write_u32(&mut self, word: u32) {
        self.write_u64(word.into());
    }

    fn write_u64(&mut self, word: u64) {
        self.0 = fold(self.0 ^ word, MULTIPLE);
    }

    #[expect(
        clippy::cast_possible_truncation,
        reason = "both 64-bit halves of the 128-bit word are hashed"
    )]
    fn write_u128(&mut self, word: u128) {
        self.write_u64(word as u64);
        self.write_u64((word >> 64) as u64);
    }

    fn write_usize(&mut self, word: usize) {
        self.write_u64(word as u64);
    }

    fn write_i8(&mut self, byte: i8) {
        self.write_u8(byte.cast_unsigned());
    }

    fn write_i16(&mut self, word: i16) {
        self.write_u16(word.cast_unsigned());
    }

    fn write_i32(&mut self, word: i32) {
        self.write_u32(word.cast_unsigned());
    }

    fn write_i64(&mut self, word: i64) {
        self.write_u64(word.cast_unsigned());
    }

    fn write_i128(&mut self, word: i128) {
        self.write_u128(word.cast_unsigned());
    }

    fn write_isize(&mut self, word: isize) {
        self.write_usize(word.cast_unsigned());
    }

    fn finish(&self) -> u64 {
        // A last round, so the low bits hashbrown buckets by mix in the
        // high ones.
        fold(self.0, MULTIPLE).rotate_left(26)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hash_with<Item: Hash>(seeded: &Seeded, item: &Item) -> u64 {
        seeded.hash_one(item)
    }

    #[test]
    fn seeded_default_steps_distinct_seeds() {
        let first = Seeded::default();
        let second = Seeded::default();
        let third = Seeded::default();
        assert_ne!(first.0, second.0);
        assert_ne!(second.0, third.0);
        assert_eq!(second.0, first.0.wrapping_add(SEED_STEP));
        assert_eq!(third.0, second.0.wrapping_add(SEED_STEP));
    }

    #[test]
    fn folded_hashes_integers_strings_and_slices_deterministically() {
        let seeded = Seeded(0x1234_5678_9abc_def0);
        assert_eq!(hash_with(&seeded, &-7_i8), hash_with(&seeded, &-7_i8));
        assert_ne!(hash_with(&seeded, &-7_i8), hash_with(&seeded, &7_i8));
        assert_eq!(hash_with(&seeded, &-300_i16), hash_with(&seeded, &-300_i16));
        assert_ne!(hash_with(&seeded, &1_i16), hash_with(&seeded, &2_i16));
        assert_eq!(hash_with(&seeded, &-99_i32), hash_with(&seeded, &-99_i32));
        assert_ne!(hash_with(&seeded, &99_i32), hash_with(&seeded, &-99_i32));
        assert_eq!(hash_with(&seeded, &i64::MIN), hash_with(&seeded, &i64::MIN));
        assert_ne!(hash_with(&seeded, &i64::MIN), hash_with(&seeded, &i64::MAX));
        assert_eq!(
            hash_with(&seeded, &i128::MIN),
            hash_with(&seeded, &i128::MIN)
        );
        assert_ne!(
            hash_with(&seeded, &1_i128),
            hash_with(&seeded, &(1_i128 << 64))
        );
        assert_eq!(hash_with(&seeded, &-5_isize), hash_with(&seeded, &-5_isize));
        assert_ne!(hash_with(&seeded, &-5_isize), hash_with(&seeded, &5_isize));
        assert_eq!(hash_with(&seeded, &42_u16), hash_with(&seeded, &42_u16));
        assert_ne!(hash_with(&seeded, &42_u16), hash_with(&seeded, &43_u16));
        assert_eq!(
            hash_with(&seeded, &u128::MAX),
            hash_with(&seeded, &u128::MAX)
        );
        assert_ne!(
            hash_with(&seeded, &1_u128),
            hash_with(&seeded, &(1_u128 << 64))
        );
    }

    #[test]
    fn folded_separates_aligned_unaligned_slices_and_strings() {
        let seeded = Seeded(0xfeed_face_cafe_beef);
        let aligned: &[u8] = b"12345678";
        let unaligned: &[u8] = b"123456789";
        let empty: &[u8] = b"";
        let zeroes: &[u8] = b"\0\0\0\0\0\0\0\0";

        let mut direct_aligned = seeded.build_hasher();
        direct_aligned.write(aligned);
        let mut direct_empty = seeded.build_hasher();
        direct_empty.write(empty);
        let mut direct_zeroes = seeded.build_hasher();
        direct_zeroes.write(zeroes);
        let mut direct_a = seeded.build_hasher();
        direct_a.write(b"a");
        let mut direct_a_nul = seeded.build_hasher();
        direct_a_nul.write(b"a\0");

        assert_ne!(direct_empty.finish(), direct_zeroes.finish());
        assert_ne!(direct_a.finish(), direct_a_nul.finish());
        assert_ne!(hash_with(&seeded, &aligned), hash_with(&seeded, &unaligned));

        assert_ne!(
            hash_with(&seeded, &("ab", "c")),
            hash_with(&seeded, &("a", "bc"))
        );
        assert_ne!(hash_with(&seeded, &"a"), hash_with(&seeded, &"a\0"));
        assert_ne!(
            hash_with(&seeded, &("12345678", "")),
            hash_with(&seeded, &("", "12345678"))
        );
        assert_eq!(
            hash_with(&seeded, &"1234567890abcdef"),
            hash_with(&seeded, &"1234567890abcdef")
        );
    }
}
