//! What a cell keeps per measure: percentiles at their rank, a min and max
//! that reveal the next value when one leaves, a count of a column that
//! notices a value its cell lacks, and every kind of cell state refusing a
//! row it never saw.

use crate::common::{Rng, condition, id, measure, percentile, text};
use crate::random::trip;
use crate::rows::base_trip_with;
use crate::views::{percentile_spec, spec, trips_by_pay, typed};
use crate::{AT, FARE, HOUR, PU, RIDER, START, TIP, TOLLED, WIDTH, first_values, trips_ask};
use straum_domain::{
    Aggregate, Answer, Ask, AskKey, Comparison, Datum, Literal, Measure, MeasureCondition,
    RowError, Spec, Store, Value, Width,
};

/// The values of each row of an answer, the keys left out.
fn values_of(answer: Answer) -> Vec<Vec<Value>> {
    let mut values = Vec::with_capacity(answer.rows.len());
    for row in answer.rows {
        values.push(row.values);
    }
    values
}

/// The named measures by pay over every bucket the tests fill.
fn percentiles(store: &Store, measures: &[&str]) -> Vec<Vec<Value>> {
    let ask = trips_ask(measures, vec![AskKey::Key(id("pay"))]);
    values_of(store.ask(&ask).unwrap())
}

/// A row of the percentile view: its time, its pay and its fare.
fn fare_row(at: i64, pay: i64, fare: i64) -> [Datum; 3] {
    [Datum::Int(at), Datum::Int(pay), Datum::Int(fare)]
}

/// Pay 1 holds 10 and 20 in one bucket, 20, 40 and 90 in the next; pay 2
/// one row of 5. Five values put the median at rank 3 and p99 at 5; a
/// delete moves p99 to the next value down.
#[test]
fn a_percentile_picks_the_value_at_its_rank() {
    let mut store = Store::new(percentile_spec());
    let width = i64::from(WIDTH);
    for (at, fare) in [(0, 10), (0, 20), (width, 20), (width, 40), (width, 90)] {
        store
            .add_row("trips", &fare_row(START + at, 1, fare))
            .unwrap();
    }
    store.add_row("trips", &fare_row(START, 2, 5)).unwrap();
    store
        .add_row("trips", &[Datum::Int(START), Datum::Int(2), Datum::Null])
        .unwrap();
    let asked = ["median", "p99", "lowest", "highest"];
    let int = Value::Int;
    assert_eq!(
        percentiles(&store, &asked),
        [
            vec![int(20), int(90), int(10), int(90)],
            vec![int(5), int(5), int(5), int(5)],
        ]
    );

    store
        .remove_row("trips", &fare_row(START + width, 1, 90))
        .unwrap();
    store.remove_row("trips", &fare_row(START, 2, 5)).unwrap();
    assert_eq!(
        percentiles(&store, &asked),
        [
            vec![int(20), int(40), int(10), int(40)],
            vec![Value::Null, Value::Null, Value::Null, Value::Null],
        ]
    );
}

/// Percentiles and modes of one column under one `FILTER` gather its
/// values once. Each gives what it gives alone, beside the others, and
/// under a HAVING on one of them; a measure with a `FILTER` of its own
/// gathers its own values.
#[test]
fn percentiles_and_modes_of_one_column_give_what_each_gives_alone() {
    let mut measures = Vec::new();
    for (name, aggregate) in [
        ("m50", percentile(5, 1, "fare")),
        ("m90", percentile(9, 1, "fare")),
        ("m99", percentile(99, 2, "fare")),
        ("mode_a", Aggregate::Mode(id("fare"))),
        ("mode_b", Aggregate::Mode(id("fare"))),
    ] {
        measures.push(measure(name, aggregate));
    }
    measures.push(Measure {
        name: id("m50_paid"),
        aggregate: percentile(5, 1, "fare"),
        filter: vec![condition("pay", vec![Literal::Int(1)])],
    });
    let names = ["m50", "m90", "m99", "mode_a", "mode_b", "m50_paid"];
    let mut store = Store::new(Spec::new(vec![], vec![trips_by_pay(measures)]).unwrap());
    // Pay 1 has close fares, pay 2 far apart ones, pay 3 both, so the
    // groups gather by a histogram and by entries; some fares are null.
    let mut rng = Rng(5);
    let width = i64::from(WIDTH);
    for pay in 1..=3 {
        for bucket in 0..4 {
            for _ in 0..=rng.below(40) {
                let fare = match (pay, rng.below(10)) {
                    (_, 0) => Datum::Null,
                    (1, _) | (3, 1..=5) => Datum::Int(rng.int(0, 50)),
                    _ => Datum::Int(rng.int(0, 1_000_000_000)),
                };
                let row = [Datum::Int(START + bucket * width), Datum::Int(pay), fare];
                store.add_row("trips", &row).unwrap();
            }
        }
    }
    let by_pay = vec![AskKey::Key(id("pay"))];
    let together = store.ask(&trips_ask(&names, by_pay.clone())).unwrap().rows;
    assert_eq!(together.len(), 3);
    for (index, name) in names.iter().enumerate() {
        let alone = store.ask(&trips_ask(&[name], by_pay.clone())).unwrap().rows;
        for (row, one) in together.iter().zip(&alone) {
            assert_eq!(row.keys, one.keys, "{name}");
            assert_eq!(row.values[index], one.values[0], "{name} of {:?}", row.keys);
        }
    }
    // Under a HAVING on m90, the groups it keeps give the same values.
    let having = MeasureCondition {
        measure: id("m90"),
        comparison: Comparison::Greater,
        value: Literal::Int(1_000),
    };
    let kept = store
        .ask(&Ask {
            having: vec![having],
            ..trips_ask(&names, by_pay)
        })
        .unwrap()
        .rows;
    let expected: Vec<_> = together
        .iter()
        .filter(|row| matches!(row.values[1], Value::Int(fare) if fare > 1_000))
        .collect();
    assert!(!expected.is_empty() && expected.len() < together.len());
    assert_eq!(kept.len(), expected.len());
    for (row, want) in kept.iter().zip(expected) {
        assert_eq!(row, want);
    }
}

