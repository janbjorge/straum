//! The groups of an ask: each combination of the values of its `by` keys
//! the cells it reads fall in. A key's values are numbered without hashing
//! any (a key by its codes, the bucket in time order), and a group is
//! found from those numbers in a flat table, or a map when the table
//! would be too big. The table leaves out the bucket: buckets come in time
//! order, so it holds the groups of the bucket at hand, and a group made
//! before it counts as none. Each group keeps its key numbers, from which
//! the answer reads its key values, in their order.

use crate::hash::{FastMap, FastSet};
use crate::rollup::{Cells, Rollup};
use crate::value::{ColumnType, Datum};
use crate::width::Width;

use super::bound::JoinRow;
use super::lookup::Lookup;

/// A cell's group while [`Groups::assign`] has yet to look it up. Groups
/// number fewer than the cells, which fit in memory.
const NEW: u32 = u32::MAX;

/// Most entries a dense group table may have: 4 MiB of `u32`, of which an
/// ask touches only the pages its groups fall on.
const DENSE: usize = 1 << 20;

/// At most two dense slots per encountered group or distinct code.
const SORT_DENSITY: usize = 2;

/// A by key of an ask, its values numbered without hashing any: a key's by
/// its codes, a time key's in time order.
// The `'s` in this file borrows the store for the length of an ask, as
// in `lookup.rs`.
pub(super) enum Grouping<'s> {
    Lookup {
        lookup: Lookup<'s>,
        bound: usize,
    },
    Time {
        width: Width,
        /// The start of each time-key bucket met so far, the one at hand last.
        bucket_starts: Vec<i64>,
    },
}

impl<'s> Grouping<'s> {
    /// A key read through `lookup`.
    pub(super) fn lookup(lookup: Lookup<'s>, rollup: &Rollup) -> Grouping<'s> {
        Grouping::Lookup {
            bound: lookup.bound(rollup),
            lookup,
        }
    }

    /// The bucket key, of `width`.
    pub(super) fn time(width: Width) -> Grouping<'s> {
        Grouping::Time {
            width,
            bucket_starts: Vec::new(),
        }
    }

    /// The type of the key's values, as the load set it.
    pub(super) fn column_type(&self, rollup: &Rollup) -> ColumnType {
        match self {
            Grouping::Lookup { lookup, .. } => lookup.column_type(rollup),
            Grouping::Time { .. } => rollup.time_type(),
        }
    }

    /// Buckets come in time order, so those of one time-key bucket come
    /// together.
    fn enter(&mut self, bucket: i64) -> Entered {
        if let Grouping::Time {
            width,
            bucket_starts,
            ..
        } = self
        {
            // `Rollup::check_time` turns away a row whose bucket at a kept
            // width would start before any `i64`, so this never falls back.
            let start = width.bucket_start(bucket).unwrap_or(i64::MIN);
            if bucket_starts.last() != Some(&start) {
                bucket_starts.push(start);
                return Entered::NewTimeKey;
            }
        }
        Entered::SameTimeKey
    }

    /// Adds to each cell's place in the dense table this key's number
    /// times `stride`.
    // Benchmark: see `Lookup::code`.
    #[inline]
    fn offsets(&mut self, rollup: &Rollup, cells: &Cells, stride: usize, at: &mut [usize]) {
        match self {
            // The table leaves out the bucket.
            Grouping::Time { .. } => {}
            // Cells passed over too, as a branch costs more than their
            // entries, which nothing reads.
            Grouping::Lookup { lookup, .. } => {
                for (cell, place) in at.iter_mut().enumerate() {
                    *place += lookup.code(rollup, cells, cell) as usize * stride;
                }
            }
        }
    }

    fn number(&mut self, rollup: &Rollup, cells: &Cells, cell: usize) -> u32 {
        match self {
            Grouping::Lookup { lookup, .. } => lookup.code(rollup, cells, cell),
            Grouping::Time { bucket_starts, .. } => current(bucket_starts),
        }
    }

