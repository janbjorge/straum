//! The aggregates a measure may name, and how an ask merges cells into
//! one answer per group. An ask hands each bucket's cell states to
//! [`Partials`], which keeps one running partial per group and turns it
//! into a [`Value`] at the end. Every match on `Aggregate` is here, so a
//! new aggregate is one variant and the arms the compiler asks for.

use crate::column::{Counts, Squares};
use crate::gathered::{Gathered, Pick, gathered_none};
use crate::identifier::Identifier;
use crate::rollup::{State, StateKind};
use crate::spread::{Moments, SPREAD_PLACES, Spread};
use crate::tally::{Distinct, Tallied, Tally, distinct_none};
use crate::value::Value;
use crate::wide::U256;

/// What a measure reads of its input column, which decides the types the
/// column may have.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reads {
    /// Integers, which a load makes of a numeric by its scale.
    Numbers,
    /// Values told apart, of any type but a time.
    Values,
    /// Whether there is a value, of any type.
    Nullness,
    /// True or false.
    Booleans,
}

/// What a measure gives an answer, which decides what HAVING may compare
/// it with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Answers {
    /// Integers in the column's scale, an average of them, or a variance
    /// or deviation of them in a scale of its own.
    Numbers,
    /// True or false.
    Booleans,
}

/// The aggregate function of a measure, and the column it reads.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Aggregate {
    Count,
    CountNotNull(Identifier),
    Sum(Identifier),
    Min(Identifier),
    Max(Identifier),
    Avg(Identifier),
    CountDistinct(Identifier),
    BoolAnd(Identifier),
    BoolOr(Identifier),
    PercentileDisc {
        fraction: Fraction,
        column: Identifier,
    },
    VarSamp(Identifier),
    VarPop(Identifier),
    StddevSamp(Identifier),
    StddevPop(Identifier),
    Mode(Identifier),
    SumDistinct(Identifier),
    AvgDistinct(Identifier),
}

/// A fraction from 0 to 1 as written: its digits and how many follow the
/// point, so a spec compares exactly.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Fraction {
    pub units: u64,
    pub places: u32,
}

impl Fraction {
    /// `None` above 1.
    pub fn new(units: u64, places: u32) -> Option<Fraction> {
        let one = 10u64.checked_pow(places)?;
        if units > one {
            return None;
        }
        Some(Fraction { units, places })
    }

    /// The 1-based position of the value `percentile_disc` gives among
    /// `total`. PostgreSQL takes `ceil(fraction * total)` in float8, which
    /// differs from exact math where the product falls near a whole number:
    /// 0.07 of 100 is rank 8 there, not 7.
    #[cfg(test)]
    pub(crate) fn rank(self, total: u64) -> u64 {
        rank_of(self.to_f64(), total)
    }

    /// The f64 nearest the fraction, as PostgreSQL reads its text.
    #[expect(
        clippy::cast_precision_loss,
        clippy::cast_possible_wrap,
        reason = "the units are below 2^53 and the places at most 22 there"
    )]
    pub(crate) fn to_f64(self) -> f64 {
        // Below 2^53 the units are exact in f64, and so is 10^22 at most.
        // The quotient then rounds once, as the parse of the text does.
        if self.units < 1 << 53 && self.places <= 22 {
            return self.units as f64 / 10f64.powi(self.places as i32);
        }
        format!("{}e-{}", self.units, self.places)
            .parse()
            .expect("digits and an exponent parse as f64")
    }
}

/// The 1-based position of a preconverted `fraction` among `total`.
#[expect(
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "PostgreSQL rounds in float8 too, and the product lies in 0..=total"
)]
pub(crate) fn rank_of(fraction: f64, total: u64) -> u64 {
    ((fraction * total as f64).ceil() as u64).clamp(1, total)
}

#[cfg(test)]
mod fraction_tests {
    use super::{Fraction, rank_of};
    use crate::test_rng::Rng;

    fn parsed(units: u64, places: u32) -> f64 {
        format!("{units}e-{places}").parse().unwrap()
    }

    /// Each fraction of 22 places at most and units below 2^53 divides to
    /// the f64 its text parses to, bit for bit.
    #[test]
    fn a_fraction_divides_to_the_f64_its_text_parses_to() {
        let mut rng = Rng::new(3);
        for places in 0..=22 {
            let most = 10u64.saturating_pow(places).min((1 << 53) - 1);
            let mut units: Vec<u64> = (0..=most.min(10_000)).collect();
            for _ in 0..20_000 {
                units.push(rng.below(most + 1));
            }
            units.push(most);
            for units in units {
                let fraction = Fraction { units, places };
                let (divided, text) = (fraction.to_f64(), parsed(units, places));
                assert_eq!(divided.to_bits(), text.to_bits(), "{units}e-{places}");
            }
        }
    }

    /// A fraction of 17 digits has units past 2^53, so it reads its text.
    /// A division would round twice and miss the nearest f64.
    #[test]
    fn a_fraction_of_17_digits_reads_its_text() {
        const UNITS: u64 = 47_389_477_056_079_149;
        let fraction = Fraction::new(UNITS, 17).unwrap();
        let text = parsed(UNITS, 17);
        assert_eq!(fraction.to_f64().to_bits(), text.to_bits());
        assert_eq!(fraction.rank(100), rank_of(fraction.to_f64(), 100));
        #[expect(clippy::cast_precision_loss, reason = "the loss is the point")]
        let divided = UNITS as f64 / 1e17;
        assert_ne!(divided.to_bits(), text.to_bits());
    }
}

