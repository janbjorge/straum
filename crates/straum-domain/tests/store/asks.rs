//! What an ask must be and what its answer looks like: filter values of
//! their column's type, answer columns named and scaled as asked, one row
//! when it groups by nothing, and an error for a name the spec lacks.

use crate::common::{Rng, condition, id, lit};
use crate::random::trip;
use crate::views::{spec, trip_types, typed};
use crate::{AT, FARE, PAY, ROW_COLUMNS, START, TIP, first_values, trips_ask};
use straum_domain::{
    Aggregate, AnswerRow, Ask, AskError, AskKey, ColumnType, Condition, Datum, Instead, Literal,
    Store, Value,
};

/// The trips over every bucket the tests fill, filtered.
fn trips_filtered(filter: Vec<Condition>) -> Ask {
    Ask {
        filter,
        ..trips_ask(&["trips"], Vec::new())
    }
}

#[test]
fn filter_values_are_of_their_column_type() {
    let mut store = typed(&spec());
    let fits = vec![
        condition("pay", vec![Literal::Int(1)]),
        condition("shared", vec![Literal::Bool(true)]),
        condition("pu", vec![Literal::Int(2)]),
        condition("pickup_borough", vec![lit("m")]),
    ];
    assert!(store.ask(&trips_filtered(fits)).is_ok());

    let wrong = vec![
        condition("pay", vec![lit("1"), Literal::Int(1)]),
        condition("shared", vec![Literal::Int(1)]),
        condition("pickup_borough", vec![Literal::Bool(true)]),
    ];
    assert_eq!(
        store.ask(&trips_filtered(wrong)).unwrap_err(),
        [
            wrong_type("pay", ColumnType::Int, lit("1")),
            wrong_type("shared", ColumnType::Bool, Literal::Int(1)),
            wrong_type("pickup_borough", ColumnType::Text, Literal::Bool(true)),
        ]
    );

    // An integer reads as one only at scale 0.
    let pay = trips_filtered(vec![condition("pay", vec![Literal::Int(1)])]);
    let mut types = trip_types();
    types[PAY] = ColumnType::Numeric { scale: 0 };
    store.set_types("trips", &types).unwrap();
    assert!(store.ask(&pay).is_ok());
    types[PAY] = ColumnType::Numeric { scale: 2 };
    store.set_types("trips", &types).unwrap();
    assert_eq!(
        store.ask(&pay).unwrap_err(),
        [wrong_type(
            "pay",
            ColumnType::Numeric { scale: 2 },
            Literal::Int(1)
        )]
    );
}

/// A filter value not of its key's type.
fn wrong_type(key: &str, column: ColumnType, value: Literal) -> AskError {
    AskError::WrongType {
        key: id(key),
        column,
        value,
    }
}

/// The trips whose `pay` is the value `text` spells.
fn trips_paid(store: &Store, text: &str) -> Result<Value, Vec<AskError>> {
    let ask = trips_filtered(vec![condition("pay", vec![lit(text)])]);
    let answer = store.ask(&ask)?;
    Ok(answer.rows[0].values[0].clone())
}

