//! Dims as an ask reads them: through the cell's join columns, as the dim
//! is now. A dim row relabelled, removed or added moves the answer at once;
//! a key of several columns matches on all; a key with a null joins
//! nothing.

use crate::common::{Rng, attribute, by_key, condition, dim, id, lit, measure, text};
use crate::random::trip;
use crate::views::{spec, trips_by_pay, typed};
use crate::{AT, DRO, FARE, PU, SHARED, START, VENDOR, WIDTH, first_values, trips_ask};
use straum_domain::{
    Aggregate, Ask, AskKey, ColumnType, Datum, Ref, RefKind, RowError, Spec, Store, Value,
};

fn trip_key_type(store: &Store, name: &str) -> Option<ColumnType> {
    store.key_type("trips", &id(name))
}

/// A key has the type the load set: a fact column's, a boolean for a
/// null-ness key, the dim's for a dim column. A measure is no key.
#[test]
fn a_key_has_the_type_the_load_set() {
    let store = typed(&spec());
    assert_eq!(trip_key_type(&store, "pay"), Some(ColumnType::Int));
    assert_eq!(trip_key_type(&store, "shared"), Some(ColumnType::Bool));
    assert_eq!(trip_key_type(&store, "known"), Some(ColumnType::Bool));
    assert_eq!(
        trip_key_type(&store, "pickup_borough"),
        Some(ColumnType::Text)
    );
    assert_eq!(trip_key_type(&store, "combo_label"), Some(ColumnType::Text));
    assert_eq!(trip_key_type(&store, "trips"), None);
    assert_eq!(trip_key_type(&store, "bucket"), None);
    assert_eq!(store.key_type("zones", &id("pay")), None);
}

/// Two rows in one cell, and a row with no time, still leave after the
/// dims they join have changed.
#[test]
fn a_fact_row_still_comes_out_after_its_dim_changes() {
    let spec = spec();
    let mut store = typed(&spec);
    store
        .add_row("zones", &[Datum::Int(1), text("m"), text("a")])
        .unwrap();
    store
        .add_row("vendors", &[Datum::Int(1), text("v1")])
        .unwrap();
    store
        .add_row("combos", &[Datum::Int(1), Datum::Int(1), text("x")])
        .unwrap();
    let mut row = trip(&mut Rng(1));
    row[AT] = Datum::Int(START);
    row[PU] = Datum::Int(1);
    row[DRO] = Datum::Int(1);
    row[VENDOR] = Datum::Int(1);
    row[SHARED] = Datum::Null;
    let mut other = row.clone();
    other[FARE] = Datum::Int(99);
    let mut untimed = row.clone();
    untimed[AT] = Datum::Null;
    store.add_row("trips", &row).unwrap();
    store.add_row("trips", &other).unwrap();
    store.add_row("trips", &untimed).unwrap();
    store
        .update_row(
            "zones",
            &[Datum::Int(1), text("m"), text("a")],
            &[Datum::Int(1), text("q"), text("b")],
        )
        .unwrap();
    store.remove_row("trips", &row).unwrap();
    store.remove_row("trips", &other).unwrap();
    store.remove_row("trips", &untimed).unwrap();
}

/// The first key of each row of the answer.
fn first_keys(store: &Store, ask: &Ask) -> Vec<Datum> {
    let mut keys = Vec::new();
    for row in store.ask(ask).unwrap().rows {
        keys.push(row.keys[0].clone());
    }
    keys
}

