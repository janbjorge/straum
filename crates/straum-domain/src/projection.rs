//! A projection: one dim as the store holds it, a map from the dim's key
//! to the coded columns the views read of each row under it. A dim row
//! comes in or goes out through here; an ask or a pour looks a cell's
//! join columns up here to find the dim's rows as they are now.

use crate::codes::{Codes, worth_recoding};
use crate::direction::Direction;
use crate::encoding::{Fault, Problem, Reader, Stop, Writer};
use crate::hash::{FastMap, give_back_room};
use crate::rollup::{RowError, arity, split_rows};
use crate::spec::Dim;
use crate::value::{ColumnType, Datum};

/// A dim projected to its key and the columns the views read: what a join
/// needs of it and nothing more. Cells are keyed by the fact's join
/// columns; an ask maps a cell's key through here to the dim's rows as
/// they are now, so a dim change is one entry here and the next ask sees
/// it. A key may hold several rows, as a join of any cardinality may
/// find.
#[derive(Debug)]
pub(crate) struct Projection {
    /// How many of a row's columns are its key, which comes first.
    key_columns: usize,
    /// In [`Dim::columns`] order: the key, then the attributes. Integers
    /// until the load sets them.
    types: Vec<ColumnType>,
    /// One per attribute, with `Null` under code 0, so a key with no row
    /// and a null value read alike without a lookup.
    codes: Vec<Codes>,
    /// Per dim key: the attribute codes of each row under it, in no
    /// order: a removal moves the last row into the gap.
    rows: FastMap<Box<[Datum]>, Vec<Box<[u32]>>>,
    /// Rows held, over every key.
    held: usize,
    /// Keys holding more than one row.
    many: usize,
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
            key_columns: dim.key.len(),
            types: vec![ColumnType::Int; dim.columns().count()],
            codes,
            rows: FastMap::default(),
            held: 0,
            many: 0,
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
        self.held
    }

    /// How many of a row's columns are its key, which comes first.
    pub(crate) fn key_column_count(&self) -> usize {
        self.key_columns
    }

    /// Every key holds one row at most, so a join through it never
    /// repeats a cell.
    pub(crate) fn is_unique(&self) -> bool {
        self.many == 0
    }

    /// Drops every row and code; the types stay.
    pub(crate) fn clear(&mut self) {
        self.rows.clear();
        self.held = 0;
        self.many = 0;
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
            if !worth_recoding(self.codes[attribute].len(), self.held + 1) {
                continue;
            }
            let mut live = vec![false; self.codes[attribute].len()];
            live[NULL as usize] = true;
            for rows in self.rows.values() {
                for row in rows {
                    live[row[attribute] as usize] = true;
                }
            }
            let map = self.codes[attribute].keep(&live);
            for rows in self.rows.values_mut() {
                for row in rows {
                    row[attribute] = map[row[attribute] as usize];
                }
            }
        }
    }

    /// Adds one row, [`Dim::columns`] wide. A row equal to one held counts
    /// twice, as PostgreSQL's join would.
    pub(crate) fn add(&mut self, row: &[Datum]) -> Result<(), RowError> {
        self.check(row)?;
        self.add_checked(row);
        Ok(())
    }

    fn add_checked(&mut self, row: &[Datum]) {
        let (key, attributes) = row.split_at(self.key_columns);
        if key.contains(&Datum::Null) {
            return;
        }
        let mut codes = Vec::with_capacity(attributes.len());
        for (value, attribute_codes) in attributes.iter().zip(&mut self.codes) {
            codes.push(attribute_codes.code(value));
        }
        let rows = self.rows.entry(key.into()).or_default();
        rows.push(codes.into_boxed_slice());
        self.held += 1;
        if rows.len() == 2 {
            self.many += 1;
        }
    }

    /// Adds one row, or removes one equal to it.
    pub(crate) fn shift(&mut self, row: &[Datum], direction: Direction) -> Result<(), RowError> {
        match direction {
            Direction::Add => self.add(row),
            Direction::Remove => self.remove(row),
        }
    }

    /// Adds whole rows laid end to end, as a load reads them. If a row
    /// fails the checks, none is added.
    pub(crate) fn add_rows(&mut self, rows: &[Datum]) -> Result<(), RowError> {
        let rows = split_rows(rows, self.column_count())?;
        for row in rows.clone() {
            self.check(row)?;
        }
        for row in rows {
            self.add_checked(row);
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
        let Some(held) = self.rows.get_mut(key) else {
            return Err(RowError::Missing);
        };
        let Some(position) = position_of(held, &self.codes, attributes) else {
            return Err(RowError::Missing);
        };
        held.swap_remove(position);
        self.held -= 1;
        if held.len() == 1 {
            self.many -= 1;
        }
        if held.is_empty() {
            self.rows.remove(key);
            give_back_room(&mut self.rows);
        }
        Ok(())
    }

    /// The rows under `key`, each as its attribute codes: none when no row
    /// is held under it, or when the key has a null, which joins nothing.
    pub(crate) fn matches(&self, key: &[Datum]) -> &[Box<[u32]>] {
        if key.contains(&Datum::Null) {
            return &[];
        }
        match self.rows.get(key) {
            Some(rows) => rows,
            None => &[],
        }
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
    /// its rows. A key's rows keep their order.
    pub(crate) fn encode(&self, writer: &mut Writer<'_>) -> Result<(), Stop> {
        writer.count(self.key_columns);
        writer.count(self.codes.len());
        writer.end_record()?;
        for codes in &self.codes {
            codes.encode(writer)?;
        }
        // The map's order is random, so the keys are sorted.
        let mut keys = Vec::with_capacity(self.rows.len());
        for key in self.rows.keys() {
            keys.push(key);
        }
        keys.sort_unstable();
        writer.count(keys.len());
        writer.end_record()?;
        for key in keys {
            for datum in key {
                writer.datum(datum)?;
            }
            let rows = &self.rows[key];
            writer.count(rows.len());
            for (index, row) in rows.iter().enumerate() {
                writer.entry(index)?;
                for &code in row {
                    writer.u32(code);
                }
            }
            writer.end_record()?;
        }
        Ok(())
    }

    /// Reads what [`Projection::encode`] wrote into this empty
    /// projection, and checks it.
    pub(crate) fn decode(&mut self, reader: &mut Reader<'_>) -> Result<(), Fault> {
        if reader.count()? != self.key_columns || reader.count()? != self.codes.len() {
            return Err(reader.fault(Problem::OtherSpec));
        }
        reader.end_record();
        for codes in &mut self.codes {
            *codes = Codes::decode(reader)?;
            if codes.first() != Some(&Datum::Null) {
                return Err(reader.fault(Problem::BadNull));
            }
        }
        let keys = reader.count()?;
        reader.end_record();
        let mut last: Option<Box<[Datum]>> = None;
        for _ in 0..keys {
            let mut key = Vec::with_capacity(self.key_columns);
            for _ in 0..self.key_columns {
                key.push(reader.datum()?);
            }
            let key = key.into_boxed_slice();
            if key.contains(&Datum::Null) {
                return Err(reader.fault(Problem::BadNull));
            }
            if let Some(last) = &last
                && *last >= key
            {
                return Err(reader.fault(Problem::NotAscending));
            }
            let rows = self.decode_rows(reader)?;
            reader.end_record();
            self.held += rows.len();
            if rows.len() > 1 {
                self.many += 1;
            }
            self.rows.insert(key.clone(), rows);
            last = Some(key);
        }
        Ok(())
    }

    /// The attribute codes of the rows under one key.
    fn decode_rows(&self, reader: &mut Reader<'_>) -> Result<Vec<Box<[u32]>>, Fault> {
        let count = reader.count()?;
        if count == 0 {
            return Err(reader.fault(Problem::Empty));
        }
        let mut rows = Vec::new();
        for index in 0..count {
            reader.entry(index);
            let mut row = Vec::with_capacity(self.codes.len());
            for codes in &self.codes {
                let code = reader.u32()?;
                if u64::from(code) >= codes.len() as u64 {
                    return Err(reader.fault(Problem::UnknownCode));
                }
                row.push(code);
            }
            rows.push(row.into_boxed_slice());
        }
        Ok(rows)
    }
}

/// Where among `held` the row of these attribute values lies, if any
/// does.
fn position_of(held: &[Box<[u32]>], known: &[Codes], attributes: &[Datum]) -> Option<usize> {
    for (position, codes) in held.iter().enumerate() {
        if codes_match(known, attributes, codes) {
            return Some(position);
        }
    }
    None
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

    /// The boroughs the projection holds under `key`, sorted.
    fn boroughs(projection: &Projection, key: &Datum) -> Vec<Datum> {
        let mut found = Vec::new();
        for codes in projection.matches(std::slice::from_ref(key)) {
            found.push(
                projection
                    .attribute_value(AttributeIndex(0), codes[0])
                    .clone(),
            );
        }
        found.sort();
        found
    }

    /// Dim rows added and removed at random, in waves that fill most keys
    /// and then empty most, give what a list of every row gives. A row
    /// never added is not found. The projection keeps no more room than
    /// its rows need.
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
                projection.add(&row).unwrap();
                reference.push(row);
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
                    let mut expected = Vec::new();
                    for [held, borough] in &reference {
                        if *held == key {
                            expected.push(borough.clone());
                        }
                    }
                    expected.sort();
                    assert_eq!(boroughs(&projection, &key), expected, "step {step}");
                }
            }
        }
    }
}