/// PostgreSQL ranks in float8: 0.07 of 100 is 7.000000000000001 there,
/// so it gives the 8th value where exact math gives the 7th.
#[test]
fn a_percentile_ranks_in_float8_as_postgresql_does() {
    let mut store = Store::new(percentile_spec());
    for fare in 1..=100 {
        store
            .add_row(
                "trips",
                &[Datum::Int(START), Datum::Int(1), Datum::Int(fare)],
            )
            .unwrap();
    }
    assert_eq!(percentiles(&store, &["p07"]), [vec![Value::Int(8)]]);
}

#[test]
fn rows_collapse_into_cells() {
    let mut store = Store::new(spec());
    let mut row = trip(&mut Rng(7));
    row[AT] = Datum::Int(START + 1);
    store.add_row("trips", &row).unwrap();
    row[AT] = Datum::Int(START + i64::from(WIDTH) - 1);
    store.add_row("trips", &row).unwrap();
    assert_eq!(store.cells("trips"), Some(1));
    row[AT] = Datum::Int(START + i64::from(WIDTH));
    store.add_row("trips", &row).unwrap();
    assert_eq!(store.cells("trips"), Some(2));
    // A join column is a key: another value is another cell.
    row[PU] = Datum::Int(9);
    store.add_row("trips", &row).unwrap();
    assert_eq!(store.cells("trips"), Some(3));
    // A dim row is none.
    store
        .add_row("zones", &[Datum::Int(9), text("m"), text("a")])
        .unwrap();
    assert_eq!(store.cells("trips"), Some(3));
}

#[test]
fn removing_an_extreme_reveals_the_next() {
    let mut store = Store::new(spec());
    let ask = trips_ask(&["tip_min", "tip_max"], Vec::new());
    let mut row = trip(&mut Rng(11));
    row[AT] = Datum::Int(START);
    let mut rows = Vec::new();
    for tip in [5, 9, 9, 2, 7] {
        row[TIP] = Datum::Int(tip);
        rows.push(row.clone());
    }
    for row in &rows {
        store.add_row("trips", row).unwrap();
    }
    assert_eq!(store.cells("trips"), Some(1));
    assert_eq!(first_values(&store, &ask), [Value::Int(2), Value::Int(9)]);

    // One of two 9s out: the max stays.
    store.remove_row("trips", &rows[1]).unwrap();
    assert_eq!(first_values(&store, &ask), [Value::Int(2), Value::Int(9)]);
    store.remove_row("trips", &rows[2]).unwrap();
    assert_eq!(first_values(&store, &ask), [Value::Int(2), Value::Int(7)]);
    store.remove_row("trips", &rows[3]).unwrap();
    assert_eq!(first_values(&store, &ask), [Value::Int(5), Value::Int(7)]);
    // A value past the old extremes after they went.
    row[TIP] = Datum::Int(1);
    store.add_row("trips", &row).unwrap();
    assert_eq!(first_values(&store, &ask), [Value::Int(1), Value::Int(7)]);
}

/// A row of the view of tips: its time, its pay and its tip.
fn tip_row(pay: i64, tip: Datum) -> Vec<Datum> {
    vec![Datum::Int(START), Datum::Int(pay), tip]
}

/// The trips and those tipped, by `keys`, over the first hour.
fn trips_and_tipped(store: &Store, keys: Vec<AskKey>) -> Vec<Vec<Value>> {
    let ask = Ask {
        to: Some(START + i64::from(HOUR)),
        ..trips_ask(&["trips", "tipped"], keys)
    };
    values_of(store.ask(&ask).unwrap())
}

