//! The values a group gathers for a percentile or a mode: the count per
//! value of each cell an ask meets, read in place for one cell and copied
//! out for several. `Gathered::answer` picks the value a `Pick` names.

use std::cmp::Ordering;
use std::mem;

use crate::aggregate::rank_of;
use crate::hash::FastMap;
use crate::value::Value;
use crate::value_counts::{ValueCount, ValueCounts};

/// Entry count past which `mode()` aggregates in a map rather than sorting.
const MODE_MAP_THRESHOLD: usize = 256;

/// What a group's gathered values answer.
#[derive(Debug, Clone, Copy)]
pub(crate) enum Pick {
    /// `percentile_disc(fraction)`, preconverted to f64.
    Rank(f64),
    /// `mode()`: the value counted most, the least of those tied.
    Mode,
}

/// The values one group has gathered for a percentile or a mode, with
/// their counts.
pub(crate) enum Gathered<'s> {
    None,
    /// The counts of the one cell met, read in place and in order.
    OneCell(&'s ValueCounts),
    /// One entry per cell a value is in, in no order.
    Cells(Vec<ValueCount>),
}

impl<'s> Gathered<'s> {
    /// Gathers the counts of one more cell.
    pub(crate) fn meet(&mut self, counts: &'s ValueCounts) {
        match self {
            Gathered::None => *self = Gathered::OneCell(counts),
            Gathered::OneCell(first) => {
                let mut values = Vec::with_capacity(first.len() + counts.len());
                values.extend(first.iter());
                values.extend(counts.iter());
                *self = Gathered::Cells(values);
            }
            Gathered::Cells(values) => {
                values.reserve(counts.len());
                values.extend(counts.iter());
            }
        }
    }

    /// The value `pick` names; null with no value gathered.
    pub(crate) fn answer(&mut self, pick: Pick) -> Value {
        match (self, pick) {
            (Gathered::None, _) => Value::Null,
            (Gathered::OneCell(counts), Pick::Rank(fraction)) => {
                percentile_in_order(fraction, counts)
            }
            (Gathered::Cells(values), Pick::Rank(fraction)) => percentile(fraction, values),
            (Gathered::OneCell(counts), Pick::Mode) => mode_in_order(counts.iter()),
            (Gathered::Cells(values), Pick::Mode) if values.len() > MODE_MAP_THRESHOLD => {
                mode_by_map(values)
            }
            (Gathered::Cells(values), Pick::Mode) => {
                values.sort_unstable_by_key(value_of);
                mode_in_order(values.iter().copied())
            }
        }
    }
}

/// A group that has gathered no value yet.
pub(crate) fn gathered_none<'s>() -> Gathered<'s> {
    Gathered::None
}

/// Boundaries and weighted counts of a three-way partition around a pivot.
struct Partition {
    low: usize,
    high: usize,
    below_count: u64,
    equal_count: u64,
}

/// Median of three values, branchless.
fn median_of_three(first: i64, middle: i64, last: i64) -> i64 {
    first.max(middle).min(last).max(first.min(middle))
}

/// Three-way partitions `entries` around `pivot` (`<`, `==`, `>`),
/// summing the counts of the first two regions in the same pass.
fn partition_three_way(entries: &mut [ValueCount], pivot: i64) -> Partition {
    let mut low = 0;
    let mut cursor = 0;
    let mut high = entries.len();
    let mut below_count = 0;
    let mut equal_count = 0;
    while cursor < high {
        let entry = entries[cursor];
        match entry.value.cmp(&pivot) {
            Ordering::Less => {
                below_count += entry.count;
                entries.swap(low, cursor);
                low += 1;
                cursor += 1;
            }
            Ordering::Equal => {
                equal_count += entry.count;
                cursor += 1;
            }
            Ordering::Greater => {
                high -= 1;
                entries.swap(cursor, high);
            }
        }
    }
    Partition {
        low,
        high,
        below_count,
        equal_count,
    }
}

fn least_value(entries: &[ValueCount]) -> i64 {
    let mut least = i64::MAX;
    for entry in entries {
        least = least.min(entry.value);
    }
    least
}

fn greatest_value(entries: &[ValueCount]) -> i64 {
    let mut greatest = i64::MIN;
    for entry in entries {
        greatest = greatest.max(entry.value);
    }
    greatest
}

/// The value at `fraction`'s rank among `values`, as `percentile_disc`
/// gives it. Each pass three-way partitions around a median-of-three pivot
/// and groups duplicate values across cells together.
// Benchmark: the median fare of the six taxi months, 2.2 million entries,
// takes 32 ms where sorting them took 49.
fn percentile(fraction: f64, values: &mut [ValueCount]) -> Value {
    let total = counted(values);
    if total == 0 {
        return Value::Null;
    }
    // From 1 up to the count of the entries left.
    let mut rank = rank_of(fraction, total);
    if rank == 1 {
        return Value::Int(least_value(values).into());
    }
    if rank == total {
        return Value::Int(greatest_value(values).into());
    }
    let mut left = values;
    loop {
        let last = left.len() - 1;
        let pivot = median_of_three(left[0].value, left[left.len() / 2].value, left[last].value);
        let part = partition_three_way(left, pivot);
        let (below, rest) = mem::take(&mut left).split_at_mut(part.low);
        let (_, above) = rest.split_at_mut(part.high - part.low);
        if rank <= part.below_count {
            left = below;
        } else if rank <= part.below_count + part.equal_count {
            return Value::Int(pivot.into());
        } else {
            rank -= part.below_count + part.equal_count;
            left = above;
        }
    }
}

