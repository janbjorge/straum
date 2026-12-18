//! Rows into and out of the store, as a load or the stream brings them.
//! A fact row goes into its keyed cells, and into its bound cells as its
//! joins resolve now. A dim row changes the projection; the bound cells
//! whose join columns name the changed dim key move to what it joins now.

use std::ops::Range;

use crate::direction::Direction;
use crate::projection::Projection;
use crate::rollup::{Cells, LevelBucket, LevelIndex, Rollup, RowError};
use crate::value::{ColumnType, Datum};

use super::bound::{Bound, KeyCodes, KeyedCell, Overlay, cell_holds};
use super::{DimIndex, FactIndex, IN_SPEC, POURED, Store, Touched};

/// One dim row and whether it goes into the projection or out of it.
#[derive(Clone, Copy)]
struct DimRowChange<'r> {
    // Borrows the row of the change at hand.
    row: &'r [Datum],
    direction: Direction,
}

impl Store {
    /// Sets the types of a row of `table`, a fact's [`Fact::columns`] or
    /// a dim's [`Dim::columns`]. Only the source knows them, so a load
    /// sets them. They touch every view.
    ///
    /// [`Fact::columns`]: crate::spec::Fact::columns
    /// [`Dim::columns`]: crate::spec::Dim::columns
    pub fn set_types(&mut self, table: &str, types: &[ColumnType]) -> Result<(), RowError> {
        self.touch_all();
        if let Some(fact) = self.fact_index(table) {
            self.rollups[fact.0].set_types(types)?;
        } else {
            let dim = self.dim_index(table).expect(IN_SPEC);
            self.projections[dim.0].set_types(types)?;
        }
        self.bind_types();
        Ok(())
    }

    /// Sets the types of each bound row: the fact's and its dims',
    /// whichever came last.
    pub(super) fn bind_types(&mut self) {
        for (rollup, bound) in self.rollups.iter().zip(&mut self.bound) {
            let Some(bound) = bound else {
                continue;
            };
            let mut types = rollup.types().to_vec();
            for reference in &bound.refs {
                let projection = &self.projections[reference.dim.0];
                for &attribute in &reference.attributes {
                    types.push(projection.attribute_type(attribute));
                }
            }
            (bound.rollup.set_types(&types)).expect("a bound row is as wide as its types");
        }
    }

    /// Adds rows laid end to end, as a load reads them, each a row of
    /// `table` wide.
    pub fn add_rows(&mut self, table: &str, rows: &[Datum]) -> Result<(), RowError> {
        let added = self.add_rows_coded(table, rows);
        if let Some(dim) = self.dim_index(table) {
            self.reclaim_dim(dim);
        }
        self.touch_if_failed(added)
    }

    fn add_rows_coded(&mut self, table: &str, rows: &[Datum]) -> Result<(), RowError> {
        if let Some(fact) = self.fact_index(table) {
            self.touched[fact.0] = Touched::All;
            self.rollups[fact.0].add_rows(rows)?;
            let Some(bound) = &mut self.bound[fact.0] else {
                return Ok(());
            };
            let row_width = self.rollups[fact.0].column_count();
            let mut bound_rows = Vec::new();
            for row in rows.chunks_exact(row_width) {
                bound.rows(&self.projections, row, &mut bound_rows);
            }
            return bound.rollup.add_rows(&bound_rows);
        }
        let dim = self.dim_index(table).expect(IN_SPEC);
        self.projections[dim.0].add_rows(rows)?;
        self.rebuild_dim(dim);
        Ok(())
    }

    /// Adds one row, as the stream brings it.
    pub fn add_row(&mut self, table: &str, row: &[Datum]) -> Result<(), RowError> {
        let added = self.add_row_coded(table, row);
        if let Some(dim) = self.dim_index(table) {
            self.reclaim_dim(dim);
        }
        self.touch_if_failed(added)
    }

    fn add_row_coded(&mut self, table: &str, row: &[Datum]) -> Result<(), RowError> {
        if let Some(fact) = self.fact_index(table) {
            self.touch_row(fact, row);
            self.rollups[fact.0].add(row)?;
            return self.bind(fact, row, Direction::Add);
        }
        let dim = self.dim_index(table).expect(IN_SPEC);
        let change = DimRowChange {
            row,
            direction: Direction::Add,
        };
        self.change_dim(dim, change, None)
    }

    /// Removes one row equal to the one given. A row never added is not
    /// found, so the caller stops.
    pub fn remove_row(&mut self, table: &str, row: &[Datum]) -> Result<(), RowError> {
        let removed = self.remove_row_coded(table, row);
        self.reclaim_table(table);
        self.touch_if_failed(removed)
    }

    fn remove_row_coded(&mut self, table: &str, row: &[Datum]) -> Result<(), RowError> {
        if let Some(fact) = self.fact_index(table) {
            self.touch_row(fact, row);
            self.rollups[fact.0].remove(row)?;
            return self.bind(fact, row, Direction::Remove);
        }
        let dim = self.dim_index(table).expect(IN_SPEC);
        let change = DimRowChange {
            row,
            direction: Direction::Remove,
        };
        self.change_dim(dim, change, None)
    }

