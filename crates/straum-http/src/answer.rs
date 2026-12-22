//! Writes an answer from the app for a client: `write` as JSON for
//! programs, `table` as plain text for people. `routes.rs` calls
//! `range_errors` on the bounds an ask writes before asking the app, then
//! calls one of the two writers on the app's answer.
//!
//! ```json
//! {
//!   "as_of": "2024-01-31T22:59:59.123456Z",
//!   "rows": [
//!     {"bucket": "2024-01-01T00:00:00Z", "pickup.borough": "Bronx",
//!      "trips": 412, "fare": 6234.50, "fare_avg": 15.1323}
//!   ]
//! }
//! ```
//!
//! - `as_of`: every commit made before it, by Straum's clock, is in the
//!   answer.
//! - `rows`: one object per group, keyed by the names the ask selected.
//! - Time keys are RFC 3339 in UTC; over a `timestamp` column, which has no
//!   zone, they are the wall clock reading with a `Z`. Numeric values are
//!   exact decimals in their column's scale; avg is rounded half to even
//!   at four places past it, with trailing zeros dropped.
//!
//! The LSN the answer reflects goes in the `Straum-LSN` header: a caller
//! can't wait for one yet, so it is there for debugging.
//!
//! For people, the same answer as a table in plain text:
//!
//! ```text
//! bucket               | pickup.borough | trips |    fare
//! ---------------------+----------------+-------+--------
//! 2024-01-01T00:00:00Z | Bronx          |   412 | 6234.50
//! 1 row, as of 2024-01-31T22:59:59.123456Z
//! ```

use std::fmt::{self, Write as _};
use std::time::SystemTime;

use jiff::Timestamp;
use straum_app::Answered;
use straum_domain::{
    AnswerColumn, AnswerRow, Ask, Cut, Datum, Value, format_date, format_uuid, push_decimal,
    push_wide_decimal,
};

use crate::json::{push_quoted, quoted};
use crate::time::{rfc3339_of, rfc3339_or_unix_second};

/// How far an ask's range stays clear of the earliest time jiff can write,
/// so a time key that starts up to a month before it still prints.
const LOOK_BACK_SECONDS: i64 = 32 * 86_400;

/// Places past a column's scale that avg keeps.
const AVG_PLACES: u32 = 4;

/// Which end of an ask's range.
#[derive(Debug, Clone, Copy)]
enum RangeEnd {
    Start,
    End,
}

/// An end of an ask's range that jiff could not write as a time.
#[derive(Debug)]
pub(crate) struct RangeError {
    end: RangeEnd,
    at_seconds: i64,
}

impl fmt::Display for RangeError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let end = match self.end {
            RangeEnd::Start => "start",
            RangeEnd::End => "end",
        };
        write!(
            formatter,
            "range {end} {} is not between {} and {}",
            self.at_seconds,
            earliest_seconds(),
            latest_seconds()
        )
    }
}

fn earliest_seconds() -> i64 {
    Timestamp::MIN.as_second() + LOOK_BACK_SECONDS
}

fn latest_seconds() -> i64 {
    Timestamp::MAX.as_second()
}

/// The bounds an ask writes that jiff could not write as a time; an open
/// end has none to check.
pub(crate) fn range_errors(ask: &Ask) -> Vec<RangeError> {
    let writable = earliest_seconds()..=latest_seconds();
    let mut errors = Vec::new();
    for (end, bound) in [(RangeEnd::Start, ask.from), (RangeEnd::End, ask.to)] {
        let Some(at_seconds) = bound else {
            continue;
        };
        if !writable.contains(&at_seconds) {
            errors.push(RangeError { end, at_seconds });
        }
    }
    errors
}

/// A time key that RFC 3339 can't write: PostgreSQL keeps times past the
/// year 9999, and an open end of an ask reads them.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct UnwritableTime {
    pub(crate) seconds: i64,
}

impl fmt::Display for UnwritableTime {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "the answer has the time key {}, which is not between the years -9999 and 9999; \
             give a range inside those years",
            self.seconds
        )
    }
}

/// Refuses an answer that has a time key that jiff can't write, so that
/// no writer makes up a text for it.
pub(crate) fn writable_times(answered: &Answered) -> Result<(), UnwritableTime> {
    let answer = &answered.answer;
    let writable = Timestamp::MIN.as_second()..=Timestamp::MAX.as_second();
    for (index, column) in answer.columns.iter().enumerate() {
        if !column.is_time {
            continue;
        }
        for row in &answer.rows {
            if let Datum::Int(seconds) = row.keys[index]
                && !writable.contains(&seconds)
            {
                return Err(UnwritableTime { seconds });
            }
        }
    }
    Ok(())
}

/// The most bytes the JSON writer reserves ahead of the rows: past it the
/// body grows by doubling.
const MAX_RESERVE: usize = 64 << 20;

/// An answer past the bytes that one answer may hold. The writer stops at
/// the first row past them, so `written` is a lower bound of the whole.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct TooBig {
    pub(crate) written: usize,
    pub(crate) max_bytes: usize,
}

impl fmt::Display for TooBig {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let TooBig { written, max_bytes } = self;
        write!(
            formatter,
            "the answer has at least {written} bytes, past the {max_bytes} that one answer may hold; \
             narrow the ask: a shorter range, fewer keys or a filter"
        )
    }
}

/// Why a writer stopped before the end of an answer.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Stopped {
    /// The answer passes the bytes one answer may hold: no retry fits it.
    TooBig(TooBig),
    /// Other answers hold the bytes this one needs, `needs` at least: a
    /// retry may fit it.
    NoBytes { needs: usize },
}

impl From<TooBig> for Stopped {
    fn from(error: TooBig) -> Stopped {
        Stopped::TooBig(error)
    }
}

/// Says that the body now holds `bytes`, and refuses when they are not free.
// Generic: the caller's reservation and the tests' free memory are closures.
fn holds(hold: &mut impl FnMut(usize) -> bool, bytes: usize) -> Result<(), Stopped> {
    if hold(bytes) {
        return Ok(());
    }
    Err(Stopped::NoBytes { needs: bytes })
}

/// Refuses an answer of which `written` bytes pass `max_bytes`.
pub(crate) fn within(written: usize, max_bytes: usize) -> Result<(), TooBig> {
    if written > max_bytes {
        return Err(TooBig { written, max_bytes });
    }
    Ok(())
}