/// A date or a uuid key is filtered by its text as PostgreSQL prints
/// it, and by no other spelling.
#[test]
fn dates_and_uuids_are_filtered_by_their_text() {
    let mut store = typed(&spec());
    let mut types = trip_types();
    types[PAY] = ColumnType::Date;
    store.set_types("trips", &types).unwrap();
    let mut rng = Rng(5);
    let mut rows = Vec::new();
    for days in [8_780, 8_780, 8_781, i32::MAX] {
        let mut row = trip(&mut rng);
        row[AT] = Datum::Int(START);
        row[PAY] = Datum::Date(days);
        rows.extend(row);
    }
    store.add_rows("trips", &rows).unwrap();
    assert_eq!(trips_paid(&store, "2024-01-15"), Ok(Value::Int(2)));
    assert_eq!(trips_paid(&store, "2024-01-16"), Ok(Value::Int(1)));
    assert_eq!(trips_paid(&store, "infinity"), Ok(Value::Int(1)));
    assert_eq!(trips_paid(&store, "2024-01-17"), Ok(Value::Int(0)));
    assert_eq!(
        trips_paid(&store, "2024-1-15").unwrap_err(),
        [wrong_type("pay", ColumnType::Date, lit("2024-1-15"))]
    );

    let uuid = "a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11";
    types[PAY] = ColumnType::Uuid;
    store.set_types("trips", &types).unwrap();
    store.clear("trips");
    let mut row = trip(&mut rng);
    row[AT] = Datum::Int(START);
    row[PAY] = Datum::Uuid(straum_domain::parse_uuid(uuid).unwrap());
    store.add_row("trips", &row).unwrap();
    assert_eq!(trips_paid(&store, uuid), Ok(Value::Int(1)));
    assert_eq!(
        trips_paid(&store, "00000000-0000-0000-0000-000000000000"),
        Ok(Value::Int(0))
    );
    assert_eq!(
        trips_paid(&store, "2024-01-15").unwrap_err(),
        [wrong_type("pay", ColumnType::Uuid, lit("2024-01-15"))]
    );
}

/// The scale of each column of the answer.
fn answer_scales(store: &Store, ask: &Ask) -> Vec<u32> {
    let answer = store.ask(ask).unwrap();
    let mut scales = Vec::with_capacity(answer.columns.len());
    for column in &answer.columns {
        scales.push(column.scale);
    }
    scales
}

#[test]
fn types_stay_through_clear() {
    let mut store = Store::new(spec());
    let ask = trips_ask(
        &["trips", "fare", "tip_max"],
        vec![AskKey::Key(id("pay")), AskKey::Key(id("pickup_zone"))],
    );
    assert_eq!(answer_scales(&store, &ask), [0, 0, 0, 0, 0]);
    let mut types = vec![ColumnType::Int; ROW_COLUMNS];
    types[PAY] = ColumnType::Numeric { scale: 3 };
    types[FARE] = ColumnType::Numeric { scale: 2 };
    types[TIP] = ColumnType::Numeric { scale: 1 };
    store.set_types("trips", &types).unwrap();
    // An attribute has the type its dim column has.
    let zone = ColumnType::Numeric { scale: 4 };
    store
        .set_types("zones", &[ColumnType::Int, ColumnType::Text, zone])
        .unwrap();
    store.clear("trips");
    store.clear("zones");
    assert_eq!(answer_scales(&store, &ask), [3, 4, 0, 2, 1]);
}

#[test]
fn columns_name_keys_and_measures_as_asked() {
    let store = Store::new(spec());
    let ask = trips_ask(
        &["fare", "trips"],
        vec![AskKey::Key(id("pickup_zone")), AskKey::Key(id("bucket"))],
    );
    let columns = store.ask(&ask).unwrap().columns;
    let mut names = Vec::new();
    let mut times = Vec::new();
    for column in columns {
        names.push(column.name);
        times.push(column.is_time);
    }
    assert_eq!(names, ["pickup_zone", "bucket", "fare", "trips"]);
    assert_eq!(times, [false, true, false, false]);
}

#[test]
fn ask_without_by_answers_one_row() {
    let store = Store::new(spec());
    let fact = spec();
    let mut measures = Vec::new();
    let mut values = Vec::new();
    for measure in &fact.fact("trips").unwrap().measures {
        measures.push(measure.name.clone());
        // Of no rows, a count counts none; every other aggregate, a
        // percentile, mode, variance or one of distinct values among
        // them, has no value to answer.
        values.push(match measure.aggregate {
            Aggregate::Count | Aggregate::CountNotNull(_) | Aggregate::CountDistinct(_) => {
                Value::Int(0)
            }
            _ => Value::Null,
        });
    }
    let ask = Ask {
        measures,
        ..trips_ask(&[], Vec::new())
    };
    assert_eq!(
        store.ask(&ask).unwrap().rows,
        [AnswerRow {
            keys: Vec::new(),
            values,
        }]
    );
}

