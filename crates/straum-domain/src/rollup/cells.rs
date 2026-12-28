//! The cells of one bucket, side by side. A cell is one distinct rollup
//! key: its key codes, its row count and one entry in each cell state.
//! A row finds its cell through the index and adds to its entries; a
//! whole cell's entries move in or out of a bound cell at once.

use crate::column::{Counts, grow};
use crate::direction::Direction;
use crate::index::{Index, Keys};

use super::state::State;
use super::{InputIndex, PartIndex};

/// Smallest index size that [`Cells::shrink_if_sparse`] shrinks.
const MIN_SHRINK_SLOTS: usize = 64;

/// The cells of one bucket, side by side: cell `c` has key
/// `keys[c * key_parts..][..key_parts]`, `rows[c]` rows and entry `c` of
/// each state, so an ask reads each measure's states as one flat run.
#[derive(Debug)]
pub(crate) struct Cells {
    /// Codes in one cell's key: the rollup key's parts.
    pub(super) key_parts: usize,
    pub(super) index: Index,
    pub(super) keys: Vec<u32>,
    pub(super) rows: Counts,
    /// One per input, in [`super::Rollup`] input order.
    pub(super) states: Vec<State>,
}

/// Where the cell of a key lies in its bucket, and whether it was made
/// just now.
#[derive(Debug, Clone, Copy)]
pub(super) struct CellEntry {
    pub(super) position: usize,
    pub(super) new: bool,
}

impl Cells {
    /// No cells yet, with a state per input of these kinds.
    pub(super) fn new(key_parts: usize, states: Vec<State>) -> Cells {
        Cells {
            key_parts,
            index: Index::default(),
            keys: Vec::new(),
            rows: Counts::Zero(0),
            states,
        }
    }

    /// As [`Cells::new`], with room for `cells` cells in the index, the
    /// keys and the rows. Each cell holds rows, so the rows start in a
    /// column of their own.
    pub(super) fn with_room(key_parts: usize, states: Vec<State>, cells: usize) -> Cells {
        Cells {
            key_parts,
            index: Index::with_room(cells),
            keys: Vec::with_capacity(cells * key_parts),
            rows: Counts::U8(Vec::with_capacity(cells)),
            states,
        }
    }

    fn keys(&self) -> Keys<'_> {
        Keys {
            codes: &self.keys,
            codes_per_key: self.key_parts,
        }
    }

    /// The position of the cell with `key`.
    pub(crate) fn find(&self, key: &[u32]) -> Option<usize> {
        self.index.get(key, self.keys())
    }

    /// How many cells the bucket holds.
    pub(crate) fn len(&self) -> usize {
        self.rows.len()
    }

    /// Whether the bucket holds no cell.
    pub(crate) fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// The key codes of `cell`.
    pub(crate) fn key(&self, cell: usize) -> &[u32] {
        &self.keys[cell * self.key_parts..][..self.key_parts]
    }

    /// The code of one part of `cell`'s key.
    pub(crate) fn code(&self, cell: usize, part: PartIndex) -> u32 {
        self.keys[cell * self.key_parts + part.0]
    }

    /// Each cell's row count.
    pub(crate) fn rows(&self) -> &Counts {
        &self.rows
    }

    /// The states of one input column.
    pub(crate) fn state(&self, input: InputIndex) -> &State {
        &self.states[input.0]
    }

    /// Folds cell `source_cell` of `source`, a bucket of a rollup with the
    /// same inputs, into `cell`, or takes it back out.
    pub(super) fn shift(
        &mut self,
        cell: usize,
        source: &Cells,
        source_cell: usize,
        direction: Direction,
    ) {
        self.rows
            .shift(cell, source.rows.get(source_cell), direction);
        for (destination, source) in self.states.iter_mut().zip(&source.states) {
            destination.shift_from(cell, source, source_cell, direction);
        }
    }

    /// The position of the cell with `key`, made empty if it's new, and
    /// whether it is.
    pub(super) fn entry(&mut self, key: &[u32]) -> CellEntry {
        if let Some(position) = self.index.get(key, self.keys()) {
            return CellEntry {
                position,
                new: false,
            };
        }
        let cell = self.len();
        grow(&mut self.keys, self.key_parts);
        self.keys.extend_from_slice(key);
        self.rows.push();
        for state in &mut self.states {
            state.push();
        }
        let keys = Keys {
            codes: &self.keys,
            codes_per_key: self.key_parts,
        };
        self.index.insert(cell, keys);
        CellEntry {
            position: cell,
            new: true,
        }
    }

    /// Gives each key part with a map the codes it maps to, then indexes
    /// the cells again, since their keys hash anew.
    pub(super) fn recode(&mut self, maps: &[Option<Vec<u32>>]) {
        if self.key_parts == 0 {
            // No codes to change, and no chunk of length zero.
            return;
        }
        for key in self.keys.chunks_exact_mut(self.key_parts) {
            for (code, map) in key.iter_mut().zip(maps) {
                if let Some(map) = map {
                    *code = map[*code as usize];
                }
            }
        }
        self.reindex();
    }

    /// Indexes the cells anew, in as few slots as they need.
    fn reindex(&mut self) {
        self.index = Index::with_room(self.len());
        for cell in 0..self.len() {
            let keys = Keys {
                codes: &self.keys,
                codes_per_key: self.key_parts,
            };
            self.index.insert(cell, keys);
        }
    }

    /// Gives back the room of cells gone once they leave most of it
    /// empty: at an eighth of the index's slots taken.
    // Indexed anew, the cells take between three eighths and three
    // quarters of the slots, so the next rebuild waits for two thirds of
    // them to go, and a cell that comes and goes at the edge rebuilds
    // once. A half would put the edge where a rebuild lands, and rebuild
    // at every cell that goes.
    fn shrink_if_sparse(&mut self) {
        if self.is_empty()
            || self.index.slots() <= MIN_SHRINK_SLOTS
            || self.len() * 8 > self.index.slots()
        {
            return;
        }
        self.reindex();
        self.keys.shrink_to_fit();
        self.rows.shrink_to_fit();
        for state in &mut self.states {
            state.shrink_to_fit();
        }
    }

    /// Drops `cell`, the last cell taking its place.
    pub(super) fn swap_remove(&mut self, cell: usize) {
        let last = self.len() - 1;
        let key_parts = self.key_parts;
        let keys = Keys {
            codes: &self.keys,
            codes_per_key: key_parts,
        };
        self.index.remove(cell, keys);
        if cell != last {
            self.index.moved(last, cell, keys);
            self.keys
                .copy_within(last * key_parts..(last + 1) * key_parts, cell * key_parts);
        }
        self.keys.truncate(last * key_parts);
        self.rows.swap_remove(cell);
        for state in &mut self.states {
            state.swap_remove(cell);
        }
        self.shrink_if_sparse();
    }
}

