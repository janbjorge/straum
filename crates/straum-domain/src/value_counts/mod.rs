//! One cell's count per value, which a min, max or percentile keeps so
//! that a removed end reveals the next one. A row adds one to its value's
//! count here and a removed row takes one away; an ask reads the least and
//! greatest value, or every value for a percentile. Values repeat little
//! inside a cell, so these counts are most of what a view with a min or
//! max holds, and a cell keeps each in the fewest bytes its values need.

mod records;
#[cfg(test)]
mod tests;

use std::collections::{BTreeMap, btree_map};
use std::mem;

use crate::direction::Direction;

use records::{
    Placement, Records, Search, Taken, Widths, byte, count_width, put, record, runs_into, settled,
    signed_width, take, write,
};

/// Bytes of records a cell holds in itself, where a run's pointer would
/// be. Nearly two thirds of the taxi cells hold no more.
const INLINE: usize = 28;

/// Ahead of a cell's own records: how many, a value's width, a count's.
const CELL_HEADER: usize = 3;

/// Ahead of a run's records: a value's width, a count's, how many records
/// in two bytes, and the base in eight.
const RUN_HEADER: usize = 12;

/// Most bytes in one run. Adding a value moves half the run on average,
/// which at this many costs about what finding the run among others does.
const RUN_MAX_BYTES: usize = 4 << 10;

/// Most values of a cell folded in or checked one at a time, not by a merge.
const MERGE_MIN: usize = 8;

/// One value a min or max column holds, and how many rows hold it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) struct ValueCount {
    pub(crate) value: i64,
    pub(crate) count: u64,
}

/// One cell's count per value, ascending by value. A record is a value
/// less its run's base, in as many bytes as the widest of the run takes,
/// then the value's count less one likewise: three fares seen once take
/// two bytes each, where a pair of integers took 16. The widths are fixed
/// within a run, so a value is found by halving, and a value or a count
/// too wide for its run has the run encoded anew.
#[derive(Debug, Clone)]
pub(crate) enum ValueCounts {
    /// Few values, in the cell itself behind [`CELL_HEADER`], their base
    /// zero.
    Inline([u8; CELL_HEADER + INLINE]),
    /// [`RUN_HEADER`], then the records.
    Run(Vec<u8>),
    /// Runs of at most [`RUN_MAX_BYTES`]. A run holds the values from its
    /// key up to the next run's, and the first those below every key too.
    Runs(BTreeMap<i64, Vec<u8>>),
}

/// The least and greatest value a cell holds: `i64::MAX` and `i64::MIN`
/// when it holds none, which any min or max passes over.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Ends {
    pub(crate) least: i64,
    pub(crate) greatest: i64,
}

// A column of these is a third of what a min or max holds beside its runs.
const _: () = assert!(mem::size_of::<ValueCounts>() == 32);

impl ValueCounts {
    /// A cell that counts no value.
    pub(crate) const EMPTY: ValueCounts = ValueCounts::Inline({
        let mut cell = [0; CELL_HEADER + INLINE];
        cell[1] = 1;
        cell
    });

    /// Whether this cell holds no value.
    pub(crate) fn is_empty(&self) -> bool {
        matches!(self, ValueCounts::Inline(cell) if cell[0] == 0)
    }

    /// The counts of `entries`, which ascend by value, each counted once
    /// at least.
    pub(crate) fn from_ascending(entries: &[ValueCount]) -> ValueCounts {
        let (Some(least), Some(greatest)) = (entries.first(), entries.last()) else {
            return ValueCounts::EMPTY;
        };
        let widths = Widths {
            value: signed_width(least.value).max(signed_width(greatest.value)),
            count: count_width(entries),
        };
        let size = widths.size();
        if entries.len() * size <= INLINE {
            let mut cell = [0; CELL_HEADER + INLINE];
            cell[..CELL_HEADER].copy_from_slice(&[
                byte(entries.len()),
                byte(widths.value),
                byte(widths.count),
            ]);
            for (position, entry) in entries.iter().enumerate() {
                let at = CELL_HEADER + position * size;
                record(&mut cell, at, widths, entry.value, entry.count);
            }
            return ValueCounts::Inline(cell);
        }
        let mut runs = BTreeMap::new();
        runs_into(entries, &mut runs);
        if runs.len() > 1 {
            return ValueCounts::Runs(runs);
        }
        let (_, run) = runs.pop_first().expect("entries make a run");
        ValueCounts::Run(run)
    }

