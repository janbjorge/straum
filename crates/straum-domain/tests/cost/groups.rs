//! The memory that a small ask needs to order groups with large codes.
//! Earlier live values keep those codes large. The asks read only later
//! buckets and compare their answers with a store without the earlier rows.

use straum_domain::{Comparison, MeasureCondition};

use super::{
    Aggregate, Ask, ColumnType, Datum, HOUR, Literal, Start, Store, Window, Zones, ask, id,
    measure, peak, spec_measuring,
};

const RECENT: i64 = 8;
const PAYMENTS: i64 = 64;
const ASK_BYTES: isize = 32 << 10;

/// Earlier values stay live, so no dictionary can compact their codes.
fn high_codes(earlier: i64, zones: Zones) -> Store {
    let spec = spec_measuring(&[], zones, vec![measure("trips", Aggregate::Count)]);
    let mut store = Store::new(spec);
    if zones == Zones::Joined {
        store
            .set_types("zones", &[ColumnType::Int, ColumnType::Int])
            .unwrap();
    }
    for number in 0..earlier {
        add_trip(&mut store, zones, number, 0, number % PAYMENTS);
    }
    for number in 1..=RECENT {
        add_trip(&mut store, zones, -number, number, -(number % 3));
    }
    store
}

fn add_trip(store: &mut Store, zones: Zones, number: i64, hour: i64, payment: i64) {
    if zones == Zones::Joined {
        store
            .add_row("zones", &[Datum::Int(number), Datum::Int(number)])
            .unwrap();
    }
    let row = [
        Datum::Int(hour * i64::from(HOUR)),
        Datum::Int(payment),
        Datum::Int(number),
    ];
    for _ in 0..=hour % 3 {
        store.add_row("trips", &row).unwrap();
    }
}

fn recent_ask(by: &[&str], groups: i64) -> Ask {
    let mut asked = if groups == 0 {
        ask(by, RECENT + 1, RECENT + 2)
    } else {
        ask(by, 1, groups + 1)
    };
    asked.measures = vec![id("trips")];
    asked
}

/// Checks every cardinality before it reports a memory failure.
fn check_small_asks(store: &Store, reference: &Store, by: &[&str]) -> bool {
    let mut bounded = true;
    for groups in [0, 1, 2, RECENT] {
        let asked = recent_ask(by, groups);
        let expected = reference.ask(&asked).unwrap();
        let answer = store.ask(&asked).unwrap();
        assert_eq!(answer, expected);
        assert_eq!(answer.rows.len(), usize::try_from(groups).unwrap());
        for pair in answer.rows.windows(2) {
            assert!(pair[0].keys < pair[1].keys);
        }
        let bytes = peak(|| drop(store.ask(&asked).unwrap()));
        eprintln!("{groups} groups by {by:?}: {bytes} bytes");
        bounded &= bytes < ASK_BYTES;
    }
    bounded
}

#[test]
fn recent_groups_use_memory_for_their_codes_not_the_largest_code() {
    // More than the dense group table permits, even with one key.
    let store = high_codes((1 << 20) + 1, Zones::Apart);
    let reference = high_codes(0, Zones::Apart);
    let mut bounded = true;
    for by in [
        &["pu"][..],
        &["pay", "pu"],
        &["bucket", "pu"],
        &["pu", "bucket", "pay"],
    ] {
        bounded &= check_small_asks(&store, &reference, by);
    }
    assert!(bounded, "a recent ask exceeded {ASK_BYTES} bytes");
}

#[test]
fn recent_attribute_groups_use_memory_for_their_codes_not_the_largest_code() {
    // The composite group domain exceeds the dense table limit.
    let store = high_codes(32_768, Zones::Joined);
    let reference = high_codes(0, Zones::Joined);
    let mut bounded = true;
    for by in [&["borough", "pay"][..], &["bucket", "pay", "borough"]] {
        bounded &= check_small_asks(&store, &reference, by);
    }
    assert!(bounded, "a recent attribute ask exceeded {ASK_BYTES} bytes");
}

#[test]
fn recent_group_windows_and_having_keep_the_value_order() {
    let store = high_codes(32_768, Zones::Apart);
    let reference = high_codes(0, Zones::Apart);
    let mut asked = recent_ask(&["pay", "pu", "bucket"], RECENT);
    let mut bounded = true;
    for having in [
        Vec::new(),
        vec![MeasureCondition {
            measure: id("trips"),
            comparison: Comparison::Greater,
            value: Literal::Int(1),
        }],
    ] {
        asked.having = having;
        for start in [Start::FromFirst(1), Start::FromLast(3)] {
            let window = Some(Window { start, count: 2 });
            let expected = reference.ask_window(&asked, window).unwrap();
            assert_eq!(store.ask_window(&asked, window).unwrap(), expected);
            assert_eq!(expected.answer.rows.len(), 2);
            let bytes = peak(|| drop(store.ask_window(&asked, window).unwrap()));
            eprintln!("window {start:?}, having {:?}: {bytes} bytes", asked.having);
            bounded &= bytes < ASK_BYTES;
        }
    }
    assert!(bounded, "a recent window exceeded {ASK_BYTES} bytes");
}