#[test]
fn unknown_names() {
    let store = Store::new(spec());
    assert!(store.cells("zones").is_none());
    let ask = Ask {
        view: id("zones"),
        ..trips_ask(&["trips"], Vec::new())
    };
    assert_eq!(
        store.ask(&ask),
        Err(vec![AskError::UnknownView {
            name: id("zones"),
            instead: Instead::Every(vec![id("trips")])
        }])
    );
}

/// `pay IN (values)`.
fn pay_in(values: &[i64]) -> Condition {
    let mut literals = Vec::new();
    for value in values {
        literals.push(Literal::Int(*value));
    }
    condition("pay", literals)
}

/// The trips `filter` keeps.
fn trips_kept(store: &Store, filter: Vec<Condition>) -> Value {
    first_values(store, &trips_filtered(filter))[0].clone()
}

/// Conditions on one key all hold: the values they share, as SQL's AND
/// of them says, however often one is repeated.
#[test]
fn conditions_on_one_key_hold_for_the_values_they_share() {
    let mut store = typed(&spec());
    let mut rng = Rng(7);
    let mut paid = [0_i128; 3];
    for _ in 0..300 {
        let mut row = trip(&mut rng);
        row[AT] = Datum::Int(START);
        let pay = rng.below(3);
        row[PAY] = Datum::Int(i64::try_from(pay).unwrap());
        paid[pay] += 1;
        store.add_row("trips", &row).unwrap();
    }
    let both = Value::Int(paid[1] + paid[2]);
    assert_eq!(trips_kept(&store, vec![pay_in(&[1, 2])]), both);
    let shared = vec![pay_in(&[1, 2]), pay_in(&[2, 0])];
    assert_eq!(trips_kept(&store, shared), Value::Int(paid[2]));
    let none = vec![pay_in(&[1]), pay_in(&[2])];
    assert_eq!(trips_kept(&store, none), Value::Int(0));
    let repeated = vec![pay_in(&[1]); 1_000];
    assert_eq!(trips_kept(&store, repeated), Value::Int(paid[1]));
}

/// Builds a two-key fact with a dim join, a filtered measure, and a
/// wide bucket of `pay_count * vendor_count` cells for point-lookup and
/// pre-resolved filter tests.
fn wide_bucket_store() -> Store {
    use crate::WIDTH;
    use crate::common::{attribute, by_key, dim, measure, table, text};
    use straum_domain::{Fact, Measure, Ref, RefKind, Spec, Time, Via, Width};

    let vendors = dim("vendors", &["id"], &["label"]);
    let fact = Fact {
        as_text: Vec::new(),
        name: id("trips"),
        table: table("trips"),
        time: Time {
            column: id("at"),
            width: Width { seconds: WIDTH },
            wider: Vec::new(),
            retained: Vec::new(),
            name: id("bucket"),
        },
        refs: vec![Ref {
            alias: id("vend"),
            dim: id("vendors"),
            via: vec![Via::Fact(id("vendor"))],
            kind: RefKind::Left,
            reads: vec![attribute("vend_label", "label")],
        }],
        by_keys: vec![by_key("pay"), by_key("vendor")],
        filter: Vec::new(),
        measures: vec![
            measure("trips", Aggregate::Count),
            measure("fare", Aggregate::Sum(id("fare"))),
            Measure {
                filter: vec![condition("pay", vec![Literal::Int(999)])],
                ..measure("ghost_trips", Aggregate::Count)
            },
            Measure {
                filter: vec![condition("pay", vec![Literal::Int(999)])],
                ..measure("ghost_fare", Aggregate::Sum(id("fare")))
            },
            Measure {
                filter: vec![condition("pay", vec![Literal::Int(3)])],
                ..measure("pay3_fare", Aggregate::Sum(id("fare")))
            },
        ],
    };
    let mut store = Store::new(Spec::new(vec![vendors], vec![fact]).unwrap());
    store
        .set_types("vendors", &[ColumnType::Int, ColumnType::Text])
        .unwrap();
    for vendor in 0..8_i64 {
        let label = if vendor % 2 == 0 { "even" } else { "odd" };
        store
            .add_row("vendors", &[Datum::Int(vendor), text(label)])
            .unwrap();
    }
    // 25 pays x 8 vendors = 200 cells in one bucket (well above 16 * 8 = 128).
    for pay in 0..25_i64 {
        for vendor in 0..8_i64 {
            let fare = pay * 100 + vendor + 1;
            store
                .add_row(
                    "trips",
                    &[
                        Datum::Int(START),
                        Datum::Int(pay),
                        Datum::Int(vendor),
                        Datum::Int(fare),
                    ],
                )
                .unwrap();
        }
    }
    store
}