/// The answer as a JSON body, ending in a newline as `--json` prints
/// it; the LSN is the caller's to send. Past `max_bytes` it stops at
/// the row that passed them. The body tells `hold` how many bytes it
/// holds as it grows, and the writer stops at the first row for which
/// `hold` says they are not free. A body holds its written bytes, which
/// is the memory it takes, but for the copy that growing makes: a body
/// that grows by doubling may take twice its bytes while it is copied.
// Generic: the caller's reservation and the tests' free memory are closures.
pub(crate) fn write(
    answered: &Answered,
    max_bytes: usize,
    hold: &mut impl FnMut(usize) -> bool,
) -> Result<Vec<u8>, Stopped> {
    let mut out = String::new();
    write_open(&mut out, answered, max_bytes, hold, &mut |_, _| {})?;
    out.push_str("}\n");
    within(out.len(), max_bytes)?;
    holds(hold, out.len())?;
    Ok(out.into_bytes())
}

/// The answer as [`write`] writes it, at the end of `out`, but open
/// after its rows: `{"as_of":"...","rows":[...]`. The caller adds the
/// `}`, and checks the bytes of what it adds. `each_row` receives each
/// row and its JSON as written.
// Generic: the caller's reservation and the tests' free memory are
// closures, and so is what a subscription keeps of each row.
pub(crate) fn write_open(
    out: &mut String,
    answered: &Answered,
    max_bytes: usize,
    hold: &mut impl FnMut(usize) -> bool,
    each_row: &mut impl FnMut(&AnswerRow, &str),
) -> Result<(), Stopped> {
    let Answered { answer, as_of, .. } = answered;
    let mut rows = RowWriter::new(&answer.columns);
    out.push_str("{\"as_of\":");
    out.push_str(&quoted(&as_of_text(*as_of)));
    out.push_str(",\"rows\":[");
    for (row_index, row) in answer.rows.iter().enumerate() {
        if row_index > 0 {
            out.push(',');
        }
        let start = out.len();
        rows.push_row(out, row);
        each_row(row, &out[start..]);
        within(out.len(), max_bytes)?;
        if row_index == 0 {
            // The rows to come, at about the first one's length: growing
            // by doubling copies the answer written so far each time. At
            // most `MAX_RESERVE`: one long first row is no measure of the
            // rest, and a 200 MB key times a million rows aborted.
            let rows_to_come = (out.len() - start + 1)
                .saturating_mul(answer.rows.len() - 1)
                .saturating_add(3);
            out.reserve(rows_to_come.min(MAX_RESERVE).min(max_bytes));
        }
        // The bytes written, not the capacity: the system gives a page only
        // when it is written, so reserved space costs no memory.
        holds(hold, out.len())?;
    }
    out.push(']');
    Ok(())
}

/// Writes the rows of one answer as JSON objects, one at a time, each
/// value under the quoted name of its column.
pub(crate) struct RowWriter {
    columns: Vec<AnswerColumn>,
    /// Pre-baked `"col":` for column 0 and `,"col":` for later columns.
    prefixes: Vec<String>,
    last_time: LastTime,
}

impl RowWriter {
    pub(crate) fn new(columns: &[AnswerColumn]) -> RowWriter {
        let mut prefixes = Vec::with_capacity(columns.len());
        for (index, column) in columns.iter().enumerate() {
            let mut prefix = String::with_capacity(column.name.len() + 4);
            if index > 0 {
                prefix.push(',');
            }
            push_quoted(&mut prefix, &column.name);
            prefix.push(':');
            prefixes.push(prefix);
        }
        RowWriter {
            columns: columns.to_vec(),
            prefixes,
            last_time: LastTime::default(),
        }
    }

    /// One row as an object, as an answer writes it.
    pub(crate) fn push_row(&mut self, out: &mut String, row: &AnswerRow) {
        push_row_json(out, &self.prefixes, &self.columns, row, &mut self.last_time);
    }

    /// The row key of a row as an object: its key values alone.
    pub(crate) fn push_key(&mut self, out: &mut String, keys: &[Datum]) {
        out.push('{');
        for (index, key) in keys.iter().enumerate() {
            out.push_str(&self.prefixes[index]);
            push_key_json(out, &self.columns[index], key, &mut self.last_time);
        }
        out.push('}');
    }
}

/// The time key written last, quoted: the rows of a bucket follow one
/// another, so most rows write the time the one before did.
#[derive(Default)]
struct LastTime {
    seconds: Option<i64>,
    quoted: String,
}

/// One row as an object: the keys first, then the measures, each under
/// its column's quoted name.
fn push_row_json(
    out: &mut String,
    prefixes: &[String],
    columns: &[AnswerColumn],
    row: &AnswerRow,
    last_time: &mut LastTime,
) {
    out.push('{');
    for (index, key) in row.keys.iter().enumerate() {
        out.push_str(&prefixes[index]);
        push_key_json(out, &columns[index], key, last_time);
    }
    let key_count = row.keys.len();
    for (offset, value) in row.values.iter().enumerate() {
        let index = key_count + offset;
        out.push_str(&prefixes[index]);
        push_value_json(out, value, columns[index].scale);
    }
    out.push('}');
}

fn push_key_json(out: &mut String, column: &AnswerColumn, key: &Datum, last_time: &mut LastTime) {
    match key {
        &Datum::Int(seconds) if column.is_time => {
            if last_time.seconds != Some(seconds) {
                last_time.quoted = quoted(&rfc3339_or_unix_second(seconds));
                last_time.seconds = Some(seconds);
            }
            out.push_str(&last_time.quoted);
        }
        key => push_datum_json(out, key, column.scale),
    }
}

pub(crate) fn as_of_text(as_of: SystemTime) -> String {
    match rfc3339_of(as_of) {
        Some(text) => text,
        // Past jiff's year 9999, which only a broken clock gives; 1970 is
        // still a true lower bound.
        None => "1970-01-01T00:00:00Z".to_owned(),
    }
}

/// Numbers line up on the right, as their digits do.
#[derive(Clone, Copy)]
enum Align {
    Left,
    Right,
}

/// One cell of the text table, before it is padded to its column.
struct Cell {
    text: String,
    align: Align,
}

