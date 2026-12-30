//! A projection: one dim as the store holds it, a map from the dim's key
//! to the coded columns that the views read of its row. A dim row
//! comes in or goes out through here. An ask or a pour looks a cell's
//! join columns up here to find the dim's row as it is now.

use std::collections::hash_map::Entry;

use crate::codes::{Codes, worth_recoding};
use crate::direction::Direction;
use crate::encoding::{Problem, Reader, Writer};
use crate::hash::{FastMap, give_back_room};
use crate::identifier::Identifier;
use crate::rollup::{RowError, arity, split_rows};
use crate::spec::Dim;
use crate::value::{ColumnType, Datum};

/// A dim projected to its key and the columns the views read: what a join
/// needs of it and nothing more. Cells are keyed by the fact's join
/// columns. An ask maps a cell's key through here to the dim's row as
/// it is now. So a dim change is one entry here, and the next ask sees
/// it. A key holds one row at most.
#[derive(Debug)]
pub(crate) struct Projection {
    /// The dim, which the error for a held key names.
    dim: Identifier,
    /// How many of a row's columns are its key, which comes first.
    key_columns: usize,
    /// In [`Dim::columns`] order: the key, then the attributes. Integers
    /// until the load sets them.
    types: Vec<ColumnType>,
    /// One per attribute, with `Null` under code 0, so a key with no row
    /// and a null value read alike without a lookup.
    codes: Vec<Codes>,
    /// Per dim key: the attribute codes of its row.
    rows: FastMap<Box<[Datum]>, Box<[u32]>>,
}

/// A position among a dim's attributes, the columns the views read
/// beside its key.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct AttributeIndex(pub(crate) usize);

/// The code of `Null` in every attribute's codes.
pub(crate) const NULL: u32 = 0;

impl Projection {
    /// An empty projection of `dim`.
    pub(crate) fn new(dim: &Dim) -> Projection {
        let mut codes = Vec::with_capacity(dim.attributes.len());
        codes.resize_with(dim.attributes.len(), Codes::default);
        let mut projection = Projection {
            dim: dim.name.clone(),
            key_columns: dim.key.len(),
            types: vec![ColumnType::Int; dim.columns().count()],
            codes,
            rows: FastMap::default(),
        };
        projection.code_null();
        projection
    }

    fn code_null(&mut self) {
        for codes in &mut self.codes {
            assert_eq!(codes.code(&Datum::Null), NULL);
        }
    }

    /// Columns a row of the dim holds.
    fn column_count(&self) -> usize {
        self.types.len()
    }

    /// Only the source knows the row's types, so a load sets them.
    pub(crate) fn set_types(&mut self, types: &[ColumnType]) -> Result<(), RowError> {
        arity(self.column_count(), types.len())?;
        self.types.copy_from_slice(types);
        Ok(())
    }

    /// Rows held; one with a null in its key is never held, since a join
    /// on null matches nothing.
    pub(crate) fn len(&self) -> usize {
        self.rows.len()
    }

    /// How many of a row's columns are its key, which comes first.
    pub(crate) fn key_column_count(&self) -> usize {
        self.key_columns
    }

    /// Drops every row and code; the types stay.
    pub(crate) fn clear(&mut self) {
        self.rows.clear();
        for codes in &mut self.codes {
            *codes = Codes::default();
        }
        self.code_null();
    }

    /// Drops the codes no row holds any more from each attribute where
    /// they may be most of its codes, and gives the rows the new ones.
    /// `Null` keeps code 0.
    pub(crate) fn reclaim_codes(&mut self) {
        for attribute in 0..self.codes.len() {
            // Each row holds one code of the attribute, and `Null` one more.
            if !worth_recoding(self.codes[attribute].len(), self.rows.len() + 1) {
                continue;
            }
            let mut live = vec![false; self.codes[attribute].len()];
            live[NULL as usize] = true;
            for row in self.rows.values() {
                live[row[attribute] as usize] = true;
            }
            let map = self.codes[attribute].keep(&live);
            for row in self.rows.values_mut() {
                row[attribute] = map[row[attribute] as usize];
            }
        }
    }