    /// Counts `count` more of `value`, `count` above zero.
    pub(crate) fn add(&mut self, value: i64, count: u64) {
        match self {
            ValueCounts::Inline(cell) => {
                if let Some(moved) = add_in_cell(cell, value, count) {
                    *self = moved;
                }
            }
            ValueCounts::Run(run) => {
                if !put(run, value, count) {
                    *self = ValueCounts::from_ascending(&Records::of(run).with(value, count));
                }
            }
            ValueCounts::Runs(runs) => {
                let (key, fits) = if let Some((&key, run)) = runs.range_mut(..=value).next_back() {
                    (key, put(run, value, count))
                } else {
                    let (&key, run) = runs.iter_mut().next().expect("runs hold a run");
                    (key, put(run, value, count))
                };
                if !fits {
                    let run = runs.remove(&key).expect("its key");
                    runs_into(&Records::of(&run).with(value, count), runs);
                }
            }
        }
    }

    /// Takes `count` of `value` back out. False, with nothing taken, when
    /// fewer are held.
    pub(crate) fn sub(&mut self, value: i64, count: u64) -> bool {
        match self {
            ValueCounts::Inline(cell) => match sub_in_cell(cell, value, count) {
                Taken::TooFew => return false,
                Taken::Some => {}
                // Empty, the cell forgets the widths its values had.
                Taken::Last => *self = ValueCounts::EMPTY,
            },
            ValueCounts::Run(run) => match take(run, value, count) {
                Taken::TooFew => return false,
                Taken::Some => {}
                Taken::Last => {
                    if let Some(moved) = settled(run) {
                        *self = moved;
                    }
                }
            },
            ValueCounts::Runs(runs) => {
                let (key, taken, empty) =
                    if let Some((&key, run)) = runs.range_mut(..=value).next_back() {
                        take_in_run(key, run, value, count)
                    } else {
                        let (&key, run) = runs.iter_mut().next().expect("runs hold a run");
                        take_in_run(key, run, value, count)
                    };
                if taken == Taken::TooFew {
                    return false;
                }
                if empty {
                    runs.remove(&key);
                }
                // One run stands without a tree.
                if taken == Taken::Last && runs.len() == 1 {
                    let (_, mut run) = runs.pop_first().expect("a run is left");
                    *self = match settled(&mut run) {
                        Some(moved) => moved,
                        None => ValueCounts::Run(run),
                    };
                }
            }
        }
        true
    }

    /// Counts every value of `other` here too.
    pub(crate) fn add_counts(&mut self, other: &ValueCounts) {
        if self.is_empty() {
            *self = other.clone();
            return;
        }
        if other.len() <= MERGE_MIN {
            for entry in other.iter() {
                self.add(entry.value, entry.count);
            }
            return;
        }
        // One pass over both cells and one encode, not a search and a shift for each value.
        let mut merged = Vec::with_capacity(self.len() + other.len());
        let (mut ours, mut theirs) = (self.iter().peekable(), other.iter().peekable());
        loop {
            let (our, their) = (ours.peek().copied(), theirs.peek().copied());
            let entry = match (our, their) {
                (Some(our), Some(their)) if our.value == their.value => {
                    ours.next();
                    theirs.next();
                    ValueCount {
                        value: our.value,
                        count: our.count + their.count,
                    }
                }
                (Some(our), Some(their)) if our.value < their.value => {
                    ours.next();
                    our
                }
                (Some(our), None) => {
                    ours.next();
                    our
                }
                (_, Some(their)) => {
                    theirs.next();
                    their
                }
                (None, None) => break,
            };
            merged.push(entry);
        }
        *self = ValueCounts::from_ascending(&merged);
    }

