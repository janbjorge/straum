//! The bytes of a store in a save, and the checks that read them back.
//! A [`Writer`] gives the bytes in pieces of at most a given length,
//! and each piece ends where a record ends, so a save file can keep each
//! piece in one save frame. A [`Reader`] takes the pieces in order and
//! checks each value before it uses it. Each number is little-endian
//! and has a fixed width. The last record holds a check of each byte
//! before it, so a changed byte gives an error and not another store.

use std::fmt;
use std::sync::Arc;

use crate::value::{ColumnType, Datum, MAX_SCALE};

#[cfg(test)]
mod tests;

/// Bytes of text in one record. Longer text continues in the next
/// records, so no record is longer than a piece.
const TEXT_CHUNK: usize = 16 << 10;

/// Entries of a list in one record, 16 bytes or less each. A longer list
/// continues in the next records.
const ENTRY_CHUNK: usize = 1 << 10;

/// Odd, as the multiples of splitmix64 are, so each step of the check is
/// a bijection of the word: a change in one word always changes the
/// check.
const CHECK_MULTIPLES: [u64; 2] = [0xbf58_476d_1ce4_e5b9, 0x94d0_49bb_1331_11eb];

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
    /// A piece has no bytes.
    EmptyPiece,
    /// A record continues past the end of its piece.
    RecordCrossesPiece,
    /// A tag or a flag is not one that the encoding uses.
    UnknownTag,
    /// A text is not UTF-8.
    NotUtf8,
    /// Values, keys or bucket starts are not in ascending order.
    NotAscending,
    /// A value or a cell key is in its list two times, or a column has
    /// more values than codes.
    TwoTimes,
    /// A cell, a bucket, an entry or a dim key holds nothing.
    Empty,
    /// A cell state does not agree with the rows of its cell.
    BadState,
    /// A code is not one that its column gave.
    UnknownCode,
    /// A narrow level holds a key code that the widest level does not.
    NotInWidest,
    /// A bucket start is not on an edge of its width, is out of range, or
    /// is before the horizon.
    BadBucket,
    /// A horizon is not on an edge of the next wider width.
    BadHorizon,
    /// A null is where the store never keeps one.
    BadNull,
    /// The encoding is of views other than those of the spec.
    OtherSpec,
    /// The check does not agree with the bytes.
    CheckFails,
    /// Bytes or pieces follow the end of the store.
    AfterEnd,
}

impl fmt::Display for Problem {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Problem::EndsEarly => "the pieces stop before the store does",
            Problem::EmptyPiece => "a piece has no bytes",
            Problem::RecordCrossesPiece => "a record continues past the end of its piece",
            Problem::UnknownTag => "a tag or a flag is not one that the encoding uses",
            Problem::NotUtf8 => "a text is not UTF-8",
            Problem::NotAscending => "values, keys or bucket starts are not in ascending order",
            Problem::TwoTimes => "a value or a cell key is in its list two times",
            Problem::Empty => "a cell, a bucket, an entry or a dim key holds nothing",
            Problem::BadState => "a cell state does not agree with the rows of its cell",
            Problem::UnknownCode => "a code is not one that its column gave",
            Problem::NotInWidest => "a narrow level holds a code that the widest level does not",
            Problem::BadBucket => "a bucket start is not on its width, or is before the horizon",
            Problem::BadHorizon => "a horizon is not on an edge of the next wider width",
            Problem::BadNull => "a null is where the store never keeps one",
            Problem::OtherSpec => "the encoding is of other views than the spec",
            Problem::CheckFails => "the check does not agree with the bytes",
            Problem::AfterEnd => "bytes or pieces follow the end of the store",
        })
    }
}

/// Why [`crate::Store::encode`] stopped.
// Generic over the error of the caller's `put`, so that the caller gets
// its own error back, such as the write error of the save file.
#[derive(Debug, PartialEq, Eq)]
pub enum EncodeError<PutError> {
    /// `put` failed with this error.
    Put(PutError),
    /// One record is longer than a piece can be.
    RecordTooLong { bytes: usize },
}