/// A row of [`trips_and_tipped`].
fn trips_and_tipped_pair(trips: i128, tipped: i128) -> Vec<Value> {
    vec![Value::Int(trips), Value::Int(tipped)]
}

/// A count of a column that nothing else reads: no sum, min or max is
/// there to notice a value its cell lacks, so the count has to. It counts
/// the nulls among a cell's rows, and tells from them both a null the
/// cell never held and a value where it holds only nulls.
#[test]
fn a_count_alone_notices_a_value_its_cell_lacks() {
    let mut trips = trips_by_pay(vec![
        measure("trips", Aggregate::Count),
        measure("tipped", Aggregate::CountNotNull(id("tip"))),
    ]);
    trips.time.wider = vec![Width { seconds: HOUR }];
    let spec = Spec::new(Vec::new(), vec![trips]).unwrap();
    // What the count makes of a row that holds each of the two.
    for (held, lacked, of_held, of_lacked) in [
        (Datum::Null, Datum::Int(5), 0, 1),
        (Datum::Int(5), Datum::Null, 1, 0),
    ] {
        let mut store = Store::new(spec.clone());
        // Two cells, so an ask merges them into one group and into two.
        for pay in [1, 1, 2] {
            store.add_row("trips", &tip_row(pay, held.clone())).unwrap();
        }
        store.add_row("trips", &tip_row(2, lacked.clone())).unwrap();
        assert_eq!(
            trips_and_tipped(&store, Vec::new()),
            [trips_and_tipped_pair(4, 3 * of_held + of_lacked)]
        );
        assert_eq!(
            trips_and_tipped(&store, vec![AskKey::Key(id("pay"))]),
            [
                trips_and_tipped_pair(2, 2 * of_held),
                trips_and_tipped_pair(2, of_held + of_lacked)
            ]
        );
        assert_eq!(
            store.remove_row("trips", &tip_row(1, lacked)),
            Err(RowError::Missing),
            "{held:?} held"
        );
        // What a cell holds leaves it. The store above missed a row, so
        // it no longer matches its table.
        let mut store = Store::new(spec.clone());
        store.add_row("trips", &tip_row(1, held.clone())).unwrap();
        assert_eq!(store.remove_row("trips", &tip_row(1, held)), Ok(()));
        assert_eq!(store.cells("trips"), Some(0));
    }
}

/// A row whose tip its cell doesn't hold was never added, whichever form
/// the cell's count per value has: in the cell, a run or several.
#[test]
fn a_tip_its_cell_lacks_is_missing() {
    for values in [1, 5, 300, 3_000] {
        let mut store = typed(&spec());
        let mut row = trip(&mut Rng(7));
        row[AT] = Datum::Int(START);
        for tip in 0..values {
            row[TIP] = Datum::Int(tip);
            store.add_row("trips", &row).unwrap();
        }
        assert_eq!(store.cells("trips"), Some(1));
        row[TIP] = Datum::Int(-1);
        assert_eq!(
            store.remove_row("trips", &row),
            Err(RowError::Missing),
            "{values} values"
        );
    }
}

#[test]
fn each_kind_of_state_notices_a_value_it_never_saw() {
    let seen = base_trip_with(FARE, Datum::Null);
    let untolled = Datum::Bool(seen[TOLLED] != Datum::Bool(true));
    for (position, datum) in [
        (FARE, Datum::Int(1)),
        (TIP, Datum::Int(301)),
        (RIDER, text("zed")),
        (TOLLED, untolled),
    ] {
        let mut store = Store::new(spec());
        store.add_row("trips", &seen).unwrap();
        let mut other = seen.clone();
        other[position] = datum;
        assert_eq!(
            store.remove_row("trips", &other),
            Err(RowError::Missing),
            "{position}"
        );
    }
}

/// A null is a value where a sum or a count reads the column, so one
/// the cell never held is noticed too.
#[test]
fn a_null_the_cell_never_held_is_noticed() {
    let mut full = base_trip_with(FARE, Datum::Int(5));
    (full[TIP], full[RIDER]) = (Datum::Int(3), text("ann"));
    for position in [FARE, TIP, RIDER] {
        let mut store = Store::new(spec());
        store.add_row("trips", &full).unwrap();
        let mut other = full.clone();
        other[position] = Datum::Null;
        assert_eq!(
            store.remove_row("trips", &other),
            Err(RowError::Missing),
            "a null at {position}"
        );
        // One it does hold leaves. A store that missed a row no longer
        // matches its table, so this is another.
        let mut store = Store::new(spec());
        store.add_row("trips", &full).unwrap();
        store.add_row("trips", &other).unwrap();
        assert_eq!(
            store.remove_row("trips", &other),
            Ok(()),
            "a null at {position}"
        );
        assert_eq!(store.remove_row("trips", &full), Ok(()), "{position}");
        assert_eq!(store.cells("trips"), Some(0), "{position}");
    }
}
