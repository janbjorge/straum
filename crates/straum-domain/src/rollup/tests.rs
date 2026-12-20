//! Code reclaiming when the `date_bin` level no longer holds every key: a
//! test drops a `date_bin` bucket by hand, as dropping old buckets there
//! while wider levels keep them would, then reclaims the codes and reads
//! the keys back from the widest level. Then the inputs that measures share.

use super::*;
use crate::spec::{ByKey, Measure, Table, Time};

const DATE_BIN_SECONDS: u32 = 900;
const HOUR_SECONDS: u32 = 3_600;
/// More keys than a part holds before a recode is worth it.
const DEAD_KEYS: i64 = 5_000;
const PAY: PartIndex = PartIndex(0);
/// The key only the hour level keeps once its `date_bin` bucket goes.
const OLD_PAY: i64 = -1;
/// The key both levels keep.
const NEW_PAY: i64 = -2;
const NEW_AT: i64 = 7_200;

fn id(name: &str) -> Identifier {
    Identifier::new(name).expect("a valid identifier")
}

/// Trips counted by pay with `measures`, every quarter hour and every hour.
fn rollup(measures: Vec<Measure>) -> Rollup {
    let fact = Fact {
        as_text: Vec::new(),
        name: id("trips"),
        table: Table {
            schema: id("public"),
            name: id("trips"),
        },
        time: Time {
            column: id("at"),
            width: Width {
                seconds: DATE_BIN_SECONDS,
            },
            wider: vec![Width {
                seconds: HOUR_SECONDS,
            }],
            retained: Vec::new(),
            name: id("bucket"),
        },
        refs: Vec::new(),
        by_keys: vec![ByKey::Column {
            column: id("pay"),
            name: id("pay"),
        }],
        filter: Vec::new(),
        measures,
    };
    Rollup::new(&fact)
}

/// A rollup whose pay part holds many dead codes, then one key at the
/// start of time and one later.
fn rollup_with_dead_codes() -> Rollup {
    let mut rollup = rollup(Vec::new());
    for pay in 0..DEAD_KEYS {
        rollup.add(&[Datum::Int(0), Datum::Int(pay)]).unwrap();
    }
    for pay in 0..DEAD_KEYS {
        rollup.remove(&[Datum::Int(0), Datum::Int(pay)]).unwrap();
    }
    rollup.add(&[Datum::Int(0), Datum::Int(OLD_PAY)]).unwrap();
    rollup
        .add(&[Datum::Int(NEW_AT), Datum::Int(NEW_PAY)])
        .unwrap();
    rollup
}

/// Takes the `date_bin` bucket at `start` out, its cells with it.
fn drop_date_bin_bucket(rollup: &mut Rollup, start: i64) {
    let cells = rollup.levels[DATE_BIN.0].buckets.remove(&Some(start));
    let cells = cells.expect("the bucket holds a cell");
    rollup.level_cells[DATE_BIN.0] -= cells.len();
}

/// The pay of every cell at the widest level, in bucket order.
fn widest_pays(rollup: &Rollup) -> Vec<Datum> {
    let mut pays = Vec::new();
    for cells in rollup.buckets(rollup.widest()).values() {
        for cell in 0..cells.len() {
            pays.push(rollup.value(PAY, cells.code(cell, PAY)).clone());
        }
    }
    pays
}

#[test]
fn a_key_only_a_wider_level_holds_keeps_its_code() {
    let mut rollup = rollup_with_dead_codes();
    drop_date_bin_bucket(&mut rollup, 0);
    rollup.reclaim_codes();
    assert_eq!(rollup.codes(PAY), 2);
    assert_eq!(
        widest_pays(&rollup),
        vec![Datum::Int(OLD_PAY), Datum::Int(NEW_PAY)]
    );
    assert!(rollup.holds_cells());
    assert_eq!(rollup.cells(), 1);
}