/// A cell is keyed by the join column, not the dim's value, so a dim row
/// relabelled, removed or added moves the answer at once and moves no
/// cell. A key with no dim row reads null, as the join gives.
#[test]
fn a_dim_change_moves_the_answer_at_once() {
    let spec = spec();
    let mut store = typed(&spec);
    store
        .add_row("vendors", &[Datum::Int(1), text("v1")])
        .unwrap();
    let mut row = trip(&mut Rng(3));
    row[AT] = Datum::Int(START);
    row[VENDOR] = Datum::Int(1);
    store.add_row("trips", &row).unwrap();
    let by_label = trips_ask(&["trips"], vec![AskKey::Key(id("vend_label"))]);
    assert_eq!(first_keys(&store, &by_label), [text("v1")]);
    let cells = store.cells("trips");
    assert_eq!(store.bound_cells("trips"), cells);

    store
        .remove_row("vendors", &[Datum::Int(1), text("v1")])
        .unwrap();
    assert_eq!(store.bound_cells("trips"), cells);
    assert_eq!(first_keys(&store, &by_label), [Datum::Null]);
    store
        .add_row("vendors", &[Datum::Int(1), text("v2")])
        .unwrap();
    assert_eq!(first_keys(&store, &by_label), [text("v2")]);
    assert_eq!(store.cells("trips"), cells);
    // Another vendor's row changes nothing here.
    store
        .add_row("vendors", &[Datum::Int(2), text("v9")])
        .unwrap();
    assert_eq!(first_keys(&store, &by_label), [text("v2")]);
    assert_eq!(store.bound_cells("trips"), cells);
    store.clear("vendors");
    assert_eq!(store.bound_cells("trips"), cells);
    assert_eq!(first_keys(&store, &by_label), [Datum::Null]);
    assert_eq!(store.dim_rows("vendors"), Some(0));
    // The fact row comes out as it went in, whatever the dim did.
    store.remove_row("trips", &row).unwrap();
    assert_eq!(store.cells("trips"), Some(0));
}

/// An update of a dim row that reads the same changed no column the
/// views read, so the bound cells stay. One that reads otherwise moves
/// them, and later fact rows bind through the new row.
#[test]
fn a_dim_update_moves_the_bound_cells_when_it_reads_otherwise() {
    let spec = spec();
    let mut store = typed(&spec);
    let labelled_v1 = [Datum::Int(1), text("v1")];
    let labelled_v2 = [Datum::Int(1), text("v2")];
    store.add_row("vendors", &labelled_v1).unwrap();
    let mut row = trip(&mut Rng(5));
    row[AT] = Datum::Int(START);
    row[VENDOR] = Datum::Int(1);
    store.add_row("trips", &row).unwrap();
    assert_eq!(store.bound_cells("trips"), Some(1));

    store
        .update_row("vendors", &labelled_v1, &labelled_v1)
        .unwrap();
    assert_eq!(store.bound_cells("trips"), Some(1));
    assert_eq!(
        store.update_row("vendors", &labelled_v1[..1], &labelled_v1[..1]),
        Err(RowError::Arity {
            expected: 2,
            found: 1
        })
    );
    store
        .update_row("vendors", &labelled_v1, &labelled_v2)
        .unwrap();
    assert_eq!(store.bound_cells("trips"), Some(1));

    let mut other = trip(&mut Rng(6));
    other[AT] = Datum::Int(START + i64::from(WIDTH));
    store.update_row("trips", &row, &other).unwrap();
    assert_eq!(store.cells("trips"), Some(1));
    let flat: Vec<Datum> = [row.clone(), other.clone()].concat();
    store.add_rows("trips", &flat).unwrap();
    assert_eq!(store.cells("trips"), Some(2));
    assert_eq!(store.bound_cells("trips"), Some(2));
}

/// A dim update whose new row is the wrong width changes nothing. The
/// answers stay, and a later update that keeps the key still moves them.
#[test]
fn a_short_dim_update_leaves_every_answer_as_it_was() {
    let mut store = typed(&spec());
    let labelled = [Datum::Int(1), text("v1")];
    store.add_row("vendors", &labelled).unwrap();
    let mut row = trip(&mut Rng(7));
    row[AT] = Datum::Int(START);
    row[VENDOR] = Datum::Int(1);
    store.add_row("trips", &row).unwrap();
    let by_label = trips_ask(&["trips"], vec![AskKey::Key(id("vend_label"))]);
    let before = store.ask(&by_label).unwrap();
    // Same key, one column short, then one column long. Each must fail
    // before the old row leaves.
    let short = [Datum::Int(1)];
    let long = [Datum::Int(1), text("nope"), Datum::Int(0)];
    let rejected = [(&short[..], 1), (&long[..], 3)];
    for (new_row, found) in rejected {
        assert_eq!(
            store.update_row("vendors", &labelled, new_row),
            Err(RowError::Arity { expected: 2, found })
        );
        assert_eq!(store.ask(&by_label).unwrap(), before);
        assert_eq!(store.dim_rows("vendors"), Some(1));
    }

    let relabelled = [Datum::Int(1), text("v2")];
    store.update_row("vendors", &labelled, &relabelled).unwrap();
    assert_eq!(first_keys(&store, &by_label), [text("v2")]);
    let mut later = row.clone();
    later[AT] = Datum::Int(START + i64::from(WIDTH));
    store.add_row("trips", &later).unwrap();
    let after = store.ask(&by_label).unwrap();
    assert_eq!(after.rows.len(), 1);
    assert_eq!(after.rows[0].keys, [text("v2")]);
    assert_eq!(after.rows[0].values, [Value::Int(2)]);
}