    /// Adds one row, [`Dim::columns`] wide. After [`RowError::RepeatedKey`]
    /// the projection does not match the table.
    pub(crate) fn add(&mut self, row: &[Datum]) -> Result<(), RowError> {
        self.check(row)?;
        let (key, attributes) = row.split_at(self.key_columns);
        // A unique index permits many rows with a null in the key.
        if key.contains(&Datum::Null) {
            return Ok(());
        }
        let Entry::Vacant(free) = self.rows.entry(key.into()) else {
            return Err(RowError::RepeatedKey {
                dim: self.dim.clone(),
            });
        };
        let mut codes = Vec::with_capacity(attributes.len());
        for (value, attribute_codes) in attributes.iter().zip(&mut self.codes) {
            codes.push(attribute_codes.code(value));
        }
        free.insert(codes.into_boxed_slice());
        Ok(())
    }

    /// Adds one row, or removes one equal to it.
    pub(crate) fn shift(&mut self, row: &[Datum], direction: Direction) -> Result<(), RowError> {
        match direction {
            Direction::Add => self.add(row),
            Direction::Remove => self.remove(row),
        }
    }

    /// Adds whole rows laid end to end, as a load reads them. If they do
    /// not split into whole rows, none is added.
    pub(crate) fn add_rows(&mut self, rows: &[Datum]) -> Result<(), RowError> {
        for row in split_rows(rows, self.column_count())? {
            self.add(row)?;
        }
        Ok(())
    }

    /// Removes one row equal to `row`; after [`RowError::Missing`] the
    /// projection no longer matches the table.
    pub(crate) fn remove(&mut self, row: &[Datum]) -> Result<(), RowError> {
        self.check(row)?;
        let (key, attributes) = row.split_at(self.key_columns);
        if key.contains(&Datum::Null) {
            return Ok(());
        }
        let Some(held) = self.rows.get(key) else {
            return Err(RowError::Missing);
        };
        if !codes_match(&self.codes, attributes, held) {
            return Err(RowError::Missing);
        }
        self.rows.remove(key);
        give_back_room(&mut self.rows);
        Ok(())
    }

    /// The attribute codes of the row under `key`. A key with a null finds
    /// none, because no row is held under one.
    pub(crate) fn find(&self, key: &[Datum]) -> Option<&[u32]> {
        self.rows.get(key).map(AsRef::as_ref)
    }

    /// The value an attribute's code stands for.
    pub(crate) fn attribute_value(&self, attribute: AttributeIndex, code: u32) -> &Datum {
        self.codes[attribute.0].value(code)
    }

    /// The value of an attribute in `found`, the codes of a dim row a
    /// join found, or `Null` where the join found none.
    pub(crate) fn value_in(&self, attribute: AttributeIndex, found: Option<&[u32]>) -> &Datum {
        match found {
            Some(codes) => self.attribute_value(attribute, codes[attribute.0]),
            None => &Datum::Null,
        }
    }

    /// Codes an attribute has, `Null`'s counted.
    pub(crate) fn attribute_codes(&self, attribute: AttributeIndex) -> usize {
        self.codes[attribute.0].len()
    }

    /// The type of an attribute's values, as the load set it.
    pub(crate) fn attribute_type(&self, attribute: AttributeIndex) -> ColumnType {
        self.types[self.key_columns + attribute.0]
    }

    /// Turns away a row that isn't [`Dim::columns`] wide.
    pub(crate) fn check(&self, row: &[Datum]) -> Result<(), RowError> {
        arity(self.column_count(), row.len())
    }

    /// The type of each column of a row, the key first.
    pub(crate) fn types(&self) -> &[ColumnType] {
        &self.types
    }

    /// The codes of each attribute, then each key in ascending order with
    /// its row.
    pub(crate) fn encode(&self, writer: &mut Writer<'_>) {
        writer.count(self.key_columns);
        writer.count(self.codes.len());
        for codes in &self.codes {
            codes.encode(writer);
        }
        // The map's order is random, so the keys are sorted.
        let mut keys = Vec::with_capacity(self.rows.len());
        for key in self.rows.keys() {
            keys.push(key);
        }
        keys.sort_unstable();
        writer.count(keys.len());
        for key in keys {
            for datum in key {
                writer.datum(datum);
            }
            for &code in &self.rows[key] {
                writer.u32(code);
            }
        }
    }

    /// Reads what [`Projection::encode`] wrote into this empty
    /// projection.
    pub(crate) fn decode(&mut self, reader: &mut Reader<'_>) -> Result<(), Problem> {
        if reader.count()? != self.key_columns || reader.count()? != self.codes.len() {
            return Err(Problem::OtherSpec);
        }
        for codes in &mut self.codes {
            *codes = Codes::decode(reader)?;
        }
        for _ in 0..reader.count()? {
            let mut key = Vec::with_capacity(self.key_columns);
            for _ in 0..self.key_columns {
                key.push(reader.datum()?);
            }
            let mut row = Vec::with_capacity(self.codes.len());
            for _ in &self.codes {
                row.push(reader.u32()?);
            }
            self.rows
                .insert(key.into_boxed_slice(), row.into_boxed_slice());
        }
        Ok(())
    }
}