    /// The key's number for `cell` under one join row.
    pub(super) fn number_in(&self, cells: &Cells, cell: usize, row: &JoinRow<'_>) -> u32 {
        match self {
            Grouping::Lookup { lookup, .. } => lookup.code_in(cells, cell, row),
            Grouping::Time { bucket_starts, .. } => current(bucket_starts),
        }
    }

    fn value(&self, rollup: &Rollup, number: u32) -> Datum {
        match self {
            Grouping::Lookup { lookup, .. } => lookup.value(rollup, number).clone(),
            Grouping::Time { bucket_starts, .. } => Datum::Int(bucket_starts[number as usize]),
        }
    }

    /// Per number of the key, the place of its value among those `met`
    /// has. A bucket's number is its place already.
    fn ranks(&self, rollup: &Rollup, met: &[u32]) -> Ranks {
        let lookup = match self {
            Grouping::Lookup { lookup, .. } => lookup,
            Grouping::Time { bucket_starts, .. } => {
                let count = u32::try_from(bucket_starts.len()).expect("codes are u32");
                return Ranks {
                    by_number: RankIndex::Time,
                    count,
                };
            }
        };
        let mut sorted = met.to_vec();
        sorted.sort_unstable_by(|left, right| {
            lookup
                .value(rollup, *left)
                .cmp(lookup.value(rollup, *right))
        });
        Ranks::sorted(&sorted)
    }
}

/// One by key's numbers ranked by their values.
struct Ranks {
    by_number: RankIndex,
    /// Places in all.
    count: u32,
}

/// A dense table only when its size follows the encountered codes.
enum RankIndex {
    Dense(Vec<u32>),
    Sparse(FastMap<u32, u32>),
    /// Time-key numbers already follow their values.
    Time,
}

impl Ranks {
    fn sorted(numbers: &[u32]) -> Ranks {
        let count = u32::try_from(numbers.len()).expect("codes are u32");
        let mut most = 0;
        for &number in numbers {
            most = most.max(number as usize);
        }
        // Codes of equal values each take a place: their groups end up
        // side by side all the same.
        let by_number = if most < numbers.len().saturating_mul(SORT_DENSITY) {
            let mut dense = vec![0; most + 1];
            for (&number, place) in numbers.iter().zip(0..count) {
                dense[number as usize] = place;
            }
            RankIndex::Dense(dense)
        } else {
            let mut sparse = FastMap::default();
            for (&number, place) in numbers.iter().zip(0..count) {
                sparse.insert(number, place);
            }
            RankIndex::Sparse(sparse)
        };
        Ranks { by_number, count }
    }

    fn place(&self, number: u32) -> u32 {
        match &self.by_number {
            RankIndex::Dense(dense) => dense[number as usize],
            RankIndex::Sparse(sparse) => sparse[&number],
            RankIndex::Time => number,
        }
    }
}

/// Bits a group number takes in a packed sort key.
const GROUP_BITS: u32 = 32;

/// Bits that hold every place below `count`.
fn bits_for(count: u32) -> u32 {
    count.saturating_sub(1).bit_width()
}

/// Whether a bucket starts a new time-key bucket.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Entered {
    NewTimeKey,
    SameTimeKey,
}

/// The number of the time-key bucket at hand.
fn current(bucket_starts: &[i64]) -> u32 {
    u32::try_from(bucket_starts.len() - 1).expect("codes are u32")
}

/// The groups an ask has met, numbered from 1 in the order it met them.
pub(super) struct Groups {
    index: GroupIndex,
    /// Per by key, what its number is multiplied by in the dense table;
    /// 0 for the bucket, which it leaves out.
    strides: Vec<usize>,
    /// Groups made before the time-key bucket at hand: a dense entry no
    /// greater is a group of an earlier bucket, so none of this one.
    before: u32,
    /// Each group's by-key numbers, `by.len()` a group, group 1's first.
    made_numbers: Vec<u32>,
    /// Groups so far, not counting group 0.
    made: usize,
    /// The by-key numbers of the group at hand.
    pub(super) numbers: Vec<u32>,
    /// Per cell of a bucket, its place in the dense table.
    at: Vec<usize>,
}

/// Where a combination of by-key numbers finds its group.
enum GroupIndex {
    /// Group per combination of by-key numbers, 0 for none yet.
    Dense(Vec<u32>),
    Sparse(FastMap<Box<[u32]>, u32>),
}

