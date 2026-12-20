//! The cells of a rollup in a save: its shape, the values of its codes,
//! then each level's buckets in time order and each bucket's cells in
//! their order. A cell is its key codes, its rows and one entry of each
//! cell state. A count per value is in ascending order of value. A map
//! of values is sorted, because its order is random. Decode checks each
//! part against the rollup of the spec and against the rows of its cell.

use crate::codes::Codes;
use crate::encoding::{Fault, Problem, Reader, Stop, Writer};
use crate::hash::FastMap;
use crate::value::Datum;
use crate::value_counts::{ValueCount, ValueCounts};
use crate::wide::U256;

use super::cells::Cells;
use super::distinct::DistinctCells;
use super::level::{Horizon, new_states};
use super::state::{State, StateKind};
use super::{LevelIndex, PartIndex, Rollup};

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
    pub(crate) fn encode(&self, writer: &mut Writer<'_>) -> Result<(), Stop> {
        self.encode_shape(writer)?;
        for codes in &self.codes {
            codes.encode(writer)?;
        }
        for level in &self.levels {
            writer.count(level.buckets.len());
            writer.end_record()?;
            for (start, cells) in &level.buckets {
                encode_bucket(writer, *start, cells)?;
            }
        }
        Ok(())
    }

    /// What the spec decides, so a decode can find a save of other views,
    /// and each horizon.
    fn encode_shape(&self, writer: &mut Writer<'_>) -> Result<(), Stop> {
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
        writer.end_record()
    }

    /// Reads what [`Rollup::encode`] wrote into this empty rollup, and
    /// checks it.
    pub(crate) fn decode(&mut self, reader: &mut Reader<'_>) -> Result<(), Fault> {
        self.decode_shape(reader)?;
        for codes in &mut self.codes {
            *codes = Codes::decode(reader)?;
        }
        for level in 0..self.levels.len() {
            self.decode_level(LevelIndex(level), reader)?;
        }
        self.check_widest_codes(reader)
    }

    /// Each code a narrower level holds, the widest level holds too. A
    /// recode relies on it, so a file that breaks it is refused.
    fn check_widest_codes(&self, reader: &Reader<'_>) -> Result<(), Fault> {
        let (widest, narrower) = self.levels.split_last().expect("a level");
        for (part, codes) in self.codes.iter().enumerate() {
            let mut live = vec![false; codes.len()];
            for cells in widest.buckets.values() {
                for cell in 0..cells.len() {
                    live[cells.code(cell, PartIndex(part)) as usize] = true;
                }
            }
            for level in narrower {
                for cells in level.buckets.values() {
                    for cell in 0..cells.len() {
                        if !live[cells.code(cell, PartIndex(part)) as usize] {
                            return Err(reader.fault(Problem::NotInWidest));
                        }
                    }
                }
            }
        }
        Ok(())
    }

    fn decode_shape(&mut self, reader: &mut Reader<'_>) -> Result<(), Fault> {
        let other_spec = reader.count()? != self.columns.len()
            || reader.count()? != self.key_columns.len()
            || reader.count()? != self.inputs.len();
        if other_spec {
            return Err(reader.fault(Problem::OtherSpec));
        }
        for input in &self.inputs {
            if reader.u8()? != kind_tag(input.kind) {
                return Err(reader.fault(Problem::OtherSpec));
            }
        }
        if reader.count()? != self.levels.len() {
            return Err(reader.fault(Problem::OtherSpec));
        }
        for level in &mut self.levels {
            if reader.u32()? != level.width.seconds {
                return Err(reader.fault(Problem::OtherSpec));
            }
            match (reader.u8()?, &mut level.horizon) {
                (NO_HORIZON, None) | (HORIZON_NOT_SET, Some(_)) => {}
                (HORIZON_SET, Some(horizon)) => {
                    let kept_from = reader.i64()?;
                    if !horizon.next_wider.is_edge(kept_from) {
                        return Err(reader.fault(Problem::BadHorizon));
                    }
                    horizon.kept_from = Some(kept_from);
                }
                (NO_HORIZON | HORIZON_NOT_SET | HORIZON_SET, _) => {
                    return Err(reader.fault(Problem::OtherSpec));
                }
                _ => return Err(reader.fault(Problem::UnknownTag)),
            }
        }
        reader.end_record();
        Ok(())
    }

    fn decode_level(&mut self, level: LevelIndex, reader: &mut Reader<'_>) -> Result<(), Fault> {
        let buckets = reader.count()?;
        reader.end_record();
        let mut last = None;
        for _ in 0..buckets {
            let start = self.decode_start(level, reader)?;
            if let Some(last) = last
                && last >= start
            {
                return Err(reader.fault(Problem::NotAscending));
            }
            let cells = self.decode_bucket(reader)?;
            self.level_cells[level.0] += cells.len();
            self.levels[level.0].buckets.insert(start, cells);
            last = Some(start);
        }
        Ok(())
    }

    /// A bucket's start: on an edge of the level's width, with its end in
    /// range, and not before the horizon.
    fn decode_start(
        &self,
        level: LevelIndex,
        reader: &mut Reader<'_>,
    ) -> Result<Option<i64>, Fault> {
        let level = &self.levels[level.0];
        let start = match reader.u8()? {
            NO_TIME => return Ok(None),
            AT_TIME => reader.i64()?,
            _ => return Err(reader.fault(Problem::UnknownTag)),
        };
        let past_horizon = match &level.horizon {
            Some(Horizon {
                kept_from: Some(kept_from),
                ..
            }) => start < *kept_from,
            _ => false,
        };
        let width = i64::from(level.width.seconds);
        if !level.width.is_edge(start) || start.checked_add(width).is_none() || past_horizon {
            return Err(reader.fault(Problem::BadBucket));
        }
        Ok(Some(start))
    }

    fn decode_bucket(&self, reader: &mut Reader<'_>) -> Result<Cells, Fault> {
        let count = reader.count()?;
        if count == 0 {
            return Err(reader.fault(Problem::Empty));
        }
        // A cell takes its key codes and its rows at least, so the bytes
        // left bound the room.
        let cell_bytes = 4 * self.codes.len() + 8;
        let room = count.min(reader.left() / cell_bytes);
        let mut states = new_states(&self.inputs, room);
        for state in &mut states {
            if let State::Distinct(distinct) = state
                && reader.flag()?
            {
                *distinct = DistinctCells::Values(Vec::with_capacity(room));
            }
        }
        let mut cells = Cells::with_room(self.key_columns.len(), states, room);
        reader.end_record();
        // One key and one list of counts for each cell in turn, so a cell
        // allocates neither.
        let mut key = Vec::with_capacity(self.codes.len());
        let mut counts = Vec::new();
        for _ in 0..count {
            self.decode_cell(&mut cells, &mut key, &mut counts, reader)?;
            reader.end_record();
        }
        Ok(cells)
    }

    fn decode_cell(
        &self,
        cells: &mut Cells,
        key: &mut Vec<u32>,
        counts: &mut Vec<ValueCount>,
        reader: &mut Reader<'_>,
    ) -> Result<(), Fault> {
        key.clear();
        for codes in &self.codes {
            let code = reader.u32()?;
            if u64::from(code) >= codes.len() as u64 {
                return Err(reader.fault(Problem::UnknownCode));
            }
            key.push(code);
        }
        let entry = cells.entry(key);
        if !entry.new {
            return Err(reader.fault(Problem::TwoTimes));
        }
        let rows = reader.u64()?;
        if rows == 0 {
            return Err(reader.fault(Problem::Empty));
        }
        let cell = entry.position;
        cells.rows.set(cell, rows);
        for state in &mut cells.states {
            decode_entry(state, cell, rows, counts, reader)?;
        }
        Ok(())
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
/// distinct values, then each cell in a record of its own.
fn encode_bucket(writer: &mut Writer<'_>, start: Option<i64>, cells: &Cells) -> Result<(), Stop> {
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
    writer.end_record()?;
    for cell in 0..cells.len() {
        for &code in cells.key(cell) {
            writer.u32(code);
        }
        writer.u64(cells.rows.get(cell));
        for state in &cells.states {
            encode_entry(writer, state, cell)?;
        }
        writer.end_record()?;
    }
    Ok(())
}

/// The entry of `cell` in one state.
fn encode_entry(writer: &mut Writer<'_>, state: &State, cell: usize) -> Result<(), Stop> {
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
            encode_counts(writer, &counts[cell])?;
        }
        State::Distinct(DistinctCells::Values(maps)) => encode_values(writer, &maps[cell])?,
        State::Bools { trues, falses } => {
            writer.u64(trues.get(cell));
            writer.u64(falses.get(cell));
        }
    }
    Ok(())
}