    /// Takes out what [`ValueCounts::covers`] found held.
    pub(crate) fn sub_counts(&mut self, other: &ValueCounts) {
        for entry in other.iter() {
            let held = self.sub(entry.value, entry.count);
            assert!(held, "covers checked");
        }
    }

    /// Counts every value of `other` here too, or takes them out, which
    /// [`ValueCounts::covers`] found held.
    pub(crate) fn shift_counts(&mut self, other: &ValueCounts, direction: Direction) {
        match direction {
            Direction::Add => self.add_counts(other),
            Direction::Remove => self.sub_counts(other),
        }
    }

    /// Whether this cell holds each value of `other` at least as often.
    pub(crate) fn covers(&self, other: &ValueCounts) -> bool {
        // A search for each value is quicker while `other` is small next to `self`.
        if other.len() <= MERGE_MIN || other.len() * 8 < self.len() {
            for entry in other.iter() {
                if !self.has(entry.value, entry.count) {
                    return false;
                }
            }
            return true;
        }
        let mut ours = self.iter();
        for their in other.iter() {
            let held = loop {
                match ours.next() {
                    Some(our) if our.value < their.value => {}
                    other => break other,
                }
            };
            match held {
                Some(our) if our.value == their.value && our.count >= their.count => {}
                _ => return false,
            }
        }
        true
    }

    /// Whether this cell holds `value` `count` times at least.
    pub(crate) fn has(&self, value: i64, count: u64) -> bool {
        let records = match self {
            ValueCounts::Runs(runs) => Records::of(run_for(runs, value)),
            ValueCounts::Inline(cell) => Records::in_cell(cell),
            ValueCounts::Run(run) => Records::of(run),
        };
        let Search::Found(record) = records.find(value) else {
            return false;
        };
        records.count(record) >= count
    }

    /// How many distinct values the cell holds, read from the headers.
    pub(crate) fn len(&self) -> usize {
        match self {
            ValueCounts::Inline(cell) => Records::in_cell(cell).record_count,
            ValueCounts::Run(run) => Records::of(run).record_count,
            ValueCounts::Runs(runs) => {
                let mut values = 0;
                for run in runs.values() {
                    values += Records::of(run).record_count;
                }
                values
            }
        }
    }

    /// Each value and its count, ascending by value.
    pub(crate) fn iter(&self) -> Entries<'_> {
        let (records, runs) = match self {
            ValueCounts::Inline(cell) => (Some(Records::in_cell(cell)), None),
            ValueCounts::Run(run) => (Some(Records::of(run)), None),
            ValueCounts::Runs(runs) => (None, Some(runs.values())),
        };
        Entries {
            records,
            next_record: 0,
            runs,
        }
    }

    /// Calls `visit` with each distinct value held, ascending by value.
    pub(crate) fn for_each_value(&self, mut visit: impl FnMut(i64)) {
        match self {
            ValueCounts::Inline(cell) => Records::in_cell(cell).for_each_value(visit),
            ValueCounts::Run(run) => Records::of(run).for_each_value(visit),
            ValueCounts::Runs(runs) => {
                for run in runs.values() {
                    Records::of(run).for_each_value(&mut visit);
                }
            }
        }
    }

    /// The least and greatest value held.
    pub(crate) fn ends(&self) -> Ends {
        let (first, last) = match self {
            ValueCounts::Inline(cell) => (Records::in_cell(cell), Records::in_cell(cell)),
            ValueCounts::Run(run) => (Records::of(run), Records::of(run)),
            ValueCounts::Runs(runs) => {
                let first = runs.values().next().expect("a tree holds runs");
                let last = runs.values().next_back().expect("a tree holds runs");
                (Records::of(first), Records::of(last))
            }
        };
        Ends {
            least: least_in(first),
            greatest: greatest_in(last),
        }
    }
}