    /// An update: the old row out and the new one in. A dim row that
    /// reads the same holds no column the views read, so it changes
    /// nothing; one that keeps its key moves the bound cells once.
    pub fn update_row(
        &mut self,
        table: &str,
        old: &[Datum],
        new: &[Datum],
    ) -> Result<(), RowError> {
        if let Some(dim) = self.dim_index(table)
            && old == new
        {
            let checked = self.projections[dim.0].check(old);
            return self.touch_if_failed(checked);
        }
        let updated = self.update_row_coded(table, old, new);
        self.reclaim_table(table);
        self.touch_if_failed(updated)
    }

    fn update_row_coded(
        &mut self,
        table: &str,
        old: &[Datum],
        new: &[Datum],
    ) -> Result<(), RowError> {
        // Add checks the new row too, but a failure after the remove
        // would drop `old` and return before the bound cells move.
        if let Some(fact) = self.fact_index(table) {
            self.rollups[fact.0].check(new)?;
        }
        if let Some(dim) = self.dim_index(table) {
            self.projections[dim.0].check(new)?;
            let key_columns = self.projections[dim.0].key_column_count();
            if old.get(..key_columns) == new.get(..key_columns) {
                let removed = DimRowChange {
                    row: old,
                    direction: Direction::Remove,
                };
                let added = DimRowChange {
                    row: new,
                    direction: Direction::Add,
                };
                return self.change_dim(dim, removed, Some(added));
            }
        }
        self.remove_row_coded(table, old)?;
        self.add_row_coded(table, new)
    }

    /// Drops dead codes only from the rollup(s) or projection that a change
    /// to `table` mutated.
    fn reclaim_table(&mut self, table: &str) {
        if let Some(fact) = self.fact_index(table) {
            self.reclaim_fact(fact);
        } else {
            let dim = self.dim_index(table).expect(IN_SPEC);
            self.reclaim_dim(dim);
        }
    }

    fn reclaim_fact(&mut self, fact: FactIndex) {
        self.rollups[fact.0].reclaim_codes();
        if let Some(bound) = &mut self.bound[fact.0] {
            bound.rollup.reclaim_codes();
        }
    }

    fn reclaim_dim(&mut self, dim: DimIndex) {
        self.projections[dim.0].reclaim_codes();
        for bound in self.bound.iter_mut().flatten() {
            if bound.reads(dim) {
                bound.rollup.reclaim_codes();
            }
        }
    }

    /// Drops every row of a table after a truncate.
    pub fn clear(&mut self, table: &str) {
        if let Some(fact) = self.fact_index(table) {
            self.touched[fact.0] = Touched::All;
            self.rollups[fact.0].clear();
            if let Some(bound) = &mut self.bound[fact.0] {
                bound.rollup.clear();
            }
            return;
        }
        let dim = self.dim_index(table).expect(IN_SPEC);
        self.projections[dim.0].clear();
        self.rebuild_dim(dim);
    }

    /// Applies one or two changes that share a key to `dim`'s projection,
    /// then moves the bound cells that name the key once.
    fn change_dim(
        &mut self,
        dim: DimIndex,
        first: DimRowChange<'_>,
        second: Option<DimRowChange<'_>>,
    ) -> Result<(), RowError> {
        let key_columns = self.projections[dim.0].key_column_count();
        let key = first.row.get(..key_columns).unwrap_or(&[]);
        // Owned, so the bound cells can leave the rows the key held after
        // the projection has moved on.
        let old = self.projections[dim.0].matches(key).to_vec();
        apply_dim_change(&mut self.projections[dim.0], first)?;
        if let Some(second) = second {
            apply_dim_change(&mut self.projections[dim.0], second)?;
        }
        if old == self.projections[dim.0].matches(key) {
            return Ok(());
        }
        self.touch_dim(dim);
        for fact in self.facts_reading(dim) {
            self.retarget(fact, dim, key, &old)?;
        }
        Ok(())
    }

    /// Adds or removes a fact row's bound rows, as the refs resolve it
    /// now.
    fn bind(
        &mut self,
        fact: FactIndex,
        row: &[Datum],
        direction: Direction,
    ) -> Result<(), RowError> {
        let Some(bound) = &mut self.bound[fact.0] else {
            return Ok(());
        };
        let mut bound_rows = std::mem::take(&mut bound.scratch);
        bound.rows(&self.projections, row, &mut bound_rows);
        let mut result = Ok(());
        for row in bound_rows.chunks_exact(bound.width) {
            result = match direction {
                Direction::Add => bound.rollup.add(row),
                Direction::Remove => bound.rollup.remove(row),
            };
            if result.is_err() {
                break;
            }
        }
        // Clear it, so that no dim value stays held until the next row.
        bound_rows.clear();
        bound.scratch = bound_rows;
        result
    }

    /// The facts whose bound cells read `dim`.
    fn facts_reading(&self, dim: DimIndex) -> Vec<FactIndex> {
        let mut facts = Vec::new();
        for (fact, bound) in self.bound.iter().enumerate() {
            if let Some(bound) = bound
                && bound.reads(dim)
            {
                facts.push(FactIndex(fact));
            }
        }
        facts
    }