/// Each value and its count, ascending by value.
fn encode_counts(writer: &mut Writer<'_>, counts: &ValueCounts) -> Result<(), Stop> {
    writer.count(counts.len());
    for (index, entry) in counts.iter().enumerate() {
        writer.entry(index)?;
        writer.i64(entry.value);
        writer.u64(entry.count);
    }
    Ok(())
}

/// Each value and its count, sorted by value, each value after the first
/// in a record of its own.
fn encode_values(writer: &mut Writer<'_>, map: &FastMap<Datum, u64>) -> Result<(), Stop> {
    // The map's order is random, so the values are sorted.
    let mut values = Vec::with_capacity(map.len());
    for value in map.keys() {
        values.push(value);
    }
    values.sort_unstable();
    writer.count(values.len());
    for (index, value) in values.into_iter().enumerate() {
        if index > 0 {
            writer.end_record()?;
        }
        writer.datum(value)?;
        writer.u64(map[value]);
    }
    Ok(())
}

/// Reads the entry of `cell` in one state, which holds `rows` rows.
/// A count per value goes through `entries`.
fn decode_entry(
    state: &mut State,
    cell: usize,
    rows: u64,
    entries: &mut Vec<ValueCount>,
    reader: &mut Reader<'_>,
) -> Result<(), Fault> {
    match state {
        State::Count { nulls } => {
            let null_rows = reader.u64()?;
            if null_rows > rows {
                return Err(reader.fault(Problem::BadState));
            }
            nulls.set(cell, null_rows);
        }
        State::Sum {
            sums,
            nulls,
            squares,
        } => {
            let sum = reader.i128()?;
            let null_rows = reader.u64()?;
            let square = match squares {
                Some(_) => U256::from_halves(reader.u128()?, reader.u128()?),
                None => U256::ZERO,
            };
            // A cell with no value has nothing to add up.
            let no_value = null_rows == rows;
            if null_rows > rows || no_value && (sum != 0 || square != U256::ZERO) {
                return Err(reader.fault(Problem::BadState));
            }
            sums.add(cell, sum);
            nulls.set(cell, null_rows);
            if let Some(squares) = squares {
                squares.add(cell, square);
            }
        }
        State::Extent { mins, maxs, counts } => {
            decode_counts(reader, rows, entries)?;
            counts[cell] = ValueCounts::from_ascending(entries);
            let ends = counts[cell].ends();
            mins[cell] = ends.least;
            maxs[cell] = ends.greatest;
        }
        State::Distinct(DistinctCells::Numbers(counts)) => {
            decode_counts(reader, rows, entries)?;
            counts[cell] = ValueCounts::from_ascending(entries);
        }
        State::Distinct(DistinctCells::Values(maps)) => maps[cell] = decode_values(reader, rows)?,
        State::Bools { trues, falses } => {
            let true_rows = reader.u64()?;
            let false_rows = reader.u64()?;
            if !within(true_rows.checked_add(false_rows), rows) {
                return Err(reader.fault(Problem::BadState));
            }
            trues.set(cell, true_rows);
            falses.set(cell, false_rows);
        }
    }
    Ok(())
}

