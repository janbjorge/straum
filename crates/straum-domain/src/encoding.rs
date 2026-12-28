//! The bytes of a store in a save. A [`Writer`] gives the bytes in
//! pieces, so a save file can keep each piece in one save frame. A
//! [`Reader`] takes the pieces in order and gives the values back. Each
//! number is little-endian and has a fixed width. The save file has a
//! check over its bytes, so the reader refuses only bytes that it cannot
//! read. It does not look for a wrong value.

use std::fmt;
use std::sync::Arc;

use crate::value::{ColumnType, Datum};

#[cfg(test)]
mod tests;

// The tags of a datum.
const NULL: u8 = 0;
const BOOL: u8 = 1;
const INT: u8 = 2;
const TEXT: u8 = 3;
const DATE: u8 = 4;
const UUID: u8 = 5;

// The tags of a column type.
const TYPE_INT: u8 = 0;
const TYPE_NUMERIC: u8 = 1;
const TYPE_BOOL: u8 = 2;
const TYPE_TEXT: u8 = 3;
const TYPE_TIME: u8 = 4;
const TYPE_DATE: u8 = 5;
const TYPE_UUID: u8 = 6;

/// Why bytes are not the encoding of a store of the spec.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Problem {
    /// The pieces stop before the store does.
    EndsEarly,
    /// A tag or a flag is not one that the encoding uses.
    UnknownTag,
    /// A text is not UTF-8.
    NotUtf8,
    /// The encoding is of views other than those of the spec.
    OtherSpec,
    /// Bytes or pieces follow the end of the store.
    AfterEnd,
}

impl fmt::Display for Problem {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Problem::EndsEarly => "the pieces stop before the store does",
            Problem::UnknownTag => "a tag or a flag is not one that the encoding uses",
            Problem::NotUtf8 => "a text is not UTF-8",
            Problem::OtherSpec => "the encoding is of other views than the spec",
            Problem::AfterEnd => "bytes or pieces follow the end of the store",
        })
    }
}

/// Why [`crate::Store::decode`] gave no store.
// Generic over the error of the pieces, so that the caller gets its own
// error back, such as the read error of the save file.
#[derive(Debug, PartialEq, Eq)]
pub enum DecodeError<SourceError> {
    /// The source of the pieces failed with this error.
    Source(SourceError),
    /// The bytes are not the encoding of a store of the spec.
    Invalid(Problem),
}

impl<SourceError: fmt::Display> fmt::Display for DecodeError<SourceError> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            DecodeError::Source(error) => write!(formatter, "cannot read a piece: {error}"),
            DecodeError::Invalid(problem) => {
                write!(formatter, "the encoding is not correct: {problem}")
            }
        }
    }
}

/// Writes values into pieces and gives each piece to `put`.
pub(crate) struct Writer<'put> {
    // A callback and not a list of pieces, so that only one piece of a
    // large store is in memory. `dyn`, so that one copy of the code
    // serves each caller.
    put: &'put mut dyn FnMut(&[u8]),
    piece: Vec<u8>,
    piece_max: usize,
}

impl<'put> Writer<'put> {
    /// Each piece has 1 to `piece_max` bytes.
    pub(crate) fn new(piece_max: usize, put: &'put mut dyn FnMut(&[u8])) -> Writer<'put> {
        Writer {
            put,
            piece: Vec::new(),
            piece_max,
        }
    }

    fn bytes(&mut self, bytes: &[u8]) {
        for chunk in bytes.chunks(self.piece_max) {
            if chunk.len() > self.piece_max - self.piece.len() {
                (self.put)(&self.piece);
                self.piece.clear();
            }
            self.piece.extend_from_slice(chunk);
        }
    }

    pub(crate) fn u8(&mut self, number: u8) {
        self.bytes(&[number]);
    }

    pub(crate) fn u32(&mut self, number: u32) {
        self.bytes(&number.to_le_bytes());
    }

    pub(crate) fn u64(&mut self, number: u64) {
        self.bytes(&number.to_le_bytes());
    }

    pub(crate) fn i64(&mut self, number: i64) {
        self.bytes(&number.to_le_bytes());
    }

    pub(crate) fn i128(&mut self, number: i128) {
        self.bytes(&number.to_le_bytes());
    }

    pub(crate) fn u128(&mut self, number: u128) {
        self.bytes(&number.to_le_bytes());
    }

    /// A length or a count.
    pub(crate) fn count(&mut self, count: usize) {
        self.u64(count as u64);
    }

    pub(crate) fn datum(&mut self, datum: &Datum) {
        match datum {
            Datum::Null => self.u8(NULL),
            Datum::Bool(value) => {
                self.u8(BOOL);
                self.u8(u8::from(*value));
            }
            Datum::Int(number) => {
                self.u8(INT);
                self.i64(*number);
            }
            Datum::Text(text) => {
                self.u8(TEXT);
                self.count(text.len());
                self.bytes(text.as_bytes());
            }
            Datum::Date(days) => {
                self.u8(DATE);
                self.bytes(&days.to_le_bytes());
            }
            Datum::Uuid(bytes) => {
                self.u8(UUID);
                self.bytes(bytes);
            }
        }
    }

    /// A count of values, then each value.
    pub(crate) fn values(&mut self, values: &[Datum]) {
        self.count(values.len());
        for value in values {
            self.datum(value);
        }
    }

    /// The types of a table's columns.
    pub(crate) fn types(&mut self, types: &[ColumnType]) {
        self.count(types.len());
        for column_type in types {
            match *column_type {
                ColumnType::Int => self.u8(TYPE_INT),
                ColumnType::Numeric { scale } => {
                    self.u8(TYPE_NUMERIC);
                    self.u32(scale);
                }
                ColumnType::Bool => self.u8(TYPE_BOOL),
                ColumnType::Text => self.u8(TYPE_TEXT),
                ColumnType::Time { zoned } => {
                    self.u8(TYPE_TIME);
                    self.u8(u8::from(zoned));
                }
                ColumnType::Date => self.u8(TYPE_DATE),
                ColumnType::Uuid => self.u8(TYPE_UUID),
            }
        }
    }

    /// Gives the last piece to `put`.
    pub(crate) fn finish(self) {
        (self.put)(&self.piece);
    }
}

/// Reads values from pieces that `next` gives in order.
pub(crate) struct Reader<'next> {
    // A callback, as the writer's `put` is: one piece in memory at a time.
    next: &'next mut dyn FnMut() -> Option<Vec<u8>>,
    piece: Vec<u8>,
    at: usize,
}