/// A fact update whose new row has text in an int measure column fails.
/// The old row stays, and every answer stays as it was.
#[test]
fn a_bad_fact_update_leaves_every_answer_as_it_was() {
    let mut store = typed(&spec());
    let mut row = trip(&mut Rng(11));
    row[AT] = Datum::Int(START);
    store.add_row("trips", &row).unwrap();
    let ask = trips_ask(&["trips", "fare"], vec![AskKey::Key(id("pay"))]);
    let before = store.ask(&ask).unwrap();
    let mut bad = row.clone();
    bad[FARE] = text("dear");
    assert_eq!(
        store.update_row("trips", &row, &bad),
        Err(RowError::NotInt { column: id("fare") })
    );
    assert_eq!(store.ask(&ask).unwrap(), before);
    store.remove_row("trips", &row).unwrap();
    assert_eq!(store.cells("trips"), Some(0));
}

/// A dim update that changes the key and has the wrong width fails. The
/// old dim row and the bound cells stay as they were.
#[test]
fn a_short_dim_update_with_a_new_key_leaves_every_answer_as_it_was() {
    let mut store = typed(&spec());
    let labelled = [Datum::Int(1), text("v1")];
    store.add_row("vendors", &labelled).unwrap();
    let mut row = trip(&mut Rng(7));
    row[AT] = Datum::Int(START);
    row[VENDOR] = Datum::Int(1);
    store.add_row("trips", &row).unwrap();
    let by_label = trips_ask(&["trips"], vec![AskKey::Key(id("vend_label"))]);
    let before = store.ask(&by_label).unwrap();
    assert_eq!(
        store.update_row("vendors", &labelled, &[Datum::Int(2)]),
        Err(RowError::Arity {
            expected: 2,
            found: 1
        })
    );
    assert_eq!(store.dim_rows("vendors"), Some(1));
    assert_eq!(store.ask(&by_label).unwrap(), before);
}

/// Combos of pickup zone 1 with vendors 1 and 2, labelled x and y, laid
/// end to end.
fn two_combos() -> Vec<Datum> {
    vec![
        Datum::Int(1),
        Datum::Int(1),
        text("x"),
        Datum::Int(1),
        Datum::Int(2),
        text("y"),
    ]
}

/// A random trip at `START` from pickup zone `pu` with `vendor`.
fn trip_at_start_from(rng: &mut Rng, pu: Datum, vendor: Datum) -> Vec<Datum> {
    let mut row = trip(rng);
    row[AT] = Datum::Int(START);
    row[PU] = pu;
    row[VENDOR] = vendor;
    row
}

/// A dim keyed by several columns matches on all of them; a via that is
/// null joins nothing, even when a dim row has a null there.
#[test]
fn a_composite_key_matches_every_column() {
    let spec = spec();
    let mut rng = Rng(4);
    for (pu, vendor, label) in [
        (Datum::Int(1), Datum::Int(1), text("x")),
        (Datum::Int(1), Datum::Int(2), text("y")),
        (Datum::Int(2), Datum::Int(1), Datum::Null),
        (Datum::Null, Datum::Int(2), Datum::Null),
    ] {
        let mut store = typed(&spec);
        store.add_rows("combos", &two_combos()).unwrap();
        let row = trip_at_start_from(&mut rng, pu, vendor);
        store.add_row("trips", &row).unwrap();
        let by_label = trips_ask(&["trips"], vec![AskKey::Key(id("combo_label"))]);
        let answer = store.ask(&by_label).unwrap();
        assert_eq!(answer.rows[0].keys, [label]);
    }
}