/// The answer as a table: the names, a rule, a line per row, then the
/// row count and `as_of`. Values print as in the JSON, text without its
/// quotes. An answer cut to a window says how many rows there are and
/// from which row it starts. Past `max_bytes` it stops at the row that
/// passed them: each cell is in the table as a `Cell` and its text, and
/// both count.
/// `hold` is told the bytes held, as for [`write`].
// Generic: the caller's reservation and the tests' free memory are closures.
pub(crate) fn table(
    answered: &Answered,
    max_bytes: usize,
    hold: &mut impl FnMut(usize) -> bool,
) -> Result<String, Stopped> {
    let Answered {
        answer, as_of, cut, ..
    } = answered;
    let mut lines = vec![name_cells(&answer.columns)];
    let mut cell_bytes = 0;
    for row in &answer.rows {
        let cells = row_cells(&answer.columns, row);
        for cell in &cells {
            cell_bytes += size_of::<Cell>() + cell.text.len();
        }
        within(cell_bytes, max_bytes)?;
        holds(hold, cell_bytes)?;
        lines.push(cells);
    }
    let widths = column_widths(&lines);

    let mut out = String::new();
    for (line_index, line) in lines.iter().enumerate() {
        // The bytes are checked before the line is built, so one wide cell
        // makes no copy of a line that the limit refuses.
        let mut needs = line_bytes(line, &widths);
        if line_index == 0 {
            needs += widths.iter().sum::<usize>() + 3 * widths.len().saturating_sub(1) + 1;
        }
        within(out.len() + needs, max_bytes)?;
        // The cells stay until the table is written.
        holds(hold, cell_bytes + out.len() + needs)?;
        out.push_str(&table_line(line, &widths));
        if line_index == 0 {
            out.push_str(&rule(&widths));
        }
    }
    let rows = row_count(*cut);
    let _ = writeln!(out, "{rows}, as of {}", as_of_text(*as_of));
    within(out.len(), max_bytes)?;
    holds(hold, cell_bytes + out.len())?;
    Ok(out)
}

fn name_cells(columns: &[AnswerColumn]) -> Vec<Cell> {
    let mut cells = Vec::with_capacity(columns.len());
    for column in columns {
        cells.push(Cell {
            text: column.name.clone(),
            align: Align::Left,
        });
    }
    cells
}

fn row_cells(columns: &[AnswerColumn], row: &AnswerRow) -> Vec<Cell> {
    let mut cells = Vec::with_capacity(columns.len());
    for (index, key) in row.keys.iter().enumerate() {
        cells.push(key_cell(&columns[index], key));
    }
    let key_count = row.keys.len();
    for (offset, value) in row.values.iter().enumerate() {
        cells.push(value_cell(&columns[key_count + offset], value));
    }
    cells
}

fn key_cell(column: &AnswerColumn, key: &Datum) -> Cell {
    let text = match key {
        &Datum::Int(seconds) if column.is_time => rfc3339_or_unix_second(seconds),
        Datum::Text(text) => escaped(text),
        Datum::Date(days) => format_date(*days),
        Datum::Uuid(bytes) => format_uuid(bytes),
        key => datum_json(key, column.scale),
    };
    let align = match key {
        Datum::Int(_) if !column.is_time => Align::Right,
        _ => Align::Left,
    };
    Cell { text, align }
}

/// What a text `null` shows as, so it differs from a null: a backslash in
/// text shows as two, so no other text shows as this.
const NULL_TEXT: &str = "\\null";

/// Text as a cell shows it: a backslash, each control character and each
/// text mark as JSON writes them, `\\`, `\n` or `\u001b`, so data can't
/// break a line of the table or reach the terminal as an escape
/// sequence; the text `null` as [`NULL_TEXT`]. A text mark is a direction
/// mark, an embedding, an isolate, or a line or paragraph separator.
fn escaped(text: &str) -> String {
    if text == "null" {
        return NULL_TEXT.to_owned();
    }
    let mut out = String::with_capacity(text.len());
    for character in text.chars() {
        match character {
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            control if control.is_control() || is_text_mark(control) => {
                let _ = write!(out, "\\u{:04x}", u32::from(control));
            }
            other => out.push(other),
        }
    }
    out
}

/// A character that turns the text around it, or ends a line, though it
/// is not a control character: a direction mark, a line or paragraph
/// separator, an embedding or an isolate.
fn is_text_mark(character: char) -> bool {
    matches!(
        character,
        '\u{200e}' | '\u{200f}' | '\u{2028}' | '\u{2029}'
            | '\u{202a}'..='\u{202e}'
            | '\u{2066}'..='\u{2069}'
    )
}

fn value_cell(column: &AnswerColumn, value: &Value) -> Cell {
    let align = match value {
        Value::Int(_) | Value::Avg { .. } | Value::Wide(_) => Align::Right,
        Value::Null | Value::Bool(_) => Align::Left,
    };
    Cell {
        text: value_json(value, column.scale),
        align,
    }
}

/// The widest cell of each column, in characters. The first line holds
/// the names, so it has every column.
fn column_widths(lines: &[Vec<Cell>]) -> Vec<usize> {
    let mut widths = vec![0; lines[0].len()];
    for line in lines {
        for (index, cell) in line.iter().enumerate() {
            widths[index] = widths[index].max(cell.text.chars().count());
        }
    }
    widths
}

fn table_line(line: &[Cell], widths: &[usize]) -> String {
    let mut cells = Vec::with_capacity(line.len());
    for (index, cell) in line.iter().enumerate() {
        cells.push(padded(cell, widths[index]));
    }
    format!("{}\n", cells.join(" | ").trim_end())
}

/// The bytes of `table_line(line, widths)`.
fn line_bytes(line: &[Cell], widths: &[usize]) -> usize {
    let mut bytes = 3 * line.len().saturating_sub(1) + 1;
    for (index, cell) in line.iter().enumerate() {
        bytes += cell.text.len() + widths[index] - cell.text.chars().count();
    }
    // The last cell loses its padding when the line is trimmed, and with
    // no text it loses the space of the separator too.
    let last = &line[line.len() - 1];
    if matches!(last.align, Align::Left) {
        bytes -= widths[line.len() - 1] - last.text.chars().count();
        if last.text.is_empty() && line.len() > 1 {
            bytes -= 1;
        }
    }
    bytes
}

fn padded(cell: &Cell, width: usize) -> String {
    let text = &cell.text;
    // A format width stops at u16::MAX; a cell can be longer.
    let pad = " ".repeat(width.saturating_sub(text.chars().count()));
    match cell.align {
        Align::Left => format!("{text}{pad}"),
        Align::Right => format!("{pad}{text}"),
    }
}

fn rule(widths: &[usize]) -> String {
    let mut dashes = Vec::with_capacity(widths.len());
    for width in widths {
        dashes.push("-".repeat(*width));
    }
    format!("{}\n", dashes.join("-+-"))
}