impl<'next> Reader<'next> {
    /// `next` gives none after the last piece.
    pub(crate) fn new(next: &'next mut dyn FnMut() -> Option<Vec<u8>>) -> Reader<'next> {
        Reader {
            next,
            piece: Vec::new(),
            at: 0,
        }
    }

    /// The next bytes of one piece, `most` at most.
    fn part(&mut self, most: usize) -> Result<&[u8], Problem> {
        while self.at == self.piece.len() {
            self.piece = (self.next)().ok_or(Problem::EndsEarly)?;
            self.at = 0;
        }
        let start = self.at;
        self.at += most.min(self.piece.len() - start);
        Ok(&self.piece[start..self.at])
    }

    fn array<const LENGTH: usize>(&mut self) -> Result<[u8; LENGTH], Problem> {
        // Most values are whole in this piece.
        if let Some(bytes) = self.piece[self.at..].first_chunk() {
            self.at += LENGTH;
            return Ok(*bytes);
        }
        let mut array = [0; LENGTH];
        for byte in &mut array {
            *byte = self.part(1)?[0];
        }
        Ok(array)
    }

    pub(crate) fn u8(&mut self) -> Result<u8, Problem> {
        Ok(self.array::<1>()?[0])
    }

    pub(crate) fn u32(&mut self) -> Result<u32, Problem> {
        Ok(u32::from_le_bytes(self.array()?))
    }

    pub(crate) fn u64(&mut self) -> Result<u64, Problem> {
        Ok(u64::from_le_bytes(self.array()?))
    }

    pub(crate) fn i64(&mut self) -> Result<i64, Problem> {
        Ok(i64::from_le_bytes(self.array()?))
    }

    pub(crate) fn i128(&mut self) -> Result<i128, Problem> {
        Ok(i128::from_le_bytes(self.array()?))
    }

    pub(crate) fn u128(&mut self) -> Result<u128, Problem> {
        Ok(u128::from_le_bytes(self.array()?))
    }

    /// A flag: 0 or 1.
    pub(crate) fn flag(&mut self) -> Result<bool, Problem> {
        match self.u8()? {
            0 => Ok(false),
            1 => Ok(true),
            _ => Err(Problem::UnknownTag),
        }
    }

    /// A length or a count. A count past `usize` reads as the largest,
    /// and the bytes end before it does.
    pub(crate) fn count(&mut self) -> Result<usize, Problem> {
        Ok(usize::try_from(self.u64()?).unwrap_or(usize::MAX))
    }

    pub(crate) fn datum(&mut self) -> Result<Datum, Problem> {
        let datum = match self.u8()? {
            NULL => Datum::Null,
            BOOL => Datum::Bool(self.flag()?),
            INT => Datum::Int(self.i64()?),
            TEXT => Datum::Text(self.text()?),
            DATE => Datum::Date(i32::from_le_bytes(self.array()?)),
            UUID => Datum::Uuid(self.array()?),
            _ => return Err(Problem::UnknownTag),
        };
        Ok(datum)
    }

    fn text(&mut self) -> Result<Arc<str>, Problem> {
        let mut left = self.count()?;
        let mut bytes = Vec::new();
        while left > 0 {
            let part = self.part(left)?;
            left -= part.len();
            bytes.extend_from_slice(part);
        }
        let Ok(text) = String::from_utf8(bytes) else {
            return Err(Problem::NotUtf8);
        };
        Ok(text.into())
    }

    /// As [`Writer::values`].
    pub(crate) fn values(&mut self) -> Result<Vec<Datum>, Problem> {
        let count = self.count()?;
        let mut values = Vec::new();
        for _ in 0..count {
            values.push(self.datum()?);
        }
        Ok(values)
    }

    /// As [`Writer::types`].
    pub(crate) fn types(&mut self) -> Result<Vec<ColumnType>, Problem> {
        let count = self.count()?;
        let mut types = Vec::new();
        for _ in 0..count {
            let column_type = match self.u8()? {
                TYPE_INT => ColumnType::Int,
                TYPE_NUMERIC => ColumnType::Numeric { scale: self.u32()? },
                TYPE_BOOL => ColumnType::Bool,
                TYPE_TEXT => ColumnType::Text,
                TYPE_TIME => ColumnType::Time {
                    zoned: self.flag()?,
                },
                TYPE_DATE => ColumnType::Date,
                TYPE_UUID => ColumnType::Uuid,
                _ => return Err(Problem::UnknownTag),
            };
            types.push(column_type);
        }
        Ok(types)
    }

    /// Finds no byte and no piece after the end.
    pub(crate) fn finish(self) -> Result<(), Problem> {
        if self.at != self.piece.len() || (self.next)().is_some() {
            return Err(Problem::AfterEnd);
        }
        Ok(())
    }
}