#[test]
fn a_filter_on_a_composite_key_attribute_reads_the_dim() {
    let mut store = typed(&spec());
    let unkeyed = vec![Datum::Null, Datum::Int(2), text("z")];
    store
        .add_rows("combos", &[two_combos(), unkeyed].concat())
        .unwrap();
    // A row with a null in its key is never held: nothing could join it.
    assert_eq!(store.dim_rows("combos"), Some(2));
    // Filtered on the attribute too.
    let by_label = Ask {
        filter: vec![condition("combo_label", vec![lit("x")])],
        ..trips_ask(&["trips"], Vec::new())
    };
    let row = trip_at_start_from(&mut Rng(4), Datum::Int(1), Datum::Int(1));
    store.add_row("trips", &row).unwrap();
    assert_eq!(
        store.ask(&by_label).unwrap().rows[0].values,
        [Value::Int(1)]
    );
    store
        .remove_row("combos", &[Datum::Int(1), Datum::Int(1), text("x")])
        .unwrap();
    assert_eq!(
        store.ask(&by_label).unwrap().rows[0].values,
        [Value::Int(0)]
    );
}

/// A measure's FILTER on a dim column reads the dim as it is now too.
#[test]
fn a_filter_on_an_attribute_reads_the_dim() {
    let spec = spec();
    let mut store = typed(&spec);
    store
        .add_rows("zones", &[Datum::Int(2), text("m"), text("a")])
        .unwrap();
    let mut row = trip(&mut Rng(8));
    row[AT] = Datum::Int(START);
    row[PU] = Datum::Int(2);
    row[VENDOR] = Datum::Int(2);
    row[FARE] = Datum::Int(100);
    store.add_row("trips", &row).unwrap();
    let mq_fare = trips_ask(&["mq_fare"], Vec::new());
    assert_eq!(first_values(&store, &mq_fare), [Value::Int(100)]);
    store
        .remove_row("zones", &[Datum::Int(2), text("m"), text("a")])
        .unwrap();
    store
        .add_row("zones", &[Datum::Int(2), text("b"), text("a")])
        .unwrap();
    assert_eq!(first_values(&store, &mq_fare), [Value::Null]);
}

#[test]
fn dim_row_errors() {
    let mut store = typed(&spec());
    let row = [Datum::Int(1), text("m"), text("a")];
    let short = Err(RowError::Arity {
        expected: 3,
        found: 2,
    });
    assert_eq!(store.add_row("zones", &row[1..]), short);
    assert_eq!(store.add_rows("zones", &row[1..]), short);
    assert_eq!(store.set_types("zones", &[ColumnType::Int; 2]), short);
    store.add_row("zones", &row).unwrap();
    let other = [Datum::Int(1), text("q"), text("a")];
    assert_eq!(store.remove_row("zones", &other), Err(RowError::Missing));
    store.remove_row("zones", &row).unwrap();
    assert_eq!(store.remove_row("zones", &row), Err(RowError::Missing));
    // A batch that does not split into whole rows adds none.
    let bad = [row.to_vec(), vec![Datum::Int(2)]].concat();
    assert_eq!(
        store.add_rows("zones", &bad),
        Err(RowError::Arity {
            expected: 3,
            found: 1
        })
    );
    assert_eq!(store.dim_rows("zones"), Some(0));
    assert_eq!(store.dim_rows("trips"), None);
}

/// The dim holds the key already, so the unique index of the dim is gone
/// or wrong. An insert of the same row or of another row is refused. So
/// are two rows of one key in a load, and an update that changes the key.
#[test]
fn a_dim_row_with_a_held_key_is_refused() {
    let mut store = typed(&spec());
    let repeated = Err(RowError::RepeatedKey { dim: id("vendors") });
    let first = [Datum::Int(1), text("v1")];
    let second = [Datum::Int(2), text("v2")];
    store
        .add_rows("vendors", &[first.clone(), second.clone()].concat())
        .unwrap();
    let relabelled = [Datum::Int(1), text("v2")];
    for again in [&first, &relabelled] {
        assert_eq!(store.add_row("vendors", again), repeated);
        assert_eq!(store.add_rows("vendors", again), repeated);
        assert_eq!(store.dim_rows("vendors"), Some(2));
    }
    assert_eq!(
        store.update_row("vendors", &second, &[Datum::Int(1), text("v2")]),
        repeated
    );
    let twice = [Datum::Int(3), text("v3"), Datum::Int(3), text("v4")];
    assert_eq!(store.add_rows("vendors", &twice), repeated);
}

