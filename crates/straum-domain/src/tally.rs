//! The distinct values a group meets for `count(DISTINCT c)`,
//! `sum(DISTINCT c)` and `avg(DISTINCT c)`: the count per value of each
//! cell, read in place; for several cells, marked in a set of bits from
//! the least value to the greatest, or listed and sorted when they lie
//! too far apart; and [`Tally`], how many there were and what they add
//! up to.

use crate::hash::{FastMap, FastSet, Seeded};
use crate::rollup::DistinctCells;
use crate::value::Datum;
use crate::value_counts::ValueCounts;

/// How many distinct values a group met, and their sum: integers in
/// their column's scale, so an `i128` holds any sum of `i64`s below
/// 2^64 of them.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct Tally {
    pub(crate) count: usize,
    pub(crate) sum: i128,
}

/// What a tally must hold: a count alone needs no sum.
#[derive(Debug, Clone, Copy)]
pub(crate) enum Tallied {
    Count,
    CountAndSum,
}

/// The distinct values one group has met: the cells of numbers, read in
/// place, and the values of cells of other kinds.
pub(crate) struct Distinct<'s> {
    numbers: Numbers<'s>,
    values: Values<'s>,
}

/// The cells of numbers one group has met.
enum Numbers<'s> {
    None,
    /// Most groups of a fine ask meet one cell, which counts its values.
    OneCell(&'s ValueCounts),
    Cells(Vec<&'s ValueCounts>),
}

/// The values of the cells of other kinds one group has met.
enum Values<'s> {
    None,
    /// The value counts of the one cell met, read in place: copying its
    /// values cost as much memory as the cell holds.
    OneCell(&'s FastMap<Datum, u64>),
    /// The values of several cells, borrowed from them.
    Cells(FastSet<&'s Datum>),
}

impl<'s> Distinct<'s> {
    /// Meets the value counts of cell `cell` of `cells`.
    pub(crate) fn meet(&mut self, cells: &'s DistinctCells, cell: usize) {
        match cells {
            DistinctCells::Numbers(counts) => self.numbers.meet(&counts[cell]),
            DistinctCells::Values(counts) => self.values.meet(&counts[cell]),
        }
    }

    /// Meets one cell's count per number, kept by a min, max or
    /// percentile on the column.
    pub(crate) fn meet_numbers(&mut self, counts: &'s ValueCounts) {
        self.numbers.meet(counts);
    }

    /// The values met, a number met both as a number and as a value
    /// counted once.
    pub(crate) fn tally(&self, tallied: Tallied) -> Tally {
        if matches!(self.numbers, Numbers::None) && matches!(tallied, Tallied::Count) {
            let count = match &self.values {
                Values::None => 0,
                Values::OneCell(values) => values.len(),
                Values::Cells(seen) => seen.len(),
            };
            return Tally { count, sum: 0 };
        }
        let mut tally = self.numbers.tally(tallied);
        match &self.values {
            Values::None => {}
            Values::OneCell(values) => {
                for value in values.keys() {
                    self.add_unless_a_number(&mut tally, value);
                }
            }
            Values::Cells(seen) => {
                for value in seen {
                    self.add_unless_a_number(&mut tally, value);
                }
            }
        }
        tally
    }

    /// Adds `value` to `tally` unless a cell of numbers holds it, which
    /// counted it already.
    fn add_unless_a_number(&self, tally: &mut Tally, value: &Datum) {
        if self.numbers.has(value) {
            return;
        }
        tally.count += 1;
        if let &Datum::Int(number) = value {
            tally.sum += i128::from(number);
        }
    }
}

impl<'s> Numbers<'s> {
    fn meet(&mut self, counts: &'s ValueCounts) {
        if counts.is_empty() {
            return;
        }
        match self {
            Numbers::None => *self = Numbers::OneCell(counts),
            Numbers::OneCell(first) => *self = Numbers::Cells(vec![*first, counts]),
            Numbers::Cells(cells) => cells.push(counts),
        }
    }

    fn tally(&self, tallied: Tallied) -> Tally {
        match self {
            Numbers::None => Tally::default(),
            Numbers::OneCell(counts) => {
                let mut tally = Tally {
                    count: counts.len(),
                    sum: 0,
                };
                // A count alone reads the length, not every value.
                if let Tallied::CountAndSum = tallied {
                    counts.for_each_value(|value| {
                        tally.sum += i128::from(value);
                    });
                }
                tally
            }
            Numbers::Cells(cells) => distinct_of_cells(cells, tallied),
        }
    }

    /// Whether a cell met holds `value`, a number.
    fn has(&self, value: &Datum) -> bool {
        let &Datum::Int(number) = value else {
            return false;
        };
        match self {
            Numbers::None => false,
            Numbers::OneCell(counts) => counts.has(number, 1),
            Numbers::Cells(cells) => {
                for counts in cells {
                    if counts.has(number, 1) {
                        return true;
                    }
                }
                false
            }
        }
    }
}

impl<'s> Values<'s> {
    fn meet(&mut self, values: &'s FastMap<Datum, u64>) {
        if values.is_empty() {
            return;
        }
        match self {
            Values::None => *self = Values::OneCell(values),
            Values::OneCell(first) => {
                let mut seen = FastSet::with_capacity_and_hasher(
                    first.len() + values.len(),
                    Seeded::default(),
                );
                seen.extend(first.keys());
                seen.extend(values.keys());
                *self = Values::Cells(seen);
            }
            Values::Cells(seen) => seen.extend(values.keys()),
        }
    }
}

/// Bits a value set may spend per value counted in its cells before it
/// sorts the values instead: at 64 a set of bits takes no more memory
/// than a list of the values would.
const BITS_PER_ENTRY: u128 = 64;

/// The distinct values of several cells. Most columns hold values close
/// together, a fare a few thousand cents from the next, so a set of bits
/// from the least value to the greatest marks each value met; the set's
/// ones are then counted and added. Values too far apart for that are
/// listed, sorted and counted once each.
// Benchmark: the distinct fares of the six taxi months for one payment
// type, 1.4 million entries in 6,398 cells, took 96 ms merged in order
// through a heap.
fn distinct_of_cells(cells: &[&ValueCounts], tallied: Tallied) -> Tally {
    let mut entries = 0;
    let mut least = i64::MAX;
    let mut greatest = i64::MIN;
    for counts in cells {
        let ends = counts.ends();
        least = least.min(ends.least);
        greatest = greatest.max(ends.greatest);
        entries += counts.len();
    }
    let span = u128::from(greatest.abs_diff(least)) + 1;
    if span <= entries as u128 * BITS_PER_ENTRY {
        return distinct_by_bits(cells, least, span, tallied);
    }
    distinct_by_sorting(cells, entries, tallied)
}

/// Bits in one word of a value set.
const WORD_BITS: usize = u64::BITS as usize;

/// [`distinct_of_cells`] over values that lie within `span` of `least`.
fn distinct_by_bits(cells: &[&ValueCounts], least: i64, span: u128, tallied: Tallied) -> Tally {
    let words = usize::try_from(span.div_ceil(WORD_BITS as u128)).expect("span is bounded");
    let mut bits = vec![0_u64; words];
    for counts in cells {
        counts.for_each_value(|value| {
            let offset = usize::try_from(value.wrapping_sub(least).cast_unsigned())
                .expect("within the span");
            bits[offset / WORD_BITS] |= 1 << (offset % WORD_BITS);
        });
    }
    if let Tallied::Count = tallied {
        let mut count = 0;
        for &set in &bits {
            count += set.count_ones() as usize;
        }
        return Tally { count, sum: 0 };
    }
    let mut count = 0;
    let mut offset_sum: i128 = 0;
    for (word, &set) in bits.iter().enumerate() {
        if set == 0 {
            continue;
        }
        let base_offset = word * WORD_BITS;
        let mut left = set;
        while left != 0 {
            let offset = base_offset + left.trailing_zeros() as usize;
            count += 1;
            offset_sum += offset as i128;
            left &= left - 1;
        }
    }
    let sum = i128::from(least) * (count as i128) + offset_sum;
    Tally { count, sum }
}

/// [`distinct_of_cells`] over values too far apart for a set of bits.
fn distinct_by_sorting(cells: &[&ValueCounts], entries: usize, tallied: Tallied) -> Tally {
    let mut values = Vec::with_capacity(entries);
    for counts in cells {
        counts.for_each_value(|value| values.push(value));
    }
    values.sort_unstable();
    values.dedup();
    let mut tally = Tally {
        count: values.len(),
        sum: 0,
    };
    if let Tallied::CountAndSum = tallied {
        for value in values {
            tally.sum += i128::from(value);
        }
    }
    tally
}

/// A group that has met no value yet.
pub(crate) fn distinct_none<'s>() -> Distinct<'s> {
    Distinct {
        numbers: Numbers::None,
        values: Values::None,
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use crate::test_rng::Rng;
    use crate::value_counts::ValueCounts;

    use super::{Tallied, Tally, distinct_none};

    fn cell_of(values: &[i64]) -> ValueCounts {
        let mut counts = ValueCounts::from_ascending(&[]);
        for &value in values {
            counts.add(value, 1);
        }
        counts
    }

    fn tally_cells(cells: &[ValueCounts], tallied: Tallied) -> Tally {
        let mut distinct = distinct_none();
        for cell in cells {
            distinct.meet_numbers(cell);
        }
        distinct.tally(tallied)
    }

    #[test]
    fn distinct_by_bits_counts_and_sums_close_values() {
        let cells = [
            cell_of(&[]),
            cell_of(&[-5, 0, 64, 65]),
            cell_of(&[-5, 64, 130]),
            cell_of(&[]),
        ];
        assert_eq!(
            tally_cells(&cells, Tallied::Count),
            Tally { count: 5, sum: 0 }
        );
        assert_eq!(
            tally_cells(&cells, Tallied::CountAndSum),
            Tally {
                count: 5,
                sum: -5 + 64 + 65 + 130,
            }
        );
    }

    #[test]
    fn distinct_by_sorting_counts_and_sums_sparse_values() {
        let cells = [
            cell_of(&[i64::MIN, 0, i64::MAX]),
            cell_of(&[i64::MIN, 42, i64::MAX]),
        ];
        assert_eq!(
            tally_cells(&cells, Tallied::Count),
            Tally { count: 4, sum: 0 }
        );
        assert_eq!(
            tally_cells(&cells, Tallied::CountAndSum),
            Tally {
                count: 4,
                sum: i128::from(i64::MIN) + i128::from(i64::MAX) + 42,
            }
        );
    }

    #[test]
    fn distinct_cells_match_set_reference() {
        let mut rng = Rng::new(0x5eed_cafe_1234);
        for case in 0..80 {
            let cell_count = 2 + rng.position_below(5);
            let sparse = case % 2 == 1;
            let mut cells = Vec::with_capacity(cell_count);
            let mut expected = HashSet::new();
            for _ in 0..cell_count {
                let mut counts = ValueCounts::from_ascending(&[]);
                let entries = rng.position_below(20);
                for _ in 0..entries {
                    let value = if sparse {
                        rng.next().cast_signed()
                    } else {
                        rng.below(250).cast_signed() - 125
                    };
                    counts.add(value, 1);
                    expected.insert(value);
                }
                cells.push(counts);
            }
            let mut expected_sum = 0_i128;
            for &value in &expected {
                expected_sum += i128::from(value);
            }
            assert_eq!(
                tally_cells(&cells, Tallied::Count),
                Tally {
                    count: expected.len(),
                    sum: 0,
                }
            );
            assert_eq!(
                tally_cells(&cells, Tallied::CountAndSum),
                Tally {
                    count: expected.len(),
                    sum: expected_sum,
                }
            );
        }
    }

    #[test]
    fn values_only_count_and_empty_cells_preserve_one_cell() {
        use crate::hash::FastMap;
        use crate::rollup::DistinctCells;
        use crate::value::Datum;

        let empty_values: FastMap<Datum, u64> = FastMap::default();
        let mut first_values: FastMap<Datum, u64> = FastMap::default();
        first_values.insert(Datum::Text("alpha".into()), 2);
        first_values.insert(Datum::Text("beta".into()), 1);
        let mut second_values: FastMap<Datum, u64> = FastMap::default();
        second_values.insert(Datum::Text("beta".into()), 3);
        second_values.insert(Datum::Text("gamma".into()), 1);

        let cells = DistinctCells::Values(vec![empty_values, first_values, second_values]);

        let mut none_distinct = distinct_none();
        none_distinct.meet(&cells, 0);
        assert_eq!(
            none_distinct.tally(Tallied::Count),
            Tally { count: 0, sum: 0 }
        );

        let mut one_cell = distinct_none();
        one_cell.meet(&cells, 0);
        one_cell.meet(&cells, 1);
        one_cell.meet(&cells, 0);
        assert_eq!(one_cell.tally(Tallied::Count), Tally { count: 2, sum: 0 });

        one_cell.meet(&cells, 2);
        assert_eq!(one_cell.tally(Tallied::Count), Tally { count: 3, sum: 0 });

        // Empty number cell must not split OneCell into Cells.
        let empty_numbers = ValueCounts::EMPTY;
        let single_numbers = cell_of(&[-10, 20]);
        let mut num_distinct = distinct_none();
        num_distinct.meet_numbers(&empty_numbers);
        num_distinct.meet_numbers(&single_numbers);
        num_distinct.meet_numbers(&empty_numbers);
        assert_eq!(
            num_distinct.tally(Tallied::CountAndSum),
            Tally { count: 2, sum: 10 }
        );
    }

    #[test]
    fn distinct_by_bits_skips_zero_words_with_negative_least() {
        let cells = [cell_of(&[-1_000, -500]), cell_of(&[-500, 1_000])];
        assert_eq!(
            tally_cells(&cells, Tallied::CountAndSum),
            Tally {
                count: 3,
                sum: -1_000 - 500 + 1_000,
            }
        );
    }
}
