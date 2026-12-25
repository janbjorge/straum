//! The encoding of a whole store. The golden store pins the format
//! fingerprint. The same state gives the same bytes. A decoded store
//! answers each ask as the encoded one did, and gives the same bytes
//! again. Short, changed or extra bytes, bad pieces and a spec of other
//! views give an error and never a panic.

use std::convert::Infallible;

use crate::ask::{Ask, AskKey, BoundZone};
use crate::encoding::{DecodeError, EncodeError, Problem};
use crate::save_fixture::{AT, HOUR, QUARTER, id, kept, measures, row, spec, trips, zones};
use crate::spec::Spec;
use crate::store::{Store, Touched};
use crate::test_rng::Rng;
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

/// A store with a datum of each kind, both forms of a count of distinct
/// values, a null-time bucket, a dim key with two rows, bound cells and a
/// horizon.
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
        (Datum::Int(2), Datum::Text("q".into())),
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
fn pieces(store: &Store, piece_max: usize) -> Result<Vec<Vec<u8>>, EncodeError<Infallible>> {
    let mut pieces = Vec::new();
    store.encode(piece_max, |piece: &[u8]| {
        pieces.push(piece.to_vec());
        Ok(())
    })?;
    Ok(pieces)
}

/// The encoding of `store` in one piece.
fn bytes(store: &Store) -> Vec<u8> {
    pieces(store, usize::MAX).unwrap().concat()
}

fn decode(spec: Spec, pieces: Vec<Vec<u8>>) -> Result<Store, DecodeError<Infallible>> {
    Store::decode(spec, pieces.into_iter().map(Ok))
}

