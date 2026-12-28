//! The cells of a rollup in a save: its shape, the values of its codes,
//! then each level's buckets in time order and each bucket's cells in
//! their order. A cell is its key codes, its rows and one entry of each
//! cell state. A count per value is in ascending order of value. A map
//! of values is sorted, because its order is random. Decode compares the
//! shape with the rollup of the spec, and trusts each value after it.

use crate::codes::Codes;
use crate::direction::Direction;
use crate::encoding::{Problem, Reader, Writer};
use crate::hash::FastMap;
use crate::value::Datum;
use crate::value_counts::{ValueCount, ValueCounts};
use crate::wide::U256;

use super::Rollup;
use super::cells::Cells;
use super::distinct::DistinctCells;
use super::level::{Horizon, new_states};
use super::state::{State, StateKind};

#[cfg(test)]
mod tests;

// The flags of a level's horizon.
const NO_HORIZON: u8 = 0;
const HORIZON_NOT_SET: u8 = 1;
const HORIZON_SET: u8 = 2;

// The flags of a bucket's start.
const NO_TIME: u8 = 0;
const AT_TIME: u8 = 1;

/// The tag of a state kind in the shape of a rollup.
fn kind_tag(kind: StateKind) -> u8 {
    match kind {
        StateKind::Count => 0,
        StateKind::Sum => 1,
        StateKind::Spread => 2,
        StateKind::Extent => 3,
        StateKind::Distinct => 4,
        StateKind::Bools => 5,
    }
}

impl Rollup {
    /// The shape, the codes, then each level's buckets.
    pub(crate) fn encode(&self, writer: &mut Writer<'_>) {
        self.encode_shape(writer);
        for codes in &self.codes {
            codes.encode(writer);
        }
        for level in &self.levels {
            writer.count(level.buckets.len());
            for (start, cells) in &level.buckets {
                encode_bucket(writer, *start, cells);
            }
        }
    }

    /// What the spec decides, so a decode can find a save of other views,
    /// and each horizon.
    fn encode_shape(&self, writer: &mut Writer<'_>) {
        writer.count(self.columns.len());
        writer.count(self.key_columns.len());
        writer.count(self.inputs.len());
        for input in &self.inputs {
            writer.u8(kind_tag(input.kind));
        }
        writer.count(self.levels.len());
        for level in &self.levels {
            writer.u32(level.width.seconds);
            match &level.horizon {
                None => writer.u8(NO_HORIZON),
                Some(Horizon {
                    kept_from: None, ..
                }) => writer.u8(HORIZON_NOT_SET),
                Some(Horizon {
                    kept_from: Some(kept_from),
                    ..
                }) => {
                    writer.u8(HORIZON_SET);
                    writer.i64(*kept_from);
                }
            }
        }
    }

    /// Reads what [`Rollup::encode`] wrote into this empty rollup.
    pub(crate) fn decode(&mut self, reader: &mut Reader<'_>) -> Result<(), Problem> {
        self.decode_shape(reader)?;
        for codes in &mut self.codes {
            *codes = Codes::decode(reader)?;
        }
        for level in 0..self.levels.len() {
            for _ in 0..reader.count()? {
                let start = match reader.u8()? {
                    NO_TIME => None,
                    AT_TIME => Some(reader.i64()?),
                    _ => return Err(Problem::UnknownTag),
                };
                let cells = self.decode_bucket(reader)?;
                self.level_cells[level] += cells.len();
                self.levels[level].buckets.insert(start, cells);
            }
        }
        Ok(())
    }

    fn decode_shape(&mut self, reader: &mut Reader<'_>) -> Result<(), Problem> {
        let other_spec = reader.count()? != self.columns.len()
            || reader.count()? != self.key_columns.len()
            || reader.count()? != self.inputs.len();
        if other_spec {
            return Err(Problem::OtherSpec);
        }
        for input in &self.inputs {
            if reader.u8()? != kind_tag(input.kind) {
                return Err(Problem::OtherSpec);
            }
        }
        if reader.count()? != self.levels.len() {
            return Err(Problem::OtherSpec);
        }
        for level in &mut self.levels {
            if reader.u32()? != level.width.seconds {
                return Err(Problem::OtherSpec);
            }
            match (reader.u8()?, &mut level.horizon) {
                (NO_HORIZON, None) | (HORIZON_NOT_SET, Some(_)) => {}
                (HORIZON_SET, Some(horizon)) => horizon.kept_from = Some(reader.i64()?),
                _ => return Err(Problem::OtherSpec),
            }
        }
        Ok(())
    }

    fn decode_bucket(&self, reader: &mut Reader<'_>) -> Result<Cells, Problem> {
        let count = reader.count()?;
        let mut states = new_states(&self.inputs, count);
        for state in &mut states {
            if let State::Distinct(distinct) = state
                && reader.flag()?
            {
                *distinct = DistinctCells::Values(Vec::with_capacity(count));
            }
        }
        let mut cells = Cells::with_room(self.key_columns.len(), states, count);
        // One key and one list of counts for each cell in turn, so a cell
        // allocates neither.
        let mut key = vec![0; self.key_columns.len()];
        let mut counts = Vec::new();
        for _ in 0..count {
            for code in &mut key {
                *code = reader.u32()?;
            }
            let cell = cells.entry(&key).position;
            cells.rows.set(cell, reader.u64()?);
            for state in &mut cells.states {
                decode_entry(state, cell, &mut counts, reader)?;
            }
        }
        Ok(cells)
    }

