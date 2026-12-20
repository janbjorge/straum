//! A rollup's cells against each check of decode. Each test breaks one
//! rule in a rollup by hand, or in its bytes where a rollup cannot hold
//! the break, and decode must name that rule. A rollup that keeps the
//! rules gives the same bytes again.

use crate::aggregate::Aggregate;
use crate::encoding::{Fault, Problem, Reader, Writer};
use crate::save_fixture::{AT, QUARTER, id, kept, measures, row, trips};
use crate::spec::{Fact, Measure};
use crate::value::Datum;
use crate::width::Width;

use super::super::cells::Cells;
use super::super::distinct::DistinctCells;
use super::super::level::new_states;
use super::super::state::State;
use super::super::{LevelIndex, Rollup};

const QUARTER_LEVEL: usize = 0;
const HOUR_LEVEL: usize = 1;
/// The pays of the rows: distinct numbers, which no other value is.
const FIRST_PAY: i64 = 1_001;
const SECOND_PAY: i64 = 1_002;

fn fact() -> Fact {
    trips(Vec::new(), measures())
}

/// A rollup of `fact` with two rows in the first quarter hour, one in
/// the next, and one with no time.
fn loaded(fact: &Fact) -> Rollup {
    let columns = fact.columns();
    let mut rollup = Rollup::new(fact);
    let quarter = i64::from(QUARTER);
    let rows = [
        vec![
            ("at", Datum::Int(AT)),
            ("pay", Datum::Int(FIRST_PAY)),
            ("fare", Datum::Int(5)),
            ("tip", Datum::Int(-1)),
            ("dist", Datum::Int(7)),
            ("pu", Datum::Int(3)),
            ("rider", Datum::Text("ann".into())),
            ("tolled", Datum::Bool(true)),
        ],
        vec![
            ("at", Datum::Int(AT)),
            ("pay", Datum::Int(FIRST_PAY)),
            ("tip", Datum::Int(1)),
            ("dist", Datum::Int(9)),
            ("pu", Datum::Int(4)),
            ("rider", Datum::Text("bob".into())),
            ("tolled", Datum::Bool(false)),
        ],
        vec![
            ("at", Datum::Int(AT + quarter)),
            ("pay", Datum::Int(SECOND_PAY)),
            ("fare", Datum::Int(10)),
        ],
        vec![("pay", Datum::Int(1_003))],
    ];
    for values in rows {
        rollup.add(&row(&columns, &values)).unwrap();
    }
    rollup
}

fn encode(rollup: &Rollup) -> Vec<u8> {
    let mut bytes = Vec::new();
    let mut put = |piece: &[u8]| {
        bytes.extend_from_slice(piece);
        true
    };
    let mut writer = Writer::new(usize::MAX, &mut put);
    rollup.encode(&mut writer).unwrap();
    writer.finish().unwrap();
    bytes
}

fn decode(fact: &Fact, bytes: Vec<u8>) -> Result<Rollup, Fault> {
    let mut pieces = vec![bytes].into_iter();
    let mut next = || pieces.next();
    let mut reader = Reader::new(&mut next);
    let mut rollup = Rollup::new(fact);
    rollup.decode(&mut reader)?;
    reader.finish()?;
    Ok(rollup)
}

/// The problem that decoding the bytes of `rollup` finds.
fn problem(fact: &Fact, bytes: Vec<u8>) -> Problem {
    decode(fact, bytes)
        .expect_err("bytes that break a rule")
        .problem
}

/// The problem that decoding `rollup` finds.
fn broken(rollup: &Rollup) -> Problem {
    problem(&fact(), encode(rollup))
}

/// Where `pattern` first starts in `bytes`: in the quarter hours, which
/// come before the hours.
fn find(bytes: &[u8], pattern: &[u8]) -> usize {
    for (start, window) in bytes.windows(pattern.len()).enumerate() {
        if window == pattern {
            return start;
        }
    }
    panic!("no {pattern:?}")
}

/// The first `first` and the first `second` change places.
fn swap(bytes: &mut [u8], first: &[u8], second: &[u8]) {
    let (at_first, at_second) = (find(bytes, first), find(bytes, second));
    bytes[at_first..at_first + first.len()].copy_from_slice(second);
    bytes[at_second..at_second + second.len()].copy_from_slice(first);
}

fn cells(rollup: &mut Rollup, level: usize, start: Option<i64>) -> &mut Cells {
    rollup.levels[level].buckets.get_mut(&start).unwrap()
}