/// As [`percentile`], over one cell's counts, which come in value order:
/// the value whose running count first reaches the rank.
fn percentile_in_order(fraction: f64, counts: &ValueCounts) -> Value {
    let mut total = 0;
    for entry in counts.iter() {
        total += entry.count;
    }
    if total == 0 {
        return Value::Null;
    }
    let rank = rank_of(fraction, total);
    let mut reached = 0;
    for entry in counts.iter() {
        reached += entry.count;
        if reached >= rank {
            return Value::Int(entry.value.into());
        }
    }
    unreachable!("the rank is at most the count of the entries")
}

/// Mode of non-empty `values` aggregated in a map, breaking ties to the
/// least value.
fn mode_by_map(values: &[ValueCount]) -> Value {
    let mut totals: FastMap<i64, u64> = FastMap::default();
    for entry in values {
        *totals.entry(entry.value).or_insert(0) += entry.count;
    }
    let mut best_value = 0;
    let mut best_count = 0;
    for (value, count) in totals {
        if count > best_count || (count == best_count && value < best_value) {
            best_value = value;
            best_count = count;
        }
    }
    Value::Int(best_value.into())
}

/// The value counted most among `entries`, which come in value order, so
/// the first of those tied is the least, as PostgreSQL's `mode()` takes
/// it. A value met in several cells comes once from each, side by side.
fn mode_in_order(entries: impl Iterator<Item = ValueCount>) -> Value {
    let mut best: Option<ValueCount> = None;
    let mut run: Option<ValueCount> = None;
    for entry in entries {
        run = match run {
            Some(current) if current.value == entry.value => Some(ValueCount {
                value: entry.value,
                count: current.count + entry.count,
            }),
            Some(current) => {
                best = Some(more_counted(best, current));
                Some(entry)
            }
            None => Some(entry),
        };
    }
    if let Some(current) = run {
        best = Some(more_counted(best, current));
    }
    match best {
        Some(entry) => Value::Int(entry.value.into()),
        None => Value::Null,
    }
}

/// `candidate` where it is counted more than `best`; a tie keeps `best`,
/// the lesser value.
fn more_counted(best: Option<ValueCount>, candidate: ValueCount) -> ValueCount {
    match best {
        Some(kept) if kept.count.cmp(&candidate.count) != Ordering::Less => kept,
        _ => candidate,
    }
}

fn counted(entries: &[ValueCount]) -> u64 {
    let mut count = 0;
    for entry in entries {
        count += entry.count;
    }
    count
}