#[cfg(test)]
mod save_tests {
    //! A projection's rows against each check of decode, as in
    //! `rollup/save/tests.rs`.

    use super::*;
    use crate::encoding::{Fault, Problem, Reader, Writer};
    use crate::save_fixture::zones;

    fn text(value: &str) -> Datum {
        Datum::Text(value.into())
    }

    /// Two zones under one key, one under another, and one with a null
    /// key, which the projection does not keep.
    fn loaded() -> Projection {
        let mut projection = Projection::new(&zones(&["borough"]));
        for (key, borough) in [(11, text("m")), (12, Datum::Null), (12, text("q"))] {
            projection.add(&[Datum::Int(key), borough]).unwrap();
        }
        projection.add(&[Datum::Null, text("x")]).unwrap();
        projection
    }

    fn encode(projection: &Projection) -> Vec<u8> {
        let mut bytes = Vec::new();
        let mut put = |piece: &[u8]| {
            bytes.extend_from_slice(piece);
            true
        };
        let mut writer = Writer::new(usize::MAX, &mut put);
        projection.encode(&mut writer).unwrap();
        writer.finish().unwrap();
        bytes
    }

    fn decode(dim: &Dim, bytes: Vec<u8>) -> Result<Projection, Fault> {
        let mut pieces = vec![bytes].into_iter();
        let mut next = || pieces.next();
        let mut reader = Reader::new(&mut next);
        let mut projection = Projection::new(dim);
        projection.decode(&mut reader)?;
        reader.finish()?;
        Ok(projection)
    }