/// The cell of the first pay in the first quarter hour.
fn first_cell(rollup: &mut Rollup) -> &mut Cells {
    cells(rollup, QUARTER_LEVEL, Some(AT))
}

/// The state of the input of `measure` in the first cell.
fn state<'r>(rollup: &'r mut Rollup, measure: &str) -> &'r mut State {
    let aggregate = measure_aggregate(measure);
    let input = rollup.state_of(&aggregate).expect("a state");
    &mut first_cell(rollup).states[input.0]
}

fn measure_aggregate(name: &str) -> Aggregate {
    for measure in measures() {
        if measure.name.as_str() == name {
            return measure.aggregate;
        }
    }
    panic!("no measure {name}")
}

/// A bucket moves to `start`.
fn move_bucket(rollup: &mut Rollup, from: i64, start: i64) {
    let buckets = &mut rollup.levels[QUARTER_LEVEL].buckets;
    let moved = buckets.remove(&Some(from)).unwrap();
    buckets.insert(Some(start), moved);
}

#[test]
fn a_rollup_gives_the_same_bytes_again() {
    let fact = fact();
    for rollup in [Rollup::new(&fact), loaded(&fact)] {
        let bytes = encode(&rollup);
        let decoded = decode(&fact, bytes.clone()).unwrap();
        assert_eq!(encode(&decoded), bytes);
        assert_eq!(decoded.level_cells, rollup.level_cells);
    }
}

/// More values in a cell than one record holds continue in the next.
#[test]
fn a_long_list_of_counts_continues_in_the_next_records() {
    let fact = fact();
    let columns = fact.columns();
    let mut rollup = Rollup::new(&fact);
    for dist in 0..3_000 {
        let values = [("at", Datum::Int(AT)), ("dist", Datum::Int(dist))];
        rollup.add(&row(&columns, &values)).unwrap();
    }
    let bytes = encode(&rollup);
    let decoded = decode(&fact, bytes.clone()).unwrap();
    assert_eq!(encode(&decoded), bytes);
}

#[test]
fn a_rollup_of_other_views_is_refused() {
    let bytes = encode(&loaded(&fact()));
    let mut other_kind = measures();
    other_kind.pop();
    other_kind.push(Measure {
        name: id("tolls"),
        aggregate: Aggregate::Sum(id("tolled")),
        filter: Vec::new(),
    });
    let mut fewer = measures();
    fewer.pop();
    let mut no_hour = fact();
    no_hour.time.wider.clear();
    let mut two_hours = fact();
    two_hours.time.wider = vec![Width { seconds: 7_200 }];
    let mut extra_key = fact();
    extra_key.by_keys.push(crate::spec::ByKey::Column {
        column: id("rider"),
        name: id("rider"),
    });
    for other in [
        trips(Vec::new(), fewer),
        trips(Vec::new(), other_kind),
        no_hour,
        two_hours,
        extra_key,
        trips(kept(), measures()),
    ] {
        assert_eq!(problem(&other, bytes.clone()), Problem::OtherSpec);
    }
    let retained = encode(&loaded(&trips(kept(), measures())));
    assert_eq!(problem(&fact(), retained), Problem::OtherSpec);
}

#[test]
fn a_horizon_off_the_next_wider_edge_is_refused() {
    let fact = trips(kept(), measures());
    let mut rollup = loaded(&fact);
    rollup.advance(AT);
    let decoded = decode(&fact, encode(&rollup)).unwrap();
    assert_eq!(decoded.horizons(), rollup.horizons());
    rollup.levels[QUARTER_LEVEL]
        .horizon
        .as_mut()
        .unwrap()
        .kept_from = Some(i64::from(QUARTER));
    assert_eq!(problem(&fact, encode(&rollup)), Problem::BadHorizon);
}

/// The flag of the first level's horizon follows four counts, a tag per
/// input and the width.
#[test]
fn an_unknown_horizon_flag_is_refused() {
    let fact = fact();
    let rollup = loaded(&fact);
    let mut bytes = encode(&rollup);
    let flag = 8 * 3 + rollup.inputs.len() + 8 + 4;
    bytes[flag] = 9;
    assert_eq!(problem(&fact, bytes), Problem::UnknownTag);
}

#[test]
fn a_bucket_off_its_edge_is_refused() {
    let mut rollup = loaded(&fact());
    move_bucket(&mut rollup, AT, AT + 1);
    assert_eq!(broken(&rollup), Problem::BadBucket);
}

#[test]
fn a_bucket_whose_end_is_past_the_last_second_is_refused() {
    let mut rollup = loaded(&fact());
    let width = i64::from(QUARTER);
    move_bucket(&mut rollup, AT, i64::MAX / width * width);
    assert_eq!(broken(&rollup), Problem::BadBucket);
}

