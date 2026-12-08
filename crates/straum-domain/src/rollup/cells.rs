//! The cells of one bucket, side by side. A cell is one distinct rollup
//! key: its key codes, its row count and one entry in each cell state.
//! A row finds its cell through the index and adds to its entries; a
//! whole cell's entries move in or out of a bound cell at once.

use crate::column::{Counts, grow};
use crate::index::{Index, Keys};

use super::state::{CellRows, State};
use super::{InputIndex, PartIndex};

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
    pub(super) fn find(&self, key: &[u32]) -> Option<usize> {
        self.index.get(key, self.keys())
    }

    /// How many cells the bucket holds.
    pub(crate) fn len(&self) -> usize {
        self.rows.len()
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

    /// The states of every input column, in the rollup's input order.
    pub(crate) fn states(&self) -> &[State] {
        &self.states
    }

    fn same_kinds(&self, source: &[State]) -> bool {
        if self.states.len() != source.len() {
            return false;
        }
        for (destination, source) in self.states.iter().zip(source) {
            if !destination.same_kind(source) {
                return false;
            }
        }
        true
    }

    /// Folds cell `source_cell` of `source`, which holds `count` rows,
    /// into `cell`. False when the columns differ.
    pub(super) fn absorb(
        &mut self,
        cell: usize,
        count: u64,
        source: &[State],
        source_cell: usize,
    ) -> bool {
        if !self.same_kinds(source) {
            return false;
        }
        self.rows.add(cell, count);
        for (destination, source) in self.states.iter_mut().zip(source) {
            destination.add_from(cell, source, source_cell);
        }
        true
    }

    /// Takes cell `source_cell` of `source`, which holds `count` rows,
    /// back out of `cell`. False when it was never there, and the cell is
    /// left as it was.
    pub(super) fn release(
        &mut self,
        cell: usize,
        count: u64,
        source: &[State],
        source_cell: usize,
    ) -> bool {
        let rows = self.rows.get(cell);
        if rows < count || source.len() != self.states.len() {
            return false;
        }
        let held = CellRows {
            position: cell,
            rows,
        };
        let given = CellRows {
            position: source_cell,
            rows: count,
        };
        for (source, destination) in source.iter().zip(&self.states) {
            if !destination.covers(held, source, given) {
                return false;
            }
        }
        self.rows.sub(cell, count);
        for (destination, source) in self.states.iter_mut().zip(source) {
            destination.sub_from(cell, source, source_cell);
        }
        true
    }

    /// The position of the cell with `key`, made empty if it's new, and
    /// whether it is.
    pub(super) fn entry(&mut self, key: &[u32]) -> CellEntry {
        if let Some(position) = self.find(key) {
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
        if self.len() * 8 > self.index.slots() {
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

    /// One cell of key 7, whose count and sum read `values`.
    fn cell_of(values: &[Datum]) -> Cells {
        let states = vec![
            State::with_room(StateKind::Count, 0),
            State::with_room(StateKind::Sum, 0),
        ];
        let mut cells = Cells::new(1, states);
        let entry = cells.entry(&[7]);
        assert!(entry.new && entry.position == 0);
        for value in values {
            cells.rows.add(entry.position, 1);
            for state in &mut cells.states {
                state.add(entry.position, value);
            }
        }
        cells
    }

    /// The cell's rows, and the nulls among them its count column holds.
    #[derive(Debug, PartialEq)]
    struct Held {
        rows: u64,
        nulls: u64,
    }

    fn held(cells: &Cells) -> Held {
        let State::Count { nulls } = &cells.states[0] else {
            panic!("the first state counts");
        };
        Held {
            rows: cells.rows.get(0),
            nulls: nulls.get(0),
        }
    }

    /// A cell gives back only a cell it holds: as many rows, as many of
    /// them null in each column a count or a sum reads, and as many not.
    /// A store never asks for more, so this is asked here.
    #[test]
    fn a_cell_gives_back_only_what_it_holds() {
        let kept = [Datum::Int(4), Datum::Int(9), Datum::Null];
        for (others, gives) in [
            // More nulls than the one it holds, and more values than two.
            (&[Datum::Null, Datum::Null][..], false),
            (&[Datum::Int(4), Datum::Int(9), Datum::Int(1)], false),
            (&[Datum::Int(4), Datum::Null, Datum::Null], false),
            (&[Datum::Int(9), Datum::Null], true),
            (&[Datum::Int(4)], true),
            (&kept, true),
        ] {
            let mut cells = cell_of(&kept);
            let other = cell_of(others);
            let before = held(&cells);
            let count = others.len() as u64;
            assert_eq!(
                cells.release(0, count, &other.states, 0),
                gives,
                "{others:?}"
            );
            let left = if gives {
                before.rows - count
            } else {
                before.rows
            };
            assert_eq!(cells.rows.get(0), left, "{others:?}");
            // What it gave it takes in again, and is as it was either way.
            assert!(!gives || cells.absorb(0, count, &other.states, 0));
            assert_eq!(held(&cells), before, "{others:?}");
        }
    }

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
}