    /// Sets the horizons of these bound cells to those of the keyed cells
    /// `from`, which move together.
    pub(crate) fn copy_horizons(&mut self, from: &Rollup) {
        for (level, source) in self.levels.iter_mut().zip(&from.levels) {
            if let (Some(horizon), Some(source)) = (&mut level.horizon, &source.horizon) {
                horizon.kept_from = source.kept_from;
            }
        }
    }
}

/// A bucket's start, its cell count and the form of each count of
/// distinct values, then each cell.
fn encode_bucket(writer: &mut Writer<'_>, start: Option<i64>, cells: &Cells) {
    match start {
        None => writer.u8(NO_TIME),
        Some(start) => {
            writer.u8(AT_TIME);
            writer.i64(start);
        }
    }
    writer.count(cells.len());
    for state in &cells.states {
        if let State::Distinct(distinct) = state {
            writer.u8(u8::from(matches!(distinct, DistinctCells::Values(_))));
        }
    }
    for cell in 0..cells.len() {
        for &code in cells.key(cell) {
            writer.u32(code);
        }
        writer.u64(cells.rows.get(cell));
        for state in &cells.states {
            encode_entry(writer, state, cell);
        }
    }
}

/// The entry of `cell` in one state.
fn encode_entry(writer: &mut Writer<'_>, state: &State, cell: usize) {
    match state {
        State::Count { nulls } => writer.u64(nulls.get(cell)),
        State::Sum {
            sums,
            nulls,
            squares,
        } => {
            writer.i128(sums.get(cell));
            writer.u64(nulls.get(cell));
            if let Some(squares) = squares {
                let [high, low] = squares.get(cell).halves();
                writer.u128(high);
                writer.u128(low);
            }
        }
        State::Extent { counts, .. } | State::Distinct(DistinctCells::Numbers(counts)) => {
            encode_counts(writer, &counts[cell]);
        }
        State::Distinct(DistinctCells::Values(maps)) => encode_values(writer, &maps[cell]),
        State::Bools { trues, falses } => {
            writer.u64(trues.get(cell));
            writer.u64(falses.get(cell));
        }
    }
}

/// Each value and its count, ascending by value.
fn encode_counts(writer: &mut Writer<'_>, counts: &ValueCounts) {
    writer.count(counts.len());
    for entry in counts.iter() {
        writer.i64(entry.value);
        writer.u64(entry.count);
    }
}

/// Each value and its count, sorted by value.
fn encode_values(writer: &mut Writer<'_>, map: &FastMap<Datum, u64>) {
    // The map's order is random, so the values are sorted.
    let mut values = Vec::with_capacity(map.len());
    for value in map.keys() {
        values.push(value);
    }
    values.sort_unstable();
    writer.count(values.len());
    for value in values {
        writer.datum(value);
        writer.u64(map[value]);
    }
}

/// Reads the entry of `cell` in one state. A count per value goes through
/// `entries`.
fn decode_entry(
    state: &mut State,
    cell: usize,
    entries: &mut Vec<ValueCount>,
    reader: &mut Reader<'_>,
) -> Result<(), Problem> {
    match state {
        State::Count { nulls } => nulls.set(cell, reader.u64()?),
        State::Sum {
            sums,
            nulls,
            squares,
        } => {
            sums.add(cell, reader.i128()?);
            nulls.set(cell, reader.u64()?);
            if let Some(squares) = squares {
                let square = U256::from_halves(reader.u128()?, reader.u128()?);
                squares.shift(cell, square, Direction::Add);
            }
        }
        State::Extent { mins, maxs, counts } => {
            decode_counts(reader, entries)?;
            counts[cell] = ValueCounts::from_ascending(entries);
            let ends = counts[cell].ends();
            mins[cell] = ends.least;
            maxs[cell] = ends.greatest;
        }
        State::Distinct(DistinctCells::Numbers(counts)) => {
            decode_counts(reader, entries)?;
            counts[cell] = ValueCounts::from_ascending(entries);
        }
        State::Distinct(DistinctCells::Values(maps)) => {
            for _ in 0..reader.count()? {
                let value = reader.datum()?;
                maps[cell].insert(value, reader.u64()?);
            }
        }
        State::Bools { trues, falses } => {
            trues.set(cell, reader.u64()?);
            falses.set(cell, reader.u64()?);
        }
    }
    Ok(())
}

/// As [`encode_counts`] wrote, into `entries`.
fn decode_counts(reader: &mut Reader<'_>, entries: &mut Vec<ValueCount>) -> Result<(), Problem> {
    entries.clear();
    for _ in 0..reader.count()? {
        entries.push(ValueCount {
            value: reader.i64()?,
            count: reader.u64()?,
        });
    }
    Ok(())
}