#[test]
fn pre_resolved_filters_cover_impossible_single_few_many_memo_and_measure_filters() {
    let store = wide_bucket_store();

    // Unsatisfiable top-level filter: 0 rows with GROUP BY, 1 zero/null row without.
    let impossible_grouped = Ask {
        filter: vec![pay_in(&[999])],
        ..trips_ask(&["trips", "fare"], vec![AskKey::Key(id("pay"))])
    };
    assert_eq!(store.ask(&impossible_grouped).unwrap().rows, []);

    let impossible_ungrouped = Ask {
        filter: vec![pay_in(&[999])],
        ..trips_ask(&["trips", "fare"], Vec::new())
    };
    assert_eq!(
        store.ask(&impossible_ungrouped).unwrap().rows,
        [AnswerRow {
            keys: Vec::new(),
            values: vec![Value::Int(0), Value::Null],
        }]
    );

    // Unsatisfiable measure FILTER keeps the groups and zeroes/nulls only
    // that measure.
    let ghost_ask = Ask {
        filter: vec![pay_in(&[3, 4])],
        ..trips_ask(
            &["trips", "ghost_trips", "ghost_fare", "pay3_fare"],
            vec![AskKey::Key(id("pay"))],
        )
    };
    let ghost_rows = store.ask(&ghost_ask).unwrap().rows;
    assert_eq!(ghost_rows.len(), 2);
    assert_eq!(ghost_rows[0].keys, [Datum::Int(3)]);
    assert_eq!(
        ghost_rows[0].values,
        [Value::Int(8), Value::Int(0), Value::Null, Value::Int(2_436)]
    );
    assert_eq!(ghost_rows[1].keys, [Datum::Int(4)]);
    assert_eq!(
        ghost_rows[1].values,
        [Value::Int(8), Value::Int(0), Value::Null, Value::Null]
    );

    // Single (1), Few (3), Many (10), and Memo (20) code sets all match exact sums.
    for pays in [
        vec![2],
        vec![1, 5, 9],
        (0..10_i64).collect(),
        (0..20_i64).collect(),
    ] {
        let mut expected_trips = 0_i128;
        let mut expected_fare = 0_i128;
        for &pay in &pays {
            for vendor in 0..8_i64 {
                expected_trips += 1;
                expected_fare += i128::from(pay * 100 + vendor + 1);
            }
        }
        let filtered = Ask {
            filter: vec![pay_in(&pays)],
            ..trips_ask(&["trips", "fare"], Vec::new())
        };
        assert_eq!(
            first_values(&store, &filtered),
            [Value::Int(expected_trips), Value::Int(expected_fare)],
            "pays={pays:?}"
        );
    }
}

/// `vendor IN (values)`.
fn vendor_in(values: &[i64]) -> Condition {
    let mut literals = Vec::new();
    for &value in values {
        literals.push(Literal::Int(value));
    }
    condition("vendor", literals)
}