/// Whether a total that did not overflow is at most `rows`.
fn within(total: Option<u64>, rows: u64) -> bool {
    match total {
        Some(total) => total <= rows,
        None => false,
    }
}

/// As [`encode_counts`] wrote: each value once, in ascending order,
/// counted once at least, and no more counts than `rows`, into
/// `entries`.
fn decode_counts(
    reader: &mut Reader<'_>,
    rows: u64,
    entries: &mut Vec<ValueCount>,
) -> Result<(), Fault> {
    let count = reader.count()?;
    entries.clear();
    let mut total = 0_u64;
    for index in 0..count {
        reader.entry(index);
        let value = reader.i64()?;
        let times = reader.u64()?;
        if times == 0 {
            return Err(reader.fault(Problem::Empty));
        }
        if let Some(last) = entries.last()
            && last.value >= value
        {
            return Err(reader.fault(Problem::NotAscending));
        }
        if !within(total.checked_add(times), rows) {
            return Err(reader.fault(Problem::BadState));
        }
        total += times;
        entries.push(ValueCount {
            value,
            count: times,
        });
    }
    Ok(())
}

/// As [`encode_values`] wrote, with the checks of [`decode_counts`],
/// and no null.
fn decode_values(reader: &mut Reader<'_>, rows: u64) -> Result<FastMap<Datum, u64>, Fault> {
    let count = reader.count()?;
    let mut map = FastMap::default();
    let mut last: Option<Datum> = None;
    let mut total = 0_u64;
    for index in 0..count {
        if index > 0 {
            reader.end_record();
        }
        let value = reader.datum()?;
        let times = reader.u64()?;
        if value == Datum::Null {
            return Err(reader.fault(Problem::BadNull));
        }
        if times == 0 {
            return Err(reader.fault(Problem::Empty));
        }
        if let Some(last) = &last
            && *last >= value
        {
            return Err(reader.fault(Problem::NotAscending));
        }
        if !within(total.checked_add(times), rows) {
            return Err(reader.fault(Problem::BadState));
        }
        total += times;
        map.insert(value.clone(), times);
        last = Some(value);
    }
    Ok(map)
}
