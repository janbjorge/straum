//! The cell loop: the pass an ask makes over the cells it reads, bucket by
//! bucket, dropping the cells its filter and joins fail and merging the
//! rest into their groups. A view whose joins find one dim row a key at
//! most walks each cell once; one whose joins can repeat a cell walks it
//! once per join row, as PostgreSQL repeats the fact row.

use std::mem;

use crate::aggregate::Partials;
use crate::ask::Ask;
use crate::hash::FastMap;
use crate::projection::{AttributeIndex, Projection};
use crate::rollup::{Cells, Cover, InputIndex, PartIndex, Rollup, State};
use crate::spec::{Measure, RefIndex, RefKind};
use crate::value::{Datum, Value};

use super::ask::{HavingCheck, buckets, meets};
use super::bound::{JoinRow, keep};
use super::groups::{Grouping, Groups};
use super::lookup::{ConditionCheck, JoinCheck, all_hold, all_hold_cell, has_impossible};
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
    /// The loop for a view that counts each cell once or not at all:
    /// one row a key at most, none joined through another dim. `joins` drop
    /// the cells an inner, semi or anti join does.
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

    /// The loop for a view whose joins repeat a cell: each cell once per
    /// join row its joins resolve it to.
    pub(super) fn ask_expanded(&mut self, ask: &Ask, expander: &mut Expander<'s>) {
        if has_impossible(&self.filter) {
            return;
        }
        let rollup = self.rollup;
        for covered in buckets(rollup, ask, self.cover) {
            if self.merging.refused() {
                return;
            }
            let cells = covered.cells;
            self.groups.enter(&mut self.by, covered.id.start);
            for cell in 0..cells.len() {
                for row in expander.expand(rollup, cells.key(cell)) {
                    if all_hold(&mut self.filter, rollup, cells, cell, row) {
                        self.merge_row(cells, cell, row);
                    }
                }
            }
        }
    }

    /// Merges `cell` under one join row into its group.
    fn merge_row(&mut self, cells: &'s Cells, cell: usize, row: &JoinRow<'_>) {
        let rollup = self.rollup;
        let groups = &mut self.groups;
        groups.numbers.clear();
        for grouping in &self.by {
            groups.numbers.push(grouping.number_in(cells, cell, row));
        }
        let mut group = [groups.insert()];
        let Some(held) = self.merging.held(groups.len(), &mut group) else {
            return;
        };
        for measure in &mut self.measures {
            if measure.shares.is_some() || has_impossible(&measure.filter) {
                continue;
            }
            measure.partials.grow(held);
            if all_hold(&mut measure.filter, rollup, cells, cell, row) {
                let state = state_in(cells, measure.state);
                (measure.partials).merge_cell(group[0], cell, cells.rows(), state);
            }
        }
    }

    /// One row per group met that meets every HAVING check, in the order
    /// of its keys; with a window, only the rows it shows. A group's
    /// checked measures are finished first and kept; a group they drop
    /// finishes no other measure and reads no keys.
    // Benchmark: `bench/taxi.py`'s ask by hour and zone over six months,
    // 509,200 groups, of which HAVING keeps one in eight.
    pub(super) fn answer_rows(self, having: &[HavingCheck], window: Option<Window>) -> Rows {
        let CellLoop {
            rollup,
            by,
            groups,
            mut measures,
            ..
        } = self;
        let group_count = groups.len();
        for measure in &mut measures {
            measure.partials.grow(group_count);
        }
        let mut values = vec![Value::Null; measures.len()];
        if having.is_empty() {
            return rows_without_having(&groups, &by, rollup, &mut measures, &mut values, window);
        }
        // Exclude Spread measures from `Which::Checked`: `meets()` reads
        // moments directly, so `Spread::answer` runs only for emitted rows.
        let mut checked = vec![false; measures.len()];
        for check in having {
            if measures[check.position].partials.spread().is_none() {
                checked[check.position] = true;
            }
        }
        let checked_positions = positions_of(&checked);
        let mut meeting = Vec::new();
        let mut kept_values = Vec::new();
        for place in 1..group_count {
            if !checked_positions.is_empty() {
                finish_where(&mut measures, &checked, Which::Checked, place, &mut values);
            }
            if meets(&measures, place, &values, having) {
                meeting.push(u32::try_from(place).expect("fewer groups than cells"));
                for &position in &checked_positions {
                    kept_values.push(mem::replace(&mut values[position], Value::Null));
                }
            }
        }
        // Sort only the surviving groups in key order before cutting to the window.
        let order = groups.order_subset(&by, rollup, &meeting);
        let cut = Cut::of(window, order.len());
        let mut rows = Vec::with_capacity(cut.end() - cut.first);
        for &slot_one_based in &order[cut.first..cut.end()] {
            let slot = slot_one_based as usize - 1;
            let group = meeting[slot];
            let first_value = slot * checked_positions.len();
            for (offset, &position) in checked_positions.iter().enumerate() {
                let value = &mut kept_values[first_value + offset];
                values[position] = mem::replace(value, Value::Null);
            }
            finish_where(
                &mut measures,
                &checked,
                Which::Unchecked,
                group as usize,
                &mut values,
            );
            rows.push(AnswerRow {
                keys: groups.key_values(&by, rollup, group),
                values: values.clone(),
            });
        }
        Rows { rows, cut }
    }
}