#[test]
fn point_lookup_fast_path_matches_full_scan_on_wide_buckets() {
    use straum_domain::{Start, Window};

    let store = wide_bucket_store();
    let keys = vec![
        AskKey::Key(id("pay")),
        AskKey::Key(id("vendor")),
        AskKey::Key(id("vend_label")),
    ];
    let measures = ["trips", "fare", "pay3_fare", "ghost_trips"];
    let all = store.ask(&trips_ask(&measures, keys.clone())).unwrap();

    // Multi-key equality (P = 1), IN product (P = 6), bound-key pin with
    // dim label, missing key (unsatisfiable), and product > 16 fallback.
    let cases = [
        (vec![3], vec![2], Vec::new()),
        (vec![1, 3, 5], vec![0, 4], Vec::new()),
        (
            vec![1, 3, 5],
            vec![0, 1, 2, 3],
            vec![condition("vend_label", vec![lit("even")])],
        ),
        (vec![3], vec![999], Vec::new()),
        (vec![0, 1, 2, 3, 4], vec![0, 1, 2, 3], Vec::new()),
    ];
    for (pays, vendors, extra) in cases {
        let mut filter = vec![pay_in(&pays), vendor_in(&vendors)];
        filter.extend(extra.clone());
        let point_ask = Ask {
            filter,
            ..trips_ask(&measures, keys.clone())
        };
        let mut expected_rows = Vec::new();
        for row in &all.rows {
            let Datum::Int(pay) = row.keys[0] else {
                panic!("pay is int");
            };
            let Datum::Int(vendor) = row.keys[1] else {
                panic!("vendor is int");
            };
            let label_ok = extra.is_empty() || row.keys[2] == Datum::Text("even".into());
            if pays.contains(&pay) && vendors.contains(&vendor) && label_ok {
                expected_rows.push(row.clone());
            }
        }
        assert_eq!(
            store.ask(&point_ask).unwrap().rows,
            expected_rows,
            "pays={pays:?} vendors={vendors:?}"
        );
        let window = Window {
            start: Start::FromFirst(1),
            count: 2,
        };
        let windowed = store.ask_window(&point_ask, Some(window)).unwrap();
        let start = expected_rows.len().min(1);
        let end = expected_rows.len().min(3);
        assert_eq!(windowed.answer.rows, expected_rows[start..end]);
    }
}

#[test]
fn single_key_point_lookup_matches_full_scan_on_wide_bucket() {
    use crate::common::measure;
    use crate::views::trips_by_pay;
    use straum_domain::Spec;

    let trips = trips_by_pay(vec![
        measure("trips", Aggregate::Count),
        measure("fare", Aggregate::Sum(id("fare"))),
    ]);
    let mut store = Store::new(Spec::new(vec![], vec![trips]).unwrap());
    // 80 cells in one bucket: P = 1 and P = 4 both satisfy P * 8 <= 80.
    for pay in 0..80_i64 {
        store
            .add_row(
                "trips",
                &[Datum::Int(START), Datum::Int(pay), Datum::Int(pay * 10)],
            )
            .unwrap();
    }
    let single = Ask {
        filter: vec![pay_in(&[42])],
        ..trips_ask(&["trips", "fare"], vec![AskKey::Key(id("pay"))])
    };
    assert_eq!(
        store.ask(&single).unwrap().rows,
        [AnswerRow {
            keys: vec![Datum::Int(42)],
            values: vec![Value::Int(1), Value::Int(420)],
        }]
    );
    let few = Ask {
        filter: vec![pay_in(&[10, 20, 79, 999])],
        ..trips_ask(&["trips", "fare"], Vec::new())
    };
    assert_eq!(
        first_values(&store, &few),
        [Value::Int(3), Value::Int(1_090)]
    );
}

#[test]
fn ask_on_zero_key_fact_answers_without_point_lookup() {
    use crate::WIDTH;
    use crate::common::{measure, table};
    use straum_domain::{Fact, Spec, Time, Width};

    let fact = Fact {
        as_text: Vec::new(),
        name: id("trips"),
        table: table("trips"),
        time: Time {
            column: id("at"),
            width: Width { seconds: WIDTH },
            wider: Vec::new(),
            retained: Vec::new(),
            name: id("bucket"),
        },
        refs: Vec::new(),
        by_keys: Vec::new(),
        filter: Vec::new(),
        measures: vec![
            measure("trips", Aggregate::Count),
            measure("fare", Aggregate::Sum(id("fare"))),
        ],
    };
    let mut store = Store::new(Spec::new(Vec::new(), vec![fact]).unwrap());
    for fare in [10_i64, 20, 30] {
        store
            .add_row("trips", &[Datum::Int(START), Datum::Int(fare)])
            .unwrap();
    }
    let ask = trips_ask(&["trips", "fare"], Vec::new());
    assert_eq!(first_values(&store, &ask), [Value::Int(3), Value::Int(60)]);
}