fn row_count(cut: Cut) -> String {
    let Cut {
        first,
        count,
        total,
    } = cut;
    let noun = if total == 1 { "row" } else { "rows" };
    if count == total {
        return format!("{total} {noun}");
    }
    if first == 0 {
        return format!("{count} of {total} {noun}");
    }
    format!("{count} of {total} {noun} from row {first}")
}

fn datum_json(datum: &Datum, scale: u32) -> String {
    let mut text = String::new();
    push_datum_json(&mut text, datum, scale);
    text
}

fn push_datum_json(out: &mut String, datum: &Datum, scale: u32) {
    match datum {
        Datum::Null => out.push_str("null"),
        Datum::Bool(true) => out.push_str("true"),
        Datum::Bool(false) => out.push_str("false"),
        Datum::Int(integer) => push_decimal(out, i128::from(*integer), scale),
        Datum::Text(text) => push_quoted(out, text),
        Datum::Date(days) => {
            out.push('"');
            out.push_str(&format_date(*days));
            out.push('"');
        }
        Datum::Uuid(bytes) => {
            out.push('"');
            push_uuid(out, bytes);
            out.push('"');
        }
    }
}

fn push_uuid(out: &mut String, bytes: &[u8; 16]) {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut buffer = [0u8; 36];
    let mut cursor = 0;
    for (index, &byte) in bytes.iter().enumerate() {
        if matches!(index, 4 | 6 | 8 | 10) {
            buffer[cursor] = b'-';
            cursor += 1;
        }
        buffer[cursor] = HEX[(byte >> 4) as usize];
        buffer[cursor + 1] = HEX[(byte & 0x0f) as usize];
        cursor += 2;
    }
    out.push_str(std::str::from_utf8(&buffer).expect("ASCII UUID"));
}

fn value_json(value: &Value, scale: u32) -> String {
    let mut text = String::new();
    push_value_json(&mut text, value, scale);
    text
}

fn push_value_json(out: &mut String, value: &Value, scale: u32) {
    match value {
        Value::Null => out.push_str("null"),
        Value::Int(integer) => push_decimal(out, *integer, scale),
        Value::Wide(units) => push_wide_decimal(out, *units, scale),
        Value::Bool(true) => out.push_str("true"),
        Value::Bool(false) => out.push_str("false"),
        Value::Avg { sum, count } => {
            push_decimal(out, avg(*sum, *count), scale + AVG_PLACES);
            // An average is only as long as it needs to be: every trailing
            // zero goes, those of the column's own scale too. AVG_PLACES
            // puts a point in every average, so the zeros end at it.
            while out.ends_with('0') {
                out.pop();
            }
            if out.ends_with('.') {
                out.pop();
            }
        }
    }
}

/// `sum / count` in units of `10^-AVG_PLACES` of the sum's, rounded half to
/// even. The whole part is an average of `i64`s, so it fits with room for
/// the places.
fn avg(sum: i128, count: u64) -> i128 {
    const SHIFT_U64: u64 = 10u64.pow(AVG_PLACES);
    // Bounds every intermediate u64 operation (`r * SHIFT`, `q * SHIFT + tail + 1`,
    // and `rest * 2`) strictly below `u64::MAX`.
    const FAST_MAX: u64 = (u64::MAX - SHIFT_U64) / SHIFT_U64;

    let negative = sum < 0;
    let abs_sum = sum.unsigned_abs();
    if abs_sum <= u128::from(FAST_MAX) && count <= FAST_MAX {
        let fast_sum = u64::try_from(abs_sum).expect("bounded by FAST_MAX");
        let tail = fast_sum % count * SHIFT_U64;
        let mut units = fast_sum / count * SHIFT_U64 + tail / count;
        let twice_rest = tail % count * 2;
        if twice_rest > count || (twice_rest == count && units % 2 == 1) {
            units += 1;
        }
        let units = i128::from(units);
        return if negative { -units } else { units };
    }
    avg_wide(abs_sum, count, negative)
}