/// The run that holds `value` if any does: the last whose key is `value`
/// or less, or the first, which holds values below every key.
fn run_for(runs: &BTreeMap<i64, Vec<u8>>, value: i64) -> &Vec<u8> {
    if let Some((_, run)) = runs.range(..=value).next_back() {
        return run;
    }
    runs.values().next().expect("runs hold a run")
}

/// Takes `count` of `value` out of one run, shrinking it when half empty.
fn take_in_run(key: i64, run: &mut Vec<u8>, value: i64, count: u64) -> (i64, Taken, bool) {
    let taken = take(run, value, count);
    // As `settled` does for one run.
    if taken == Taken::Last && run.len() <= run.capacity() / 2 {
        run.shrink_to_fit();
    }
    (key, taken, run.len() == RUN_HEADER)
}

/// Each value and its count of one cell, ascending by value: the records
/// at hand, then those of each run left.
// Borrows the cell, so an ask reads its values in place, without a copy.
pub(crate) struct Entries<'cell> {
    records: Option<Records<'cell>>,
    next_record: usize,
    runs: Option<btree_map::Values<'cell, i64, Vec<u8>>>,
}

impl Iterator for Entries<'_> {
    type Item = ValueCount;

    fn next(&mut self) -> Option<ValueCount> {
        loop {
            if let Some(records) = self.records
                && self.next_record < records.record_count
            {
                self.next_record += 1;
                return Some(records.entry(self.next_record - 1));
            }
            let run = self.runs.as_mut()?.next()?;
            self.records = Some(Records::of(run));
            self.next_record = 0;
        }
    }
}

/// Counts `count` more of `value` among a cell's own records: the counts
/// the cell moves to when they no longer fit it as it is.
fn add_in_cell(
    cell: &mut [u8; CELL_HEADER + INLINE],
    value: i64,
    count: u64,
) -> Option<ValueCounts> {
    let held = Records::in_cell(cell);
    let (size, widths) = (held.size(), held.widths);
    let end = held.at(held.record_count);
    match held.place(value, count) {
        Placement::Counted {
            record: place,
            new_count,
        } => {
            let count_end = held.at(place + 1);
            write(cell, count_end, widths.count, new_count - 1);
            None
        }
        Placement::Inserted { record: place } if end + size <= cell.len() => {
            let at = held.at(place);
            cell.copy_within(at..end, at + size);
            record(cell, at, widths, value, count);
            cell[0] += 1;
            None
        }
        // Too many or too wide for the cell as it is: encoded anew they
        // may fit it yet.
        Placement::Inserted { .. } | Placement::TooWide => {
            let mut few = held.few();
            match held.find(value) {
                Search::Found(place) => few.entries[place].count += count,
                Search::Absent(place) => {
                    few.entries.copy_within(place..few.length, place + 1);
                    few.entries[place] = ValueCount { value, count };
                    few.length += 1;
                }
            }
            Some(ValueCounts::from_ascending(few.as_slice()))
        }
    }
}

/// Takes `count` of `value` out of a cell's own records.
/// [`Taken::Last`] only when the cell held nothing else, so it is empty.
fn sub_in_cell(cell: &mut [u8; CELL_HEADER + INLINE], value: i64, count: u64) -> Taken {
    let held = Records::in_cell(cell);
    let (size, end) = (held.size(), held.at(held.record_count));
    let Search::Found(place) = held.find(value) else {
        return Taken::TooFew;
    };
    let held_count = held.count(place);
    if held_count < count {
        return Taken::TooFew;
    }
    let (at, count_width, record_count) = (held.at(place), held.widths.count, held.record_count);
    if held_count > count {
        write(cell, at + size, count_width, held_count - count - 1);
        return Taken::Some;
    }
    if record_count > 1 {
        cell.copy_within(at + size..end, at);
        cell[0] -= 1;
        return Taken::Some;
    }
    Taken::Last
}

fn least_in(records: Records<'_>) -> i64 {
    if records.record_count == 0 {
        return i64::MAX;
    }
    records.value(0)
}

fn greatest_in(records: Records<'_>) -> i64 {
    if records.record_count == 0 {
        return i64::MIN;
    }
    records.value(records.record_count - 1)
}
