//! The encoding of a whole store. The golden store pins the format
//! fingerprint. The same state gives the same bytes. A decoded store
//! answers each ask as the encoded one did, and gives the same bytes
//! again. Short or extra bytes and a spec of other views give an error.

use std::convert::Infallible;

use crate::ask::{Ask, AskKey, BoundZone};
use crate::encoding::{DecodeError, Problem};
use crate::save_fixture::{AT, HOUR, QUARTER, id, kept, measures, row, spec, trips, zones};
use crate::spec::Spec;
use crate::store::Store;
use crate::value::{ColumnType, Datum};

/// The type of each column of the trips, so that each type is encoded.
fn trip_type(column: &str) -> ColumnType {
    match column {
        "at" => ColumnType::Time { zoned: false },
        "pay" => ColumnType::Uuid,
        "home" => ColumnType::Date,
        "fare" => ColumnType::Numeric { scale: 2 },
        "rider" => ColumnType::Text,
        "tolled" => ColumnType::Bool,
        _ => ColumnType::Int,
    }
}

/// A store with a datum of each kind and both forms of a count of distinct
/// values. It also has a null-time bucket, a dim row with a null, bound
/// cells and a horizon.
fn golden() -> Store {
    store_of(golden_rows())
}

/// The golden store with the trips `rows` in place of its own.
fn store_of(rows: Vec<Vec<(&'static str, Datum)>>) -> Store {
    let spec = spec();
    let columns = spec.fact("trips").expect("the trips").columns();
    let mut store = Store::new(spec);
    let mut types = Vec::new();
    for column in &columns {
        types.push(trip_type(column.as_str()));
    }
    store.set_types("trips", &types).unwrap();
    let zone_types = [ColumnType::Time { zoned: true }, ColumnType::Text];
    store.set_types("zones", &zone_types).unwrap();
    for (key, borough) in [
        (Datum::Int(1), Datum::Text("m".into())),
        (Datum::Int(2), Datum::Null),
        (Datum::Int(3), Datum::Text("q".into())),
        (Datum::Null, Datum::Text("x".into())),
    ] {
        store.add_row("zones", &[key, borough]).unwrap();
    }
    for values in rows {
        store.add_row("trips", &row(&columns, &values)).unwrap();
    }
    store.advance(AT + i64::from(HOUR));
    store
}

/// The trips of the golden store, by column name.
fn golden_rows() -> Vec<Vec<(&'static str, Datum)>> {
    let quarter = i64::from(QUARTER);
    vec![
        vec![
            ("at", Datum::Int(AT)),
            ("pay", Datum::Int(1_001)),
            ("home", Datum::Int(1)),
            ("fare", Datum::Int(5)),
            ("tip", Datum::Int(-1)),
            ("dist", Datum::Int(7)),
            ("pu", Datum::Int(3)),
            ("rider", Datum::Text("ann".into())),
            ("tolled", Datum::Bool(true)),
        ],
        vec![
            ("at", Datum::Int(AT)),
            ("pay", Datum::Int(1_001)),
            ("home", Datum::Int(2)),
            ("tip", Datum::Int(1)),
            ("dist", Datum::Int(9)),
            ("pu", Datum::Int(4)),
            ("rider", Datum::Text("bob".into())),
            ("tolled", Datum::Bool(false)),
        ],
        vec![
            ("at", Datum::Int(AT + quarter)),
            ("pay", Datum::Text("cash".into())),
            ("home", Datum::Int(1)),
            ("fare", Datum::Int(10)),
            ("rider", Datum::Int(5)),
        ],
        vec![
            ("at", Datum::Int(AT + quarter)),
            ("pay", Datum::Bool(true)),
            ("home", Datum::Int(3)),
        ],
        vec![
            ("at", Datum::Int(AT + 2 * quarter)),
            ("pay", Datum::Date(9_000)),
        ],
        vec![
            ("at", Datum::Int(AT + 2 * quarter)),
            ("pay", Datum::Uuid([7; 16])),
            ("fare", Datum::Int(-3)),
        ],
        vec![("pay", Datum::Null), ("fare", Datum::Int(4))],
    ]
}

/// The pieces of `store`'s encoding, each at most `piece_max` bytes.
fn pieces(store: &Store, piece_max: usize) -> Vec<Vec<u8>> {
    let mut pieces = Vec::new();
    let Ok(()) = store.encode(piece_max, |piece: &[u8]| {
        pieces.push(piece.to_vec());
        Ok::<(), Infallible>(())
    });
    pieces
}

/// The encoding of `store` in one piece.
fn bytes(store: &Store) -> Vec<u8> {
    pieces(store, usize::MAX).concat()
}

fn decode(spec: Spec, pieces: Vec<Vec<u8>>) -> Result<Store, DecodeError<Infallible>> {
    Store::decode(spec, pieces.into_iter().map(Ok))
}

/// The problem that decoding `pieces` finds.
fn problem(spec: Spec, pieces: Vec<Vec<u8>>) -> Problem {
    match decode(spec, pieces) {
        Err(DecodeError::Invalid(problem)) => problem,
        Ok(_) => panic!("decoded bytes that are not correct"),
    }
}

/// Asks of each measure, by each key, over the range and with open ends.
fn asks() -> Vec<Ask> {
    let mut names = Vec::new();
    for measure in measures() {
        names.push(measure.name);
    }
    let mut asks = Vec::new();
    for keys in [vec![], vec!["pay"], vec!["borough"], vec!["bucket", "pay"]] {
        let mut ask_keys = Vec::new();
        for key in keys {
            ask_keys.push(AskKey::Key(id(key)));
        }
        for (from, to) in [(Some(AT), Some(AT + 4 * i64::from(HOUR))), (None, None)] {
            asks.push(Ask {
                view: id("trips"),
                measures: names.clone(),
                keys: ask_keys.clone(),
                filter: Vec::new(),
                having: Vec::new(),
                from,
                to,
                bounded: None,
                bound_zone: BoundZone::Utc,
            });
        }
    }
    asks
}

/// Every answer and every count that `store` gives.
fn assert_same_answers(store: &Store, decoded: &Store) {
    for ask in asks() {
        assert_eq!(store.ask(&ask), decoded.ask(&ask), "{ask:?}");
    }
    assert_eq!(store.width_cells("trips"), decoded.width_cells("trips"));
    assert_eq!(store.bound_cells("trips"), decoded.bound_cells("trips"));
    assert_eq!(store.dim_rows("zones"), decoded.dim_rows("zones"));
    assert_eq!(store.range("trips"), decoded.range("trips"));
    assert_eq!(store.horizons("trips"), decoded.horizons("trips"));
    assert_eq!(store.time_type("trips"), decoded.time_type("trips"));
    for key in ["pay", "borough"] {
        assert_eq!(
            store.key_type("trips", &id(key)),
            decoded.key_type("trips", &id(key))
        );
    }
}

/// The hash is FNV-1a.
#[test]
fn the_fingerprint_is_the_hash_of_the_golden_store() {
    let mut hash = 0xcbf2_9ce4_8422_2325_u64;
    for byte in bytes(&golden()) {
        hash = (hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3);
    }
    assert_eq!(
        hash,
        Store::FORMAT_FINGERPRINT,
        "the encoding changed: set FORMAT_FINGERPRINT to {hash:#018x}"
    );
}

/// The maps of two stores of the same rows have their own random
/// seeds, so their orders differ. The bytes do not.
#[test]
fn the_same_state_gives_the_same_bytes() {
    let first = bytes(&golden());
    for _ in 0..8 {
        assert_eq!(bytes(&golden()), first);
    }
}

#[test]
fn a_decoded_store_answers_as_the_encoded_one() {
    // The golden store counts a number among the riders, which no source
    // gives and no ask reads. Its bytes are pinned, so that row stays.
    let mut rows = golden_rows();
    for (name, value) in rows.iter_mut().flatten() {
        if *name == "rider" && *value == Datum::Int(5) {
            *value = Datum::Text("cy".into());
        }
    }
    let store = store_of(rows);
    assert_eq!(store.bound_cells("trips"), Some(7));
    let bytes = bytes(&store);
    let mut decoded = decode(spec(), vec![bytes.clone()]).unwrap();
    assert_same_answers(&store, &decoded);
    assert_eq!(self::bytes(&decoded), bytes);
    // A row added to both changes both alike.
    let columns = spec().fact("trips").unwrap().columns();
    let late = row(&columns, &[("at", Datum::Int(AT)), ("home", Datum::Int(2))]);
    let mut store = store;
    for each in [&mut store, &mut decoded] {
        each.add_row("trips", &late).unwrap();
        each.update_row(
            "zones",
            &[Datum::Int(1), Datum::Text("m".into())],
            &[Datum::Int(1), Datum::Text("b".into())],
        )
        .unwrap();
    }
    assert_same_answers(&store, &decoded);
}

/// A view joined to nothing keeps no bound cells to pour into.
#[test]
fn a_view_without_bound_cells_reads_back() {
    let mut alone = trips(kept(), measures());
    alone.refs.clear();
    let spec = Spec::new(Vec::new(), vec![alone]).unwrap();
    let columns = spec.fact("trips").unwrap().columns();
    let mut store = Store::new(spec.clone());
    for mut values in golden_rows() {
        values.retain(|(name, _)| *name != "home");
        store.add_row("trips", &row(&columns, &values)).unwrap();
    }
    let bytes = bytes(&store);
    let decoded = decode(spec, vec![bytes.clone()]).unwrap();
    assert_eq!(self::bytes(&decoded), bytes);
    assert_eq!(decoded.bound_cells("trips"), None);
    assert_eq!(decoded.width_cells("trips"), store.width_cells("trips"));
}

#[test]
fn an_empty_store_gives_the_same_bytes_again() {
    let store = Store::new(spec());
    let bytes = bytes(&store);
    let decoded = decode(spec(), vec![bytes.clone()]).unwrap();
    assert_eq!(self::bytes(&decoded), bytes);
    assert_same_answers(&store, &decoded);
}

#[test]
fn every_piece_size_gives_the_same_store() {
    let whole = bytes(&golden());
    for piece_max in 1..=whole.len() + 1 {
        let pieces = pieces(&golden(), piece_max);
        assert_eq!(pieces.concat(), whole, "{piece_max}");
        let decoded = decode(spec(), pieces).unwrap();
        assert_eq!(bytes(&decoded), whole, "{piece_max}");
    }
}

#[test]
fn every_cut_short_encoding_is_refused() {
    let whole = bytes(&golden());
    for end in 0..whole.len() {
        let cut = vec![whole[..end].to_vec()];
        assert_eq!(problem(spec(), cut), Problem::EndsEarly, "{end}");
    }
}

#[test]
fn bytes_and_pieces_after_the_end_are_refused() {
    let whole = bytes(&golden());
    let mut longer = whole.clone();
    longer.push(0);
    assert_eq!(problem(spec(), vec![longer]), Problem::AfterEnd);
    assert_eq!(problem(spec(), vec![whole, vec![0]]), Problem::AfterEnd);
}

#[test]
fn a_spec_of_other_views_is_refused() {
    let whole = bytes(&golden());
    let no_dims = Spec::new(
        Vec::new(),
        vec![{
            let mut alone = trips(kept(), measures());
            alone.refs.clear();
            alone
        }],
    )
    .unwrap();
    let mut extra = trips(kept(), measures());
    extra.by_keys.push(crate::spec::ByKey::Column {
        column: id("vendor"),
        name: id("vendor"),
    });
    let wider_dim = Spec::new(
        vec![zones(&["borough", "zone"])],
        vec![trips(kept(), measures())],
    )
    .unwrap();
    let extra_column = Spec::new(vec![zones(&["borough"])], vec![extra]).unwrap();
    for other in [no_dims, extra_column, wider_dim] {
        assert_eq!(problem(other, vec![whole.clone()]), Problem::OtherSpec);
    }
}

#[test]
fn a_failed_put_gets_no_piece_again() {
    let mut puts = 0;
    let failed = golden().encode(256, |_: &[u8]| {
        puts += 1;
        if puts < 2 { Ok(()) } else { Err("full") }
    });
    assert_eq!((failed, puts), (Err("full"), 2));
}

#[test]
fn a_failed_source_stops_the_decoding() {
    let first = pieces(&golden(), 256).swap_remove(0);
    let decoded = Store::decode(spec(), [Ok(first), Err("disk")]);
    assert_eq!(decoded.err(), Some(DecodeError::Source("disk")));
}

#[test]
fn errors_name_their_problem() {
    let invalid: DecodeError<&str> = DecodeError::Invalid(Problem::AfterEnd);
    assert_eq!(
        invalid.to_string(),
        "the encoding is not correct: bytes or pieces follow the end of the store"
    );
    assert_eq!(
        DecodeError::Source("disk").to_string(),
        "cannot read a piece: disk"
    );
}