/// `u128` fallback for sums or counts past the `u64` fast path.
fn avg_wide(sum: u128, count: u64, negative: bool) -> i128 {
    let count = u128::from(count);
    let shift = 10u128.pow(AVG_PLACES);
    let tail = sum % count * shift;
    let mut units = sum / count * shift + tail / count;
    // Doubled, what is left over compares with half of count without
    // dividing, which would round the half away.
    let twice_rest = tail % count * 2;
    if twice_rest > count || (twice_rest == count && units % 2 == 1) {
        units += 1;
    }
    let units = i128::try_from(units).expect("an average of i64s");
    if negative { -units } else { units }
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, UNIX_EPOCH};

    use straum_app::Lsn;
    use straum_domain::{Answer, Start, U256, Window};

    use super::*;

    #[test]
    fn writes_values() {
        let mut out = String::new();
        for (datum, scale) in [
            (Datum::Null, 0),
            (Datum::Bool(true), 0),
            (Datum::Bool(false), 0),
            (Datum::Int(-15), 1),
            (Datum::Text("a\"b".into()), 0),
            (Datum::Date(8_780), 0),
            (Datum::Date(i32::MAX), 0),
            (Datum::Uuid([0xab; 16]), 0),
        ] {
            out.push_str(&datum_json(&datum, scale));
            out.push(' ');
        }
        for (value, scale) in [
            (Value::Null, 2),
            (Value::Int(7), 2),
            (Value::Avg { sum: 15, count: 4 }, 1),
            (Value::Bool(true), 0),
            (Value::Bool(false), 0),
            (Value::Wide(U256::product(10u128.pow(38), 10)), 8),
        ] {
            out.push_str(&value_json(&value, scale));
            out.push(' ');
        }
        assert_eq!(
            out,
            "null true false -1.5 \"a\\\"b\" \"2024-01-15\" \"infinity\" \
             \"abababab-abab-abab-abab-abababababab\" null 0.07 0.375 true false \
             10000000000000000000000000000000.00000000 "
        );
    }

    #[test]
    fn push_key_json_writes_all_datum_variants() {
        let uuid = [
            0xa0, 0xee, 0xbc, 0x99, 0x9c, 0x0b, 0x4e, 0xf8, 0xbb, 0x6d, 0x6b, 0xb9, 0xbd, 0x38,
            0x0a, 0x11,
        ];
        let cases = [
            (column("k", 0, false), Datum::Null, "null"),
            (column("k", 0, false), Datum::Bool(true), "true"),
            (column("k", 0, false), Datum::Bool(false), "false"),
            (column("k", 0, false), Datum::Int(42), "42"),
            (column("k", 2, false), Datum::Int(-125), "-1.25"),
            (
                column("t", 0, true),
                Datum::Int(0),
                "\"1970-01-01T00:00:00Z\"",
            ),
            (
                column("k", 0, false),
                Datum::Text("a\"b\\c\n\u{1}ø".into()),
                "\"a\\\"b\\\\c\\n\\u0001ø\"",
            ),
            (column("k", 0, false), Datum::Date(8_780), "\"2024-01-15\""),
            (
                column("k", 0, false),
                Datum::Date(-746_480),
                "\"0045-03-17 BC\"",
            ),
            (column("k", 0, false), Datum::Date(i32::MAX), "\"infinity\""),
            (
                column("k", 0, false),
                Datum::Date(i32::MIN),
                "\"-infinity\"",
            ),
            (
                column("k", 0, false),
                Datum::Uuid(uuid),
                "\"a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11\"",
            ),
        ];
        let mut last_time = LastTime::default();
        for (col, key, expected) in cases {
            let mut out = String::new();
            push_key_json(&mut out, &col, &key, &mut last_time);
            assert_eq!(out, expected);
        }
    }

    fn column(name: &str, scale: u32, is_time: bool) -> AnswerColumn {
        AnswerColumn {
            name: name.to_owned(),
            scale,
            is_time,
        }
    }

    fn answered(rows: Vec<AnswerRow>) -> Answered {
        let cut = Cut::whole(rows.len());
        Answered {
            answer: Answer {
                columns: vec![
                    column("bucket", 0, true),
                    column("shared", 0, false),
                    column("fare", 2, false),
                ],
                rows,
            },
            cut,
            applied: Lsn(0),
            as_of: UNIX_EPOCH,
        }
    }

    /// A long first row reserves no more than [`MAX_RESERVE`] for the
    /// rest: one key of a megabyte before 100,000 short rows would have
    /// reserved 100 GB.
    #[test]
    fn a_long_first_row_reserves_a_bounded_amount() {
        let long = "x".repeat(1 << 20);
        let mut rows = vec![row(Datum::Text(long.as_str().into()), Value::Int(1))];
        for _ in 0..100_000 {
            rows.push(row(Datum::Bool(true), Value::Int(1)));
        }
        let body = whole_json(&answered(rows));
        assert!(body.len() > long.len() && body.capacity() < 2 * MAX_RESERVE);
        let short = whole_json(&answered(vec![row(Datum::Bool(true), Value::Int(1))]));
        assert!(short.ends_with(b"]}\n"));
    }

    /// Memory with no limit: every byte is free.
    fn free(_: usize) -> bool {
        true
    }

    /// The answer as JSON with no limit on its bytes.
    fn whole_json(answered: &Answered) -> Vec<u8> {
        write(answered, usize::MAX, &mut free).unwrap()
    }

    /// The answer as a table with no limit on its bytes.
    fn whole_table(answered: &Answered) -> String {
        table(answered, usize::MAX, &mut free).unwrap()
    }

    /// A writer stops at the first row past the bytes one answer may hold.
    /// Before, 100,000 rows of a 3 KB key built 300 MB, then got 400.
    #[test]
    fn a_writer_stops_at_the_first_row_past_the_byte_limit() {
        let key = "x".repeat(3_000);
        let mut rows = Vec::new();
        for _ in 0..1_000 {
            rows.push(row(Datum::Text(key.as_str().into()), Value::Int(1)));
        }
        let answered = answered(rows);
        let max_bytes = 10_000;
        let Err(Stopped::TooBig(json)) = write(&answered, max_bytes, &mut free) else {
            panic!("the JSON writer passed the limit");
        };
        let Err(Stopped::TooBig(text)) = table(&answered, max_bytes, &mut free) else {
            panic!("the table writer passed the limit");
        };
        assert_eq!(json.max_bytes, max_bytes);
        assert!(json.written > max_bytes, "{json}");
        // The whole body is about 3 MB: the writer stopped one row past.
        assert!(json.written < max_bytes + 2 * key.len(), "{json}");
        // The table stops while it collects the cells, before it pads a
        // line: at the first row whose cells pass the limit.
        let row_bytes =
            3 * size_of::<Cell>() + key.len() + "1970-01-02T00:00:00Z".len() + "0.01".len();
        let rows_kept = max_bytes / row_bytes + 1;
        assert_eq!(
            text,
            TooBig {
                written: row_bytes * rows_kept,
                max_bytes
            }
        );
    }

    /// One wide cell pads every line of its column, so a table can pass
    /// the limit while its cells do not: it stops at that line, one line
    /// past the limit at most. A table of one row is refused with the bytes
    /// of the line that it would build, not after the line: the cells fit
    /// in 5,000 bytes, the header and its rule, each as wide as the cell,
    /// do not.
    #[test]
    fn a_table_stops_at_the_first_line_past_the_byte_limit() {
        let wide = "x".repeat(3_000);
        // Each case: the null rows after the wide row, the limit, and how
        // far past the limit the table may go.
        for (null_rows, max_bytes, slack) in [(1_000, 50_000, 2 * wide.len()), (0, 5_000, 5_000)] {
            let mut rows = vec![row(Datum::Text(wide.as_str().into()), Value::Int(1))];
            rows.extend((0..null_rows).map(|_| row(Datum::Null, Value::Int(1))));
            let Err(Stopped::TooBig(too_big)) = table(&answered(rows), max_bytes, &mut free) else {
                panic!("{null_rows} null rows: the table writer passed the limit");
            };
            let label = format!("{null_rows} null rows: {too_big}");
            assert!(too_big.written > max_bytes, "{label}");
            assert!(too_big.written < max_bytes + slack, "{label}");
        }
    }

    /// The bytes of a line are known before the line is built, with the
    /// padding of wide characters and of a last cell that is trimmed.
    #[test]
    fn a_line_says_its_bytes_before_it_is_built() {
        let cell = |text: &str, align| Cell {
            text: text.to_owned(),
            align,
        };
        let widths = [6, 4, 5];
        let lines = [
            vec![
                cell("name", Align::Left),
                cell("é", Align::Right),
                cell("ab", Align::Left),
            ],
            vec![
                cell("naïve", Align::Left),
                cell("1234", Align::Right),
                cell("x", Align::Right),
            ],
            vec![
                cell("", Align::Left),
                cell("日本", Align::Left),
                cell("", Align::Left),
            ],
        ];
        for line in &lines {
            assert_eq!(line_bytes(line, &widths), table_line(line, &widths).len());
        }
    }

    /// A cell counts its own size and its text: 1,000 short rows are cells
    /// that the text of the table does not show.
    #[test]
    fn a_table_counts_the_size_of_its_cells() {
        let rows: Vec<_> = (0..1_000)
            .map(|_| row(Datum::Bool(true), Value::Int(1)))
            .collect();
        let answered = answered(rows);
        let text = whole_table(&answered).len();
        let Err(Stopped::TooBig(_)) = table(&answered, 2 * text, &mut free) else {
            panic!("the cells of the table passed the limit");
        };
        let cells = 3_000 * size_of::<Cell>();
        assert!(table(&answered, 2 * text + cells, &mut free).is_ok());
    }

    /// A writer holds the bytes of its body as the body grows, and stops at
    /// the first row for which they are not free. Before, a body took its
    /// bytes only once it was built: at the same time, as many bodies as
    /// there are cores could each build as much as the whole budget.
    #[test]
    fn a_writer_stops_when_the_bytes_it_needs_are_not_free() {
        let key = "x".repeat(3_000);
        // A short first row reserves little, so the body grows by doubling.
        let mut rows = vec![row(Datum::Bool(true), Value::Int(1))];
        for _ in 0..1_000 {
            rows.push(row(Datum::Text(key.as_str().into()), Value::Int(1)));
        }
        let answered = answered(rows);
        let free_bytes = 100_000;
        let mut last = 0;
        let mut hold = |bytes: usize| {
            last = bytes;
            bytes <= free_bytes
        };
        let Err(Stopped::NoBytes { needs }) = write(&answered, usize::MAX, &mut hold) else {
            panic!("the JSON writer held bytes that were not free");
        };
        // It stopped at the first row past the free bytes, long before the
        // 3 MB body was built.
        assert!(
            needs > free_bytes && needs < free_bytes + 2 * key.len(),
            "{needs}"
        );
        assert_eq!(last, needs);
        let mut hold = |bytes: usize| bytes <= free_bytes;
        let Err(Stopped::NoBytes { needs }) = table(&answered, usize::MAX, &mut hold) else {
            panic!("the table writer held bytes that were not free");
        };
        assert!(
            needs > free_bytes && needs < free_bytes + 2 * key.len(),
            "{needs}"
        );
    }

    /// What a body holds at the end is the body itself, and never more
    /// than `max_bytes`.
    #[test]
    fn a_body_ends_holding_its_own_bytes() {
        let rows = vec![
            row(Datum::Bool(true), Value::Int(123_456)),
            row(Datum::Null, Value::Null),
        ];
        let answered = answered(rows);
        let mut most = 0;
        let mut hold = |bytes: usize| {
            most = most.max(bytes);
            true
        };
        let json = write(&answered, usize::MAX, &mut hold).unwrap();
        assert_eq!(most, json.len());
        let capped = json.len() + 1;
        let mut most = 0;
        let mut hold = |bytes: usize| {
            most = most.max(bytes);
            true
        };
        write(&answered, capped, &mut hold).unwrap();
        assert!(most <= capped, "{most}");
    }

    /// An answer of exactly the limit is written; one byte less refuses it.
    #[test]
    fn an_answer_at_the_byte_limit_is_written() {
        let rows = vec![
            row(Datum::Bool(true), Value::Int(123_456)),
            row(Datum::Null, Value::Null),
        ];
        let answered = answered(rows);
        let json = whole_json(&answered);
        assert_eq!(write(&answered, json.len(), &mut free), Ok(json.clone()));
        assert!(write(&answered, json.len() - 1, &mut free).is_err());
        let text = whole_table(&answered);
        // The limit of a table counts each cell of a row as a `Cell` and its
        // text too, so the least limit is the larger of the two counts.
        let cells: usize = answered
            .answer
            .rows
            .iter()
            .flat_map(|row| row_cells(&answered.answer.columns, row))
            .map(|cell| size_of::<Cell>() + cell.text.len())
            .sum();
        let limit = cells.max(text.len());
        assert_eq!(table(&answered, limit, &mut free), Ok(text.clone()));
        let Err(Stopped::TooBig(refused)) = table(&answered, limit - 1, &mut free) else {
            panic!("the table writer passed the limit");
        };
        assert_eq!(
            refused.to_string(),
            format!(
                "the answer has at least {} bytes, past the {} that one answer may hold; \
                 narrow the ask: a shorter range, fewer keys or a filter",
                refused.written,
                limit - 1
            )
        );
    }

    /// A row in the second day of 1970.
    fn row(shared: Datum, fare: Value) -> AnswerRow {
        AnswerRow {
            keys: vec![Datum::Int(86_400), shared],
            values: vec![fare],
        }
    }

    #[test]
    fn writes_rows_as_json() {
        let rows = vec![
            row(Datum::Bool(true), Value::Int(123_456)),
            row(Datum::Null, Value::Null),
        ];
        let json = String::from_utf8(whole_json(&answered(rows))).unwrap();
        assert_eq!(
            json,
            concat!(
                r#"{"as_of":"1970-01-01T00:00:00Z","rows":["#,
                r#"{"bucket":"1970-01-02T00:00:00Z","shared":true,"fare":1234.56},"#,
                r#"{"bucket":"1970-01-02T00:00:00Z","shared":null,"fare":null}]}"#,
                "\n"
            )
        );
    }

    #[test]
    fn a_table_lines_numbers_up_on_the_right() {
        let rows = vec![
            row(Datum::Bool(true), Value::Int(123_456)),
            row(Datum::Null, Value::Null),
        ];
        assert_eq!(
            whole_table(&windowed(rows.clone(), first(2))),
            "\
bucket               | shared | fare
---------------------+--------+--------
1970-01-02T00:00:00Z | true   | 1234.56
1970-01-02T00:00:00Z | null   | null
2 rows, as of 1970-01-01T00:00:00Z
"
        );
        assert_eq!(
            whole_table(&windowed(rows, first(1))),
            "\
bucket               | shared | fare
---------------------+--------+--------
1970-01-02T00:00:00Z | true   | 1234.56
1 of 2 rows, as of 1970-01-01T00:00:00Z
"
        );
    }

    #[test]
    fn a_table_writes_a_cell_past_the_widest_format_width() {
        let long = "x".repeat(70_000);
        let rows = vec![
            row(Datum::Text(long.as_str().into()), Value::Int(1)),
            row(Datum::Null, Value::Int(2)),
        ];
        let table = whole_table(&windowed(rows, first(2)));
        assert!(table.contains(&long));
        assert!(table.contains(&format!("| null{} | ", " ".repeat(69_996))));
    }

    /// Text from the data can't forge a row of the table or reach the
    /// terminal as an escape: a backslash and control characters show as
    /// JSON writes them, and other text as it is.
    #[test]
    fn a_table_escapes_control_characters_in_text() {
        let forged = "Bronx\n1970-01-02T00:00:00Z | true | 1.00\r\t\u{1b}[31m\\ ø";
        let rows = vec![row(Datum::Text(forged.into()), Value::Int(100))];
        let text = whole_table(&windowed(rows, first(1)));
        assert_eq!(text.lines().count(), 4, "{text}");
        assert!(
            text.contains(r"Bronx\n1970-01-02T00:00:00Z | true | 1.00\r\t\u001b[31m\\ ø"),
            "{text}"
        );
        assert_eq!(escaped("plain | text"), "plain | text");
    }

    /// A mark that turns the text around it, or a line separator, shows
    /// as `\uXXXX`, so data can't make a table line read in another order.
    /// Other text that is not ASCII shows as it is.
    #[test]
    fn a_table_escapes_direction_marks_and_line_separators() {
        let marks = [
            ('\u{200e}', r"\u200e"),
            ('\u{200f}', r"\u200f"),
            ('\u{2028}', r"\u2028"),
            ('\u{2029}', r"\u2029"),
            ('\u{202a}', r"\u202a"),
            ('\u{202b}', r"\u202b"),
            ('\u{202c}', r"\u202c"),
            ('\u{202d}', r"\u202d"),
            ('\u{202e}', r"\u202e"),
            ('\u{2066}', r"\u2066"),
            ('\u{2067}', r"\u2067"),
            ('\u{2068}', r"\u2068"),
            ('\u{2069}', r"\u2069"),
        ];
        for (mark, shown) in marks {
            assert_eq!(escaped(&format!("a{mark}b")), format!("a{shown}b"));
        }
        assert_eq!(escaped("Å æ ø"), "Å æ ø");
        assert_eq!(escaped("\u{2065}\u{206a}"), "\u{2065}\u{206a}");
    }

    /// A time key that RFC 3339 can't write refuses the answer, so no body
    /// holds a made-up text for it. A big number in another column is no
    /// time.
    #[test]
    fn a_time_key_past_the_year_9999_is_refused() {
        let last = Timestamp::MAX.as_second();
        let with_time = |seconds: i64| {
            let mut answered = answered(vec![row(Datum::Null, Value::Int(1))]);
            answered.answer.rows[0].keys[0] = Datum::Int(seconds);
            answered
        };
        assert_eq!(writable_times(&with_time(last)), Ok(()));
        let past = writable_times(&with_time(last + 1)).unwrap_err();
        assert_eq!(
            past.to_string(),
            format!(
                "the answer has the time key {}, which is not between the years \
                 -9999 and 9999; give a range inside those years",
                last + 1
            )
        );
        assert!(writable_times(&with_time(i64::MIN)).is_err());
        let other = answered(vec![row(Datum::Int(i64::MAX), Value::Int(1))]);
        assert_eq!(writable_times(&other), Ok(()));
    }

    /// A null prints as `null`, and the text `null` otherwise, so the two
    /// differ; text that only holds `null` prints as written.
    #[test]
    fn a_table_tells_a_null_from_the_text_null() {
        let rows = vec![
            row(Datum::Null, Value::Int(1)),
            row(Datum::Text("null".into()), Value::Int(2)),
            row(Datum::Text("nullable".into()), Value::Int(3)),
            row(Datum::Text("\\null".into()), Value::Int(4)),
        ];
        let text = whole_table(&windowed(rows, first(4)));
        let mut keys = Vec::new();
        for line in text.lines().skip(2).take(4) {
            keys.push(line.split(" | ").nth(1).unwrap().trim_end().to_owned());
        }
        assert_eq!(keys, ["null", r"\null", "nullable", r"\\null"], "{text}");
    }

    /// A date and a uuid print as PostgreSQL prints them, unquoted, on
    /// the left.
    #[test]
    fn a_table_prints_dates_and_uuids_as_postgresql_does() {
        let rows = vec![
            row(Datum::Date(-746_117), Value::Int(1)),
            row(Datum::Uuid([0x0f; 16]), Value::Int(2)),
        ];
        let text = whole_table(&windowed(rows, first(2)));
        let mut keys = Vec::new();
        for line in text.lines().skip(2).take(2) {
            keys.push(line.split(" | ").nth(1).unwrap().to_owned());
        }
        assert_eq!(
            keys,
            [
                "0044-03-15 BC                       ",
                "0f0f0f0f-0f0f-0f0f-0f0f-0f0f0f0f0f0f"
            ],
            "{text}"
        );
    }

    /// The answer of `rows` cut to `window`, as the store cuts it.
    fn windowed(rows: Vec<AnswerRow>, window: Window) -> Answered {
        let cut = Cut::of(Some(window), rows.len());
        let mut answered = answered(rows);
        answered.answer.rows = answered.answer.rows[cut.first..cut.end()].to_vec();
        answered.cut = cut;
        answered
    }

    fn first(count: usize) -> Window {
        Window {
            start: Start::FromFirst(0),
            count,
        }
    }

    /// The bucket each row of a table shows, over five rows whose fares
    /// are 0 to 4, and its count.
    fn fares_shown(start: Start, count: usize) -> (Vec<String>, String) {
        let mut rows = Vec::new();
        for fare in 0..5 {
            rows.push(row(Datum::Null, Value::Int(fare * 100)));
        }
        let text = whole_table(&windowed(rows, Window { start, count }));
        let mut lines: Vec<&str> = text.lines().skip(2).collect();
        let count = lines.pop().unwrap();
        let (count, _) = count.split_once(", as of").unwrap();
        let mut fares = Vec::new();
        for line in lines {
            fares.push(line.rsplit(' ').next().unwrap().to_owned());
        }
        (fares, count.to_owned())
    }

    fn fares(fares: &[&str], count: &str) -> (Vec<String>, String) {
        let mut owned = Vec::new();
        for fare in fares {
            owned.push((*fare).to_owned());
        }
        (owned, count.to_owned())
    }

    #[test]
    fn a_window_shows_its_rows_and_says_from_which() {
        assert_eq!(
            fares_shown(Start::FromFirst(1), 2),
            fares(&["1.00", "2.00"], "2 of 5 rows from row 1")
        );
        assert_eq!(
            fares_shown(Start::FromLast(2), 1000),
            fares(&["3.00", "4.00"], "2 of 5 rows from row 3")
        );
        assert_eq!(
            fares_shown(Start::FromLast(3), 1),
            fares(&["2.00"], "1 of 5 rows from row 2")
        );
        assert_eq!(
            fares_shown(Start::FromFirst(0), 5),
            fares(&["0.00", "1.00", "2.00", "3.00", "4.00"], "5 rows")
        );
    }

    #[test]
    fn a_window_past_either_end_is_held_at_it() {
        assert_eq!(
            fares_shown(Start::FromFirst(7), 2),
            fares(&[], "0 of 5 rows from row 5")
        );
        assert_eq!(
            fares_shown(Start::FromLast(9), 2),
            fares(&["0.00", "1.00"], "2 of 5 rows")
        );
        assert_eq!(
            fares_shown(Start::FromFirst(usize::MAX), usize::MAX),
            fares(&[], "0 of 5 rows from row 5")
        );
        assert_eq!(
            fares_shown(Start::FromFirst(2), 0),
            fares(&[], "0 of 5 rows from row 2")
        );
    }

    #[test]
    fn a_count_of_one_row_says_row() {
        let rows = vec![row(Datum::Null, Value::Null)];
        let text = whole_table(&windowed(rows, first(0)));
        assert!(
            text.ends_with("0 of 1 row, as of 1970-01-01T00:00:00Z\n"),
            "{text}"
        );
    }

    #[test]
    fn a_table_lines_a_boolean_measure_up_on_the_left() {
        let rows = vec![
            row(Datum::Null, Value::Bool(true)),
            row(Datum::Null, Value::Int(123_456)),
        ];
        assert_eq!(
            whole_table(&answered(rows)),
            "\
bucket               | shared | fare
---------------------+--------+--------
1970-01-02T00:00:00Z | null   | true
1970-01-02T00:00:00Z | null   | 1234.56
2 rows, as of 1970-01-01T00:00:00Z
"
        );
    }

    #[test]
    fn a_table_without_rows_keeps_its_names() {
        assert_eq!(
            whole_table(&answered(Vec::new())),
            "\
bucket | shared | fare
-------+--------+-----
0 rows, as of 1970-01-01T00:00:00Z
"
        );
    }

    #[test]
    fn an_as_of_past_jiff_is_1970() {
        let answered = Answered {
            as_of: UNIX_EPOCH + Duration::from_secs(400_000_000_000),
            ..answered(Vec::new())
        };
        let json = String::from_utf8(whole_json(&answered)).unwrap();
        assert_eq!(json, "{\"as_of\":\"1970-01-01T00:00:00Z\",\"rows\":[]}\n");
        let text = whole_table(&answered);
        assert!(
            text.ends_with("0 rows, as of 1970-01-01T00:00:00Z\n"),
            "{text}"
        );
    }

    fn ask_over(from: Option<i64>, to: Option<i64>) -> Ask {
        Ask {
            view: straum_domain::Identifier::new("trips").unwrap(),
            measures: Vec::new(),
            keys: Vec::new(),
            filter: Vec::new(),
            having: Vec::new(),
            from,
            to,
            bounded: None,
            bound_zone: straum_domain::BoundZone::Utc,
        }
    }

    #[test]
    fn a_range_jiff_can_write_has_no_errors() {
        assert!(range_errors(&ask_over(Some(0), Some(3_600))).is_empty());
        let errors = range_errors(&ask_over(Some(i64::MIN), Some(i64::MAX)));
        let mut lines = Vec::new();
        for error in &errors {
            lines.push(error.to_string());
        }
        assert_eq!(lines.len(), 2);
        assert!(lines[0].starts_with("range start -9223372036854775808 is not between "));
        assert!(lines[1].starts_with("range end 9223372036854775807 is not between "));
    }

    #[test]
    fn an_open_end_has_no_range_error() {
        assert!(range_errors(&ask_over(None, None)).is_empty());
        let errors = range_errors(&ask_over(None, Some(i64::MAX)));
        assert_eq!(errors.len(), 1);
        assert!(errors[0].to_string().starts_with("range end "));
    }

    fn written(sum: i128, count: u64, scale: u32) -> String {
        value_json(&Value::Avg { sum, count }, scale)
    }

    #[test]
    fn rounds_avg_half_to_even() {
        assert_eq!(written(2, 3, 0), "0.6667");
        assert_eq!(written(-1, 3, 2), "-0.003333");
        // Ties go to the even last place, either way.
        assert_eq!(written(1, 20_000, 0), "0");
        assert_eq!(written(3, 20_000, 0), "0.0002");
        assert_eq!(written(-3, 20_000, 0), "-0.0002");
        // Trailing zeros go, but not those of the whole part.
        assert_eq!(written(10, 1, 0), "10");
        assert_eq!(written(1_595, 5, 2), "3.19");
    }

    #[test]
    fn averages_the_widest_sums() {
        let max = i128::from(i64::MAX);
        assert_eq!(avg(max * 3, 3), max * 10_000);
        assert_eq!(avg(-max * 3, 3), -max * 10_000);
    }

    #[test]
    fn avg_fast_path_matches_u128_across_boundary_and_overflow() {
        let shift = 10u64.pow(AVG_PLACES);
        let boundary = (u64::MAX - shift) / shift;
        let boundary_sum = i128::from(boundary);
        let cases = [
            (0i128, 1u64),
            (1, 20_000),
            (3, 20_000),
            (-3, 20_000),
            (boundary_sum, 1),
            (-boundary_sum, 1),
            (boundary_sum, 3),
            (boundary_sum, boundary),
            (boundary_sum - 1, boundary),
            (boundary_sum + 1, 1),
            (-(boundary_sum + 1), 3),
            (boundary_sum, boundary + 1),
            (1, u64::MAX),
            (i128::from(u64::MAX) * 7 + 3, u64::MAX),
            (-(i128::from(u64::MAX) * 7 + 3), u64::MAX),
        ];
        for (sum, count) in cases {
            assert_eq!(
                avg(sum, count),
                avg_wide(sum.unsigned_abs(), count, sum < 0),
                "sum={sum} count={count}"
            );
        }
    }
}