#[test]
fn offset_bound_zone_is_refused_on_wall_clock_time() {
    use straum_domain::BoundZone;

    let mut store = typed(&spec());
    let mut types = trip_types();
    types[AT] = ColumnType::Time { zoned: false };
    store.set_types("trips", &types).unwrap();

    let offset_ask = Ask {
        bound_zone: BoundZone::Offset,
        ..trips_ask(&["trips"], Vec::new())
    };
    assert_eq!(
        store.ask(&offset_ask).unwrap_err(),
        [AskError::OffsetOnWallClock]
    );
    assert!(store.ask(&trips_ask(&["trips"], Vec::new())).is_ok());

    types[AT] = ColumnType::Time { zoned: true };
    store.set_types("trips", &types).unwrap();
    assert!(store.ask(&offset_ask).is_ok());
}

#[test]
fn sparse_memo_filter_on_key_part_and_attribute() {
    use crate::WIDTH;
    use crate::common::{attribute, by_key, dim, measure, table, text};
    use straum_domain::{Fact, Ref, RefKind, Spec, Time, Via, Width};

    let vendors = dim("vendors", &["id"], &["label"]);
    let fact = Fact {
        as_text: Vec::new(),
        name: id("trips"),
        table: table("trips"),
        time: Time {
            column: id("at"),
            width: Width { seconds: WIDTH },
            wider: Vec::new(),
            retained: Vec::new(),
            name: id("bucket"),
        },
        refs: vec![Ref {
            alias: id("vend"),
            dim: id("vendors"),
            via: vec![Via::Fact(id("vendor"))],
            kind: RefKind::Left,
            reads: vec![attribute("vend_label", "label")],
        }],
        by_keys: vec![by_key("pay"), by_key("vendor")],
        filter: Vec::new(),
        measures: vec![measure("trips", Aggregate::Count)],
    };
    let mut store = Store::new(Spec::new(vec![vendors], vec![fact]).unwrap());
    store
        .set_types("vendors", &[ColumnType::Int, ColumnType::Text])
        .unwrap();
    for vendor in 0..40_i64 {
        let label = format!("label_{vendor}");
        store
            .add_row("vendors", &[Datum::Int(vendor), text(&label)])
            .unwrap();
    }
    // First bucket populates 40 distinct pay codes; second bucket holds 10 cells.
    for pay in 0..40_i64 {
        store
            .add_row(
                "trips",
                &[Datum::Int(START), Datum::Int(pay), Datum::Int(pay)],
            )
            .unwrap();
    }
    let later = START + i64::from(WIDTH);
    for pay in 0..10_i64 {
        let vendor = pay % 3;
        store
            .add_row(
                "trips",
                &[Datum::Int(later), Datum::Int(pay), Datum::Int(vendor)],
            )
            .unwrap();
    }
    // Queries only the 10-cell bucket: codes (40) > cells (10) forces Sparse memo
    // on both the KeyPart (>16 candidates) and Attribute filters.
    let pays: Vec<i64> = (0..20).collect();
    let ask = Ask {
        from: Some(later),
        to: Some(later + i64::from(WIDTH)),
        filter: vec![
            pay_in(&pays),
            condition("vend_label", vec![lit("label_0"), lit("label_2")]),
        ],
        ..trips_ask(&["trips"], Vec::new())
    };
    // pay in 0..10 with vendor = pay % 3 in {0, 2}: pays 0, 2, 3, 5, 6, 8, 9 -> 7 rows.
    assert_eq!(first_values(&store, &ask), [Value::Int(7)]);
}