/// Builds the answer rows for `window` when the ask has no HAVING clause.
fn rows_without_having(
    groups: &Groups,
    by: &[Grouping<'_>],
    rollup: &Rollup,
    measures: &mut [Asked<'_>],
    values: &mut [Value],
    window: Option<Window>,
) -> Rows {
    let unchecked = vec![false; measures.len()];
    let kept = groups.in_key_order(by, rollup);
    let cut = Cut::of(window, kept.len());
    let mut rows = Vec::with_capacity(cut.end() - cut.first);
    for &group in &kept[cut.first..cut.end()] {
        finish_where(
            measures,
            &unchecked,
            Which::Unchecked,
            group as usize,
            values,
        );
        rows.push(AnswerRow {
            keys: groups.key_values(by, rollup, group),
            values: values.to_vec(),
        });
    }
    Rows { rows, cut }
}

impl CellLoop<'_> {
    /// The groups `window` shows, in the order of their keys, and where
    /// they lie among all of the groups.
    pub(super) fn shown(&self, window: Option<Window>) -> (Vec<u32>, Cut) {
        let kept = self.groups.in_key_order(&self.by, self.rollup);
        let cut = Cut::of(window, kept.len());
        (kept[cut.first..cut.end()].to_vec(), cut)
    }

    /// The rows of the `shown` groups, from a loop that merged only them
    /// (`Merging::Shown`).
    pub(super) fn shown_rows(self, shown: &[u32], cut: Cut) -> Rows {
        let CellLoop {
            rollup,
            by,
            groups,
            mut measures,
            ..
        } = self;
        let unchecked = vec![false; measures.len()];
        let mut values = vec![Value::Null; measures.len()];
        let mut rows = Vec::with_capacity(shown.len());
        for measure in &mut measures {
            measure.partials.grow(shown.len() + 1);
        }
        for (place, &group) in (1..).zip(shown) {
            finish_where(
                &mut measures,
                &unchecked,
                Which::Unchecked,
                place,
                &mut values,
            );
            rows.push(AnswerRow {
                keys: groups.key_values(&by, rollup, group),
                values: values.clone(),
            });
        }
        Rows { rows, cut }
    }
}

/// The rows of an answer the cell loop built, and where they lie among
/// all of its rows.
pub(super) struct Rows {
    pub(super) rows: Vec<AnswerRow>,
    pub(super) cut: Cut,
}

/// Which of a group's measures to finish: those a HAVING check reads, or
/// the rest.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Which {
    Checked,
    Unchecked,
}

/// The places of the measures `checked` marks.
fn positions_of(checked: &[bool]) -> Vec<usize> {
    let mut positions = Vec::new();
    for (position, &is_checked) in checked.iter().enumerate() {
        if is_checked {
            positions.push(position);
        }
    }
    positions
}

