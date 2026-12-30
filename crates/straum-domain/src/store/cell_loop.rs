//! The cell loop: the pass an ask makes over the cells it reads, bucket by
//! bucket. It drops the cells its filter and joins fail and merges the
//! rest into their groups. It walks each cell once, because a join finds
//! one dim row or none.

use crate::aggregate::Partials;
use crate::ask::Ask;
use crate::rollup::{Cells, Cover, InputIndex, Rollup, State};
use crate::spec::Measure;
use crate::value::Value;

use super::ask::{HavingCheck, buckets, meets};
use super::groups::{Grouping, Groups, group_number};
use super::lookup::{ConditionCheck, JoinCheck, all_hold_cell, has_impossible};
use super::{AnswerRow, Cut, Window};

/// What the cell loop fills in: per by key its grouping, the groups met,
/// the ask's and the view's filter, and per measure its partial answers.
// The `'s` in this file borrows the store for the length of the ask.
pub(super) struct CellLoop<'s> {
    pub(super) rollup: &'s Rollup,
    pub(super) merging: Merging<'s>,
    /// Which buckets the ask reads.
    pub(super) cover: Cover,
    /// The cells the ask reads.
    pub(super) cells: usize,
    pub(super) by: Vec<Grouping<'s>>,
    pub(super) groups: Groups,
    pub(super) filter: Vec<ConditionCheck<'s>>,
    pub(super) measures: Vec<Asked<'s>>,
}

/// A measure an ask names, as the cell loop merges it.
pub(super) struct Asked<'s> {
    pub(super) partials: Partials<'s>,
    /// The cell state the measure reads; none for a count of rows.
    pub(super) state: Option<InputIndex>,
    /// The measure's own `FILTER`.
    pub(super) filter: Vec<ConditionCheck<'s>>,
    /// An earlier measure whose distinct values this one reads, merging
    /// none of its own: `count`, `sum` and `avg` of one column's distinct
    /// values under one `FILTER` tally them once.
    pub(super) shares: Option<AskedIndex>,
}

/// Which groups the cell loop merges into partials.
pub(super) enum Merging<'h> {
    /// The groups while they are at most this many, group 0 counted.
    /// Past that, the loop only counts the groups it meets.
    AtMost(usize),
    /// Only the groups of a window: per group, the place of its row in
    /// the window, from 1, and 0 for a group the window does not show.
    Shown { places: Vec<u32>, rows: usize },
    /// Every group, as HAVING needs. A group that is new asks `hold` for
    /// the bytes of the partials of all groups so far, `per_group` each.
    /// Once `hold` says no, the loop only counts the groups it meets, and
    /// `refused` has the bytes that `hold` refused.
    Held {
        hold: &'h mut dyn FnMut(usize) -> bool,
        per_group: usize,
        asked: usize,
        refused: Option<usize>,
    },
}

impl<'h> Merging<'h> {
    /// The groups a loop that made `made` groups merges when it shows
    /// `shown` alone.
    pub(super) fn shown(shown: &[u32], made: usize) -> Merging<'h> {
        let mut places = vec![0; made];
        for (place, &group) in (1..).zip(shown) {
            places[group as usize] = place;
        }
        let rows = shown.len();
        Merging::Shown { places, rows }
    }

    /// Whether `hold` said no: the loop then reads no more buckets.
    fn refused(&self) -> bool {
        matches!(
            self,
            Merging::Held {
                refused: Some(_),
                ..
            }
        )
    }

    /// The groups the partials hold, group 0 counted, once each of
    /// `groups` is its place among them; `None` past the most to merge.
    fn held(&mut self, made: usize, groups: &mut [u32]) -> Option<usize> {
        match self {
            Merging::AtMost(most) => (made <= *most).then_some(made),
            Merging::Shown { places, rows } => {
                for group in groups {
                    *group = places[*group as usize];
                }
                Some(*rows + 1)
            }
            Merging::Held {
                hold,
                per_group,
                asked,
                refused,
            } => {
                if refused.is_some() {
                    return None;
                }
                if made > *asked {
                    let bytes = made.saturating_mul(*per_group);
                    if !hold(bytes) {
                        *refused = Some(bytes);
                        return None;
                    }
                    *asked = made;
                }
                Some(made)
            }
        }
    }
}