/// A rollup whose widest level lacks a key that a narrower level holds
/// breaks the rule that the widest level holds every key. A recode must
/// still leave a code in each cell that a value answers to.
#[test]
fn a_key_only_a_narrow_level_holds_keeps_its_code() {
    let mut rollup = rollup_with_dead_codes();
    let widest = rollup.widest();
    let cells = rollup.levels[widest.0].buckets.remove(&Some(0));
    rollup.level_cells[widest.0] -= cells.expect("the bucket holds a cell").len();
    rollup.reclaim_codes();
    assert_eq!(rollup.codes(PAY), 2);
    let mut pays = Vec::new();
    for cells in rollup.buckets(DATE_BIN).values() {
        for cell in 0..cells.len() {
            pays.push(rollup.value(PAY, cells.code(cell, PAY)).clone());
        }
    }
    assert_eq!(pays, vec![Datum::Int(OLD_PAY), Datum::Int(NEW_PAY)]);
}

#[test]
fn a_key_no_level_holds_loses_its_code() {
    let mut rollup = rollup_with_dead_codes();
    rollup.reclaim_codes();
    assert_eq!(rollup.codes(PAY), 2);
    assert_eq!(rollup.code_of(PAY, &Datum::Int(0)), None);
    rollup
        .remove(&[Datum::Int(0), Datum::Int(OLD_PAY)])
        .unwrap();
    rollup
        .remove(&[Datum::Int(NEW_AT), Datum::Int(NEW_PAY)])
        .unwrap();
    assert!(!rollup.holds_cells());
}

/// A count of a column beside a sum of it reads the nulls that the sum
/// keeps, so the cells keep one state for both. A count alone keeps its own.
#[test]
fn a_count_beside_a_sum_shares_its_state() {
    let count = Aggregate::CountNotNull(id("fare"));
    let sum = Aggregate::Sum(id("fare"));
    let alone = rollup(vec![measure("fares", &count)]);
    assert_eq!(alone.inputs.len(), 1);
    let both = rollup(vec![measure("fares", &count), measure("fare", &sum)]);
    assert_eq!(both.inputs.len(), 1);
    assert_eq!(both.state_of(&count), both.state_of(&sum));
}

fn measure(name: &str, aggregate: &Aggregate) -> Measure {
    Measure {
        name: id(name),
        aggregate: aggregate.clone(),
        filter: Vec::new(),
    }
}

fn retained_rollup() -> Rollup {
    let fact = Fact {
        as_text: Vec::new(),
        name: id("trips"),
        table: Table {
            schema: id("public"),
            name: id("trips"),
        },
        time: Time {
            column: id("at"),
            width: Width {
                seconds: DATE_BIN_SECONDS,
            },
            wider: vec![Width {
                seconds: HOUR_SECONDS,
            }],
            retained: vec![Retention {
                width: Width {
                    seconds: DATE_BIN_SECONDS,
                },
                kept_for: Width {
                    seconds: HOUR_SECONDS,
                },
            }],
            name: id("bucket"),
        },
        refs: Vec::new(),
        by_keys: vec![ByKey::Column {
            column: id("pay"),
            name: id("pay"),
        }],
        filter: Vec::new(),
        measures: vec![measure("fare", &Aggregate::Sum(id("fare")))],
    };
    Rollup::new(&fact)
}