impl Groups {
    /// No groups yet, for the by keys `by`; without by keys, the one
    /// group.
    pub(super) fn new(by: &[Grouping<'_>]) -> Groups {
        let mut strides = Vec::with_capacity(by.len());
        let mut size = Some(1_usize);
        // Past an overflow the table is sparse, which reads no stride.
        for grouping in by {
            if let Some(so_far) = size {
                match grouping {
                    Grouping::Time { .. } => strides.push(0),
                    Grouping::Lookup { bound, .. } => {
                        strides.push(so_far);
                        size = so_far.checked_mul(*bound);
                    }
                }
            }
        }
        let index = match size {
            Some(size) if size <= DENSE => GroupIndex::Dense(vec![0; size]),
            _ => GroupIndex::Sparse(FastMap::default()),
        };
        let mut groups = Groups {
            index,
            strides,
            before: 0,
            made_numbers: Vec::new(),
            made: 0,
            numbers: Vec::with_capacity(by.len()),
            at: Vec::new(),
        };
        if by.is_empty() {
            // As in SQL without GROUP BY: one row even when nothing matches.
            groups.insert();
        }
        groups
    }

    /// Groups so far, counting group 0.
    pub(super) fn len(&self) -> usize {
        self.made + 1
    }

    /// Moves each by key to the bucket that starts at `bucket`.
    pub(super) fn enter(&mut self, by: &mut [Grouping<'_>], bucket: i64) {
        for grouping in by {
            if grouping.enter(bucket) == Entered::NewTimeKey {
                self.before = u32::try_from(self.made).expect("fewer groups than cells");
            }
        }
    }

    /// Replaces each nonzero entry of `groups`, one per cell, with the
    /// cell's group. Without `by`, every nonzero entry is group 1 already.
    pub(super) fn assign(
        &mut self,
        by: &mut [Grouping<'_>],
        rollup: &Rollup,
        cells: &Cells,
        groups: &mut [u32],
    ) {
        if by.is_empty() {
            return;
        }
        // Known groups in one tight pass, the rest after: few cells start
        // a group.
        let new = match &self.index {
            GroupIndex::Dense(table) => {
                let places = Places {
                    strides: &self.strides,
                    at: &mut self.at,
                    before: self.before,
                };
                assign_known(table, places, by, rollup, cells, groups)
            }
            GroupIndex::Sparse(_) => {
                for group in groups.iter_mut() {
                    if *group != 0 {
                        *group = NEW;
                    }
                }
                true
            }
        };
        if !new {
            return;
        }
        for (cell, group) in groups.iter_mut().enumerate() {
            if *group != NEW {
                continue;
            }
            // A cell before it in the bucket may have made its group.
            *group = match &self.index {
                GroupIndex::Dense(table) if table[self.at[cell]] > self.before => {
                    table[self.at[cell]]
                }
                _ => self.make(by, rollup, cells, cell),
            };
        }
    }

    /// The group of `cell`, made if new.
    fn make(
        &mut self,
        by: &mut [Grouping<'_>],
        rollup: &Rollup,
        cells: &Cells,
        cell: usize,
    ) -> u32 {
        self.numbers.clear();
        for grouping in by.iter_mut() {
            self.numbers.push(grouping.number(rollup, cells, cell));
        }
        self.insert()
    }

    /// The group `numbers` names, made if new.
    pub(super) fn insert(&mut self) -> u32 {
        let next = u32::try_from(self.len()).expect("fewer groups than cells");
        let group = match &mut self.index {
            GroupIndex::Dense(table) => {
                let mut at = 0;
                for (&number, stride) in self.numbers.iter().zip(&self.strides) {
                    at += number as usize * stride;
                }
                if table[at] <= self.before {
                    table[at] = next;
                }
                table[at]
            }
            // Looked up before inserting, so only a new group allocates.
            GroupIndex::Sparse(map) => {
                if let Some(&group) = map.get(self.numbers.as_slice()) {
                    group
                } else {
                    map.insert(self.numbers.as_slice().into(), next);
                    next
                }
            }
        };
        if group == next {
            self.made_numbers.extend_from_slice(&self.numbers);
            self.made += 1;
        }
        group
    }

    /// Group `group`'s key values.
    pub(super) fn key_values(
        &self,
        by: &[Grouping<'_>],
        rollup: &Rollup,
        group: u32,
    ) -> Vec<Datum> {
        let start = (group as usize - 1) * by.len();
        let numbers = &self.made_numbers[start..start + by.len()];
        let mut values = Vec::with_capacity(by.len());
        for (grouping, &number) in by.iter().zip(numbers) {
            values.push(grouping.value(rollup, number));
        }
        values
    }

    /// Every group made, in the order of its key values. Each key's
    /// numbers are ranked once, so groups compare as integers, packed in
    /// one where they fit.
    // Benchmark: `bench/taxi.py`'s ask by hour and zone over six months,
    // 509,200 groups, answers in 80 ms where sorting its rows by their key
    // values took 118.
    pub(super) fn in_key_order(&self, by: &[Grouping<'_>], rollup: &Rollup) -> Vec<u32> {
        let made = u32::try_from(self.made).expect("fewer groups than cells");
        if self.made <= 1 || by.is_empty() {
            // Zero or one group needs no rank table.
            return (1..=made).collect();
        }
        let mut ranks = Vec::with_capacity(by.len());
        for (position, grouping) in by.iter().enumerate() {
            ranks.push(grouping.ranks(rollup, &self.met(by.len(), position)));
        }
        order_groups(&self.made_numbers, &ranks, made)
    }

    /// The numbers the groups have for by key `position`, each once.
    fn met(&self, key_count: usize, position: usize) -> Vec<u32> {
        let mut met = Vec::new();
        let mut seen = Vec::new();
        let mut sparse = FastSet::default();
        let dense_bound = self.made.saturating_mul(SORT_DENSITY);
        for numbers in self.made_numbers.chunks_exact(key_count) {
            let number = numbers[position] as usize;
            // Large codes cost one set entry, not every code below them.
            if number >= dense_bound {
                if sparse.insert(numbers[position]) {
                    met.push(numbers[position]);
                }
                continue;
            }
            if number >= seen.len() {
                seen.resize(number + 1, false);
            }
            if !seen[number] {
                seen[number] = true;
                met.push(numbers[position]);
            }
        }
        met
    }
}

/// Returns groups 1 to `made` in the order of their key ranks.
/// Packs keys into one integer when they fit.
fn order_groups(made_numbers: &[u32], ranks: &[Ranks], made: u32) -> Vec<u32> {
    let mut widths = Vec::with_capacity(ranks.len());
    let mut bits = GROUP_BITS;
    for key_ranks in ranks {
        let width = bits_for(key_ranks.count);
        widths.push(width);
        bits = bits.saturating_add(width);
    }
    if bits <= u64::BITS {
        return packed_order_u64(made_numbers, ranks, &widths, made);
    }
    if bits <= u128::BITS {
        return packed_order_u128(made_numbers, ranks, &widths, made);
    }
    // Stores the places of each group in order, with `ranks.len()` places per group.
    let mut places = Vec::with_capacity(made_numbers.len());
    for group_numbers in made_numbers.chunks_exact(ranks.len()) {
        for (&number, key_ranks) in group_numbers.iter().zip(ranks) {
            places.push(key_ranks.place(number));
        }
    }
    in_place_order(&places, ranks.len(), made)
}

/// Returns groups 1 to `made` in the order of their key ranks, packed into `u64`.
fn packed_order_u64(made_numbers: &[u32], ranks: &[Ranks], widths: &[u32], made: u32) -> Vec<u32> {
    let mut packed = Vec::with_capacity(made as usize);
    for (index, group_numbers) in made_numbers.chunks_exact(ranks.len()).enumerate() {
        let mut key: u64 = 0;
        for ((&number, key_ranks), &width) in group_numbers.iter().zip(ranks).zip(widths) {
            let place = key_ranks.place(number);
            key = (key << width) | u64::from(place);
        }
        let group = u32::try_from(index + 1).expect("fewer groups than cells");
        packed.push((key << GROUP_BITS) | u64::from(group));
    }
    packed.sort_unstable();
    let mut order = Vec::with_capacity(packed.len());
    for key in packed {
        order.push(u32::try_from(key & u64::from(u32::MAX)).expect("masked to u32"));
    }
    order
}

/// Returns groups 1 to `made` in the order of their key ranks, packed into `u128`.
fn packed_order_u128(made_numbers: &[u32], ranks: &[Ranks], widths: &[u32], made: u32) -> Vec<u32> {
    let mut packed = Vec::with_capacity(made as usize);
    for (index, group_numbers) in made_numbers.chunks_exact(ranks.len()).enumerate() {
        let mut key: u128 = 0;
        for ((&number, key_ranks), &width) in group_numbers.iter().zip(ranks).zip(widths) {
            let place = key_ranks.place(number);
            key = (key << width) | u128::from(place);
        }
        let group = u32::try_from(index + 1).expect("fewer groups than cells");
        packed.push((key << GROUP_BITS) | u128::from(group));
    }
    packed.sort_unstable();
    let mut order = Vec::with_capacity(packed.len());
    for key in packed {
        order.push(u32::try_from(key & u128::from(u32::MAX)).expect("masked to u32"));
    }
    order
}

/// Groups 1 to `made` ordered by their key places, `key_count` a group,
/// for keys too many to pack in one integer.
fn in_place_order(places: &[u32], key_count: usize, made: u32) -> Vec<u32> {
    let mut order = Vec::with_capacity(made as usize);
    for group in 1..=made {
        order.push(group);
    }
    // Ties go by group, as in the packed order.
    order.sort_unstable_by(|&left, &right| {
        let left_places = group_places(places, key_count, left);
        let right_places = group_places(places, key_count, right);
        left_places.cmp(right_places).then(left.cmp(&right))
    });
    order
}

fn group_places(places: &[u32], key_count: usize, group: u32) -> &[u32] {
    let start = (group as usize - 1) * key_count;
    &places[start..start + key_count]
}

/// Where each cell of a bucket lies in the dense group table: its key's
/// numbers times their strides.
struct Places<'g> {
    // Borrowed from `Groups`, beside its table.
    strides: &'g [usize],
    at: &'g mut Vec<usize>,
    /// As [`Groups::before`].
    before: u32,
}

/// With a dense table: the group of each cell whose group is known,
/// [`NEW`] for the rest; whether any is new.
fn assign_known(
    table: &[u32],
    places: Places<'_>,
    by: &mut [Grouping<'_>],
    rollup: &Rollup,
    cells: &Cells,
    groups: &mut [u32],
) -> bool {
    let Places {
        strides,
        at,
        before,
    } = places;
    at.clear();
    at.resize(groups.len(), 0);
    for (grouping, &stride) in by.iter_mut().zip(strides) {
        grouping.offsets(rollup, cells, stride, at);
    }
    // Selects, not branches: under a filter, whether a cell passed is
    // as likely as not. `at` is in the table for every cell.
    let mut new = false;
    for (group, &place) in groups.iter_mut().zip(at.iter()) {
        let known = table[place];
        let unknown = known <= before;
        new |= unknown && *group != 0;
        let found = if unknown { NEW } else { known };
        *group = if *group != 0 { found } else { 0 };
    }
    new
}

#[cfg(test)]
mod tests {
    use super::{
        GroupIndex, Groups, RankIndex, Ranks, bits_for, in_place_order, order_groups,
        packed_order_u64, packed_order_u128,
    };
    use crate::hash::FastMap;
    use crate::test_rng::Rng;

    /// Returns a key count whose bit width equals `width`.
    fn count_for_width(width: u32) -> u32 {
        match width {
            0 => 1,
            32 => u32::MAX,
            other => 1_u32 << other,
        }
    }

    /// Groups 1 to `made` sorted by their places, then by number.
    fn reference(made_numbers: &[u32], ranks: &[Ranks], made: u32) -> Vec<u32> {
        let key_count = ranks.len();
        let mut keyed = Vec::new();
        for group in 1..=made {
            let start = (group as usize - 1) * key_count;
            let mut places = Vec::with_capacity(key_count);
            for (&number, key_ranks) in made_numbers[start..start + key_count].iter().zip(ranks) {
                places.push(key_ranks.place(number));
            }
            keyed.push((places, group));
        }
        keyed.sort();
        let mut order = Vec::new();
        for (_, group) in keyed {
            order.push(group);
        }
        order
    }

    /// Builds random group numbers and non-identity ranks for `widths`.
    fn random_case(rng: &mut Rng, widths: &[u32], made: u32) -> (Vec<u32>, Vec<Ranks>) {
        let mut ranks = Vec::with_capacity(widths.len());
        let mut domain_sizes = Vec::with_capacity(widths.len());
        for &width in widths {
            // Small domains create frequent ties across groups.
            let domain = 1_u32 << width.min(3);
            let mut by_number = Vec::with_capacity(domain as usize);
            for index in 0..domain {
                // Reverses number order so ranks are not the identity map.
                by_number.push(domain - 1 - index);
            }
            let count = count_for_width(width);
            assert_eq!(bits_for(count), width);
            ranks.push(Ranks {
                by_number: RankIndex::Dense(by_number),
                count,
            });
            domain_sizes.push(u64::from(domain));
        }
        let mut made_numbers = Vec::with_capacity(made as usize * widths.len());
        for _ in 0..made {
            for &domain in &domain_sizes {
                let number = u32::try_from(rng.below(domain)).unwrap();
                made_numbers.push(number);
            }
        }
        (made_numbers, ranks)
    }

    /// Codes from both ends of `u32` keep the same value ranks.
    fn spread_code(number: u32, spread: u32) -> u32 {
        if number.is_multiple_of(2) {
            number
        } else {
            number ^ spread
        }
    }

    fn spread_ranks(widths: &[u32], spread: u32) -> Vec<Ranks> {
        let mut ranks = Vec::new();
        for &width in widths {
            let domain = 1_u32 << width.min(3);
            let mut sorted = Vec::new();
            for number in (0..domain).rev() {
                sorted.push(spread_code(number, spread));
            }
            let mut ranked = Ranks::sorted(&sorted);
            for (&number, place) in sorted.iter().zip(0_u32..) {
                assert_eq!(ranked.place(number), place);
            }
            if spread == 0 || domain == 1 {
                assert!(matches!(ranked.by_number, RankIndex::Dense(_)));
            } else {
                assert!(matches!(ranked.by_number, RankIndex::Sparse(_)));
            }
            // The widths also exercise packed keys and the fallback.
            ranked.count = count_for_width(width);
            ranks.push(ranked);
        }
        ranks
    }

    fn check_met(numbers: Vec<u32>, key_count: usize) {
        let groups = Groups {
            made: numbers.len() / key_count,
            made_numbers: numbers,
            index: GroupIndex::Sparse(FastMap::default()),
            strides: Vec::new(),
            before: 0,
            numbers: Vec::new(),
            at: Vec::new(),
        };
        for position in 0..key_count {
            let mut expected = Vec::new();
            for group in groups.made_numbers.chunks_exact(key_count) {
                if !expected.contains(&group[position]) {
                    expected.push(group[position]);
                }
            }
            assert_eq!(groups.met(key_count, position), expected);
        }
    }

    #[test]
    fn dense_and_sparse_codes_match_the_reference() {
        for seed in 0..32 {
            let mut rng = Rng::new(seed);
            for widths in [
                vec![0],
                vec![3],
                vec![3, 2, 1],
                vec![16, 16],
                vec![32],
                vec![17, 16],
                vec![32, 32, 32],
                vec![32, 32, 32, 1],
            ] {
                for made in [0, 1, 2, 200] {
                    let (numbers, ranks) = random_case(&mut rng, &widths, made);
                    let expected = reference(&numbers, &ranks, made);
                    for spread in [0, u32::MAX] {
                        let spread_ranks = spread_ranks(&widths, spread);
                        let mut spread_numbers = Vec::new();
                        for &number in &numbers {
                            spread_numbers.push(spread_code(number, spread));
                        }
                        assert_eq!(
                            order_groups(&spread_numbers, &spread_ranks, made),
                            expected,
                            "seed {seed}, widths {widths:?}, made {made}, spread {spread}"
                        );
                        check_met(spread_numbers, widths.len());
                    }
                }
            }
        }
    }

    #[test]
    fn u64_packed_order_matches_reference() {
        let mut rng = Rng::new(7);
        for widths in [
            vec![0],
            vec![1],
            vec![3, 2],
            vec![2, 1, 3],
            vec![16, 16],
            vec![32],
        ] {
            let made = 200;
            let (made_numbers, ranks) = random_case(&mut rng, &widths, made);
            let wanted = reference(&made_numbers, &ranks, made);
            assert_eq!(order_groups(&made_numbers, &ranks, made), wanted);
            assert_eq!(
                packed_order_u64(&made_numbers, &ranks, &widths, made),
                wanted
            );
        }
    }

    #[test]
    fn u128_packed_order_matches_reference() {
        let mut rng = Rng::new(11);
        for widths in [vec![17, 16], vec![32, 1], vec![32, 32, 32]] {
            let made = 200;
            let (made_numbers, ranks) = random_case(&mut rng, &widths, made);
            let wanted = reference(&made_numbers, &ranks, made);
            assert_eq!(order_groups(&made_numbers, &ranks, made), wanted);
            assert_eq!(
                packed_order_u128(&made_numbers, &ranks, &widths, made),
                wanted
            );
        }
    }

    #[test]
    fn fallback_order_handles_keys_wider_than_u128() {
        let mut rng = Rng::new(19);
        let widths = vec![32, 32, 32, 1];
        let made = 200;
        let (made_numbers, ranks) = random_case(&mut rng, &widths, made);
        let wanted = reference(&made_numbers, &ranks, made);
        assert_eq!(order_groups(&made_numbers, &ranks, made), wanted);
        let mut places = Vec::with_capacity(made_numbers.len());
        for group_numbers in made_numbers.chunks_exact(ranks.len()) {
            for (&number, key_ranks) in group_numbers.iter().zip(&ranks) {
                places.push(key_ranks.place(number));
            }
        }
        assert_eq!(in_place_order(&places, ranks.len(), made), wanted);
    }

    #[test]
    fn exact_bit_boundaries_keep_high_bits_and_tie_order() {
        // 64 bits exact: [16, 16] with full 16-bit places and equal-value ties.
        let ranks_64 = vec![
            Ranks {
                by_number: RankIndex::Dense(vec![0xFFFF, 0]),
                count: count_for_width(16),
            },
            Ranks {
                by_number: RankIndex::Dense(vec![0xFFFF, 0]),
                count: count_for_width(16),
            },
        ];
        // Groups 1 and 3 tie at (0xFFFF, 0); group 2 is (0, 0xFFFF); group 4 is (0xFFFF, 0xFFFF).
        let numbers_64 = vec![0, 1, 1, 0, 0, 1, 0, 0];
        assert_eq!(order_groups(&numbers_64, &ranks_64, 4), vec![2, 1, 3, 4]);

        // 128 bits exact: [32, 32, 32] with full 32-bit places and equal-value ties.
        let ranks_128 = vec![
            Ranks {
                by_number: RankIndex::Dense(vec![u32::MAX, 0]),
                count: count_for_width(32),
            },
            Ranks {
                by_number: RankIndex::Dense(vec![u32::MAX, 0]),
                count: count_for_width(32),
            },
            Ranks {
                by_number: RankIndex::Dense(vec![u32::MAX, 0]),
                count: count_for_width(32),
            },
        ];
        // Groups 1 and 4 tie at (MAX, 0, MAX); group 2 is (0, MAX, MAX); group 3 is (MAX, MAX, 0).
        let numbers_128 = vec![0, 1, 0, 1, 0, 0, 0, 0, 1, 0, 1, 0];
        assert_eq!(order_groups(&numbers_128, &ranks_128, 4), vec![2, 1, 4, 3]);

        // Empty input returns an empty order.
        assert_eq!(order_groups(&[], &ranks_64, 0), Vec::<u32>::new());
    }
}