    fn broken(projection: &Projection) -> Problem {
        let decoded = decode(&zones(&["borough"]), encode(projection));
        decoded.expect_err("bytes that break a rule").problem
    }

    #[test]
    fn a_projection_gives_the_same_bytes_again() {
        let projection = loaded();
        let bytes = encode(&projection);
        let decoded = decode(&zones(&["borough"]), bytes.clone()).unwrap();
        assert_eq!(encode(&decoded), bytes);
        assert_eq!((decoded.held, decoded.many), (3, 1));
        assert!(!decoded.is_unique());
    }

    /// More rows under a key than one record holds continue in the next.
    #[test]
    fn many_rows_under_one_key_continue_in_the_next_records() {
        let mut projection = Projection::new(&zones(&["borough"]));
        for _ in 0..3_000 {
            projection.add(&[Datum::Int(1), text("m")]).unwrap();
        }
        let bytes = encode(&projection);
        let decoded = decode(&zones(&["borough"]), bytes.clone()).unwrap();
        assert_eq!(encode(&decoded), bytes);
        assert_eq!(decoded.len(), 3_000);
    }

    #[test]
    fn a_projection_of_another_dim_is_refused() {
        let bytes = encode(&loaded());
        let mut two_keys = zones(&["borough"]);
        two_keys.key.push(two_keys.attributes[0].clone());
        for other in [zones(&["borough", "zone"]), two_keys] {
            let problem = decode(&other, bytes.clone()).err().unwrap().problem;
            assert_eq!(problem, Problem::OtherSpec);
        }
    }

    #[test]
    fn codes_that_do_not_start_with_null_are_refused() {
        let mut projection = loaded();
        projection.codes[0] = Codes::default();
        projection.codes[0].code(&text("m"));
        assert_eq!(broken(&projection), Problem::BadNull);
    }

    #[test]
    fn a_key_with_a_null_is_refused() {
        let mut projection = loaded();
        let row: Box<[u32]> = Box::new([NULL]);
        projection.rows.insert(Box::new([Datum::Null]), vec![row]);
        assert_eq!(broken(&projection), Problem::BadNull);
    }

    #[test]
    fn a_key_with_no_rows_is_refused() {
        let mut projection = loaded();
        projection
            .rows
            .insert(Box::new([Datum::Int(13)]), Vec::new());
        assert_eq!(broken(&projection), Problem::Empty);
    }

    #[test]
    fn an_unknown_code_is_refused() {
        let mut projection = loaded();
        let rows = projection.rows.get_mut(&[Datum::Int(11)][..]).unwrap();
        rows[0][0] = 99;
        assert_eq!(broken(&projection), Problem::UnknownCode);
    }

    /// Each key is an integer: its tag, then its value.
    #[test]
    fn keys_out_of_order_are_refused() {
        let mut bytes = encode(&loaded());
        let mut keys = Vec::new();
        for key in [11_i64, 12] {
            let mut pattern = vec![2];
            pattern.extend_from_slice(&key.to_le_bytes());
            let mut found = None;
            for (start, window) in bytes.windows(pattern.len()).enumerate() {
                if window == pattern.as_slice() {
                    found = Some(start);
                }
            }
            keys.push(found.unwrap());
        }
        bytes[keys[0] + 1..keys[0] + 9].copy_from_slice(&12_i64.to_le_bytes());
        bytes[keys[1] + 1..keys[1] + 9].copy_from_slice(&11_i64.to_le_bytes());
        let problem = decode(&zones(&["borough"]), bytes).err().unwrap().problem;
        assert_eq!(problem, Problem::NotAscending);
    }
}