/// `add_rows` produces the same buckets, cells and sums as `add` for
/// empty batches, contiguous runs, interleaved buckets, null times and
/// rows before a retention horizon.
#[test]
fn add_rows_matches_add_across_bucket_runs_nulls_and_horizon() {
    let mut batch = retained_rollup();
    let mut one_by_one = retained_rollup();
    batch.advance(7_200);
    one_by_one.advance(7_200);

    batch.add_rows(&[]).unwrap();
    assert_eq!(batch.level_cells(), one_by_one.level_cells());

    let rows: &[[Datum; 3]] = &[
        // Dropped at date_bin (< 3600), kept at hour.
        [Datum::Int(0), Datum::Int(1), Datum::Int(10)],
        [Datum::Int(100), Datum::Int(1), Datum::Int(20)],
        // Contiguous run in bucket 3600.
        [Datum::Int(3_600), Datum::Int(1), Datum::Int(30)],
        [Datum::Int(3_700), Datum::Int(2), Datum::Int(40)],
        [Datum::Int(3_800), Datum::Int(1), Datum::Int(50)],
        // Null-time run.
        [Datum::Null, Datum::Int(3), Datum::Int(60)],
        [Datum::Null, Datum::Int(3), Datum::Int(70)],
        // Interleaved buckets and a dropped row in the middle.
        [Datum::Int(4_500), Datum::Int(2), Datum::Int(80)],
        [Datum::Int(3_599), Datum::Int(4), Datum::Int(90)],
        [Datum::Int(3_650), Datum::Int(2), Datum::Int(100)],
        [Datum::Int(7_200), Datum::Int(1), Datum::Int(110)],
        [Datum::Int(7_300), Datum::Int(1), Datum::Int(120)],
        [Datum::Null, Datum::Int(1), Datum::Int(130)],
        // Dropped row at the end of the batch.
        [Datum::Int(900), Datum::Int(5), Datum::Int(140)],
    ];

    let mut flat = Vec::with_capacity(rows.len() * 3);
    for row in rows {
        flat.extend_from_slice(row);
        one_by_one.add(row).unwrap();
    }
    batch.add_rows(&flat).unwrap();

    assert_eq!(batch.level_cells(), one_by_one.level_cells());
    for level in 0..batch.level_count() {
        let level = LevelIndex(level);
        let actual = batch.buckets(level);
        let expected = one_by_one.buckets(level);
        assert_eq!(actual.len(), expected.len());
        for ((start, actual_cells), (expected_start, expected_cells)) in
            actual.iter().zip(expected.iter())
        {
            assert_eq!(start, expected_start);
            assert_eq!(actual_cells.len(), expected_cells.len());
            for cell in 0..expected_cells.len() {
                let key = expected_cells.key(cell);
                let actual_cell = actual_cells.find(key).expect("key exists");
                assert_eq!(
                    actual_cells.rows().get(actual_cell),
                    expected_cells.rows().get(cell)
                );
                let State::Sum {
                    sums: actual_sum, ..
                } = actual_cells.state(InputIndex(0))
                else {
                    panic!("the first state is a sum");
                };
                let State::Sum {
                    sums: expected_sum, ..
                } = expected_cells.state(InputIndex(0))
                else {
                    panic!("the first state is a sum");
                };
                assert_eq!(actual_sum.get(actual_cell), expected_sum.get(cell));
            }
        }
    }
}

#[test]
fn check_time_matches_bucket_start_at_extreme_boundaries() {
    let mut tested = rollup(Vec::new());
    let min_time = tested.min_time;
    let max_time = tested.max_time;
    assert!(min_time > i64::MIN);
    assert!(max_time < i64::MAX);

    for bad in [i64::MIN, min_time - 1, max_time + 1, i64::MAX] {
        assert_eq!(
            tested.add(&[Datum::Int(bad), Datum::Int(1)]),
            Err(RowError::TimeOutOfRange { column: id("at") })
        );
    }

    // Valid boundaries and same_bucket near both extremes succeed without
    // signed subtraction overflow.
    tested.add(&[Datum::Int(min_time), Datum::Int(1)]).unwrap();
    tested
        .add_rows(&[
            Datum::Int(min_time),
            Datum::Int(2),
            Datum::Int(max_time),
            Datum::Int(1),
            Datum::Int(max_time - 1),
            Datum::Int(2),
        ])
        .unwrap();
    assert_eq!(tested.cells(), 4);
}