#[test]
fn a_bucket_before_the_horizon_is_refused() {
    let fact = trips(kept(), measures());
    let mut rollup = loaded(&fact);
    rollup.advance(AT + 2 * 3_600);
    let kept_from = rollup.horizons()[0].kept_from.unwrap();
    let buckets = &mut rollup.levels[QUARTER_LEVEL].buckets;
    buckets.insert(
        Some(kept_from - i64::from(QUARTER)),
        loaded(&fact).levels[QUARTER_LEVEL]
            .buckets
            .remove(&Some(AT))
            .unwrap(),
    );
    assert_eq!(problem(&fact, encode(&rollup)), Problem::BadBucket);
}

#[test]
fn buckets_out_of_order_are_refused() {
    let fact = fact();
    let mut bytes = encode(&loaded(&fact));
    // The first two buckets of the quarter hours: a flag, then the start.
    let mut first = vec![1];
    first.extend_from_slice(&AT.to_le_bytes());
    first.extend_from_slice(&1_u64.to_le_bytes());
    let mut second = vec![1];
    second.extend_from_slice(&(AT + i64::from(QUARTER)).to_le_bytes());
    second.extend_from_slice(&1_u64.to_le_bytes());
    swap(&mut bytes, &first, &second);
    assert_eq!(problem(&fact, bytes), Problem::NotAscending);
}

#[test]
fn an_unknown_bucket_or_distinct_flag_is_refused() {
    let fact = fact();
    let bytes = encode(&loaded(&fact));
    let mut start = vec![1];
    start.extend_from_slice(&(AT + i64::from(QUARTER)).to_le_bytes());
    let at = find(&bytes, &start);
    let mut flag = bytes.clone();
    flag[at] = 7;
    assert_eq!(problem(&fact, flag), Problem::UnknownTag);
    // After the flag, the start and the count of cells.
    let mut distinct = bytes;
    distinct[at + 1 + 8 + 8] = 7;
    assert_eq!(problem(&fact, distinct), Problem::UnknownTag);
}

#[test]
fn an_empty_bucket_is_refused() {
    let mut rollup = loaded(&fact());
    let empty = Cells::new(rollup.key_columns.len(), new_states(&rollup.inputs, 0));
    rollup.levels[QUARTER_LEVEL]
        .buckets
        .insert(Some(AT + 7_200), empty);
    assert_eq!(broken(&rollup), Problem::Empty);
}

#[test]
fn an_unknown_code_is_refused() {
    let mut rollup = loaded(&fact());
    first_cell(&mut rollup).keys[0] = 99;
    assert_eq!(broken(&rollup), Problem::UnknownCode);
}

/// The hour holds the cells of both pays. With its bucket gone, the
/// quarter hours hold codes that the widest level lacks.
#[test]
fn a_code_only_a_narrow_level_holds_is_refused() {
    let mut rollup = loaded(&fact());
    rollup.levels[HOUR_LEVEL].buckets.remove(&Some(AT));
    assert_eq!(broken(&rollup), Problem::NotInWidest);
}

#[test]
fn a_value_two_times_among_the_codes_is_refused() {
    let fact = fact();
    let mut bytes = encode(&loaded(&fact));
    let mut second = vec![2];
    second.extend_from_slice(&SECOND_PAY.to_le_bytes());
    let at = find(&bytes, &second);
    bytes[at + 1..at + 9].copy_from_slice(&FIRST_PAY.to_le_bytes());
    assert_eq!(problem(&fact, bytes), Problem::TwoTimes);
}

/// The hour holds the cells of both pays.
#[test]
fn a_cell_key_two_times_is_refused() {
    let mut rollup = loaded(&fact());
    let hour = cells(&mut rollup, HOUR_LEVEL, Some(AT));
    let parts = hour.key_parts;
    hour.keys.copy_within(0..parts, parts);
    assert_eq!(broken(&rollup), Problem::TwoTimes);
}

#[test]
fn a_cell_with_no_rows_is_refused() {
    let mut rollup = loaded(&fact());
    first_cell(&mut rollup).rows.set(0, 0);
    assert_eq!(broken(&rollup), Problem::Empty);
}

#[test]
fn more_nulls_than_rows_are_refused() {
    for measure in ["riders", "fare"] {
        let mut rollup = loaded(&fact());
        let (State::Count { nulls } | State::Sum { nulls, .. }) = state(&mut rollup, measure)
        else {
            panic!("{measure} counts nulls");
        };
        nulls.set(0, 3);
        assert_eq!(broken(&rollup), Problem::BadState, "{measure}");
    }
}