fn value_of(entry: &ValueCount) -> i64 {
    entry.value
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::aggregate::Fraction;
    use crate::test_rng::Rng;

    fn percentile_reference(fraction: Fraction, entries: &[ValueCount]) -> Value {
        let mut sorted = entries.to_vec();
        sorted.sort_unstable_by_key(value_of);
        let total = counted(&sorted);
        if total == 0 {
            return Value::Null;
        }
        let rank = fraction.rank(total);
        let mut reached = 0;
        for entry in sorted {
            reached += entry.count;
            if reached >= rank {
                return Value::Int(entry.value.into());
            }
        }
        unreachable!("rank is bounded by total")
    }

    /// One cell's counts read in value order give the value a split of
    /// the same entries in no order does, at every fraction.
    #[test]
    fn a_cell_read_in_order_gives_the_percentile_of_its_entries() {
        let mut rng = Rng::new(7);
        for _ in 0..500 {
            let mut entries = Vec::new();
            let mut value = i64::try_from(rng.below(100)).unwrap() - 50;
            for _ in 0..rng.below(20) {
                value += 1 + i64::try_from(rng.below(5)).unwrap();
                entries.push(ValueCount {
                    value,
                    count: 1 + rng.below(4),
                });
            }
            let counts = ValueCounts::from_ascending(&entries);
            let mut shuffled = entries.clone();
            shuffled.reverse();
            for units in [0, 1, 25, 50, 75, 99, 100] {
                let fraction = Fraction::new(units, 2).unwrap();
                let fraction_f64 = fraction.to_f64();
                assert_eq!(
                    percentile_in_order(fraction_f64, &counts),
                    percentile(fraction_f64, &mut shuffled),
                    "{entries:?} at {units}"
                );
            }
        }
    }

    /// Three-way quickselect matches a sorted reference across duplicates,
    /// skew, negative values, all-equal entries, rank 1, and rank total.
    #[test]
    fn percentile_handles_duplicates_skew_extremes_and_all_equal() {
        let mut empty: Vec<ValueCount> = Vec::new();
        assert_eq!(percentile(0.5, &mut empty), Value::Null);

        let all_equal = vec![
            ValueCount {
                value: -42,
                count: 3
            };
            30
        ];
        for units in [0, 1, 50, 99, 100] {
            let fraction = Fraction::new(units, 2).unwrap();
            let mut copy = all_equal.clone();
            assert_eq!(percentile(fraction.to_f64(), &mut copy), Value::Int(-42));
        }

        let skewed = vec![
            ValueCount {
                value: i64::MIN,
                count: 1,
            },
            ValueCount {
                value: -10,
                count: 50,
            },
            ValueCount {
                value: -10,
                count: 50,
            },
            ValueCount { value: 0, count: 1 },
            ValueCount {
                value: 10,
                count: 2,
            },
            ValueCount {
                value: 10,
                count: 2,
            },
            ValueCount {
                value: i64::MAX,
                count: 1,
            },
        ];
        for units in [0, 1, 2, 50, 95, 98, 99, 100] {
            let fraction = Fraction::new(units, 2).unwrap();
            let mut copy = skewed.clone();
            assert_eq!(
                percentile(fraction.to_f64(), &mut copy),
                percentile_reference(fraction, &skewed),
                "skewed at {units}"
            );
        }

        let mut rng = Rng::new(42);
        for _ in 0..200 {
            let mut entries = Vec::new();
            for _ in 0..=rng.below(40) {
                entries.push(ValueCount {
                    value: i64::try_from(rng.below(15)).unwrap() - 7,
                    count: 1 + rng.below(5),
                });
            }
            for units in [0, 1, 10, 33, 50, 67, 90, 99, 100] {
                let fraction = Fraction::new(units, 2).unwrap();
                let mut copy = entries.clone();
                assert_eq!(
                    percentile(fraction.to_f64(), &mut copy),
                    percentile_reference(fraction, &entries),
                    "random at {units}"
                );
            }
        }
    }

    /// The value counted most, the least of those tied, by a count of
    /// its own over the entries.
    fn mode_by_counting(entries: &[ValueCount]) -> Value {
        let mut totals: Vec<ValueCount> = Vec::new();
        for entry in entries {
            match totals.iter_mut().find(|total| total.value == entry.value) {
                Some(total) => total.count += entry.count,
                None => totals.push(*entry),
            }
        }
        let mut best: Option<ValueCount> = None;
        for total in totals {
            let wins = match best {
                None => true,
                Some(kept) => {
                    total.count > kept.count
                        || (total.count == kept.count && total.value < kept.value)
                }
            };
            if wins {
                best = Some(total);
            }
        }
        match best {
            Some(entry) => Value::Int(entry.value.into()),
            None => Value::Null,
        }
    }

    /// One cell's counts in order and several cells' copied out in no
    /// order give the mode a count of the entries gives, ties to the
    /// least value.
    #[test]
    fn a_mode_is_the_value_counted_most() {
        let mut rng = Rng::new(9);
        for _ in 0..2_000 {
            let mut cells = Vec::new();
            for _ in 0..=rng.below(4) {
                let mut entries = Vec::new();
                let mut value = i64::try_from(rng.below(10)).unwrap() - 5;
                for _ in 0..rng.below(8) {
                    value += 1 + i64::try_from(rng.below(3)).unwrap();
                    entries.push(ValueCount {
                        value,
                        count: 1 + rng.below(3),
                    });
                }
                cells.push(ValueCounts::from_ascending(&entries));
            }
            let mut all = Vec::new();
            let mut gathered = gathered_none();
            for cell in &cells {
                all.extend(cell.iter());
                gathered.meet(cell);
            }
            let expected = mode_by_counting(&all);
            assert_eq!(gathered.answer(Pick::Mode), expected, "{all:?}");
            assert_eq!(
                mode_in_order(cells[0].iter()),
                mode_by_counting(&cells[0].iter().collect::<Vec<_>>())
            );
        }
        let tied = [
            ValueCount { value: 7, count: 2 },
            ValueCount { value: 3, count: 2 },
        ];
        let mut values = tied.to_vec();
        assert_eq!(
            Gathered::Cells(values.clone()).answer(Pick::Mode),
            Value::Int(3)
        );
        values.clear();
        assert_eq!(Gathered::Cells(values).answer(Pick::Mode), Value::Null);
    }

    /// Past [`MODE_MAP_THRESHOLD`], `mode()` aggregates via map and still
    /// breaks ties to the smallest value.
    #[test]
    fn mode_above_threshold_breaks_ties_to_smallest() {
        let mut entries = Vec::with_capacity(400);
        for step in 0..100_i64 {
            entries.push(ValueCount {
                value: 50,
                count: 1,
            });
            entries.push(ValueCount {
                value: -50,
                count: 1,
            });
            entries.push(ValueCount {
                value: step % 10,
                count: 1,
            });
            entries.push(ValueCount {
                value: 200 + (step % 5),
                count: 1,
            });
        }
        assert!(entries.len() > MODE_MAP_THRESHOLD);
        let expected = mode_by_counting(&entries);
        assert_eq!(expected, Value::Int(-50));
        assert_eq!(Gathered::Cells(entries).answer(Pick::Mode), expected);
    }
}
