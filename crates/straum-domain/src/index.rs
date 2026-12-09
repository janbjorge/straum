//! Finds a cell of a bucket by its key. A bucket keeps its cells side by
//! side in columns; this index maps a cell key (a few codes) to the
//! cell's place among them. A row added looks its cell up here, a new cell
//! is put in, and a removed cell's place is taken by the last one.

use std::hash::{BuildHasher, Hasher};

use crate::hash::Seeded;

/// No cell.
const EMPTY: u32 = u32::MAX;

/// The keys of a bucket's cells, end to end, `codes_per_key` codes each.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Keys<'bucket> {
    // Borrowed from the bucket, which keeps every key once.
    pub(crate) codes: &'bucket [u32],
    pub(crate) codes_per_key: usize,
}

impl<'bucket> Keys<'bucket> {
    /// The key of the cell at `cell`.
    pub(crate) fn of(self, cell: usize) -> &'bucket [u32] {
        &self.codes[cell * self.codes_per_key..][..self.codes_per_key]
    }
}

/// Open addressing over the cells' places: a slot holds a cell's place,
/// and the key column says whose it is. A map from keys would hold every
/// key a second time, each in an allocation of its own behind a pointer
/// four times its size.
#[derive(Debug, Default)]
pub(crate) struct Index {
    /// None, or a power of two of them, at most three quarters taken: a
    /// key looked for goes from its home slot on until it or no cell.
    slots: Vec<u32>,
    seed: Seeded,
}

/// Whether two keys of a bucket are one. Compared as slices, two or three
/// codes are a call.
fn same(left: &[u32], right: &[u32]) -> bool {
    for (left_code, right_code) in left.iter().zip(right) {
        if left_code != right_code {
            return false;
        }
    }
    true
}

/// The result of probing for a key in [`Index`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Probe {
    /// Found an existing cell at this position.
    Found(usize),
    /// Not found; an empty slot ready to hold the key if the index does
    /// not grow.
    Empty(usize),
    /// The index holds no slots yet.
    Unallocated,
}