impl Aggregate {
    /// The column the aggregate reads; none for `count(*)`.
    pub fn input(&self) -> Option<&Identifier> {
        match self {
            Aggregate::Count => None,
            Aggregate::CountNotNull(column)
            | Aggregate::Sum(column)
            | Aggregate::Avg(column)
            | Aggregate::Min(column)
            | Aggregate::Max(column)
            | Aggregate::PercentileDisc { column, .. }
            | Aggregate::CountDistinct(column)
            | Aggregate::BoolAnd(column)
            | Aggregate::BoolOr(column)
            | Aggregate::VarSamp(column)
            | Aggregate::VarPop(column)
            | Aggregate::StddevSamp(column)
            | Aggregate::StddevPop(column)
            | Aggregate::Mode(column)
            | Aggregate::SumDistinct(column)
            | Aggregate::AvgDistinct(column) => Some(column),
        }
    }

    /// The scale of the answer, for an input column of `column_scale`: a
    /// variance is in the column's units squared, so twice its scale, and
    /// a variance and a deviation keep [`SPREAD_PLACES`] more.
    pub(crate) fn answer_scale(&self, column_scale: u32) -> u32 {
        match self.spread() {
            Some(Spread::VarSamp | Spread::VarPop) => 2 * column_scale + SPREAD_PLACES,
            Some(Spread::StddevSamp | Spread::StddevPop) => column_scale + SPREAD_PLACES,
            None => column_scale,
        }
    }

    /// Which spread the aggregate gives, if it is a variance or deviation.
    fn spread(&self) -> Option<Spread> {
        match self {
            Aggregate::VarSamp(_) => Some(Spread::VarSamp),
            Aggregate::VarPop(_) => Some(Spread::VarPop),
            Aggregate::StddevSamp(_) => Some(Spread::StddevSamp),
            Aggregate::StddevPop(_) => Some(Spread::StddevPop),
            _ => None,
        }
    }

    /// What the measure's answer is: a number, or for `bool_and` and
    /// `bool_or` true or false.
    pub(crate) fn answers(&self) -> Answers {
        match self {
            Aggregate::BoolAnd(_) | Aggregate::BoolOr(_) => Answers::Booleans,
            Aggregate::Count
            | Aggregate::CountNotNull(_)
            | Aggregate::Sum(_)
            | Aggregate::Avg(_)
            | Aggregate::Min(_)
            | Aggregate::Max(_)
            | Aggregate::PercentileDisc { .. }
            | Aggregate::CountDistinct(_)
            | Aggregate::VarSamp(_)
            | Aggregate::VarPop(_)
            | Aggregate::StddevSamp(_)
            | Aggregate::StddevPop(_)
            | Aggregate::Mode(_)
            | Aggregate::SumDistinct(_)
            | Aggregate::AvgDistinct(_) => Answers::Numbers,
        }
    }

    /// What the aggregate reads of its column; none for `count(*)`.
    pub fn reads(&self) -> Option<Reads> {
        let kind = self.state_kind()?;
        match self {
            // Adds its values, so they must be numbers, though the state
            // it shares with `count(DISTINCT c)` tells any values apart.
            Aggregate::SumDistinct(_) | Aggregate::AvgDistinct(_) => Some(Reads::Numbers),
            _ => Some(kind.reads()),
        }
    }

    /// The form of cell state the aggregate keeps of its column; none for
    /// `count(*)`, which reads the cell's row count.
    pub(crate) fn state_kind(&self) -> Option<StateKind> {
        match self {
            Aggregate::Count => None,
            Aggregate::CountNotNull(_) => Some(StateKind::Count),
            Aggregate::Sum(_) | Aggregate::Avg(_) => Some(StateKind::Sum),
            Aggregate::Min(_)
            | Aggregate::Max(_)
            | Aggregate::PercentileDisc { .. }
            | Aggregate::Mode(_) => Some(StateKind::Extent),
            Aggregate::CountDistinct(_) | Aggregate::SumDistinct(_) | Aggregate::AvgDistinct(_) => {
                Some(StateKind::Distinct)
            }
            Aggregate::BoolAnd(_) | Aggregate::BoolOr(_) => Some(StateKind::Bools),
            Aggregate::VarSamp(_)
            | Aggregate::VarPop(_)
            | Aggregate::StddevSamp(_)
            | Aggregate::StddevPop(_) => Some(StateKind::Spread),
        }
    }
}

/// Copies of each group's partial, cell `cell` merging into copy
/// `cell % LANES`. Most cells of a bucket can fall in one group, and adds
/// to one place in memory each wait on the last; spread over copies, they
/// overlap.
const LANES: usize = 4;

/// Where cell `cell` of group `group` merges among the partials.
fn lane(cell: usize, group: u32) -> usize {
    group as usize * LANES + cell % LANES
}

// The closures below are visitors: the column walks its cells in the
// width it keeps them in, and hands each count over.
// Benchmark: tests/cost/main.rs an_ask_stays_within_its_time_per_cell, by
// borough, least of 6 runs: 10.1 ns a cell with visitors, 15.3 ns with a
// `for` loop calling `Counts::get` and `Sums::get` per cell.

fn add_counts(partials: &mut [u64], groups: &[u32], counts: &Counts) {
    counts.each(groups, |cell, group, count| {
        partials[lane(cell, group)] += count;
    });
}