/// Whether `codes` are the codes of `attributes`.
fn codes_match(known: &[Codes], attributes: &[Datum], codes: &[u32]) -> bool {
    for ((value, known), &code) in attributes.iter().zip(known).zip(codes) {
        if known.get(value) != Some(code) {
            return false;
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use crate::hash::keeps_its_room;
    use crate::identifier::Identifier;
    use crate::rollup::RowError;
    use crate::spec::{Dim, Table};
    use crate::test_rng::Rng;
    use crate::value::Datum;

    use super::{AttributeIndex, Projection};

    /// Keys a run draws from: more than the room a map keeps, so the map
    /// grows past it.
    const KEYS: u64 = 400;
    /// Steps of one wave: adds win in one wave, removes in the next.
    const WAVE: usize = 1_000;
    const BOROUGHS: [&str; 3] = ["m", "q", "b"];

    fn id(name: &str) -> Identifier {
        Identifier::new(name).unwrap()
    }

    fn zones() -> Dim {
        Dim {
            name: id("zones"),
            table: Table {
                schema: id("public"),
                name: id("zones"),
            },
            key: vec![id("id")],
            attributes: vec![id("borough")],
            as_text: Vec::new(),
        }
    }

    fn random_row(rng: &mut Rng) -> [Datum; 2] {
        let key = i64::try_from(rng.below(KEYS)).unwrap();
        let borough = BOROUGHS[rng.position_below(BOROUGHS.len())];
        [Datum::Int(key), Datum::Text(borough.into())]
    }

    /// The borough that the projection holds under `key`.
    // Borrows from the projection, not from the key.
    fn borough<'p>(projection: &'p Projection, key: &Datum) -> Option<&'p Datum> {
        let codes = projection.find(std::slice::from_ref(key))?;
        Some(projection.attribute_value(AttributeIndex(0), codes[0]))
    }

    /// The borough of the row under `key` in a list of rows.
    // Borrows from the list, not from the key.
    fn listed<'r>(rows: &'r [[Datum; 2]], key: &Datum) -> Option<&'r Datum> {
        for [held, borough] in rows {
            if held == key {
                return Some(borough);
            }
        }
        None
    }

    /// Dim rows added and removed at random, in waves that fill most keys
    /// and then empty most, give what a list of every row gives. A row
    /// whose key is held is refused and changes nothing. A row never added
    /// is not found. The projection keeps no more room than its rows need.
    #[test]
    fn a_projection_follows_a_list_of_every_row() {
        let mut rng = Rng::new(5);
        let mut projection = Projection::new(&zones());
        let mut reference: Vec<[Datum; 2]> = Vec::new();
        for step in 0..20 * WAVE {
            let adds = if (step / WAVE).is_multiple_of(2) {
                8
            } else {
                2
            };
            if reference.is_empty() || rng.below(10) < adds {
                let row = random_row(&mut rng);
                if listed(&reference, &row[0]).is_some() {
                    let refused = Err(RowError::RepeatedKey { dim: id("zones") });
                    assert_eq!(projection.add(&row), refused, "step {step}");
                } else {
                    projection.add(&row).unwrap();
                    reference.push(row);
                }
            } else if rng.below(20) == 0 {
                let never = [Datum::Int(-1), Datum::Text("m".into())];
                assert_eq!(projection.remove(&never), Err(RowError::Missing));
            } else {
                let row = reference.swap_remove(rng.position_below(reference.len()));
                projection.remove(&row).unwrap();
            }
            projection.reclaim_codes();
            assert_eq!(projection.len(), reference.len(), "step {step}");
            let (len, capacity) = (projection.rows.len(), projection.rows.capacity());
            assert!(
                keeps_its_room(&projection.rows),
                "step {step}: {len} keys in the room of {capacity}"
            );
            if step % 100 == 0 {
                for key in 0..KEYS {
                    let key = Datum::Int(i64::try_from(key).unwrap());
                    let expected = listed(&reference, &key);
                    assert_eq!(borough(&projection, &key), expected, "step {step}");
                }
            }
        }
    }
}