impl Index {
    fn home(&self, key: &[u32]) -> usize {
        // Pack pairs of codes into u64 so each multiply mixes two codes.
        let mut hasher = self.seed.build_hasher();
        let (pairs, rest) = key.as_chunks::<2>();
        for &[first, second] in pairs {
            hasher.write_u64(u64::from(first) | (u64::from(second) << 32));
        }
        if let [last] = *rest {
            hasher.write_u32(last);
        }
        #[expect(
            clippy::cast_possible_truncation,
            reason = "the mask keeps only low bits"
        )]
        let hash = hasher.finish() as usize;
        hash & (self.slots.len() - 1)
    }

    fn next(&self, slot: usize) -> usize {
        (slot + 1) & (self.slots.len() - 1)
    }

    /// No cells yet, with slots for `cells` cells.
    pub(crate) fn with_room(cells: usize) -> Index {
        if cells == 0 {
            return Index::default();
        }
        let mut slots = 4;
        while slots * 3 < cells * 4 {
            slots *= 2;
        }
        Index {
            slots: vec![EMPTY; slots],
            seed: Seeded::default(),
        }
    }

    /// How many slots the index holds, taken or not.
    pub(crate) fn slots(&self) -> usize {
        self.slots.len()
    }

    /// Probes for `key`, returning its cell position or the empty slot
    /// where a new cell with `key` fits if the index does not grow.
    pub(crate) fn find_slot(&self, key: &[u32], keys: Keys<'_>) -> Probe {
        if self.slots.is_empty() {
            return Probe::Unallocated;
        }
        let mut slot = self.home(key);
        loop {
            match self.slots[slot] {
                EMPTY => return Probe::Empty(slot),
                cell if same(keys.of(cell as usize), key) => return Probe::Found(cell as usize),
                _ => slot = self.next(slot),
            }
        }
    }

    /// The place of the cell with `key`, if any cell has it.
    pub(crate) fn get(&self, key: &[u32], keys: Keys<'_>) -> Option<usize> {
        match self.find_slot(key, keys) {
            Probe::Found(cell) => Some(cell),
            Probe::Empty(_) | Probe::Unallocated => None,
        }
    }

    /// Takes in the newest cell, the one at `cell`, whose key no other
    /// holds. Uses `empty_slot` from a prior [`Index::find_slot`] probe
    /// when the index does not grow.
    pub(crate) fn place_at(&mut self, cell: usize, empty_slot: Option<usize>, keys: Keys<'_>) {
        if (cell + 1) * 4 > self.slots.len() * 3 {
            self.slots = vec![EMPTY; (self.slots.len() * 2).max(4)];
            for held in 0..cell {
                self.place(held, keys);
            }
            self.place(cell, keys);
            return;
        }
        if let Some(slot) = empty_slot {
            self.slots[slot] =
                u32::try_from(cell).expect("a bucket's cells are counted in four bytes");
        } else {
            self.place(cell, keys);
        }
    }

    /// Takes in the newest cell, the one at `cell`, whose key no other
    /// holds.
    pub(crate) fn insert(&mut self, cell: usize, keys: Keys<'_>) {
        self.place_at(cell, None, keys);
    }

    fn place(&mut self, cell: usize, keys: Keys<'_>) {
        let mut slot = self.home(keys.of(cell));
        while self.slots[slot] != EMPTY {
            slot = self.next(slot);
        }
        self.slots[slot] = u32::try_from(cell).expect("a bucket's cells are counted in four bytes");
    }

    fn slot_of(&self, cell: usize, keys: Keys<'_>) -> usize {
        let mut slot = self.home(keys.of(cell));
        while self.slots[slot] as usize != cell {
            slot = self.next(slot);
        }
        slot
    }

    /// Forgets the cell at `cell`, whose key is still among `keys`.
    pub(crate) fn remove(&mut self, cell: usize, keys: Keys<'_>) {
        let mask = self.slots.len() - 1;
        let mut hole = self.slot_of(cell, keys);
        let mut slot = self.next(hole);
        // A cell is looked for from its home on, so none may lie past an
        // empty slot: each that the hole would cut off moves into it.
        while self.slots[slot] != EMPTY {
            let home_slot = self.home(keys.of(self.slots[slot] as usize));
            if slot.wrapping_sub(home_slot) & mask >= slot.wrapping_sub(hole) & mask {
                self.slots[hole] = self.slots[slot];
                hole = slot;
            }
            slot = self.next(slot);
        }
        self.slots[hole] = EMPTY;
    }

    /// The cell at `from` lies at `to` from now on.
    pub(crate) fn moved(&mut self, from: usize, to: usize, keys: Keys<'_>) {
        let slot = self.slot_of(from, keys);
        self.slots[slot] = u32::try_from(to).expect("less than `from`");
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::*;

    use crate::test_rng::Rng;

    /// A key of `codes_per_key` codes, each below `values`.
    fn key_below(rng: &mut Rng, codes_per_key: usize, values: usize) -> Vec<u32> {
        let mut key = Vec::with_capacity(codes_per_key);
        for _ in 0..codes_per_key {
            key.push(u32::try_from(rng.position_below(values)).expect("codes fit u32"));
        }
        key
    }

    /// A bucket's keys and their index, beside a map from key to place.
    struct Followed {
        codes_per_key: usize,
        index: Index,
        codes: Vec<u32>,
        held: HashMap<Vec<u32>, usize>,
    }

    impl Followed {
        fn keys(&self) -> Keys<'_> {
            Keys {
                codes: &self.codes,
                codes_per_key: self.codes_per_key,
            }
        }

        /// A new cell takes the next place.
        fn arrive(&mut self, key: Vec<u32>) {
            let cell = self.held.len();
            self.codes.extend(&key);
            let keys = Keys {
                codes: &self.codes,
                codes_per_key: self.codes_per_key,
            };
            self.index.insert(cell, keys);
            self.held.insert(key, cell);
        }

        /// The cell at `cell` leaves, and the last cell takes its place.
        fn leave(&mut self, key: &[u32], cell: usize) {
            let codes_per_key = self.codes_per_key;
            let last = self.held.len() - 1;
            let keys = Keys {
                codes: &self.codes,
                codes_per_key,
            };
            self.index.remove(cell, keys);
            self.held.remove(key);
            if cell != last {
                self.index.moved(last, cell, keys);
                let moved = self
                    .held
                    .get_mut(keys.of(last))
                    .expect("the last key is held");
                *moved = cell;
                let last_codes = last * codes_per_key..(last + 1) * codes_per_key;
                self.codes.copy_within(last_codes, cell * codes_per_key);
            }
            self.codes.truncate(last * codes_per_key);
        }
    }

    /// Cells come and go as a bucket's do, the last taking the place of
    /// one that leaves, against a map from key to place: every key held
    /// is found where it lies, and no other is found at all.
    #[test]
    fn places_follow_a_map_as_cells_come_and_go() {
        for (codes_per_key, values) in [(1, 40), (1, 3_000), (3, 6), (0, 1)] {
            let mut rng = Rng::new(3);
            let mut followed = Followed {
                codes_per_key,
                index: Index::default(),
                codes: Vec::new(),
                held: HashMap::new(),
            };
            for step in 0..20_000 {
                let at = format!("{codes_per_key} codes of {values}, step {step}");
                let key = key_below(&mut rng, codes_per_key, values);
                let found = followed.index.get(&key, followed.keys());
                let place = followed.held.get(&key).copied();
                assert_eq!(found, place, "{at}");
                // More come than go until most keys are held, then as many.
                let arrives = rng.position_below(100) < if step < 8_000 { 70 } else { 45 };
                match (place, arrives) {
                    (None, true) => followed.arrive(key),
                    (Some(cell), false) => followed.leave(&key, cell),
                    _ => {}
                }
                if step % 997 == 0 {
                    for (key, &cell) in &followed.held {
                        let found = followed.index.get(key, followed.keys());
                        assert_eq!(found, Some(cell), "{at}: {key:?}");
                    }
                }
            }
            // At most three quarters of the slots are taken.
            assert!(followed.held.len() * 4 <= followed.index.slots.len() * 3);
        }
    }

    #[test]
    fn with_room_zero_is_empty_and_find_slot_place_at_handles_multi_part_keys() {
        let empty = Index::with_room(0);
        assert_eq!(empty.slots(), 0);
        let no_keys = Keys {
            codes: &[],
            codes_per_key: 1,
        };
        assert!(matches!(empty.find_slot(&[1], no_keys), Probe::Unallocated));

        for codes_per_key in [1_usize, 2, 3, 4] {
            let mut index = Index::with_room(0);
            let mut codes = Vec::new();
            let total = 40_u32;
            for item in 0..total {
                let mut key = Vec::with_capacity(codes_per_key);
                for part in 0..codes_per_key {
                    key.push(item * 7 + u32::try_from(part).expect("small part"));
                }
                let keys = Keys {
                    codes: &codes,
                    codes_per_key,
                };
                let hint = match index.find_slot(&key, keys) {
                    Probe::Found(_) => panic!("fresh key was already present"),
                    Probe::Empty(slot) => Some(slot),
                    Probe::Unallocated => None,
                };
                let cell = item as usize;
                codes.extend_from_slice(&key);
                let keys = Keys {
                    codes: &codes,
                    codes_per_key,
                };
                index.place_at(cell, hint, keys);
            }
            let keys = Keys {
                codes: &codes,
                codes_per_key,
            };
            for item in 0..total {
                let mut key = Vec::with_capacity(codes_per_key);
                for part in 0..codes_per_key {
                    key.push(item * 7 + u32::try_from(part).expect("small part"));
                }
                assert!(matches!(
                    index.find_slot(&key, keys),
                    Probe::Found(found) if found == item as usize
                ));
                assert_eq!(index.get(&key, keys), Some(item as usize));
            }
            let missing = vec![u32::MAX; codes_per_key];
            assert!(matches!(index.find_slot(&missing, keys), Probe::Empty(_)));
            assert_eq!(index.get(&missing, keys), None);
        }
    }
}