fn take_counts(partials: &mut [u64], groups: &[u32], counts: &Counts) {
    counts.each(groups, |cell, group, count| {
        partials[lane(cell, group)] -= count;
    });
}

/// The one group every cell of a bucket falls in, if they all fall in one.
fn single_group(groups: &[u32]) -> Option<u32> {
    let first = *groups.first()?;
    for &group in groups {
        if group != first {
            return None;
        }
    }
    Some(first)
}

/// Whether any cell holds a value: an empty cell's min lies above its max.
fn any_value(mins: &[i64], maxs: &[i64]) -> bool {
    for (min, max) in mins.iter().zip(maxs) {
        if min <= max {
            return true;
        }
    }
    false
}

/// Adds the sum of squares of every cell into lane `at`. Only a variance
/// or standard deviation fills `squares`, and only its cells hold them.
fn merge_squares(squares: &mut [U256], at: usize, cell_squares: Option<&Squares>) {
    let Some(cell_squares) = cell_squares else {
        return;
    };
    if squares.is_empty() {
        return;
    }
    squares[at] = squares[at].wrapping_add(cell_squares.total());
}

/// Bits in one group's boolean partial: bit 0 is a true seen, bit 1 a false.
const SEEN_TRUE: u8 = 1;
const SEEN_FALSE: u8 = 2;

/// Marks `bit` in `flags` for each cell whose count in `counts` is above zero.
fn mark_seen(flags: &mut [u8], groups: &[u32], counts: &Counts, bit: u8) {
    counts.each(groups, |_cell, group, count| {
        if count > 0 {
            flags[group as usize] |= bit;
        }
    });
}

/// Which end of a column's values a [`Partials::Extreme`] keeps.
#[derive(Debug, Clone, Copy)]
pub(crate) enum End {
    Least,
    Greatest,
}

impl End {
    /// The value of an empty cell set: no value lies beyond it.
    fn start(self) -> i64 {
        match self {
            End::Least => i64::MAX,
            End::Greatest => i64::MIN,
        }
    }

    /// The one of `kept` and `value` that lies nearer this end.
    fn fold(self, kept: i64, value: i64) -> i64 {
        match self {
            End::Least => kept.min(value),
            End::Greatest => kept.max(value),
        }
    }

    /// The lower or the upper of two bounds, as this end needs.
    fn bound<T>(self, min: T, max: T) -> T {
        match self {
            End::Least => min,
            End::Greatest => max,
        }
    }
}

/// Folds the cells' bounds at `end` into `value` in a local register,
/// checking the other bound only when `value` stays at `end.start()` and
/// no value was seen yet.
fn merge_extreme_into(end: End, value: &mut i64, seen: &mut bool, mins: &[i64], maxs: &[i64]) {
    let bounds = end.bound(mins, maxs);
    let mut best = *value;
    for &bound in bounds {
        best = end.fold(best, bound);
    }
    *value = best;
    if !*seen {
        *seen = best != end.start() || any_value(mins, maxs);
    }
}

/// Marks true/false bits in `flag` for a single cell.
fn merge_bool_cell(flag: &mut u8, cell: usize, cell_trues: &Counts, cell_falses: &Counts) {
    if cell_trues.get(cell) > 0 {
        *flag |= SEEN_TRUE;
    }
    if cell_falses.get(cell) > 0 {
        *flag |= SEEN_FALSE;
    }
}

/// Marks true/false bits in `flag` for all cells of one bucket.
fn merge_bools_into(flag: &mut u8, cell_trues: &Counts, cell_falses: &Counts) {
    if *flag & SEEN_TRUE == 0 && cell_trues.any() {
        *flag |= SEEN_TRUE;
    }
    if *flag & SEEN_FALSE == 0 && cell_falses.any() {
        *flag |= SEEN_FALSE;
    }
}

/// One measure merged over cells, per group: entries `group * LANES..`
/// are group `group`'s. Group 0 takes the cells an ask passes over, so
/// merging needs no test per cell; [`Partials::finish`] never reads it.
// `'s` borrows the cells the ask reads: a count of distinct values
// keeps references to their values rather than copies.
pub(crate) enum Partials<'s> {
    Count(Vec<u64>),
    /// A sum, an average, a variance and a deviation merge alike and part
    /// only when finished. Only the last two fill `squares`.
    Sum {
        sums: Vec<i128>,
        counts: Vec<u64>,
        squares: Vec<U256>,
        finish: Finish,
    },
    /// The least or the greatest value, as `end` says: `end.start()` while
    /// there is none. `seen` tells whether there is one.
    Extreme {
        end: End,
        values: Vec<i64>,
        seen: Vec<bool>,
    },
    /// `count`, `sum` and `avg` of distinct values merge alike and part
    /// only when finished. Each group's tally is kept once worked out, so
    /// the other distinct measures of the column read it too.
    Distinct {
        seen: Vec<Distinct<'s>>,
        tallies: Vec<Option<Tally>>,
        tallied: Tallied,
        finish: DistinctFinish,
    },
    /// Each group's values with their counts, for a percentile or a mode.
    Percentile {
        pick: Pick,
        values: Vec<Gathered<'s>>,
    },
    /// A `bool_and` and a `bool_or` merge alike and part only when finished.
    /// One byte per group: bit 0 for true seen, bit 1 for false seen.
    Bools {
        flags: Vec<u8>,
        all: bool,
    },
}