/// The fares of the first cell are 5 and a null; the tips are -1 and 1,
/// which add up to 0 and whose squares do not.
#[test]
fn a_sum_in_a_cell_of_nulls_is_refused() {
    for measure in ["fare", "tip_var"] {
        let mut rollup = loaded(&fact());
        let State::Sum { nulls, .. } = state(&mut rollup, measure) else {
            panic!("{measure} sums");
        };
        nulls.set(0, 2);
        assert_eq!(broken(&rollup), Problem::BadState, "{measure}");
    }
}

#[test]
fn more_values_than_rows_are_refused() {
    let mut rollup = loaded(&fact());
    let State::Extent { counts, .. } = state(&mut rollup, "longest") else {
        panic!("a max keeps counts");
    };
    counts[0].add(7, 5);
    assert_eq!(broken(&rollup), Problem::BadState);
    let mut rollup = loaded(&fact());
    let State::Distinct(DistinctCells::Values(maps)) = state(&mut rollup, "distinct_riders") else {
        panic!("the riders are text");
    };
    maps[0].insert(Datum::Text("ann".into()), 5);
    assert_eq!(broken(&rollup), Problem::BadState);
}

/// The distances of the first cell are 7 and 9, once each.
#[test]
fn counts_out_of_order_or_of_none_are_refused() {
    let fact = fact();
    let bytes = encode(&loaded(&fact));
    let mut entries = Vec::new();
    for value in [7_i64, 9] {
        entries.extend_from_slice(&value.to_le_bytes());
        entries.extend_from_slice(&1_u64.to_le_bytes());
    }
    let at = find(&bytes, &entries);
    let mut swapped = bytes.clone();
    swapped[at..at + 8].copy_from_slice(&9_i64.to_le_bytes());
    swapped[at + 16..at + 24].copy_from_slice(&7_i64.to_le_bytes());
    assert_eq!(problem(&fact, swapped), Problem::NotAscending);
    // A value two times is not in ascending order either.
    let mut twice = bytes.clone();
    twice[at + 16..at + 24].copy_from_slice(&7_i64.to_le_bytes());
    assert_eq!(problem(&fact, twice), Problem::NotAscending);
    let mut none = bytes;
    none[at + 8..at + 16].copy_from_slice(&0_u64.to_le_bytes());
    assert_eq!(problem(&fact, none), Problem::Empty);
}

#[test]
fn distinct_values_out_of_order_null_or_of_none_are_refused() {
    let fact = fact();
    let bytes = encode(&loaded(&fact));
    let mut swapped = bytes.clone();
    swap(&mut swapped, b"ann", b"bob");
    assert_eq!(problem(&fact, swapped), Problem::NotAscending);
    let mut twice = bytes;
    let bob = find(&twice, b"bob");
    twice[bob..bob + 3].copy_from_slice(b"ann");
    assert_eq!(problem(&fact, twice), Problem::NotAscending);
    let mut rollup = loaded(&fact);
    let State::Distinct(DistinctCells::Values(maps)) = state(&mut rollup, "distinct_riders") else {
        panic!("the riders are text");
    };
    maps[0].insert(Datum::Null, 1);
    assert_eq!(broken(&rollup), Problem::BadNull);
    let mut rollup = loaded(&fact);
    let State::Distinct(DistinctCells::Values(maps)) = state(&mut rollup, "distinct_riders") else {
        panic!("the riders are text");
    };
    maps[0].insert(Datum::Text("cy".into()), 0);
    assert_eq!(broken(&rollup), Problem::Empty);
}

#[test]
fn more_booleans_than_rows_are_refused() {
    for (true_rows, false_rows) in [(3, 0), (u64::MAX, 1)] {
        let mut rollup = loaded(&fact());
        let State::Bools { trues, falses } = state(&mut rollup, "all_tolled") else {
            panic!("a boolean state");
        };
        trues.set(0, true_rows);
        falses.set(0, false_rows);
        assert_eq!(broken(&rollup), Problem::BadState);
    }
}

#[test]
fn bound_cells_take_the_horizons_of_the_keyed_cells() {
    let fact = trips(kept(), measures());
    let mut keyed = loaded(&fact);
    keyed.advance(AT);
    let mut bound = Rollup::bound(&fact);
    bound.copy_horizons(&keyed);
    assert_eq!(bound.horizons(), keyed.horizons());
    assert_eq!(LevelIndex(QUARTER_LEVEL), super::super::DATE_BIN);
}