impl<PutError: fmt::Display> fmt::Display for EncodeError<PutError> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            EncodeError::Put(error) => write!(formatter, "cannot write a piece: {error}"),
            EncodeError::RecordTooLong { bytes } => {
                write!(
                    formatter,
                    "a record of {bytes} bytes is longer than a piece"
                )
            }
        }
    }
}

/// Why [`crate::Store::decode`] gave no store.
// Generic over the error of the pieces, as [`EncodeError`] is.
#[derive(Debug, PartialEq, Eq)]
pub enum DecodeError<SourceError> {
    /// The source of the pieces failed with this error.
    Source(SourceError),
    /// The bytes are not the encoding of a store of the spec. `offset`
    /// counts the bytes of all pieces before the problem.
    Invalid { offset: u64, problem: Problem },
}

impl<SourceError: fmt::Display> fmt::Display for DecodeError<SourceError> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            DecodeError::Source(error) => write!(formatter, "cannot read a piece: {error}"),
            DecodeError::Invalid { offset, problem } => {
                write!(
                    formatter,
                    "the encoding is not correct at byte {offset}: {problem}"
                )
            }
        }
    }
}

/// Why the writer stopped: `put` failed, or a record is too long.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Stop {
    Put,
    RecordTooLong(usize),
}

/// A problem and where the reader found it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Fault {
    pub(crate) offset: u64,
    pub(crate) problem: Problem,
}

/// A check of a stream of bytes, a block of 64 bytes at a time, however
/// the stream is cut. Each word of 8 bytes in a block goes to a lane of
/// its own, so the lanes do not wait for each other.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Check {
    lanes: [u64; LANES],
    /// The bytes of a block that is not full yet.
    pending: [u8; BLOCK],
    pending_length: usize,
    length: u64,
}

/// Lanes of a check, one word of a block each.
const LANES: usize = 8;
const BLOCK: usize = 8 * LANES;

/// Mixes `word` into `state` as splitmix64 mixes its state: each step is
/// a bijection, and each bit of the word reaches each bit of the state.
fn mix(state: u64, word: u64) -> u64 {
    let mut mixed = state ^ word;
    mixed = (mixed ^ (mixed >> 30)).wrapping_mul(CHECK_MULTIPLES[0]);
    mixed = (mixed ^ (mixed >> 27)).wrapping_mul(CHECK_MULTIPLES[1]);
    mixed ^ (mixed >> 31)
}

impl Check {
    pub(crate) fn new() -> Check {
        Check {
            lanes: [0; LANES],
            pending: [0; BLOCK],
            pending_length: 0,
            length: 0,
        }
    }

    pub(crate) fn update(&mut self, bytes: &[u8]) {
        self.length += bytes.len() as u64;
        let mut rest = bytes;
        if self.pending_length > 0 {
            let room = (BLOCK - self.pending_length).min(rest.len());
            let (head, tail) = rest.split_at(room);
            self.pending[self.pending_length..self.pending_length + room].copy_from_slice(head);
            self.pending_length += room;
            rest = tail;
            if self.pending_length < BLOCK {
                return;
            }
            self.fold(self.pending);
            self.pending_length = 0;
        }
        let (blocks, tail) = rest.as_chunks::<BLOCK>();
        for &block in blocks {
            self.fold(block);
        }
        self.pending[..tail.len()].copy_from_slice(tail);
        self.pending_length = tail.len();
    }

    /// Mixes each word of `block` into its lane.
    fn fold(&mut self, block: [u8; BLOCK]) {
        let (words, _) = block.as_chunks::<8>();
        for (lane, &word) in self.lanes.iter_mut().zip(words) {
            *lane = mix(*lane, u64::from_le_bytes(word));
        }
    }

    /// The check of every byte so far: each lane mixed into one word,
    /// then the length, which keeps "a" and "a\0" apart.
    pub(crate) fn finish(&self) -> u64 {
        let mut done = *self;
        let mut last = [0; BLOCK];
        last[..self.pending_length].copy_from_slice(&self.pending[..self.pending_length]);
        done.fold(last);
        let mut state = 0;
        for lane in done.lanes {
            state = mix(state, lane);
        }
        mix(state, self.length)
    }
}