/// A dim row with a null in its key joins nothing, so it is never held:
/// its insert and its delete are nothing, and neither is an error. A
/// second row with the same nulls is no repeated key. An update that fills
/// the key in adds the row; one that nulls it takes the row out.
#[test]
fn a_dim_row_with_a_null_key_is_never_held() {
    let mut store = typed(&spec());
    let unkeyed = [Datum::Null, Datum::Int(2), text("z")];
    let keyed = [Datum::Int(1), Datum::Int(2), text("z")];
    store.add_row("combos", &unkeyed).unwrap();
    store.add_row("combos", &unkeyed).unwrap();
    let both = [unkeyed.clone(), unkeyed.clone()].concat();
    store.add_rows("combos", &both).unwrap();
    assert_eq!(store.dim_rows("combos"), Some(0));
    store.update_row("combos", &unkeyed, &keyed).unwrap();
    assert_eq!(store.dim_rows("combos"), Some(1));
    store.update_row("combos", &keyed, &unkeyed).unwrap();
    assert_eq!(store.dim_rows("combos"), Some(0));
    store.remove_row("combos", &unkeyed).unwrap();
    // A row with its key whole is missed when it is not held.
    assert_eq!(store.remove_row("combos", &keyed), Err(RowError::Missing));
}

/// Trips by pay, pickup and vendor, joined to the combos on both: every
/// via column is a by key, so asks read the dim through the projection,
/// not through bound cells.
fn combos_on_by_keys_spec() -> Spec {
    let combos = dim("combos", &["pu_id", "vendor_id"], &["label"]);
    let mut trips = trips_by_pay(vec![measure("trips", Aggregate::Count)]);
    trips.refs = vec![Ref {
        alias: id("combo"),
        dim: id("combos"),
        via: vec![id("pu"), id("vendor")],
        kind: RefKind::Left,
        reads: vec![attribute("combo_label", "label")],
    }];
    trips.by_keys = vec![by_key("pay"), by_key("pu"), by_key("vendor")];
    Spec::new(vec![combos], vec![trips]).unwrap()
}

/// A dim key of two columns read through the projection matches on
/// both: two combos share a pickup and differ in vendor, and each trip
/// finds its own.
#[test]
fn a_key_of_two_columns_read_through_the_projection_matches_on_both() {
    let spec = combos_on_by_keys_spec();
    let mut store = Store::new(spec.clone());
    assert_eq!(store.bound_cells("trips"), None);
    store
        .set_types(
            "combos",
            &[ColumnType::Int, ColumnType::Int, ColumnType::Text],
        )
        .unwrap();
    for (vendor, label) in [(1, "a"), (2, "b")] {
        let combo = [Datum::Int(7), Datum::Int(vendor), text(label)];
        store.add_row("combos", &combo).unwrap();
    }
    let columns = spec.fact("trips").unwrap().columns().clone();
    for vendor in [1, 2, 2] {
        let mut row = Vec::new();
        for column in &columns {
            row.push(match column.as_str() {
                "at" => Datum::Int(START),
                "pu" => Datum::Int(7),
                "vendor" => Datum::Int(vendor),
                _ => Datum::Int(1),
            });
        }
        store.add_row("trips", &row).unwrap();
    }
    let ask = trips_ask(&["trips"], vec![AskKey::Key(id("combo_label"))]);
    let mut counted = Vec::new();
    for row in store.ask(&ask).unwrap().rows {
        counted.push((row.keys[0].clone(), row.values[0].clone()));
    }
    assert_eq!(
        counted,
        [(text("a"), Value::Int(1)), (text("b"), Value::Int(2))]
    );
}