/// The problem that decoding `pieces` finds.
fn problem(spec: Spec, pieces: Vec<Vec<u8>>) -> Problem {
    match decode(spec, pieces) {
        Err(DecodeError::Invalid { problem, .. }) => problem,
        Err(DecodeError::Source(never)) => match never {},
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

#[test]
fn the_fingerprint_is_the_check_of_the_golden_store() {
    let bytes = bytes(&golden());
    let check = u64::from_le_bytes(bytes[bytes.len() - 8..].try_into().unwrap());
    assert_eq!(
        check,
        Store::FORMAT_FINGERPRINT,
        "the encoding changed: set FORMAT_FINGERPRINT to {check:#018x}"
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
    assert_eq!(store.bound_cells("trips"), Some(8));
    let bytes = bytes(&store);
    let mut decoded = decode(spec(), vec![bytes.clone()]).unwrap();
    assert_same_answers(&store, &decoded);
    assert_eq!(self::bytes(&decoded), bytes);
    assert_eq!(decoded.take_touched(), vec![Touched::All]);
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

/// Each size of piece gives pieces of at most that size, each the end
/// of a record, or the length of a record that does not fit.
#[test]
fn every_piece_size_gives_the_same_store() {
    let store = golden();
    let whole = bytes(&store);
    let mut fitted = 0;
    for piece_max in 0..=whole.len() + 1 {
        match pieces(&store, piece_max) {
            Ok(pieces) => {
                fitted += 1;
                for piece in &pieces {
                    assert!(!piece.is_empty() && piece.len() <= piece_max);
                }
                assert_eq!(pieces.concat(), whole, "{piece_max}");
                let decoded = decode(spec(), pieces).unwrap();
                assert_eq!(bytes(&decoded), whole, "{piece_max}");
            }
            Err(EncodeError::RecordTooLong { bytes }) => assert!(bytes > piece_max),
            Err(EncodeError::Put(never)) => match never {},
        }
    }
    assert!(fitted > whole.len() * 3 / 4, "{fitted} of {}", whole.len());
}

#[test]
fn every_cut_short_encoding_is_refused() {
    let whole = bytes(&golden());
    for end in 1..whole.len() {
        let problem = problem(spec(), vec![whole[..end].to_vec()]);
        assert!(
            matches!(problem, Problem::RecordCrossesPiece | Problem::EndsEarly),
            "{end}: {problem:?}"
        );
    }
    assert_eq!(problem(spec(), vec![]), Problem::EndsEarly);
    let mut small = pieces(&golden(), 256).unwrap();
    small.pop();
    assert_eq!(problem(spec(), small), Problem::EndsEarly);
}

/// A changed bit changes a word of the check, so each one is refused,
/// most by a check of a value and the rest by the check at the end.
#[test]
fn every_changed_bit_is_refused() {
    let whole = bytes(&golden());
    let mut by_check = 0;
    for bit in 0..whole.len() * 8 {
        let mut changed = whole.clone();
        changed[bit / 8] ^= 1 << (bit % 8);
        if problem(spec(), vec![changed]) == Problem::CheckFails {
            by_check += 1;
        }
    }
    assert!(by_check > 0);
}

/// Many random bits at once change the store at random too.
#[test]
fn random_changed_bits_are_refused() {
    let whole = bytes(&golden());
    let mut rng = Rng::new(7);
    for _ in 0..2_000 {
        let mut changed = whole.clone();
        for _ in 0..=rng.below(8) {
            let bit = rng.position_below(whole.len() * 8);
            changed[bit / 8] ^= 1 << (bit % 8);
        }
        if changed != whole {
            assert!(decode(spec(), vec![changed]).is_err());
        }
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
fn an_empty_piece_is_refused() {
    let mut pieces = pieces(&golden(), 256).unwrap();
    pieces.insert(1, Vec::new());
    assert_eq!(problem(spec(), pieces), Problem::EmptyPiece);
}

/// The first record holds two counts, so a cut inside it is inside a
/// record: inside a count, or between the two.
#[test]
fn a_piece_that_ends_inside_a_record_is_refused() {
    let whole = bytes(&golden());
    for at in [3, 8] {
        let (head, tail) = whole.split_at(at);
        let cut = vec![head.to_vec(), tail.to_vec()];
        assert_eq!(problem(spec(), cut), Problem::RecordCrossesPiece, "{at}");
    }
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
fn a_failed_put_stops_the_encoding() {
    let store = golden();
    for piece_max in [256, usize::MAX] {
        let failed = store.encode(piece_max, |_: &[u8]| Err("full"));
        assert_eq!(failed, Err(EncodeError::Put("full")));
    }
    let failed = store.encode(4, |_: &[u8]| Ok::<(), Infallible>(()));
    assert_eq!(failed, Err(EncodeError::RecordTooLong { bytes: 16 }));
}

#[test]
fn a_failed_source_stops_the_decoding() {
    let pieces = pieces(&golden(), 256).unwrap();
    let first = pieces[0].clone();
    let failing = [Ok(first), Err("disk"), Ok(pieces[1].clone())];
    let decoded = Store::decode(spec(), failing);
    assert_eq!(decoded.err(), Some(DecodeError::Source("disk")));
    let at_once = Store::decode(spec(), [Err::<Vec<u8>, _>("disk")]);
    assert_eq!(at_once.err(), Some(DecodeError::Source("disk")));
}

/// A length far past the bytes ends at the end of its piece.
#[test]
fn a_false_length_ends_at_its_piece() {
    let whole = bytes(&golden());
    let cash = whole
        .windows(4)
        .position(|window| window == b"cash")
        .unwrap();
    for length in [whole.len() as u64, u64::MAX] {
        let mut changed = whole.clone();
        changed[cash - 8..cash].copy_from_slice(&length.to_le_bytes());
        assert_eq!(problem(spec(), vec![changed]), Problem::RecordCrossesPiece);
    }
    let mut not_utf8 = whole.clone();
    not_utf8[cash] = 0xff;
    assert_eq!(problem(spec(), vec![not_utf8]), Problem::NotUtf8);
}

#[test]
fn errors_name_their_problem() {
    let invalid: DecodeError<&str> = DecodeError::Invalid {
        offset: 9,
        problem: Problem::CheckFails,
    };
    assert_eq!(
        invalid.to_string(),
        "the encoding is not correct at byte 9: the check does not agree with the bytes"
    );
    assert_eq!(
        DecodeError::Source("disk").to_string(),
        "cannot read a piece: disk"
    );
    assert_eq!(
        EncodeError::Put("full").to_string(),
        "cannot write a piece: full"
    );
    let too_long: EncodeError<&str> = EncodeError::RecordTooLong { bytes: 9 };
    assert_eq!(
        too_long.to_string(),
        "a record of 9 bytes is longer than a piece"
    );
}