/// Writes records into pieces and gives each piece to `put`.
pub(crate) struct Writer<'put> {
    // A callback and not a list of pieces, so that only one piece of a
    // large store is in memory. `dyn`, so that one copy of the code
    // serves each caller.
    put: &'put mut dyn FnMut(&[u8]) -> bool,
    piece: Vec<u8>,
    piece_max: usize,
    /// Where the record that is not ended yet starts in `piece`.
    record_start: usize,
    check: Check,
}

impl<'put> Writer<'put> {
    /// `put` gives false when it cannot take a piece.
    pub(crate) fn new(piece_max: usize, put: &'put mut dyn FnMut(&[u8]) -> bool) -> Writer<'put> {
        Writer {
            put,
            piece: Vec::new(),
            piece_max,
            record_start: 0,
            check: Check::new(),
        }
    }

    pub(crate) fn u8(&mut self, number: u8) {
        self.piece.push(number);
    }

    pub(crate) fn u32(&mut self, number: u32) {
        self.piece.extend_from_slice(&number.to_le_bytes());
    }

    pub(crate) fn u64(&mut self, number: u64) {
        self.piece.extend_from_slice(&number.to_le_bytes());
    }

    pub(crate) fn i64(&mut self, number: i64) {
        self.piece.extend_from_slice(&number.to_le_bytes());
    }

    pub(crate) fn i128(&mut self, number: i128) {
        self.piece.extend_from_slice(&number.to_le_bytes());
    }

    pub(crate) fn u128(&mut self, number: u128) {
        self.piece.extend_from_slice(&number.to_le_bytes());
    }

    /// A length or a count.
    pub(crate) fn count(&mut self, count: usize) {
        self.u64(count as u64);
    }

    /// Ends the record written since the last end. A piece that would
    /// grow past its most ends before the record.
    pub(crate) fn end_record(&mut self) -> Result<(), Stop> {
        self.cut()
    }

    /// Gives the records before the last one to `put` once the last one
    /// makes the piece too long.
    fn cut(&mut self) -> Result<(), Stop> {
        if self.piece.len() > self.piece_max {
            let record = self.piece.len() - self.record_start;
            if record > self.piece_max {
                return Err(Stop::RecordTooLong(record));
            }
            // A whole piece at a time, so the check reads long runs.
            self.check.update(&self.piece[..self.record_start]);
            if !(self.put)(&self.piece[..self.record_start]) {
                return Err(Stop::Put);
            }
            self.piece.drain(..self.record_start);
        }
        self.record_start = self.piece.len();
        Ok(())
    }

    /// Ends a record before entry `index` of a list once a record holds
    /// [`ENTRY_CHUNK`] entries.
    pub(crate) fn entry(&mut self, index: usize) -> Result<(), Stop> {
        if index > 0 && index.is_multiple_of(ENTRY_CHUNK) {
            self.end_record()?;
        }
        Ok(())
    }

    pub(crate) fn datum(&mut self, datum: &Datum) -> Result<(), Stop> {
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
                for (index, chunk) in text.as_bytes().chunks(TEXT_CHUNK).enumerate() {
                    if index > 0 {
                        self.end_record()?;
                    }
                    self.piece.extend_from_slice(chunk);
                }
            }
            Datum::Date(days) => {
                self.u8(DATE);
                self.piece.extend_from_slice(&days.to_le_bytes());
            }
            Datum::Uuid(bytes) => {
                self.u8(UUID);
                self.piece.extend_from_slice(bytes);
            }
        }
        Ok(())
    }

    /// A count of values, then each value in a record of its own.
    pub(crate) fn values(&mut self, values: &[Datum]) -> Result<(), Stop> {
        self.count(values.len());
        self.end_record()?;
        for value in values {
            self.datum(value)?;
            self.end_record()?;
        }
        Ok(())
    }

    /// The types of a table's columns, in one record.
    pub(crate) fn types(&mut self, types: &[ColumnType]) -> Result<(), Stop> {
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
        self.end_record()
    }

    /// Ends the last record with the check of each byte before it, and
    /// gives the last pieces to `put`.
    pub(crate) fn finish(mut self) -> Result<(), Stop> {
        // The bytes not given yet go into a copy: a cut folds them again.
        let mut check = self.check;
        check.update(&self.piece);
        self.u64(check.finish());
        self.cut()?;
        if !(self.put)(&self.piece) {
            return Err(Stop::Put);
        }
        Ok(())
    }
}

