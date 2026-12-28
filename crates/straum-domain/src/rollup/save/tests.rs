//! The shape of a rollup against another spec. The tests of
//! `store/save.rs` encode and decode the cells.

use crate::aggregate::Aggregate;
use crate::encoding::{Problem, Reader, Writer};
use crate::save_fixture::{AT, id, kept, measures, trips};
use crate::spec::{ByKey, Fact, Measure};
use crate::width::Width;

use super::super::Rollup;

fn encode(rollup: &Rollup) -> Vec<u8> {
    let mut bytes = Vec::new();
    let mut put = |piece: &[u8]| bytes.extend_from_slice(piece);
    let mut writer = Writer::new(usize::MAX, &mut put);
    rollup.encode(&mut writer);
    writer.finish();
    bytes
}

fn decode(fact: &Fact, bytes: Vec<u8>) -> Result<Rollup, Problem> {
    let mut piece = Some(bytes);
    let mut next = || piece.take();
    let mut reader = Reader::new(&mut next);
    let mut rollup = Rollup::new(fact);
    rollup.decode(&mut reader)?;
    reader.finish()?;
    Ok(rollup)
}

#[test]
fn a_rollup_of_other_views_is_refused() {
    let fact = trips(Vec::new(), measures());
    let bytes = encode(&Rollup::new(&fact));
    assert!(decode(&fact, bytes.clone()).is_ok());
    let mut other_kind = measures();
    other_kind.pop();
    other_kind.push(Measure {
        name: id("tolls"),
        aggregate: Aggregate::Sum(id("tolled")),
        filter: Vec::new(),
    });
    let mut fewer = measures();
    fewer.pop();
    let mut no_hour = fact.clone();
    no_hour.time.wider.clear();
    let mut two_hours = fact.clone();
    two_hours.time.wider = vec![Width { seconds: 7_200 }];
    let mut extra_key = fact.clone();
    extra_key.by_keys.push(ByKey::Column {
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
        assert_eq!(
            decode(&other, bytes.clone()).err(),
            Some(Problem::OtherSpec)
        );
    }
    let retained = encode(&Rollup::new(&trips(kept(), measures())));
    assert_eq!(decode(&fact, retained).err(), Some(Problem::OtherSpec));
}

#[test]
fn bound_cells_take_the_horizons_of_the_keyed_cells() {
    let fact = trips(kept(), measures());
    let mut keyed = Rollup::new(&fact);
    keyed.advance(AT);
    let mut bound = Rollup::bound(&fact);
    bound.copy_horizons(&keyed);
    assert_eq!(bound.horizons(), keyed.horizons());
}