#[cfg(test)]
mod tests {
    use crate::value::Datum;

    use super::super::state::StateKind;
    use super::*;

    /// Reindexing empty, small and large buckets preserves every key and
    /// its row count.
    #[test]
    fn reindex_preserves_cells_across_sizes() {
        for count in [0_u32, 1, 3, 200] {
            let mut cells = Cells::new(1, vec![State::with_room(StateKind::Sum, 0)]);
            for code in 0..count {
                let entry = cells.entry(&[code]);
                assert!(entry.new);
                cells.rows.add(entry.position, u64::from(code) + 1);
                cells.states[0].add(entry.position, &Datum::Int(i64::from(code)));
            }
            let map: Vec<u32> = (0..count).map(|code| code + 10).collect();
            cells.recode(&[Some(map)]);
            assert_eq!(cells.len(), count as usize);
            for code in 0..count {
                let position = cells.find(&[code + 10]).expect("recoded key exists");
                assert_eq!(cells.rows.get(position), u64::from(code) + 1);
            }
            if count == 200 {
                // Remove most cells to trigger `shrink_if_sparse`.
                for code in 0..180_u32 {
                    let position = cells.find(&[code + 10]).expect("key exists");
                    cells.swap_remove(position);
                }
                assert_eq!(cells.len(), 20);
                for code in 180..200_u32 {
                    let position = cells.find(&[code + 10]).expect("kept key exists");
                    assert_eq!(cells.rows.get(position), u64::from(code) + 1);
                }
            }
        }
    }

    #[test]
    fn shrink_if_sparse_keeps_small_index_below_floor() {
        let mut small = Cells::new(1, vec![State::with_room(StateKind::Count, 0)]);
        for code in 0..10_u32 {
            let entry = small.entry(&[code]);
            assert!(entry.new);
            small.rows.add(entry.position, 1);
        }
        let slots_before = small.index.slots();
        assert!(slots_before <= MIN_SHRINK_SLOTS);
        for code in 0..9_u32 {
            let position = small.find(&[code]).expect("key exists");
            small.swap_remove(position);
        }
        assert_eq!(small.len(), 1);
        assert_eq!(small.index.slots(), slots_before);
        assert!(small.find(&[9]).is_some());

        let mut large = Cells::new(1, vec![State::with_room(StateKind::Count, 0)]);
        for code in 0..100_u32 {
            let entry = large.entry(&[code]);
            assert!(entry.new);
            large.rows.add(entry.position, 1);
        }
        let large_before = large.index.slots();
        assert!(large_before > MIN_SHRINK_SLOTS);
        for code in 0..90_u32 {
            let position = large.find(&[code]).expect("key exists");
            large.swap_remove(position);
        }
        assert_eq!(large.len(), 10);
        assert!(large.index.slots() < large_before);
        for code in 90..100_u32 {
            assert!(large.find(&[code]).is_some());
        }
    }
}