/// What a [`Partials::Distinct`] gives when finished.
#[derive(Debug, Clone, Copy)]
pub(crate) enum DistinctFinish {
    Count,
    Sum,
    Avg,
}

/// What a [`Partials::Sum`] gives when finished.
#[derive(Debug, Clone, Copy)]
pub(crate) enum Finish {
    Sum,
    Avg,
    Spread(Spread),
}

impl<'s> Partials<'s> {
    /// No group yet, for the measure's aggregate.
    pub(crate) fn new(aggregate: &Aggregate) -> Partials<'s> {
        match aggregate {
            Aggregate::Count | Aggregate::CountNotNull(_) => Partials::Count(Vec::new()),
            Aggregate::Sum(_) => Partials::sums(Finish::Sum),
            Aggregate::Avg(_) => Partials::sums(Finish::Avg),
            Aggregate::Min(_) => Partials::extreme(End::Least),
            Aggregate::Max(_) => Partials::extreme(End::Greatest),
            Aggregate::CountDistinct(_) => Partials::distinct(DistinctFinish::Count),
            Aggregate::SumDistinct(_) => Partials::distinct(DistinctFinish::Sum),
            Aggregate::AvgDistinct(_) => Partials::distinct(DistinctFinish::Avg),
            &Aggregate::PercentileDisc { fraction, .. } => Partials::Percentile {
                pick: Pick::Rank(fraction.to_f64()),
                values: Vec::new(),
            },
            Aggregate::Mode(_) => Partials::Percentile {
                pick: Pick::Mode,
                values: Vec::new(),
            },
            Aggregate::BoolAnd(_) | Aggregate::BoolOr(_) => Partials::Bools {
                flags: Vec::new(),
                all: matches!(aggregate, Aggregate::BoolAnd(_)),
            },
            Aggregate::VarSamp(_)
            | Aggregate::VarPop(_)
            | Aggregate::StddevSamp(_)
            | Aggregate::StddevPop(_) => {
                let spread = aggregate.spread().expect("a variance or deviation");
                Partials::sums(Finish::Spread(spread))
            }
        }
    }

    fn distinct(finish: DistinctFinish) -> Partials<'s> {
        Partials::Distinct {
            seen: Vec::new(),
            tallies: Vec::new(),
            tallied: finish.tallied(),
            finish,
        }
    }

    fn extreme(end: End) -> Partials<'s> {
        Partials::Extreme {
            end,
            values: Vec::new(),
            seen: Vec::new(),
        }
    }

    fn sums(finish: Finish) -> Partials<'s> {
        Partials::Sum {
            sums: Vec::new(),
            counts: Vec::new(),
            squares: Vec::new(),
            finish,
        }
    }

    /// The bytes that one group takes in these partials, `LANES` lanes of
    /// each part; a set or a list counts its handle only.
    pub(crate) fn group_bytes(&self) -> usize {
        match self {
            Partials::Count(_) => size_of::<u64>() * LANES,
            Partials::Sum { finish, .. } => {
                let squares = if let Finish::Spread(_) = finish {
                    size_of::<U256>()
                } else {
                    0
                };
                (size_of::<i128>() + size_of::<u64>() + squares) * LANES
            }
            Partials::Extreme { .. } => (size_of::<i64>() + size_of::<bool>()) * LANES,
            Partials::Distinct { .. } => size_of::<Distinct>() + size_of::<Option<Tally>>(),
            Partials::Percentile { .. } => size_of::<Gathered>(),
            Partials::Bools { .. } => size_of::<u8>(),
        }
    }

    /// Makes room for `groups` groups, group 0 counted.
    pub(crate) fn grow(&mut self, groups: usize) {
        let lanes = groups * LANES;
        match self {
            Partials::Count(counts) => counts.resize(lanes, 0),
            Partials::Sum {
                sums,
                counts,
                squares,
                finish,
            } => {
                sums.resize(lanes, 0);
                counts.resize(lanes, 0);
                if let Finish::Spread(_) = finish {
                    squares.resize(lanes, U256::ZERO);
                }
            }
            Partials::Extreme { end, values, seen } => {
                values.resize(lanes, end.start());
                seen.resize(lanes, false);
            }
            // A set per lane would cost a merge of sets; one per group.
            Partials::Distinct { seen, tallies, .. } => {
                seen.resize_with(groups, distinct_none);
                tallies.resize(groups, None);
            }
            Partials::Percentile { values, .. } => values.resize_with(groups, gathered_none),
            Partials::Bools { flags, .. } => flags.resize(groups, 0),
        }
    }

    /// Merges every cell of a bucket into its group, `groups` giving each
    /// cell's. `rows` are the cells' rows, which a count is and which a
    /// column's nulls are taken from.
    pub(crate) fn merge(&mut self, groups: &[u32], rows: &Counts, state: Option<&'s State>) {
        if let Some(group) = single_group(groups) {
            return self.merge_into(group, rows, state);
        }
        match (self, state) {
            (Partials::Count(counts), None) => add_counts(counts, groups, rows),
            (Partials::Count(counts), Some(State::Count { nulls } | State::Sum { nulls, .. })) => {
                add_counts(counts, groups, rows);
                take_counts(counts, groups, nulls);
            }
            (
                Partials::Sum {
                    sums,
                    counts,
                    squares,
                    ..
                },
                Some(State::Sum {
                    sums: cell_sums,
                    nulls,
                    squares: cell_squares,
                }),
            ) => {
                // Benchmark: as for `add_counts`.
                cell_sums.each(rows, groups, |cell, group, sum, count| {
                    let at = lane(cell, group);
                    sums[at] += sum;
                    counts[at] += count;
                });
                take_counts(counts, groups, nulls);
                if let Some(cell_squares) = cell_squares
                    && !squares.is_empty()
                {
                    cell_squares.each(groups, |cell, group, square| {
                        let at = lane(cell, group);
                        squares[at] = squares[at].wrapping_add(square);
                    });
                }
            }
            (Partials::Extreme { end, values, seen }, Some(State::Extent { mins, maxs, .. })) => {
                let cells = groups.iter().zip(mins).zip(maxs);
                for (cell, ((&group, &min), &max)) in cells.enumerate() {
                    let at = lane(cell, group);
                    values[at] = end.fold(values[at], end.bound(min, max));
                    seen[at] |= min <= max;
                }
            }
            (partials, state) => partials.merge_collected(groups, state),
        }
    }

    /// The rest of [`Partials::merge`]: the aggregates that collect values
    /// rather than add them, and the booleans.
    fn merge_collected(&mut self, groups: &[u32], state: Option<&'s State>) {
        match (self, state) {
            (Partials::Distinct { seen, .. }, Some(State::Distinct(cells))) => {
                // Unlike a sum, a value set costs its group 0 merge.
                for (cell, &group) in groups.iter().enumerate() {
                    if group != 0 {
                        seen[group as usize].meet(cells, cell);
                    }
                }
            }
            (Partials::Distinct { seen, .. }, Some(State::Extent { counts, .. })) => {
                for (&group, counts) in groups.iter().zip(counts) {
                    if group != 0 {
                        seen[group as usize].meet_numbers(counts);
                    }
                }
            }
            (Partials::Percentile { values, .. }, Some(State::Extent { counts, .. })) => {
                for (&group, counts) in groups.iter().zip(counts) {
                    if group != 0 {
                        values[group as usize].meet(counts);
                    }
                }
            }
            (
                Partials::Bools { flags, .. },
                Some(State::Bools {
                    trues: cell_trues,
                    falses: cell_falses,
                }),
            ) => {
                mark_seen(flags, groups, cell_trues, SEEN_TRUE);
                mark_seen(flags, groups, cell_falses, SEEN_FALSE);
            }
            _ => unreachable!("Aggregate::state_kind names the state the measure reads"),
        }
    }

    /// One cell into one group, for a cell that counts more than once or
    /// under several groups.
    pub(crate) fn merge_cell(
        &mut self,
        group: u32,
        cell: usize,
        rows: &Counts,
        state: Option<&'s State>,
    ) {
        // Group 0 is never finished, and a value set or list costs its merge.
        if group == 0 {
            return;
        }
        let at = lane(cell, group);
        match (self, state) {
            (Partials::Count(counts), None) => counts[at] += rows.get(cell),
            (Partials::Count(counts), Some(State::Count { nulls } | State::Sum { nulls, .. })) => {
                counts[at] += rows.get(cell) - nulls.get(cell);
            }
            (
                Partials::Sum {
                    sums,
                    counts,
                    squares,
                    ..
                },
                Some(State::Sum {
                    sums: cell_sums,
                    nulls,
                    squares: cell_squares,
                }),
            ) => {
                sums[at] += cell_sums.get(cell);
                counts[at] += rows.get(cell) - nulls.get(cell);
                if let Some(cell_squares) = cell_squares
                    && !squares.is_empty()
                {
                    squares[at] = squares[at].wrapping_add(cell_squares.get(cell));
                }
            }
            (Partials::Extreme { end, values, seen }, Some(State::Extent { mins, maxs, .. })) => {
                values[at] = end.fold(values[at], end.bound(mins[cell], maxs[cell]));
                seen[at] |= mins[cell] <= maxs[cell];
            }
            (Partials::Distinct { seen, .. }, Some(State::Distinct(cells))) => {
                seen[group as usize].meet(cells, cell);
            }
            (Partials::Distinct { seen, .. }, Some(State::Extent { counts, .. })) => {
                seen[group as usize].meet_numbers(&counts[cell]);
            }
            (Partials::Percentile { values, .. }, Some(State::Extent { counts, .. })) => {
                values[group as usize].meet(&counts[cell]);
            }
            (
                Partials::Bools { flags, .. },
                Some(State::Bools {
                    trues: cell_trues,
                    falses: cell_falses,
                }),
            ) => merge_bool_cell(&mut flags[group as usize], cell, cell_trues, cell_falses),
            _ => unreachable!("Aggregate::state_kind names the state the measure reads"),
        }
    }

    /// Every cell of a bucket into one group. Folding in registers beats
    /// adding to one place in memory, each add waiting on the last.
    fn merge_into(&mut self, group: u32, rows: &Counts, state: Option<&'s State>) {
        if group == 0 {
            return;
        }
        let at = lane(0, group);
        let group = group as usize;
        match (self, state) {
            (Partials::Count(counts), None) => counts[at] += rows.total(),
            (Partials::Count(counts), Some(State::Count { nulls } | State::Sum { nulls, .. })) => {
                counts[at] += rows.total() - nulls.total();
            }
            (
                Partials::Sum {
                    sums,
                    counts,
                    squares,
                    ..
                },
                Some(State::Sum {
                    sums: cell_sums,
                    nulls,
                    squares: cell_squares,
                }),
            ) => {
                sums[at] += cell_sums.total();
                counts[at] += rows.total() - nulls.total();
                merge_squares(squares, at, cell_squares.as_ref());
            }
            (Partials::Extreme { end, values, seen }, Some(State::Extent { mins, maxs, .. })) => {
                merge_extreme_into(*end, &mut values[at], &mut seen[at], mins, maxs);
            }
            (Partials::Distinct { seen, .. }, Some(State::Distinct(cells))) => {
                for cell in 0..cells.len() {
                    seen[group].meet(cells, cell);
                }
            }
            (Partials::Distinct { seen, .. }, Some(State::Extent { counts, .. })) => {
                for cell in counts {
                    seen[group].meet_numbers(cell);
                }
            }
            (Partials::Percentile { values, .. }, Some(State::Extent { counts, .. })) => {
                for cell in counts {
                    values[group].meet(cell);
                }
            }
            (
                Partials::Bools { flags, .. },
                Some(State::Bools {
                    trues: cell_trues,
                    falses: cell_falses,
                }),
            ) => merge_bools_into(&mut flags[group], cell_trues, cell_falses),
            _ => unreachable!("Aggregate::state_kind names the state the measure reads"),
        }
    }

    /// The answer of group `group`, from its partials.
    pub(crate) fn finish(&mut self, group: usize) -> Value {
        if let Some(spread) = self.spread() {
            return spread.answer(self.moments(group));
        }
        let lanes = group * LANES..(group + 1) * LANES;
        match self {
            Partials::Count(counts) => Value::Int(counts[lanes].iter().sum::<u64>().into()),
            Partials::Sum {
                sums,
                counts,
                finish,
                ..
            } => {
                let count: u64 = counts[lanes.clone()].iter().sum();
                let sum: i128 = sums[lanes].iter().sum();
                match finish {
                    _ if count == 0 => Value::Null,
                    Finish::Sum => Value::Int(sum),
                    Finish::Avg => Value::Avg { sum, count },
                    Finish::Spread(_) => unreachable!("a spread answers before the match"),
                }
            }
            Partials::Extreme { seen, .. } if !seen[lanes.clone()].contains(&true) => Value::Null,
            Partials::Extreme { end, values, .. } => {
                let mut kept = end.start();
                for &value in &values[lanes] {
                    kept = end.fold(kept, value);
                }
                Value::Int(kept.into())
            }
            Partials::Distinct { finish, .. } => {
                let finish = *finish;
                self.finish_as(group, finish)
            }
            Partials::Percentile { pick, values } => values[group].answer(*pick),
            Partials::Bools { flags, all } => {
                let seen = flags[group];
                let any_true = seen & SEEN_TRUE != 0;
                let any_false = seen & SEEN_FALSE != 0;
                match (any_true, any_false) {
                    (false, false) => Value::Null,
                    _ if *all => Value::Bool(!any_false),
                    _ => Value::Bool(any_true),
                }
            }
        }
    }

    /// The variance or deviation that the measure gives, if it gives one.
    pub(crate) fn spread(&self) -> Option<Spread> {
        match self {
            Partials::Sum {
                finish: Finish::Spread(spread),
                ..
            } => Some(*spread),
            _ => None,
        }
    }

    /// What the cells of group `group` merged into, for a measure that
    /// [`Partials::spread`] names.
    pub(crate) fn moments(&self, group: usize) -> Moments {
        let Partials::Sum {
            sums,
            counts,
            squares,
            ..
        } = self
        else {
            panic!("only a variance or deviation keeps moments")
        };
        let lanes = group * LANES..(group + 1) * LANES;
        let mut total = U256::ZERO;
        for &square in &squares[lanes.clone()] {
            total = total.wrapping_add(square);
        }
        Moments {
            count: counts[lanes.clone()].iter().sum(),
            sum: sums[lanes].iter().sum(),
            squares: total,
        }
    }
}