    /// `dim`'s `key` held the `old` attribute rows before it changed.
    /// Bound cells whose join columns name `key` move; the rest stay.
    /// Scans the widest level first and visits only overlapping buckets in
    /// narrower levels.
    fn retarget(
        &mut self,
        fact: FactIndex,
        dim: DimIndex,
        key: &[Datum],
        old: &[Box<[u32]>],
    ) -> Result<(), RowError> {
        let bound = self.bound[fact.0]
            .as_mut()
            .expect("bound fact has bound cells");
        let keyed = &self.rollups[fact.0];
        let codes = bound.key_codes(keyed, dim, key);
        if codes.is_empty() {
            return Ok(());
        }
        let overlay = Overlay {
            dim,
            key,
            rows: old,
        };
        let widest = LevelIndex(keyed.level_count() - 1);
        let widest_seconds = i64::from(keyed.level_width(widest).seconds);
        let mut matched_null = false;
        let mut matched_spans: Vec<Range<i64>> = Vec::new();
        for (start, cells) in keyed.buckets(widest) {
            let at = LevelBucket {
                level: widest,
                start: *start,
            };
            if retarget_bucket(bound, keyed, &self.projections, at, cells, &codes, overlay)? {
                match *start {
                    None => matched_null = true,
                    Some(wide_start) => matched_spans.push(wide_start..wide_start + widest_seconds),
                }
            }
        }
        if !matched_null && matched_spans.is_empty() {
            return Ok(());
        }
        for level in 0..widest.0 {
            let level = LevelIndex(level);
            let buckets = keyed.buckets(level);
            if matched_null && let Some(cells) = buckets.get(&None) {
                let at = LevelBucket { level, start: None };
                retarget_bucket(bound, keyed, &self.projections, at, cells, &codes, overlay)?;
            }
            for span in &matched_spans {
                for (start, cells) in buckets.range(Some(span.start)..Some(span.end)) {
                    let at = LevelBucket {
                        level,
                        start: *start,
                    };
                    retarget_bucket(bound, keyed, &self.projections, at, cells, &codes, overlay)?;
                }
            }
        }
        Ok(())
    }

    /// The dim was replaced wholesale: pour the keyed cells into a
    /// fresh bound rollup.
    fn rebuild_dim(&mut self, dim: DimIndex) {
        self.touch_dim(dim);
        for fact in self.facts_reading(dim) {
            if !self.rollups[fact.0].holds_cells() {
                continue;
            }
            self.rebuild_fact(fact);
        }
    }

    /// Pours every keyed cell of `fact` into its bound cells, made anew.
    pub(super) fn rebuild_fact(&mut self, fact: FactIndex) {
        let bound = self.bound[fact.0]
            .as_mut()
            .expect("bound fact has bound cells");
        bound.rollup.clear();
        let keyed = &self.rollups[fact.0];
        for level in 0..keyed.level_count() {
            let level = LevelIndex(level);
            for (start, cells) in keyed.buckets(level) {
                let at = LevelBucket {
                    level,
                    start: *start,
                };
                (bound.pour(keyed, &self.projections, at, cells)).expect(POURED);
            }
        }
    }
}

fn apply_dim_change(projection: &mut Projection, change: DimRowChange<'_>) -> Result<(), RowError> {
    match change.direction {
        Direction::Add => projection.add(change.row),
        Direction::Remove => projection.remove(change.row),
    }
}

/// Moves every cell of one keyed bucket that holds `codes`; returns
/// whether any cell matched.
fn retarget_bucket(
    bound: &mut Bound,
    keyed: &Rollup,
    projections: &[Projection],
    at: LevelBucket,
    cells: &Cells,
    codes: &[KeyCodes],
    overlay: Overlay<'_>,
) -> Result<bool, RowError> {
    let mut matched = false;
    for cell in 0..cells.len() {
        let cell = KeyedCell { cells, cell };
        if cell_holds(cell, codes) {
            matched = true;
            move_cell(bound, keyed, projections, at, cell, overlay)?;
        }
    }
    Ok(matched)
}

/// Moves a keyed cell's share of the bound cells from the join rows it
/// resolved to under `overlay`, the dim key as it was, to those it
/// resolves to now.
fn move_cell(
    bound: &mut Bound,
    keyed: &Rollup,
    projections: &[Projection],
    at: LevelBucket,
    cell: KeyedCell<'_>,
    overlay: Overlay<'_>,
) -> Result<(), RowError> {
    let old_keys = bound.keys(keyed, cell, projections, Some(overlay));
    let new_keys = bound.keys(keyed, cell, projections, None);
    if old_keys == new_keys {
        return Ok(());
    }
    let KeyedCell { cells, cell } = cell;
    let count = cells.rows().get(cell);
    for key in &old_keys {
        (bound.rollup).adjust(at, key, count, cells.states(), cell, Direction::Remove)?;
    }
    for key in &new_keys {
        (bound.rollup).adjust(at, key, count, cells.states(), cell, Direction::Add)?;
    }
    Ok(())
}