/// Reads records from pieces that `next` gives in order.
pub(crate) struct Reader<'next> {
    // A callback, as the writer's `put` is: one piece in memory at a time.
    next: &'next mut dyn FnMut() -> Option<Vec<u8>>,
    piece: Vec<u8>,
    at: usize,
    /// Where the record that is not ended yet starts in `piece`.
    record_start: usize,
    /// Bytes in the pieces before this one.
    before: u64,
    check: Check,
}

impl<'next> Reader<'next> {
    /// `next` gives none after the last piece.
    pub(crate) fn new(next: &'next mut dyn FnMut() -> Option<Vec<u8>>) -> Reader<'next> {
        Reader {
            next,
            piece: Vec::new(),
            at: 0,
            record_start: 0,
            before: 0,
            check: Check::new(),
        }
    }

    /// `problem` at the byte the reader is at.
    pub(crate) fn fault(&self, problem: Problem) -> Fault {
        Fault {
            offset: self.before + self.at as u64,
            problem,
        }
    }

    /// The next `length` bytes. A record starts a new piece only where
    /// the last one ended.
    fn take(&mut self, length: usize) -> Result<&[u8], Fault> {
        if length == 0 {
            return Ok(&[]);
        }
        if self.at == self.piece.len() && self.at == self.record_start {
            let Some(piece) = (self.next)() else {
                return Err(self.fault(Problem::EndsEarly));
            };
            if piece.is_empty() {
                return Err(self.fault(Problem::EmptyPiece));
            }
            // A whole piece at a time, so the check reads long runs.
            self.check.update(&self.piece);
            self.before += self.piece.len() as u64;
            self.piece = piece;
            self.at = 0;
            self.record_start = 0;
        }
        let start = self.at;
        let end = start.saturating_add(length);
        if end > self.piece.len() {
            return Err(self.fault(Problem::RecordCrossesPiece));
        }
        self.at = end;
        Ok(&self.piece[start..end])
    }

    fn array<const LENGTH: usize>(&mut self) -> Result<[u8; LENGTH], Fault> {
        // Most values lie whole in this piece, and then need no other
        // check.
        if let Some(bytes) = self.piece[self.at..].first_chunk::<LENGTH>() {
            self.at += LENGTH;
            return Ok(*bytes);
        }
        let bytes = self.take(LENGTH)?;
        let mut array = [0; LENGTH];
        array.copy_from_slice(bytes);
        Ok(array)
    }

    /// The bytes left in this piece. A count of things that each take
    /// some bytes is at most these bytes over that size in this piece.
    pub(crate) fn left(&self) -> usize {
        self.piece.len() - self.at
    }

    pub(crate) fn u8(&mut self) -> Result<u8, Fault> {
        Ok(self.array::<1>()?[0])
    }

    pub(crate) fn u32(&mut self) -> Result<u32, Fault> {
        Ok(u32::from_le_bytes(self.array()?))
    }

    pub(crate) fn u64(&mut self) -> Result<u64, Fault> {
        Ok(u64::from_le_bytes(self.array()?))
    }

    pub(crate) fn i64(&mut self) -> Result<i64, Fault> {
        Ok(i64::from_le_bytes(self.array()?))
    }

    pub(crate) fn i128(&mut self) -> Result<i128, Fault> {
        Ok(i128::from_le_bytes(self.array()?))
    }

    pub(crate) fn u128(&mut self) -> Result<u128, Fault> {
        Ok(u128::from_le_bytes(self.array()?))
    }

    /// A flag: 0 or 1.
    pub(crate) fn flag(&mut self) -> Result<bool, Fault> {
        match self.u8()? {
            0 => Ok(false),
            1 => Ok(true),
            _ => Err(self.fault(Problem::UnknownTag)),
        }
    }

    /// A length or a count. A count past `usize` reads as the largest,
    /// and the bytes end before it does.
    pub(crate) fn count(&mut self) -> Result<usize, Fault> {
        Ok(usize::try_from(self.u64()?).unwrap_or(usize::MAX))
    }

    pub(crate) fn end_record(&mut self) {
        self.record_start = self.at;
    }

    /// As [`Writer::entry`].
    pub(crate) fn entry(&mut self, index: usize) {
        if index > 0 && index.is_multiple_of(ENTRY_CHUNK) {
            self.end_record();
        }
    }

    pub(crate) fn datum(&mut self) -> Result<Datum, Fault> {
        let datum = match self.u8()? {
            NULL => Datum::Null,
            BOOL => Datum::Bool(self.flag()?),
            INT => Datum::Int(self.i64()?),
            TEXT => Datum::Text(self.text()?),
            DATE => Datum::Date(i32::from_le_bytes(self.array()?)),
            UUID => Datum::Uuid(self.array()?),
            _ => return Err(self.fault(Problem::UnknownTag)),
        };
        Ok(datum)
    }

    /// Text that can continue in the next records. The bytes grow only as
    /// they come, so a false length allocates nothing.
    fn text(&mut self) -> Result<Arc<str>, Fault> {
        let mut left = self.count()?;
        if left <= TEXT_CHUNK {
            let slice = self.take(left)?;
            let Ok(text) = std::str::from_utf8(slice) else {
                return Err(self.fault(Problem::NotUtf8));
            };
            return Ok(Arc::from(text));
        }
        let mut bytes = Vec::new();
        loop {
            let length = left.min(TEXT_CHUNK);
            bytes.extend_from_slice(self.take(length)?);
            left -= length;
            if left == 0 {
                break;
            }
            self.end_record();
        }
        let Ok(text) = String::from_utf8(bytes) else {
            return Err(self.fault(Problem::NotUtf8));
        };
        Ok(text.into())
    }

    /// As [`Writer::values`].
    pub(crate) fn values(&mut self) -> Result<Vec<Datum>, Fault> {
        // Bound the first reservation so a false count allocates little before
        // reading bytes; larger lists grow as real datums arrive.
        const INITIAL_CAP: usize = 128;
        let count = self.count()?;
        self.end_record();
        let mut values = Vec::with_capacity(count.min(self.left()).min(INITIAL_CAP));
        for _ in 0..count {
            values.push(self.datum()?);
            self.end_record();
        }
        Ok(values)
    }

    /// As [`Writer::types`].
    pub(crate) fn types(&mut self) -> Result<Vec<ColumnType>, Fault> {
        const INITIAL_CAP: usize = 256;
        let count = self.count()?;
        let mut types = Vec::with_capacity(count.min(self.left()).min(INITIAL_CAP));
        for _ in 0..count {
            let column_type = match self.u8()? {
                TYPE_INT => ColumnType::Int,
                TYPE_NUMERIC => {
                    let scale = self.u32()?;
                    if scale > MAX_SCALE {
                        return Err(self.fault(Problem::UnknownTag));
                    }
                    ColumnType::Numeric { scale }
                }
                TYPE_BOOL => ColumnType::Bool,
                TYPE_TEXT => ColumnType::Text,
                TYPE_TIME => ColumnType::Time {
                    zoned: self.flag()?,
                },
                TYPE_DATE => ColumnType::Date,
                TYPE_UUID => ColumnType::Uuid,
                _ => return Err(self.fault(Problem::UnknownTag)),
            };
            types.push(column_type);
        }
        self.end_record();
        Ok(types)
    }

    /// Reads the check, and finds no byte and no piece after it.
    pub(crate) fn finish(mut self) -> Result<(), Fault> {
        // A copy, as for the writer: the next piece folds this one again.
        let mut check = self.check;
        check.update(&self.piece[..self.at]);
        let expected = check.finish();
        if self.u64()? != expected {
            return Err(self.fault(Problem::CheckFails));
        }
        if self.at != self.piece.len() || (self.next)().is_some() {
            return Err(self.fault(Problem::AfterEnd));
        }
        Ok(())
    }
}