impl DistinctFinish {
    /// What a tally must hold to give this answer.
    fn tallied(self) -> Tallied {
        match self {
            DistinctFinish::Count => Tallied::Count,
            DistinctFinish::Sum | DistinctFinish::Avg => Tallied::CountAndSum,
        }
    }
}

impl Partials<'_> {
    /// The pick a percentile or a mode measure makes, when this is one.
    pub(crate) fn percentile_pick(&self) -> Option<Pick> {
        match self {
            Partials::Percentile { pick, .. } => Some(*pick),
            _ => None,
        }
    }

    /// Group `group`'s gathered values as `pick` names them. Measures
    /// that gather alike ask one `Partials`, which keeps what its first
    /// answer made of the values for the next.
    pub(crate) fn answer_as(&mut self, group: usize, pick: Pick) -> Value {
        let Partials::Percentile { values, .. } = self else {
            unreachable!("only percentile partials are shared");
        };
        values[group].answer(pick)
    }

    /// The answer a distinct measure gives, when this is one.
    pub(crate) fn distinct_finish(&self) -> Option<DistinctFinish> {
        match self {
            Partials::Distinct { finish, .. } => Some(*finish),
            _ => None,
        }
    }

    /// Readies these distinct partials to give `finish` as well, from the
    /// same tallies.
    pub(crate) fn share(&mut self, finish: DistinctFinish) {
        let Partials::Distinct { tallied, .. } = self else {
            unreachable!("only distinct partials are shared");
        };
        if let Tallied::CountAndSum = finish.tallied() {
            *tallied = Tallied::CountAndSum;
        }
    }

    /// Group `group`'s distinct values as `finish` gives them: their
    /// count, or their sum or average, null when there are none. The
    /// tally is worked out on first ask and kept.
    pub(crate) fn finish_as(&mut self, group: usize, finish: DistinctFinish) -> Value {
        let Partials::Distinct {
            seen,
            tallies,
            tallied,
            ..
        } = self
        else {
            unreachable!("only distinct partials are shared");
        };
        if tallies[group].is_none() {
            tallies[group] = Some(seen[group].tally(*tallied));
        }
        let tally = tallies[group].expect("worked out above");
        match finish {
            DistinctFinish::Count => Value::Int(tally.count as i128),
            _ if tally.count == 0 => Value::Null,
            DistinctFinish::Sum => Value::Int(tally.sum),
            DistinctFinish::Avg => Value::Avg {
                sum: tally.sum,
                count: tally.count as u64,
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::column::{Counts, Squares, Sums};
    use crate::rollup::{DistinctCells, State};
    use crate::value_counts::ValueCounts;

    fn two_rows() -> Counts {
        let mut rows = Counts::Zero(2);
        rows.add(0, 1);
        rows.add(1, 1);
        rows
    }

    fn sum_state(values: [i64; 2], with_squares: bool) -> State {
        let mut sums = Sums::with_room(2);
        let mut squares = with_squares.then(|| Squares::with_room(2));
        for (cell, value) in values.into_iter().enumerate() {
            sums.push();
            sums.add(cell, i128::from(value));
            if let Some(sq) = &mut squares {
                sq.push();
                let mag = u128::from(value.unsigned_abs());
                sq.add(cell, U256::product(mag, mag));
            }
        }
        State::Sum {
            sums,
            nulls: Counts::Zero(2),
            squares,
        }
    }

    fn extent_state(values: [i64; 2]) -> State {
        let mut counts = vec![
            ValueCounts::from_ascending(&[]),
            ValueCounts::from_ascending(&[]),
        ];
        for (cell, value) in values.into_iter().enumerate() {
            counts[cell].add(value, 1);
        }
        State::Extent {
            mins: values.to_vec(),
            maxs: values.to_vec(),
            counts,
        }
    }

    fn distinct_state(values: [i64; 2]) -> State {
        let mut counts = vec![
            ValueCounts::from_ascending(&[]),
            ValueCounts::from_ascending(&[]),
        ];
        for (cell, value) in values.into_iter().enumerate() {
            counts[cell].add(value, 1);
        }
        State::Distinct(DistinctCells::Numbers(counts))
    }

    fn bool_state(values: [bool; 2]) -> State {
        let mut trues = Counts::Zero(2);
        let mut falses = Counts::Zero(2);
        for (cell, value) in values.into_iter().enumerate() {
            if value {
                trues.add(cell, 1);
            } else {
                falses.add(cell, 1);
            }
        }
        State::Bools { trues, falses }
    }

    #[test]
    fn merge_skips_all_zero_bucket_without_grow() {
        let col = Identifier::new("x").unwrap();
        let half = Fraction::new(5, 1).unwrap();
        let rows = two_rows();
        let count_nulls = State::Count {
            nulls: Counts::Zero(2),
        };
        let sum = sum_state([10, 20], false);
        let spread = sum_state([10, 20], true);
        let extent = extent_state([3, 7]);
        let distinct = distinct_state([1, 2]);
        let bools = bool_state([true, false]);

        let cases: Vec<(Aggregate, Option<&State>)> = vec![
            (Aggregate::Count, None),
            (Aggregate::CountNotNull(col.clone()), Some(&count_nulls)),
            (Aggregate::Sum(col.clone()), Some(&sum)),
            (Aggregate::Avg(col.clone()), Some(&sum)),
            (Aggregate::StddevPop(col.clone()), Some(&spread)),
            (Aggregate::Min(col.clone()), Some(&extent)),
            (Aggregate::Max(col.clone()), Some(&extent)),
            (Aggregate::BoolAnd(col.clone()), Some(&bools)),
            (Aggregate::BoolOr(col.clone()), Some(&bools)),
            (Aggregate::CountDistinct(col.clone()), Some(&distinct)),
            (Aggregate::CountDistinct(col.clone()), Some(&extent)),
            (
                Aggregate::PercentileDisc {
                    fraction: half,
                    column: col.clone(),
                },
                Some(&extent),
            ),
            (Aggregate::Mode(col), Some(&extent)),
        ];

        // Partials has 0 groups; merging an all-zero bucket must return early without indexing.
        for (aggregate, state) in cases {
            let mut partials = Partials::new(&aggregate);
            partials.merge(&[0, 0], &rows, state);
        }
    }

    #[test]
    fn merge_all_zero_all_one_and_mixed_buckets() {
        let col = Identifier::new("x").unwrap();
        let half = Fraction::new(5, 1).unwrap();
        let rows = two_rows();

        let kept_sum = sum_state([10, 20], false);
        let drop_sum = sum_state([999, 999], false);
        let mixed_sum = sum_state([500, 30], false);

        let mut count = Partials::new(&Aggregate::Count);
        count.grow(2);
        count.merge(&[0, 0], &rows, None);
        count.merge(&[1, 1], &rows, None);
        count.merge(&[0, 1], &rows, None);
        assert_eq!(count.finish(1), Value::Int(3));

        let mut sum = Partials::new(&Aggregate::Sum(col.clone()));
        sum.grow(2);
        sum.merge(&[0, 0], &rows, Some(&drop_sum));
        sum.merge(&[1, 1], &rows, Some(&kept_sum));
        sum.merge(&[0, 1], &rows, Some(&mixed_sum));
        assert_eq!(sum.finish(1), Value::Int(60));

        let kept_ext = extent_state([10, 20]);
        let drop_ext = extent_state([1, 999]);
        let mixed_ext = extent_state([0, 30]);

        let mut min = Partials::new(&Aggregate::Min(col.clone()));
        min.grow(2);
        min.merge(&[0, 0], &rows, Some(&drop_ext));
        min.merge(&[1, 1], &rows, Some(&kept_ext));
        min.merge(&[0, 1], &rows, Some(&mixed_ext));
        assert_eq!(min.finish(1), Value::Int(10));

        let mut max = Partials::new(&Aggregate::Max(col.clone()));
        max.grow(2);
        max.merge(&[0, 0], &rows, Some(&drop_ext));
        max.merge(&[1, 1], &rows, Some(&kept_ext));
        max.merge(&[0, 1], &rows, Some(&mixed_ext));
        assert_eq!(max.finish(1), Value::Int(30));

        let mut pct = Partials::new(&Aggregate::PercentileDisc {
            fraction: half,
            column: col.clone(),
        });
        pct.grow(2);
        pct.merge(&[0, 0], &rows, Some(&drop_ext));
        pct.merge(&[1, 1], &rows, Some(&kept_ext));
        pct.merge(&[0, 1], &rows, Some(&mixed_ext));
        assert_eq!(pct.finish(1), Value::Int(20));

        let kept_bool = bool_state([true, true]);
        let drop_bool = bool_state([false, false]);

        let mut bool_and = Partials::new(&Aggregate::BoolAnd(col));
        bool_and.grow(2);
        bool_and.merge(&[0, 0], &rows, Some(&drop_bool));
        bool_and.merge(&[1, 1], &rows, Some(&kept_bool));
        assert_eq!(bool_and.finish(1), Value::Bool(true));
    }

    #[test]
    fn bool_partials_cover_none_true_false_both_across_merge_paths() {
        let col = Identifier::new("b").unwrap();
        let rows = two_rows();
        let empty = State::Bools {
            trues: Counts::Zero(2),
            falses: Counts::Zero(2),
        };
        let all_true = bool_state([true, true]);
        let all_false = bool_state([false, false]);
        let mixed = bool_state([true, false]);

        for aggregate in [Aggregate::BoolAnd(col.clone()), Aggregate::BoolOr(col)] {
            let is_and = matches!(aggregate, Aggregate::BoolAnd(_));
            let mut partials = Partials::new(&aggregate);
            partials.grow(5);
            // Group 1: empty only -> Null
            partials.merge(&[1, 1], &rows, Some(&empty));
            // Group 2: true-only across merge_into and merge_cell -> Bool(true)
            partials.merge(&[2, 2], &rows, Some(&all_true));
            partials.merge_cell(2, 0, &rows, Some(&all_true));
            // Group 3: false-only across merge_into and merge_cell -> Bool(false)
            partials.merge(&[3, 3], &rows, Some(&all_false));
            partials.merge_cell(3, 1, &rows, Some(&all_false));
            // Group 4: true from one bucket, false from mixed bucket -> Bool(!is_and)
            partials.merge(&[4, 4], &rows, Some(&all_true));
            partials.merge(&[0, 4], &rows, Some(&mixed));

            assert_eq!(partials.finish(1), Value::Null);
            assert_eq!(partials.finish(2), Value::Bool(true));
            assert_eq!(partials.finish(3), Value::Bool(false));
            assert_eq!(partials.finish(4), Value::Bool(!is_and));
        }
    }

    #[test]
    fn min_and_max_merge_into_handles_all_null_and_i64_extremes() {
        let col = Identifier::new("x").unwrap();
        let rows = two_rows();
        let all_null = State::Extent {
            mins: vec![i64::MAX, i64::MAX],
            maxs: vec![i64::MIN, i64::MIN],
            counts: vec![ValueCounts::EMPTY, ValueCounts::EMPTY],
        };
        let max_extreme = extent_state([i64::MAX, i64::MAX]);
        let min_extreme = extent_state([i64::MIN, i64::MIN]);

        let mut min = Partials::new(&Aggregate::Min(col.clone()));
        min.grow(4);
        min.merge(&[1, 1], &rows, Some(&all_null));
        min.merge(&[2, 2], &rows, Some(&all_null));
        min.merge(&[2, 2], &rows, Some(&max_extreme));
        min.merge(&[3, 3], &rows, Some(&min_extreme));
        assert_eq!(min.finish(1), Value::Null);
        assert_eq!(min.finish(2), Value::Int(i64::MAX.into()));
        assert_eq!(min.finish(3), Value::Int(i64::MIN.into()));

        let mut max = Partials::new(&Aggregate::Max(col));
        max.grow(4);
        max.merge(&[1, 1], &rows, Some(&all_null));
        max.merge(&[2, 2], &rows, Some(&all_null));
        max.merge(&[2, 2], &rows, Some(&min_extreme));
        max.merge(&[3, 3], &rows, Some(&max_extreme));
        assert_eq!(max.finish(1), Value::Null);
        assert_eq!(max.finish(2), Value::Int(i64::MIN.into()));
        assert_eq!(max.finish(3), Value::Int(i64::MAX.into()));
    }
}