/// Finishes `group`'s measures of the kind `which` into their place among
/// `values`.
fn finish_where(
    measures: &mut [Asked<'_>],
    checked: &[bool],
    which: Which,
    group: usize,
    values: &mut [Value],
) {
    for position in 0..measures.len() {
        let kind = if checked[position] {
            Which::Checked
        } else {
            Which::Unchecked
        };
        if kind != which {
            continue;
        }
        values[position] = match measures[position].shares {
            Some(AskedIndex(source)) => {
                if let Some(pick) = measures[position].partials.percentile_pick() {
                    measures[source].partials.answer_as(group, pick)
                } else {
                    let finish = measures[position].partials.distinct_finish();
                    let finish = finish.expect("only a distinct or a gathering measure shares");
                    measures[source].partials.finish_as(group, finish)
                }
            }
            None => measures[position].partials.finish(group),
        };
    }
}

/// Enumerates how each cell's joins resolve, once per distinct tuple of
/// its join codes.
pub(super) struct Expander<'s> {
    plans: Vec<RefPlan<'s>>,
    /// The rollup-key parts the refs read, each once.
    parts: Vec<PartIndex>,
    /// The codes of `parts` of the cell at hand, kept to spare an
    /// allocation per cell.
    tuple: Vec<u32>,
    /// Each tuple's place in `resolved`.
    memo: FastMap<Box<[u32]>, usize>,
    resolved: Vec<Vec<JoinRow<'s>>>,
}

/// One ref, as the expander resolves it.
pub(super) struct RefPlan<'s> {
    pub(super) kind: RefKind,
    pub(super) projection: &'s Projection,
    /// Where each column of the ref's key comes from.
    pub(super) via: Vec<ViaFrom>,
}

impl RefPlan<'_> {
    /// Whether the ref keeps or drops a cell without repeating it: its key
    /// finds one row at most, or its join keeps no row, and its key comes
    /// from the cell alone.
    pub(super) fn counts_once(&self) -> bool {
        if self.kind.repeats() && !self.projection.is_unique() {
            return false;
        }
        for via in &self.via {
            if let ViaFrom::Through { .. } = via {
                return false;
            }
        }
        true
    }
}

/// Where a ref's key column comes from: a cell's part, or an attribute
/// of a ref before it.
pub(super) enum ViaFrom {
    KeyPart(PartIndex),
    Through {
        reference: RefIndex,
        attribute: AttributeIndex,
    },
}

impl<'s> Expander<'s> {
    /// The expander for `plans`, one per ref; none when each counts a
    /// cell once.
    pub(super) fn new(plans: Vec<RefPlan<'s>>) -> Option<Expander<'s>> {
        let mut parts = Vec::new();
        let mut every_once = true;
        for plan in &plans {
            every_once &= plan.counts_once();
            for via in &plan.via {
                if let ViaFrom::KeyPart(part) = via
                    && !parts.contains(part)
                {
                    parts.push(*part);
                }
            }
        }
        if every_once {
            return None;
        }
        Some(Expander {
            plans,
            parts,
            tuple: Vec::new(),
            memo: FastMap::default(),
            resolved: Vec::new(),
        })
    }

    fn expand(&mut self, rollup: &Rollup, key: &[u32]) -> &[JoinRow<'s>] {
        self.tuple.clear();
        for part in &self.parts {
            self.tuple.push(key[part.0]);
        }
        let index = if let Some(&index) = self.memo.get(self.tuple.as_slice()) {
            index
        } else {
            let rows = self.resolve(rollup, key);
            let index = self.resolved.len();
            self.resolved.push(rows);
            self.memo.insert(self.tuple.as_slice().into(), index);
            index
        };
        &self.resolved[index]
    }

    /// Every join row the refs resolve a cell to, in ref order: a ref's key
    /// comes from the cell or from a ref before it, and its kind says what
    /// of the rows matched goes on.
    fn resolve(&self, rollup: &Rollup, key: &[u32]) -> Vec<JoinRow<'s>> {
        let mut rows: Vec<JoinRow<'s>> = vec![Vec::new()];
        let mut dim_key = Vec::new();
        for plan in &self.plans {
            let mut next = Vec::new();
            for row in &rows {
                dim_key.clear();
                for via in &plan.via {
                    dim_key.push(self.via_value(rollup, key, row, via).clone());
                }
                keep(plan.kind, plan.projection.matches(&dim_key), row, &mut next);
            }
            rows = next;
        }
        rows
    }

    /// The value of one column of a ref's key, for the cell with `key`
    /// under the join row `row` of the refs before it.
    // The value borrows the rollup or a projection, so both share `'r`.
    fn via_value<'r>(
        &'r self,
        rollup: &'r Rollup,
        key: &[u32],
        row: &JoinRow<'_>,
        via: &ViaFrom,
    ) -> &'r Datum {
        match *via {
            ViaFrom::KeyPart(part) => rollup.value(part, key[part.0]),
            ViaFrom::Through {
                reference,
                attribute,
            } => self.plans[reference.0]
                .projection
                .value_in(attribute, row[reference.0]),
        }
    }
}