/// A sparse join memo reuses both matched and unmatched composite keys
/// across cells.
#[test]
fn a_sparse_memo_reuses_composite_join_keys_across_cells() {
    let spec = combos_on_by_keys_spec();
    let mut store = Store::new(spec.clone());
    store
        .set_types(
            "combos",
            &[ColumnType::Int, ColumnType::Int, ColumnType::Text],
        )
        .unwrap();
    for (vendor, label) in [(1, "a"), (2, "b")] {
        let combo = [Datum::Int(7), Datum::Int(vendor), text(label)];
        store.add_row("combos", &combo).unwrap();
    }
    let columns = spec.fact("trips").unwrap().columns().clone();
    // Different pay values put the same `(pu, vendor)` tuple in several
    // cells, so the first misses the sparse memo and the rest hit it.
    for pay in [1, 2, 3] {
        for vendor in [1, 2, 3] {
            let mut row = Vec::new();
            for column in &columns {
                row.push(match column.as_str() {
                    "at" => Datum::Int(START),
                    "pay" => Datum::Int(pay),
                    "pu" => Datum::Int(7),
                    "vendor" => Datum::Int(vendor),
                    _ => Datum::Int(1),
                });
            }
            store.add_row("trips", &row).unwrap();
        }
    }
    let ask = trips_ask(&["trips"], vec![AskKey::Key(id("combo_label"))]);
    let mut counted = Vec::new();
    for row in store.ask(&ask).unwrap().rows {
        counted.push((row.keys[0].clone(), row.values[0].clone()));
    }
    assert_eq!(
        counted,
        [
            (Datum::Null, Value::Int(3)),
            (text("a"), Value::Int(3)),
            (text("b"), Value::Int(3)),
        ]
    );
}

/// A single-column join picks a sparse memo when the column has more
/// codes than the ask reads cells, and reuses matched and unmatched keys.
#[test]
fn a_sparse_memo_reuses_single_column_join_keys_across_cells() {
    let vendors = dim("vendors", &["id"], &["label"]);
    let mut trips = trips_by_pay(vec![measure("trips", Aggregate::Count)]);
    trips.refs = vec![Ref {
        alias: id("vend"),
        dim: id("vendors"),
        via: vec![id("vendor")],
        kind: RefKind::Left,
        reads: vec![attribute("vend_label", "label")],
    }];
    trips.by_keys = vec![by_key("pay"), by_key("vendor")];
    let spec = Spec::new(vec![vendors], vec![trips]).unwrap();
    let mut store = Store::new(spec.clone());
    store
        .set_types("vendors", &[ColumnType::Int, ColumnType::Text])
        .unwrap();
    store
        .add_row("vendors", &[Datum::Int(1), text("v1")])
        .unwrap();
    let columns = spec.fact("trips").unwrap().columns().clone();
    for vendor in 1..=10 {
        let mut row = Vec::new();
        for column in &columns {
            row.push(match column.as_str() {
                "at" => Datum::Int(START),
                "vendor" => Datum::Int(vendor),
                _ => Datum::Int(1),
            });
        }
        store.add_row("trips", &row).unwrap();
    }
    let next_bucket = START + i64::from(WIDTH);
    for pay in [1, 2] {
        for vendor in [1, 99] {
            let mut row = Vec::new();
            for column in &columns {
                row.push(match column.as_str() {
                    "at" => Datum::Int(next_bucket),
                    "pay" => Datum::Int(pay),
                    "vendor" => Datum::Int(vendor),
                    _ => Datum::Int(1),
                });
            }
            store.add_row("trips", &row).unwrap();
        }
    }
    let mut narrow = trips_ask(&["trips"], vec![AskKey::Key(id("vend_label"))]);
    narrow.from = Some(next_bucket);
    narrow.to = Some(next_bucket + i64::from(WIDTH));
    let mut counted = Vec::new();
    for row in store.ask(&narrow).unwrap().rows {
        counted.push((row.keys[0].clone(), row.values[0].clone()));
    }
    assert_eq!(
        counted,
        [(Datum::Null, Value::Int(2)), (text("v1"), Value::Int(2))]
    );
}