#[test]
fn add_rows_keeps_scratch_key_bounded_across_bulk_and_single_level_loads() {
    // Multi-level rollup triggers the threaded path at >= 1024 rows.
    let mut multi = rollup(vec![measure("fare", &Aggregate::Sum(id("fare")))]);
    let mut single_fact = Fact {
        as_text: Vec::new(),
        name: id("trips"),
        table: Table {
            schema: id("public"),
            name: id("trips"),
        },
        time: Time {
            column: id("at"),
            width: Width {
                seconds: DATE_BIN_SECONDS,
            },
            wider: Vec::new(),
            retained: Vec::new(),
            name: id("bucket"),
        },
        refs: Vec::new(),
        by_keys: vec![ByKey::Column {
            column: id("pay"),
            name: id("pay"),
        }],
        filter: Vec::new(),
        measures: vec![measure("fare", &Aggregate::Sum(id("fare")))],
    };
    let mut single = Rollup::new(&single_fact);
    single_fact.time.wider.push(Width {
        seconds: HOUR_SECONDS,
    });
    let mut one_by_one = Rollup::new(&single_fact);

    let row_count = 1_500_i64;
    let mut flat = Vec::with_capacity(usize::try_from(row_count).unwrap() * 3);
    for index in 0..row_count {
        let row = [
            Datum::Int((index / 50) * i64::from(DATE_BIN_SECONDS)),
            Datum::Int(index % 17),
            Datum::Int(index),
        ];
        flat.extend_from_slice(&row);
        one_by_one.add(&row).unwrap();
    }
    multi.add_rows(&flat).unwrap();
    single.add_rows(&flat).unwrap();

    assert_eq!(multi.level_cells(), one_by_one.level_cells());
    assert_eq!(single.cells(), one_by_one.cells());
    assert!(multi.key.capacity() <= multi.key_parts());
    assert!(single.key.capacity() <= single.key_parts());
}

#[test]
fn drop_cell_removes_last_cell_and_bucket_cleanly() {
    let mut tested = rollup(Vec::new());
    tested.add(&[Datum::Int(0), Datum::Int(7)]).unwrap();
    assert_eq!(tested.cells(), 1);
    assert_eq!(tested.buckets(DATE_BIN).len(), 1);
    assert_eq!(tested.buckets(tested.widest()).len(), 1);

    tested.remove(&[Datum::Int(0), Datum::Int(7)]).unwrap();
    assert!(!tested.holds_cells());
    assert!(tested.buckets(DATE_BIN).is_empty());
    assert!(tested.buckets(tested.widest()).is_empty());

    tested.add(&[Datum::Int(0), Datum::Int(7)]).unwrap();
    assert_eq!(tested.cells(), 1);
}

#[test]
fn check_reports_number_column_error_before_bool_column_error() {
    let mut tested = rollup(vec![
        measure("all_ok", &Aggregate::BoolAnd(id("ok"))),
        measure("fare", &Aggregate::Sum(id("fare"))),
    ]);
    // Columns are [at, pay, ok, fare]: ok is bool (2), fare is number (3).
    // Even though `ok` appears earlier in row order, number columns check
    // before bool columns.
    let error = tested
        .add(&[
            Datum::Int(0),
            Datum::Int(1),
            Datum::Text("bad_bool".into()),
            Datum::Text("bad_num".into()),
        ])
        .unwrap_err();
    assert_eq!(error, RowError::NotInt { column: id("fare") });

    let bool_error = tested
        .add(&[
            Datum::Int(0),
            Datum::Int(1),
            Datum::Text("bad_bool".into()),
            Datum::Int(10),
        ])
        .unwrap_err();
    assert_eq!(bool_error, RowError::NotBool { column: id("ok") });
}

/// A delete of a row that the second measure does not hold fails, and the
/// first measure keeps the value that it held.
#[test]
fn a_failed_remove_leaves_every_state_as_it_was() {
    let mut tested = rollup(vec![
        measure("fares", &Aggregate::Sum(id("fare"))),
        measure("least_tip", &Aggregate::Min(id("tip"))),
    ]);
    // Columns are [at, pay, fare, tip].
    let held = [Datum::Int(0), Datum::Int(1), Datum::Int(5), Datum::Int(6)];
    let never = [Datum::Int(0), Datum::Int(1), Datum::Int(5), Datum::Int(7)];
    tested.add(&held).unwrap();
    let states_of = |rollup: &Rollup| -> Vec<String> {
        let mut states = Vec::new();
        for level in 0..rollup.levels.len() {
            for cells in rollup.buckets(LevelIndex(level)).values() {
                states.push(format!("{:?}", cells.states));
            }
        }
        states
    };
    let before = states_of(&tested);
    assert_eq!(tested.remove(&never), Err(RowError::Missing));
    assert_eq!(states_of(&tested), before);
    tested.remove(&held).unwrap();
    assert!(!tested.holds_cells());
}