/// A measure's place among those an ask names.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct AskedIndex(pub(super) usize);

impl<'s> Asked<'s> {
    /// Points this measure, `asked[position]`, at the first of `measures`
    /// that tallies the same distinct values, or gathers the same values
    /// for a percentile or a mode: the same column's state under the same
    /// `FILTER`.
    pub(super) fn share_tally(
        &mut self,
        measures: &mut [Asked<'s>],
        asked: &[&Measure],
        position: usize,
    ) {
        let finish = self.partials.distinct_finish();
        let gathers = self.partials.percentile_pick().is_some();
        if finish.is_none() && !gathers {
            return;
        }
        for (earlier, measure) in measures.iter_mut().enumerate() {
            let same_kind = if finish.is_some() {
                measure.partials.distinct_finish().is_some()
            } else {
                measure.partials.percentile_pick().is_some()
            };
            let alike = measure.shares.is_none()
                && measure.state == self.state
                && same_kind
                && asked[earlier].filter == asked[position].filter;
            if alike {
                if let Some(finish) = finish {
                    measure.partials.share(finish);
                }
                self.shares = Some(AskedIndex(earlier));
                return;
            }
        }
    }
}

fn state_in(cells: &Cells, input: Option<InputIndex>) -> Option<&State> {
    match input {
        Some(input) => Some(cells.state(input)),
        None => None,
    }
}

/// Maximum Cartesian product of pinned keys for direct point-lookup.
const POINT_LOOKUP_MAX: usize = 16;

/// Minimum ratio of bucket cells to probe keys for direct point-lookup.
const POINT_LOOKUP_RATIO: usize = 8;

/// Pre-resolved full rollup-key probes for direct [`Cells::find`] lookups.
// Benchmark: an ask for one of 200,000 keys takes 1.5 µs, against 1.4 ms
// when it scans the cells.
struct PointLookup {
    /// Probe keys laid end to end, `key_parts` codes each.
    keys: Vec<u32>,
    key_parts: usize,
    product: usize,
    /// Indices in `CellLoop::filter` not already guaranteed by `keys`.
    remaining_filters: Vec<usize>,
}

impl PointLookup {
    /// Builds a point-lookup plan when every rollup-key part is pinned by
    /// pre-resolved filter codes and the Cartesian product is at most
    /// [`POINT_LOOKUP_MAX`].
    fn new(key_parts: usize, filter: &[ConditionCheck<'_>]) -> Option<PointLookup> {
        if key_parts == 0 {
            return None;
        }
        let mut pinned: Vec<Option<&[u32]>> = vec![None; key_parts];
        let mut remaining_filters = Vec::new();
        for (index, check) in filter.iter().enumerate() {
            if let Some((part, codes)) = check.pinned_codes()
                && pinned[part.0].is_none()
            {
                pinned[part.0] = Some(codes);
            } else {
                remaining_filters.push(index);
            }
        }
        let mut slices = Vec::with_capacity(key_parts);
        let mut product = 1_usize;
        for slot in pinned {
            let codes = slot?;
            product = product.saturating_mul(codes.len());
            if product > POINT_LOOKUP_MAX {
                return None;
            }
            slices.push(codes);
        }
        Some(PointLookup {
            keys: build_probe_keys(&slices, product),
            key_parts,
            product,
            remaining_filters,
        })
    }
}

/// Builds the Cartesian product of `pinned` slices, laid end to end.
fn build_probe_keys(pinned: &[&[u32]], product: usize) -> Vec<u32> {
    let key_parts = pinned.len();
    let mut keys = Vec::with_capacity(product * key_parts);
    let mut indices = vec![0_usize; key_parts];
    for _ in 0..product {
        for (part, &index) in indices.iter().enumerate() {
            keys.push(pinned[part][index]);
        }
        for part in (0..key_parts).rev() {
            indices[part] += 1;
            if indices[part] < pinned[part].len() {
                break;
            }
            indices[part] = 0;
        }
    }
    keys
}

fn joins_hold(joins: &mut [JoinCheck<'_>], rollup: &Rollup, cells: &Cells, cell: usize) -> bool {
    for join in joins {
        if !join.holds_cell(rollup, cells, cell) {
            return false;
        }
    }
    true
}

fn remaining_hold(
    filter: &mut [ConditionCheck<'_>],
    remaining: &[usize],
    rollup: &Rollup,
    cells: &Cells,
    cell: usize,
) -> bool {
    for &index in remaining {
        if !filter[index].holds_cell(rollup, cells, cell) {
            return false;
        }
    }
    true
}

impl<'s> CellLoop<'s> {
    /// Merges each cell once or not at all. `joins` drop the cells that an
    /// inner, semi or anti join does.
    pub(super) fn ask_once(&mut self, joins: &mut [JoinCheck<'s>], ask: &Ask) {
        if has_impossible(&self.filter) {
            return;
        }
        let rollup = self.rollup;
        let plan = PointLookup::new(rollup.key_parts(), &self.filter);
        // Per cell of a bucket: 1 while it may pass, then its group; 0 for
        // cells passed over. Again per measure with a filter of its own.
        let mut cell_groups = Vec::new();
        let mut measure_groups = Vec::new();
        for covered in buckets(rollup, ask, self.cover) {
            if self.merging.refused() {
                return;
            }
            let cells = covered.cells;
            if let Some(plan) = &plan
                && plan.product * POINT_LOOKUP_RATIO <= cells.len()
            {
                self.probe_bucket(plan, joins, covered.id.start, cells);
                continue;
            }
            self.scan_bucket(
                joins,
                covered.id.start,
                cells,
                &mut cell_groups,
                &mut measure_groups,
            );
        }
    }

    /// Probes pinned keys directly in `cells` using [`Cells::find`].
    fn probe_bucket(
        &mut self,
        plan: &PointLookup,
        joins: &mut [JoinCheck<'s>],
        bucket_start: i64,
        cells: &'s Cells,
    ) {
        let rollup = self.rollup;
        let mut entered = false;
        for key in plan.keys.chunks_exact(plan.key_parts) {
            let Some(cell) = cells.find(key) else {
                continue;
            };
            if !joins_hold(joins, rollup, cells, cell) {
                continue;
            }
            if !remaining_hold(
                &mut self.filter,
                &plan.remaining_filters,
                rollup,
                cells,
                cell,
            ) {
                continue;
            }
            if !entered {
                self.groups.enter(&mut self.by, bucket_start);
                entered = true;
            }
            self.merge_point_cell(cells, cell);
        }
    }

    /// Assigns a single matched cell to its group and merges it into every
    /// asked measure.
    fn merge_point_cell(&mut self, cells: &'s Cells, cell: usize) {
        let rollup = self.rollup;
        let group_id = if self.by.is_empty() {
            1
        } else {
            self.groups.numbers.clear();
            for grouping in &mut self.by {
                self.groups
                    .numbers
                    .push(grouping.number(rollup, cells, cell));
            }
            self.groups.insert()
        };
        let mut group = [group_id];
        let Some(held) = self.merging.held(self.groups.len(), &mut group) else {
            return;
        };
        if group[0] == 0 {
            return;
        }
        for measure in &mut self.measures {
            if measure.shares.is_some() || has_impossible(&measure.filter) {
                continue;
            }
            if all_hold_cell(&mut measure.filter, rollup, cells, cell) {
                measure.partials.grow(held);
                let state = state_in(cells, measure.state);
                measure
                    .partials
                    .merge_cell(group[0], cell, cells.rows(), state);
            }
        }
    }

    /// Scans all cells of one bucket, skipping grouping and measures if no
    /// cell passes the joins and filter.
    fn scan_bucket(
        &mut self,
        joins: &mut [JoinCheck<'s>],
        bucket_start: i64,
        cells: &'s Cells,
        cell_groups: &mut Vec<u32>,
        measure_groups: &mut Vec<u32>,
    ) {
        let rollup = self.rollup;
        cell_groups.clear();
        cell_groups.resize(cells.len(), 1);
        let mut any_kept = !cells.is_empty();
        for join in joins.iter_mut() {
            if !any_kept {
                break;
            }
            any_kept = join.pass(rollup, cells, cell_groups);
        }
        for check in &mut self.filter {
            if !any_kept {
                break;
            }
            any_kept = check.pass(rollup, cells, cell_groups);
        }
        if !any_kept {
            return;
        }
        self.groups.enter(&mut self.by, bucket_start);
        (self.groups).assign(&mut self.by, rollup, cells, cell_groups);
        let made = self.groups.len();
        let Some(held) = self.merging.held(made, cell_groups) else {
            return;
        };
        for measure in &mut self.measures {
            if measure.shares.is_some() || has_impossible(&measure.filter) {
                continue;
            }
            let read = if measure.filter.is_empty() {
                cell_groups.as_slice()
            } else {
                measure_groups.clone_from(cell_groups);
                let mut measure_kept = true;
                for check in &mut measure.filter {
                    if !check.pass(rollup, cells, measure_groups) {
                        measure_kept = false;
                        break;
                    }
                }
                if !measure_kept {
                    continue;
                }
                measure_groups.as_slice()
            };
            measure.partials.grow(held);
            let state = state_in(cells, measure.state);
            measure.partials.merge(read, cells.rows(), state);
        }
    }

    /// One row per group met that meets every HAVING check, in the order
    /// of its keys; with a window, only the rows it shows.
    // Benchmark: `bench/taxi.py`'s ask by hour and zone over six months,
    // 509,200 groups, of which HAVING keeps one in eight.
    pub(super) fn answer_rows(mut self, having: &[HavingCheck], window: Option<Window>) -> Rows {
        let group_count = self.groups.len();
        for measure in &mut self.measures {
            measure.partials.grow(group_count);
        }
        let mut meeting = Vec::with_capacity(group_count);
        for group in 1..group_count {
            if meets(&mut self.measures, group, having) {
                meeting.push(group_number(group));
            }
        }
        let order = self.groups.in_key_order(&self.by, self.rollup, &meeting);
        let cut = Cut::of(window, order.len());
        let mut rows = Vec::with_capacity(cut.end() - cut.first);
        for &group in &order[cut.first..cut.end()] {
            rows.push(self.row(group, group as usize));
        }
        Rows { rows, cut }
    }

    /// The groups `window` shows, in the order of their keys, and where
    /// they lie among all of the groups.
    pub(super) fn shown(&self, window: Option<Window>) -> (Vec<u32>, Cut) {
        let mut every = Vec::with_capacity(self.groups.len());
        every.extend(1..group_number(self.groups.len()));
        let order = self.groups.in_key_order(&self.by, self.rollup, &every);
        let cut = Cut::of(window, order.len());
        (order[cut.first..cut.end()].to_vec(), cut)
    }

    /// The rows of the `shown` groups, from a loop that merged only them
    /// (`Merging::Shown`).
    pub(super) fn shown_rows(mut self, shown: &[u32], cut: Cut) -> Rows {
        for measure in &mut self.measures {
            measure.partials.grow(shown.len() + 1);
        }
        let mut rows = Vec::with_capacity(shown.len());
        for (place, &group) in (1..).zip(shown) {
            rows.push(self.row(group, place));
        }
        Rows { rows, cut }
    }

    /// The row of `group`, whose partial answers are at `place`.
    fn row(&mut self, group: u32, place: usize) -> AnswerRow {
        let mut values = Vec::with_capacity(self.measures.len());
        for position in 0..self.measures.len() {
            values.push(finish(&mut self.measures, position, place));
        }
        AnswerRow {
            keys: self.groups.key_values(&self.by, self.rollup, group),
            values,
        }
    }
}

/// The rows of an answer the cell loop built, and where they lie among
/// all of its rows.
pub(super) struct Rows {
    pub(super) rows: Vec<AnswerRow>,
    pub(super) cut: Cut,
}

/// The answer of the measure at `position` for the partial answers at
/// `place`. A second call gives the same answer.
pub(super) fn finish(measures: &mut [Asked<'_>], position: usize, place: usize) -> Value {
    let Some(AskedIndex(source)) = measures[position].shares else {
        return measures[position].partials.finish(place);
    };
    if let Some(pick) = measures[position].partials.percentile_pick() {
        return measures[source].partials.answer_as(place, pick);
    }
    let distinct = measures[position].partials.distinct_finish();
    let distinct = distinct.expect("only a distinct or a gathering measure shares");
    measures[source].partials.finish_as(place, distinct)
}
