//! Column types Straum reads, by their type OIDs: their text form as
//! PostgreSQL prints it under `DateStyle = ISO` and `TimeZone = UTC`, which
//! Straum sets on connect, for the logical stream; and their binary form,
//! which loads (`load.rs`) read. Each becomes a `Datum`, the domain's
//! value. Also PostgreSQL's timestamps as clock times, as the stream reads
//! and writes them.

use std::fmt::{self, Write as _};
use std::str;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use straum_domain::{
    ColumnType, Datum, Era, Identifier, MAX_SCALE, parse_calendar_day, parse_date, parse_uuid,
};

/// An object id: how PostgreSQL names a row of its catalog, such as a
/// table (`pg_class`), a type (`pg_type`) or an enum label (`pg_enum`).
pub(crate) type Oid = u32;

/// The OIDs of the built-in types Straum reads, from `pg_type`.
pub(crate) const BOOL: Oid = 16;
pub(crate) const INT8: Oid = 20;
pub(crate) const INT2: Oid = 21;
pub(crate) const INT4: Oid = 23;
pub(crate) const TEXT: Oid = 25;
pub(crate) const FLOAT4: Oid = 700;
pub(crate) const FLOAT8: Oid = 701;
pub(crate) const BPCHAR: Oid = 1042;
pub(crate) const VARCHAR: Oid = 1043;
pub(crate) const DATE: Oid = 1082;
pub(crate) const TIMESTAMP: Oid = 1114;
pub(crate) const TIMESTAMPTZ: Oid = 1184;
pub(crate) const NUMERIC: Oid = 1700;
pub(crate) const UUID: Oid = 2950;

/// `VARHDRSZ`, which a numeric typmod adds to precision and scale.
const TYPMOD_HEADER: i32 = 4;
/// Less `VARHDRSZ`, a numeric typmod holds the precision from bit 16 and
/// the scale in the low 11 bits (`make_numeric_typmod`).
const TYPMOD_PRECISION_SHIFT: i32 = 16;
const TYPMOD_SCALE_MASK: i32 = 0x7ff;
const TYPMOD_SCALE_SIGN: i32 = 0x400;
/// The most digits an `i64` holds whole.
const MAX_PRECISION: i32 = 18;
const SECONDS_PER_MINUTE: i64 = 60;
const SECONDS_PER_HOUR: i64 = 3_600;
const SECONDS_PER_DAY: i64 = 86_400;
const MAX_HOUR: i64 = 23;
const MAX_MINUTE: i64 = 59;
/// A leap second reads as `:60`.
const MAX_SECOND: i64 = 60;
/// Seconds from 1970-01-01 to 2000-01-01, PostgreSQL's epoch.
const PG_EPOCH: i64 = 946_684_800;
const MICROS_PER_SECOND: i64 = 1_000_000;
/// [`PG_EPOCH`] as a clock time, less [`UNIX_EPOCH`].
const PG_EPOCH_AFTER_UNIX: Duration = Duration::from_secs(PG_EPOCH.unsigned_abs());
/// The sign words of a binary numeric; NaN and the infinities have others.
const NUMERIC_POS: u16 = 0x0000;
const NUMERIC_NEG: u16 = 0x4000;
/// `numeric_send`'s header, two bytes each: `ndigits`, `weight`, `sign`
/// and `dscale`, then the digits.
const NUMERIC_HEADER: usize = 8;
/// `DEC_DIGITS`: the decimal digits in one base-10000 digit.
const DECIMAL_DIGITS: i32 = 4;
/// `NBASE`: a numeric digit holds four decimal ones.
const NUMERIC_BASE_U64: u64 = 10_000;
const NUMERIC_BASE: u128 = 10_000;
/// Powers of ten that fit in `u64` (`10^0`..=`10^19`).
const POW10_U64: [u64; 20] = {
    let mut table = [1_u64; 20];
    let mut index = 1;
    while index < 20 {
        table[index] = table[index - 1] * 10;
        index += 1;
    }
    table
};
/// Powers of ten that fit in `u128` (`10^0`..=`10^38`).
const POW10_U128: [u128; 39] = {
    let mut table = [1_u128; 39];
    let mut index = 1;
    while index < 39 {
        table[index] = table[index - 1] * 10;
        index += 1;
    }
    table
};

/// How Straum reads a column of this type: `int2`, `int4` and `int8` as
/// integers, `numeric(p, s)` with `p` at most 18 and `s` at most 38 as an integer in units of
/// `10^-s`, `text`, `varchar` and `bpchar` as text, `timestamptz` as Unix
/// seconds, rounded down, and `timestamp` as the Unix seconds its wall
/// clock reading would be in UTC, `date` as days since 2000-01-01 and
/// `uuid` as its bytes. `None` for a type Straum doesn't read: among them
/// `real` and `double precision`, whose sums can't equal PostgreSQL's.
pub(crate) fn type_of(type_oid: Oid, typmod: i32) -> Option<ColumnType> {
    match type_oid {
        INT2 | INT4 | INT8 => Some(ColumnType::Int),
        NUMERIC => {
            // An unconstrained numeric (typmod -1) has no fixed scale.
            let packed = typmod.checked_sub(TYPMOD_HEADER)?;
            if packed < 0 {
                return None;
            }
            let precision = packed >> TYPMOD_PRECISION_SHIFT;
            // The low 11 bits hold the scale, signed since PostgreSQL 15.
            let scale = ((packed & TYPMOD_SCALE_MASK) ^ TYPMOD_SCALE_SIGN) - TYPMOD_SCALE_SIGN;
            let scale = u32::try_from(scale)
                .ok()
                .filter(|scale| *scale <= MAX_SCALE)?;
            if precision > MAX_PRECISION {
                return None;
            }
            Some(ColumnType::Numeric { scale })
        }
        BOOL => Some(ColumnType::Bool),
        TEXT | VARCHAR | BPCHAR => Some(ColumnType::Text),
        TIMESTAMPTZ => Some(ColumnType::Time { zoned: true }),
        TIMESTAMP => Some(ColumnType::Time { zoned: false }),
        DATE => Some(ColumnType::Date),
        UUID => Some(ColumnType::Uuid),
        _ => None,
    }
}

/// Reads a value's text form as `column_type`.
pub(crate) fn read(column_type: ColumnType, text: &str) -> Result<Datum, ValueError> {
    let datum = match column_type {
        ColumnType::Int => text.parse().ok().map(Datum::Int),
        ColumnType::Numeric { scale } => match decimal(text, scale).map(i64::try_from) {
            Some(Ok(value)) => Some(Datum::Int(value)),
            _ => None,
        },
        ColumnType::Bool => match text {
            "t" => Some(Datum::Bool(true)),
            "f" => Some(Datum::Bool(false)),
            _ => None,
        },
        ColumnType::Text => Some(Datum::Text(text.into())),
        // An infinite time is kept as a null one: the row counts in no
        // bucket an ask reads, and the load goes on.
        ColumnType::Time { .. } if text == "infinity" || text == "-infinity" => Some(Datum::Null),
        ColumnType::Time { zoned } => timestamp(text, zoned).map(Datum::Int),
        // Unlike a time's, a date's infinities are kept: a date is a key,
        // and PostgreSQL groups by them.
        ColumnType::Date => parse_date(text).map(Datum::Date),
        ColumnType::Uuid => parse_uuid(text).map(Datum::Uuid),
    };
    match datum {
        Some(datum) => Ok(datum),
        None => Err(ValueError::new(column_type, text)),
    }
}

/// Reads the binary form `COPY ... (FORMAT binary)` sends.
pub(crate) fn read_binary(column_type: ColumnType, bytes: &[u8]) -> Result<Datum, ValueError> {
    let datum = match column_type {
        ColumnType::Int => int(bytes).map(Datum::Int),
        ColumnType::Numeric { scale } => binary_decimal(bytes, scale).map(Datum::Int),
        ColumnType::Bool => match bytes {
            [0] => Some(Datum::Bool(false)),
            [1] => Some(Datum::Bool(true)),
            _ => None,
        },
        ColumnType::Text => match str::from_utf8(bytes) {
            Ok(text) => Some(Datum::Text(text.into())),
            Err(_) => None,
        },
        // Both types are microseconds since 2000-01-01, a `timestamp`'s
        // read as if UTC.
        ColumnType::Time { .. } => match <[u8; 8]>::try_from(bytes) {
            Ok(array) => Some(time(i64::from_be_bytes(array))),
            Err(_) => None,
        },
        // Days since 2000-01-01, as the text reader has them.
        ColumnType::Date => match <[u8; 4]>::try_from(bytes) {
            Ok(array) => Some(Datum::Date(i32::from_be_bytes(array))),
            Err(_) => None,
        },
        ColumnType::Uuid => match <[u8; 16]>::try_from(bytes) {
            Ok(array) => Some(Datum::Uuid(array)),
            Err(_) => None,
        },
    };
    match datum {
        Some(datum) => Ok(datum),
        None => Err(ValueError::binary(column_type, bytes)),
    }
}

/// A timestamp, microseconds since PostgreSQL's epoch, as Straum reads
/// it: Unix seconds, rounded down. `infinity` and `-infinity` are null,
/// as the text reader has them.
pub(crate) fn time(micros: i64) -> Datum {
    match micros {
        i64::MIN | i64::MAX => Datum::Null,
        _ => Datum::Int(micros.div_euclid(MICROS_PER_SECOND) + PG_EPOCH),
    }
}

/// A PostgreSQL timestamp, microseconds since its epoch, as a clock time.
pub(crate) fn system_time(micros: i64) -> SystemTime {
    let epoch = UNIX_EPOCH + PG_EPOCH_AFTER_UNIX;
    let offset = Duration::from_micros(micros.unsigned_abs());
    if micros < 0 {
        epoch - offset
    } else {
        epoch + offset
    }
}

/// A clock time as a PostgreSQL timestamp; 0 for one before its epoch.
pub(crate) fn timestamp_micros(time: SystemTime) -> i64 {
    let Ok(since) = time.duration_since(UNIX_EPOCH + PG_EPOCH_AFTER_UNIX) else {
        return 0;
    };
    i64::try_from(since.as_micros()).unwrap_or(i64::MAX)
}

/// `int2`, `int4` or `int8`, big-endian, told apart by length.
fn int(bytes: &[u8]) -> Option<i64> {
    match bytes.len() {
        2 => Some(i16::from_be_bytes(bytes.try_into().ok()?).into()),
        4 => Some(i32::from_be_bytes(bytes.try_into().ok()?).into()),
        8 => Some(i64::from_be_bytes(bytes.try_into().ok()?)),
        _ => None,
    }
}

/// A binary numeric: digit count, weight, sign and display scale, then
/// big-endian base-10000 digits.
fn binary_decimal(bytes: &[u8], scale: u32) -> Option<i64> {
    let (header, rest) = bytes.split_first_chunk::<NUMERIC_HEADER>()?;
    let count = u16::from_be_bytes([header[0], header[1]]);
    let weight = i16::from_be_bytes([header[2], header[3]]);
    let negative = match u16::from_be_bytes([header[4], header[5]]) {
        NUMERIC_POS => false,
        NUMERIC_NEG => true,
        _ => return None,
    };
    let (digits, odd) = rest.as_chunks::<2>();
    if !odd.is_empty() || digits.len() != usize::from(count) {
        return None;
    }
    let digits = digits.iter().copied().map(u16::from_be_bytes);
    scaled(digits, weight.into(), negative, scale)
}

/// Base-10000 digits, the first worth `10000^weight`, in units of
/// `10^-scale`, as [`decimal`] scales text. `None` for a digit below the
/// scale, or past an `i64`.
// `impl Iterator`: the load and the WAL read digits from different byte
// layouts, and neither collects them first.
pub(crate) fn scaled(
    digits: impl Iterator<Item = u16>,
    weight: i32,
    negative: bool,
    scale: u32,
) -> Option<i64> {
    let scale = i32::try_from(scale).ok()?;
    // Horner's rule in u64, widening to u128 only if the unscaled digits
    // exceed u64::MAX (for example, trailing zeros divided away below).
    let mut small: u64 = 0;
    let mut wide: u128 = 0;
    let mut is_wide = false;
    let mut count: i32 = 0;
    for digit in digits {
        count = count.checked_add(1)?;
        if !is_wide {
            if let Some(next) = small
                .checked_mul(NUMERIC_BASE_U64)
                .and_then(|shifted| shifted.checked_add(u64::from(digit)))
            {
                small = next;
                continue;
            }
            wide = u128::from(small);
            is_wide = true;
        }
        wide = wide
            .checked_mul(NUMERIC_BASE)?
            .checked_add(u128::from(digit))?;
    }
    // Zero has no digits and any weight, so no place to scale.
    if !is_wide && small == 0 {
        return Some(0);
    }
    let last_place = weight.checked_sub(count)?.checked_add(1)?;
    let exponent = DECIMAL_DIGITS.checked_mul(last_place)?.checked_add(scale)?;
    let value = if is_wide { wide } else { u128::from(small) };
    scale_u128(value, exponent, negative)
}

/// Scales a mantissa by `10^exponent` into a signed `i64`.
fn scale_u128(value: u128, exponent: i32, negative: bool) -> Option<i64> {
    let index = usize::try_from(exponent.unsigned_abs()).ok()?;
    let power = *POW10_U128.get(index)?;
    let magnitude = if exponent < 0 {
        exact_div_u128(value, power)?
    } else {
        value.checked_mul(power)?
    };
    signed_i64_u64(u64::try_from(magnitude).ok()?, negative)
}

fn exact_div_u128(value: u128, unit: u128) -> Option<u128> {
    value.is_multiple_of(unit).then_some(value / unit)
}

fn signed_i64_u64(magnitude: u64, negative: bool) -> Option<i64> {
    if negative {
        if magnitude == i64::MIN.unsigned_abs() {
            return Some(i64::MIN);
        }
        i64::try_from(magnitude).ok().map(|signed| -signed)
    } else {
        i64::try_from(magnitude).ok()
    }
}

/// `-123.45` at scale 2 is -12345. More fraction digits than the scale, or
/// anything else (`NaN`, `Infinity`, an exponent), is `None`.
fn decimal(text: &str, scale: u32) -> Option<i128> {
    let bytes = text.as_bytes();
    let (negative, bytes) = match bytes.first() {
        Some(b'-') => (true, &bytes[1..]),
        _ => (false, bytes),
    };
    if bytes.is_empty() {
        return None;
    }
    let mut small: u64 = 0;
    let mut wide: i128 = 0;
    let mut is_wide = false;
    let mut whole_digits = 0_usize;
    let mut fraction_digits = 0_u32;
    let mut saw_dot = false;
    for &byte in bytes {
        if byte == b'.' {
            if saw_dot {
                return None;
            }
            saw_dot = true;
            continue;
        }
        let digit = byte.wrapping_sub(b'0');
        if digit > 9 {
            return None;
        }
        if saw_dot {
            fraction_digits = fraction_digits.checked_add(1)?;
        } else {
            whole_digits += 1;
        }
        if !is_wide {
            if let Some(next) = small
                .checked_mul(10)
                .and_then(|shifted| shifted.checked_add(u64::from(digit)))
            {
                small = next;
                continue;
            }
            wide = i128::from(small);
            is_wide = true;
        }
        wide = wide.checked_mul(10)?.checked_add(i128::from(digit))?;
    }
    if whole_digits == 0 {
        return None;
    }
    let pad = scale.checked_sub(fraction_digits)?;
    if !is_wide {
        if pad == 0 {
            let value = i128::from(small);
            return Some(if negative { -value } else { value });
        }
        if let Some(&factor) = usize::try_from(pad).ok().and_then(|idx| POW10_U64.get(idx))
            && let Some(scaled) = small.checked_mul(factor)
        {
            let value = i128::from(scaled);
            return Some(if negative { -value } else { value });
        }
        wide = i128::from(small);
    }
    if pad > 0 {
        let index = usize::try_from(pad).ok()?;
        let factor = i128::try_from(*POW10_U128.get(index)?).ok()?;
        wide = wide.checked_mul(factor)?;
    }
    Some(if negative { -wide } else { wide })
}

/// `2024-01-15 10:30:00.5+00` is 1705314600. Offsets other than `+00` are
/// read, though Straum always asks for UTC. A `timestamp` has no offset,
/// and its text must have none. A ` BC` at the end counts years back from
/// 1 BC, the year before 1 AD, as the binary form does. The date part
/// reads by the same rules as a `date`.
fn timestamp(text: &str, zoned: bool) -> Option<i64> {
    match timestamp_iso_fast(text, zoned) {
        IsoFast::Value(seconds) => Some(seconds),
        IsoFast::Invalid => None,
        IsoFast::Fallback => timestamp_general(text, zoned),
    }
}

enum IsoFast {
    Value(i64),
    Invalid,
    Fallback,
}

/// Fixed-position parser for 4-digit AD ISO timestamps (`YYYY-MM-DD HH:MM:SS...`).
/// Returns [`IsoFast::Fallback`] when the text does not have that fixed shape
/// so the caller falls back to [`timestamp_general`].
fn timestamp_iso_fast(text: &str, zoned: bool) -> IsoFast {
    let bytes = text.as_bytes();
    if bytes.len() < 19
        || bytes.ends_with(b" BC")
        || bytes[4] != b'-'
        || bytes[7] != b'-'
        || bytes[10] != b' '
        || bytes[13] != b':'
        || bytes[16] != b':'
    {
        return IsoFast::Fallback;
    }
    let rest = &bytes[19..];
    let offset = match rest.first() {
        None => {
            if zoned {
                return IsoFast::Invalid;
            }
            0
        }
        Some(b'+' | b'-') => {
            if !zoned {
                return IsoFast::Invalid;
            }
            if rest == b"+00" {
                0
            } else {
                let Some(seconds) = offset_seconds(&text[19..]) else {
                    return IsoFast::Invalid;
                };
                seconds
            }
        }
        Some(b'.') => {
            let mut offset_pos = None;
            for (index, &byte) in rest[1..].iter().enumerate() {
                if byte == b'+' || byte == b'-' {
                    offset_pos = Some(index);
                    break;
                }
            }
            match offset_pos {
                Some(pos) if zoned => {
                    let offset_bytes = &rest[1 + pos..];
                    if offset_bytes == b"+00" {
                        0
                    } else {
                        let Some(seconds) = offset_seconds(&text[20 + pos..]) else {
                            return IsoFast::Invalid;
                        };
                        seconds
                    }
                }
                None if !zoned => 0,
                _ => return IsoFast::Invalid,
            }
        }
        Some(_) => return IsoFast::Fallback,
    };
    match parse_iso_ymd_hms(bytes, offset) {
        Some(seconds) => IsoFast::Value(seconds),
        None => IsoFast::Invalid,
    }
}

/// Parses the fixed 19-byte `YYYY-MM-DD HH:MM:SS` prefix and subtracts `offset`.
fn parse_iso_ymd_hms(bytes: &[u8], offset: i64) -> Option<i64> {
    let year = two_digits(bytes[0], bytes[1])? * 100 + two_digits(bytes[2], bytes[3])?;
    let month = two_digits(bytes[5], bytes[6])?;
    let day = two_digits(bytes[8], bytes[9])?;
    let hour = two_digits(bytes[11], bytes[12])?;
    let minute = two_digits(bytes[14], bytes[15])?;
    let second = two_digits(bytes[17], bytes[18])?;
    if hour > MAX_HOUR || minute > MAX_MINUTE || second > MAX_SECOND {
        return None;
    }
    let days = days_from_ad_date(year, month, day)?;
    let seconds =
        days * SECONDS_PER_DAY + hour * SECONDS_PER_HOUR + minute * SECONDS_PER_MINUTE + second;
    seconds.checked_sub(offset)
}

/// Days since 1970-01-01 for a 4-digit AD proleptic Gregorian date.
fn days_from_ad_date(year: i64, month: i64, day: i64) -> Option<i64> {
    if year == 0 || !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }
    if day > 28 {
        let max_day = match month {
            4 | 6 | 9 | 11 => 30,
            2 => {
                let leap = (year.trailing_zeros() >= 2 && year % 100 != 0) || year % 400 == 0;
                if leap { 29 } else { 28 }
            }
            _ => 31,
        };
        if day > max_day {
            return None;
        }
    }
    let adjusted = if month <= 2 { year - 1 } else { year };
    let era = adjusted / 400;
    let year_of_era = adjusted - era * 400;
    let day_of_year = (153 * ((month + 9) % 12) + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    Some(era * 146_097 + day_of_era - 719_468)
}

/// General timestamp parser for BC dates, years past 9999, or irregular clocks.
fn timestamp_general(text: &str, zoned: bool) -> Option<i64> {
    let (text, era) = match text.strip_suffix(" BC") {
        Some(text) => (text, Era::BeforeChrist),
        None => (text, Era::AnnoDomini),
    };
    let (date, rest) = text.split_once(' ')?;
    let (clock, offset) = match rest.find(['+', '-']) {
        Some(at) if zoned => rest.split_at(at),
        None if !zoned => (rest, ""),
        _ => return None,
    };
    let (clock, _fraction) = clock.split_once('.').unwrap_or((clock, ""));
    let mut clock = clock.split(':');
    let hour = clock_field(clock.next(), MAX_HOUR)?;
    let minute = clock_field(clock.next(), MAX_MINUTE)?;
    let second = clock_field(clock.next(), MAX_SECOND)?;
    if clock.next().is_some() {
        return None;
    }
    // A date part's year has at most seven digits, so these seconds stay
    // far inside an `i64`; only the offset needs a checked step.
    let days = parse_calendar_day(date, era)?;
    let seconds =
        days * SECONDS_PER_DAY + hour * SECONDS_PER_HOUR + minute * SECONDS_PER_MINUTE + second;
    let offset = if zoned { offset_seconds(offset)? } else { 0 };
    seconds.checked_sub(offset)
}

/// An hour, minute or second of a clock, at most `max`.
fn clock_field(text: Option<&str>, max: i64) -> Option<i64> {
    let value = number(text?)?;
    if value > max {
        return None;
    }
    Some(value)
}

/// `+05:30` is 19800 seconds. `None` for an offset past an `i64` of
/// seconds, which PostgreSQL never prints.
fn offset_seconds(text: &str) -> Option<i64> {
    let sign = if text.starts_with('-') { -1 } else { 1 };
    let mut parts = text[1..].split(':');
    let hours: i64 = number(parts.next()?)?;
    let minutes: i64 = parts.next().map_or(Some(0), number)?;
    let seconds: i64 = parts.next().map_or(Some(0), number)?;
    if parts.next().is_some() {
        return None;
    }
    let total = hours
        .checked_mul(SECONDS_PER_HOUR)?
        .checked_add(minutes.checked_mul(SECONDS_PER_MINUTE)?)?
        .checked_add(seconds)?;
    Some(sign * total)
}

fn digit_byte(byte: u8) -> Option<i64> {
    let digit = byte.wrapping_sub(b'0');
    if digit <= 9 {
        Some(i64::from(digit))
    } else {
        None
    }
}

fn two_digits(tens: u8, ones: u8) -> Option<i64> {
    Some(digit_byte(tens)? * 10 + digit_byte(ones)?)
}

/// Digits only; no sign.
fn number(text: &str) -> Option<i64> {
    if text.is_empty() {
        return None;
    }
    let mut value: i64 = 0;
    for byte in text.bytes() {
        let digit = digit_byte(byte)?;
        value = value.checked_mul(10)?.checked_add(digit)?;
    }
    Some(value)
}

/// A value PostgreSQL sent that doesn't read as its column's type.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ValueError {
    column_type: ColumnType,
    text: String,
    /// Set by the reader that knows it.
    place: Option<Place>,
}

/// Where a value was: its table, as `schema.table`, and its column.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Place {
    table: String,
    column: Identifier,
}

impl ValueError {
    fn new(column_type: ColumnType, text: &str) -> ValueError {
        ValueError {
            column_type,
            text: text.to_owned(),
            place: None,
        }
    }

    /// Shows the bytes in hex, as `bytea` prints.
    fn binary(column_type: ColumnType, bytes: &[u8]) -> ValueError {
        let mut hex = String::with_capacity(2 * bytes.len());
        for byte in bytes {
            write!(hex, "{byte:02x}").expect("a String takes any text");
        }
        ValueError {
            column_type,
            text: format!("\\x{hex}"),
            place: None,
        }
    }

    /// Names where the value came from, so a poison row can be found.
    pub(crate) fn at(mut self, table: &str, column: &Identifier) -> ValueError {
        self.place = Some(Place {
            table: table.to_owned(),
            column: column.clone(),
        });
        self
    }
}

impl fmt::Display for ValueError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "can't read {:?} as {}",
            self.text, self.column_type
        )?;
        if let Some(Place { table, column }) = &self.place {
            write!(formatter, " in column {column} of {table}")?;
        }
        Ok(())
    }
}

impl std::error::Error for ValueError {}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_rng::Rng;

    /// `scaled` as written first, a power of ten per digit: the reference
    /// the one-pass rule must match.
    fn scaled_digit_by_digit(
        digits: &[u16],
        weight: i32,
        negative: bool,
        scale: u32,
    ) -> Option<i64> {
        let scale = i32::try_from(scale).ok()?;
        let mut value: i128 = 0;
        for (position, &digit) in digits.iter().enumerate() {
            let exponent = DECIMAL_DIGITS * (weight - i32::try_from(position).ok()?) + scale;
            let scaled = match u32::try_from(exponent) {
                Ok(exponent) => i128::from(digit).checked_mul(10_i128.checked_pow(exponent)?)?,
                Err(_) => match 10_u16.checked_pow(exponent.unsigned_abs()) {
                    Some(unit) if digit % unit == 0 => (digit / unit).into(),
                    _ if digit == 0 => 0,
                    _ => return None,
                },
            };
            value = value.checked_add(scaled)?;
        }
        i64::try_from(if negative { -value } else { value }).ok()
    }

    #[test]
    fn scales_numerics_as_the_reference_does() {
        let mut rng = Rng::new(7);
        let mut read = 0;
        for _ in 0..200_000 {
            let mut digits = Vec::new();
            for _ in 0..rng.below(8) {
                // Mostly whole digits, often ones with zeros at the end.
                let digit = match rng.below(3) {
                    0 => rng.below(10) * 1000,
                    1 => rng.below(100) * 100,
                    _ => rng.below(10_000),
                };
                digits.push(u16::try_from(digit).unwrap());
            }
            let weight = i32::try_from(rng.below(12)).unwrap() - 6;
            let negative = rng.below(2) == 0;
            let scale = u32::try_from(rng.below(10)).unwrap();
            let ours = scaled(digits.iter().copied(), weight, negative, scale);
            let reference = scaled_digit_by_digit(&digits, weight, negative, scale);
            assert_eq!(ours, reference, "{digits:?} weight {weight} scale {scale}");
            read += usize::from(ours.is_some());
        }
        // Both answers, so neither side is vacuous.
        assert!(read > 20_000, "{read}");
    }

    /// The exact decimal text of base-10000 `digits` at `weight`.
    fn numeric_text(digits: &[u16], weight: i32, negative: bool) -> String {
        let count = i32::try_from(digits.len()).unwrap();
        let top = weight.max(0);
        let bottom = (weight - count + 1).min(-1);
        let (mut whole, mut fraction) = (String::new(), String::new());
        for place in (bottom..=top).rev() {
            let digit = usize::try_from(weight - place)
                .ok()
                .and_then(|index| digits.get(index))
                .copied()
                .unwrap_or(0);
            let group = format!("{digit:04}");
            if place >= 0 {
                whole.push_str(&group);
            } else {
                fraction.push_str(&group);
            }
        }
        let whole = whole.trim_start_matches('0');
        let whole = if whole.is_empty() { "0" } else { whole };
        let fraction = fraction.trim_end_matches('0');
        let sign = if negative { "-" } else { "" };
        if fraction.is_empty() {
            format!("{sign}{whole}")
        } else {
            format!("{sign}{whole}.{fraction}")
        }
    }

    /// A binary numeric and its text scale to the same integer, or both to
    /// none, for edge cases and for random digits of every width.
    #[test]
    fn binary_numerics_scale_as_their_text_does() {
        let agree = |digits: &[u16], weight: i32, negative: bool, scale: u32| {
            let text = numeric_text(digits, weight, negative);
            let from_text = decimal(&text, scale).and_then(|units| i64::try_from(units).ok());
            let from_bytes = scaled(digits.iter().copied(), weight, negative, scale);
            assert_eq!(from_bytes, from_text, "{text} at scale {scale}");
            from_bytes
        };
        // Zero, the largest digits, and the `i64` limits, at the scales
        // that bound the exponent: none, small, and the largest.
        let limits: [(&[u16], i32); 7] = [
            (&[], 0),
            (&[0], 3),
            (&[9999; 7], 6),
            (&[922, 3372, 368, 5477, 5807], 4),
            (&[922, 3372, 368, 5477, 5808], 4),
            (&[922, 3372, 368, 5477, 5808, 0], 5),
            (&[1], -9),
        ];
        for (digits, weight) in limits {
            for scale in [0, 1, 4, 18, 19, 38] {
                for negative in [false, true] {
                    agree(digits, weight, negative, scale);
                }
            }
        }
        assert_eq!(
            agree(&[922, 3372, 368, 5477, 5808], 4, true, 0),
            Some(i64::MIN)
        );
        assert_eq!(agree(&[922, 3372, 368, 5477, 5808], 4, false, 0), None);
        assert_eq!(agree(&[1], 4, false, 18), None);

        let mut rng = Rng::new(11);
        let mut read = 0;
        for _ in 0..100_000 {
            let count = rng.below(8) + 1;
            let digits: Vec<u16> = (0..count)
                .map(|_| match rng.below(3) {
                    0 => u16::try_from(rng.below(10) * 1000).unwrap(),
                    1 => u16::try_from(rng.below(100) * 100).unwrap(),
                    _ => u16::try_from(rng.below(10_000)).unwrap(),
                })
                .collect();
            // The last digit is near the scale, so many values are exact.
            let scale = u32::try_from(rng.below(10)).unwrap();
            let last_place =
                -i32::try_from(scale).unwrap() / 4 + i32::try_from(rng.below(3)).unwrap() - 1;
            let weight = last_place + i32::try_from(count).unwrap() - 1;
            let negative = rng.below(2) == 0;
            read += usize::from(agree(&digits, weight, negative, scale).is_some());
        }
        // Both answers, so neither side is vacuous.
        assert!(read > 10_000, "{read}");
    }

    /// Text numerics read whole up to an `i128`, and none past it.
    #[test]
    fn decimals_up_to_the_i128_boundary() {
        let max = i128::MAX.to_string();
        let past = (u128::try_from(i128::MAX).unwrap() + 1).to_string();
        let (head, last) = max.split_at(max.len() - 1);
        let cases = [
            (max.clone(), 0, Some(i128::MAX)),
            (format!("-{max}"), 0, Some(-i128::MAX)),
            (format!("0000{max}"), 0, Some(i128::MAX)),
            (format!("{head}.{last}"), 1, Some(i128::MAX)),
            (head.to_owned(), 1, Some(i128::MAX - 7)),
            (past.clone(), 0, None),
            (format!("-{past}"), 0, None),
            (format!("{max}0"), 0, None),
            // Whole, but past an `i128` once scaled.
            (max, 1, None),
        ];
        for (text, scale, expected) in cases {
            assert_eq!(decimal(&text, scale), expected, "{text} at scale {scale}");
        }
    }

    fn numeric(precision: i32, scale: i32) -> i32 {
        ((precision << TYPMOD_PRECISION_SHIFT) | (scale & TYPMOD_SCALE_MASK)) + TYPMOD_HEADER
    }

    #[test]
    fn timestamps_as_clock_times() {
        // 10 957 days, from 1970-01-01 to 2000-01-01.
        let epoch = UNIX_EPOCH + Duration::from_hours(262_968);
        assert_eq!(system_time(0), epoch);
        assert_eq!(system_time(-1), epoch - Duration::from_micros(1));
        for micros in [0, 1, 1_000_000, 758_629_800_500_000] {
            assert_eq!(timestamp_micros(system_time(micros)), micros);
        }
        // Before PostgreSQL's epoch, which only a broken clock gives.
        assert_eq!(timestamp_micros(system_time(-1)), 0);
        assert_eq!(timestamp_micros(UNIX_EPOCH), 0);
    }

    #[test]
    fn column_types_from_oids() {
        let cases = [
            (INT2, -1, Some(ColumnType::Int)),
            (INT4, -1, Some(ColumnType::Int)),
            (INT8, -1, Some(ColumnType::Int)),
            (
                NUMERIC,
                numeric(12, 2),
                Some(ColumnType::Numeric { scale: 2 }),
            ),
            (
                NUMERIC,
                numeric(18, 0),
                Some(ColumnType::Numeric { scale: 0 }),
            ),
            (NUMERIC, numeric(19, 2), None),
            (
                NUMERIC,
                numeric(5, 38),
                Some(ColumnType::Numeric { scale: 38 }),
            ),
            (NUMERIC, numeric(5, 39), None),
            (NUMERIC, numeric(5, 40), None),
            (NUMERIC, numeric(5, -2), None),
            (NUMERIC, -1, None),
            (BOOL, -1, Some(ColumnType::Bool)),
            (TEXT, -1, Some(ColumnType::Text)),
            (VARCHAR, 14, Some(ColumnType::Text)),
            (BPCHAR, 7, Some(ColumnType::Text)),
            (TIMESTAMPTZ, -1, Some(ColumnType::Time { zoned: true })),
            (TIMESTAMP, -1, Some(ColumnType::Time { zoned: false })),
            (DATE, -1, Some(ColumnType::Date)),
            (UUID, -1, Some(ColumnType::Uuid)),
            (FLOAT4, -1, None),
            (FLOAT8, -1, None),
            // time, interval, jsonb
            (1083, -1, None),
            (1186, -1, None),
            (3802, -1, None),
        ];
        for (oid, typmod, column_type) in cases {
            assert_eq!(type_of(oid, typmod), column_type, "{oid} {typmod}");
        }
    }

    #[test]
    fn reads_values() {
        let zoned = ColumnType::Time { zoned: true };
        let naive = ColumnType::Time { zoned: false };
        let cases = [
            (ColumnType::Int, "-42", Datum::Int(-42)),
            (ColumnType::Int, "9223372036854775807", Datum::Int(i64::MAX)),
            (ColumnType::Numeric { scale: 2 }, "12.50", Datum::Int(1250)),
            (ColumnType::Numeric { scale: 2 }, "-0.05", Datum::Int(-5)),
            (ColumnType::Numeric { scale: 2 }, "7", Datum::Int(700)),
            (ColumnType::Numeric { scale: 0 }, "7", Datum::Int(7)),
            (ColumnType::Bool, "t", Datum::Bool(true)),
            (ColumnType::Bool, "f", Datum::Bool(false)),
            (
                ColumnType::Text,
                "Upper East Side",
                Datum::Text("Upper East Side".into()),
            ),
            (ColumnType::Text, "", Datum::Text("".into())),
            // Expected values from `date -u -d ... +%s`.
            (zoned, "2024-01-15 10:30:00+00", Datum::Int(1_705_314_600)),
            (
                zoned,
                "2024-02-29 13:47:05.999+00",
                Datum::Int(1_709_214_425),
            ),
            (
                zoned,
                "2024-01-15 16:00:00+05:30",
                Datum::Int(1_705_314_600),
            ),
            (zoned, "2024-01-15 05:30:00-05", Datum::Int(1_705_314_600)),
            (zoned, "1970-01-01 00:00:00+00", Datum::Int(0)),
            (zoned, "1969-12-31 23:59:59.5+00", Datum::Int(-1)),
            (zoned, "1900-03-01 00:00:00+00", Datum::Int(-2_203_891_200)),
            (
                zoned,
                "12345-06-07 00:00:00+00",
                Datum::Int(327_416_947_200),
            ),
            (
                zoned,
                "1901-12-13 20:45:52+00:00:08",
                Datum::Int(-2_147_483_656),
            ),
            // A timestamp reads as the wall clock in UTC, whatever zone the
            // session has.
            (naive, "2024-01-15 10:30:00", Datum::Int(1_705_314_600)),
            (naive, "2024-02-29 13:47:05.999", Datum::Int(1_709_214_425)),
            (naive, "1969-12-31 23:59:59.5", Datum::Int(-1)),
            (naive, "0001-01-01 00:00:00", Datum::Int(-62_135_596_800)),
            // 1 BC, a leap year, is year 0.
            (naive, "0001-01-01 00:00:00 BC", Datum::Int(-62_167_219_200)),
            (
                zoned,
                "0044-03-15 12:00:00+00 BC",
                Datum::Int(-63_517_780_800),
            ),
            // The infinities are times no bucket holds.
            (zoned, "infinity", Datum::Null),
            (zoned, "-infinity", Datum::Null),
            (naive, "infinity", Datum::Null),
            (naive, "-infinity", Datum::Null),
        ];
        for (column_type, text, datum) in cases {
            assert_eq!(read(column_type, text), Ok(datum), "{column_type} {text}");
        }
    }

    /// The ends of the range a timestamp holds, 4714-11-24 BC to
    /// 294276-12-31 AD. Expected values from Howard Hinnant's
    /// `days_from_civil` run in Python.
    #[test]
    fn reads_timestamps_at_the_ends_of_their_range() {
        let zoned = ColumnType::Time { zoned: true };
        let naive = ColumnType::Time { zoned: false };
        let cases = [
            (
                zoned,
                "4714-11-24 00:00:00+00 BC",
                Datum::Int(-210_866_803_200),
            ),
            (
                zoned,
                "294276-12-31 23:59:59.999999+00",
                Datum::Int(9_224_318_015_999),
            ),
            (
                naive,
                "4714-11-24 00:00:00 BC",
                Datum::Int(-210_866_803_200),
            ),
            (
                naive,
                "294276-12-31 23:59:59.999999",
                Datum::Int(9_224_318_015_999),
            ),
        ];
        for (column_type, text, datum) in cases {
            assert_eq!(read(column_type, text), Ok(datum), "{column_type} {text}");
        }
    }

    #[test]
    fn reads_dates_and_uuids() {
        let cases = [
            // Days since 2000-01-01; a date keeps its infinities.
            (ColumnType::Date, "2024-01-15", Datum::Date(8_780)),
            (ColumnType::Date, "0044-03-15 BC", Datum::Date(-746_117)),
            (ColumnType::Date, "infinity", Datum::Date(i32::MAX)),
            (ColumnType::Date, "-infinity", Datum::Date(i32::MIN)),
            (
                ColumnType::Uuid,
                "a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11",
                Datum::Uuid([
                    0xa0, 0xee, 0xbc, 0x99, 0x9c, 0x0b, 0x4e, 0xf8, 0xbb, 0x6d, 0x6b, 0xb9, 0xbd,
                    0x38, 0x0a, 0x11,
                ]),
            ),
        ];
        for (column_type, text, datum) in cases {
            assert_eq!(read(column_type, text), Ok(datum), "{column_type} {text}");
        }
    }

    #[test]
    fn rejects_values() {
        let zoned = ColumnType::Time { zoned: true };
        let naive = ColumnType::Time { zoned: false };
        let cases = [
            (ColumnType::Int, "1.5"),
            (ColumnType::Int, "9223372036854775808"),
            (ColumnType::Int, ""),
            (ColumnType::Numeric { scale: 2 }, "1.234"),
            (ColumnType::Numeric { scale: 2 }, "NaN"),
            (ColumnType::Numeric { scale: 2 }, "Infinity"),
            (ColumnType::Numeric { scale: 2 }, "-Infinity"),
            (ColumnType::Numeric { scale: 2 }, "1e5"),
            (ColumnType::Numeric { scale: 2 }, ".5"),
            (ColumnType::Numeric { scale: 2 }, "1.-5"),
            (ColumnType::Numeric { scale: 0 }, "92233720368547758070"),
            (ColumnType::Numeric { scale: 0 }, "9223372036854775808"),
            (ColumnType::Bool, "true"),
            (zoned, "Infinity"),
            (zoned, "+infinity"),
            (zoned, "0000-01-01 00:00:00+00 BC"),
            // A date part a `date` would refuse: year zero, or digits of
            // the wrong width.
            (zoned, "0000-01-01 00:00:00+00"),
            (naive, "0000-01-01 00:00:00"),
            (zoned, "2024-1-15 00:00:00+00"),
            (zoned, "2024-01-5 00:00:00+00"),
            (zoned, "24-01-15 00:00:00+00"),
            (zoned, "02024-01-15 00:00:00+00"),
            (naive, "12345678-01-01 00:00:00"),
            (zoned, "0044-03-15 12:00:00+00 AD"),
            (zoned, "2024-13-01 00:00:00+00"),
            (zoned, "2024-00-01 00:00:00+00"),
            (zoned, "2024-01-32 00:00:00+00"),
            (zoned, "2024-01-00 00:00:00+00"),
            (zoned, "2024-01-01 24:00:00+00"),
            (zoned, "2024-01-01 00:60:00+00"),
            (zoned, "2024-01-01 00:00:61+00"),
            (zoned, "2024-01-01 00:00+00"),
            (zoned, "2024-01-01 00:00:00:00+00"),
            (zoned, "2024-01-01 00:00:00"),
            (zoned, "2024-01-01T00:00:00+00"),
            (zoned, "2024-01 00:00:00+00"),
            (zoned, "2024-01-01 0a:00:00+00"),
            (zoned, "2024-01-01 00:00:00+0a"),
            (zoned, "2024-01-01 00:00:00+00:0a"),
            (zoned, "2024-01-01 00:00:00+00:00:0a"),
            (zoned, "2024-01-01 00:00:00+00:00:00:00"),
            (zoned, "2024-01-01 00:00:00+"),
            // An offset past an `i64` of seconds, on its own or with the
            // time it shifts.
            (zoned, "2024-01-01 00:00:00+9999999999999999"),
            (zoned, "2024-01-01 00:00:00+00:999999999999999999"),
            (zoned, "2024-01-01 00:00:00-00:00:9223372036854775807"),
            (zoned, "0044-03-15 12:00:00+00:00:9223372036854775807 BC"),
            // A timestamp never carries an offset; one that does was read
            // under the wrong type.
            (naive, "2024-01-01 00:00:00+00"),
            (naive, "2024-01-01 00:00:00-05"),
            (naive, "0044-03-15 12:00:00+00 BC"),
            (naive, "2024-01-01 00:00"),
            (naive, "2024-01-01"),
            (naive, "2023-02-29 00:00:00"),
            (naive, "9999999999-01-01 00:00:00"),
            (ColumnType::Date, "2024-01-15 00:00:00"),
            (ColumnType::Date, "2023-02-29"),
            (ColumnType::Date, "01/15/2024"),
            (ColumnType::Uuid, "A0EEBC99-9C0B-4EF8-BB6D-6BB9BD380A11"),
            (ColumnType::Uuid, "a0eebc999c0b4ef8bb6d6bb9bd380a11"),
        ];
        for (column_type, text) in cases {
            assert_eq!(
                read(column_type, text),
                Err(ValueError::new(column_type, text)),
                "{column_type} {text}"
            );
        }
    }

    /// A binary numeric of base-10000 `digits`, the first worth
    /// `10000^weight`.
    fn numeric_bytes(weight: i16, sign: u16, digits: &[u16]) -> Vec<u8> {
        let count = u16::try_from(digits.len()).unwrap();
        let mut bytes = count.to_be_bytes().to_vec();
        bytes.extend(weight.to_be_bytes());
        bytes.extend(sign.to_be_bytes());
        bytes.extend(0_u16.to_be_bytes());
        for digit in digits {
            bytes.extend(digit.to_be_bytes());
        }
        bytes
    }

    fn micros(unix: i64, micros: i64) -> Vec<u8> {
        ((unix - PG_EPOCH) * MICROS_PER_SECOND + micros)
            .to_be_bytes()
            .to_vec()
    }

    fn assert_reads_binary(cases: &[(ColumnType, Vec<u8>, Datum)]) {
        for (column_type, bytes, datum) in cases {
            assert_eq!(
                read_binary(*column_type, bytes),
                Ok(datum.clone()),
                "{column_type} {bytes:?}"
            );
        }
    }

    #[test]
    fn reads_binary_numbers() {
        let cents = ColumnType::Numeric { scale: 2 };
        let whole = ColumnType::Numeric { scale: 0 };
        assert_reads_binary(&[
            (ColumnType::Int, 7_i16.to_be_bytes().to_vec(), Datum::Int(7)),
            (
                ColumnType::Int,
                (-2_i32).to_be_bytes().to_vec(),
                Datum::Int(-2),
            ),
            (
                ColumnType::Int,
                i64::MAX.to_be_bytes().to_vec(),
                Datum::Int(i64::MAX),
            ),
            (
                cents,
                numeric_bytes(0, NUMERIC_POS, &[12, 5000]),
                Datum::Int(1250),
            ),
            (
                cents,
                numeric_bytes(-1, NUMERIC_NEG, &[500]),
                Datum::Int(-5),
            ),
            (cents, numeric_bytes(0, NUMERIC_POS, &[7]), Datum::Int(700)),
            (cents, numeric_bytes(0, NUMERIC_POS, &[]), Datum::Int(0)),
            // Zero has no digits, so no scale puts it past an `i64`.
            (
                ColumnType::Numeric { scale: 35 },
                numeric_bytes(0, NUMERIC_POS, &[]),
                Datum::Int(0),
            ),
            (
                cents,
                numeric_bytes(2, NUMERIC_POS, &[1, 2345, 6789, 100]),
                Datum::Int(12_345_678_901),
            ),
            (whole, numeric_bytes(0, NUMERIC_POS, &[7]), Datum::Int(7)),
            (
                whole,
                numeric_bytes(4, NUMERIC_POS, &[1]),
                Datum::Int(10_000_000_000_000_000),
            ),
        ]);
    }

    #[test]
    fn reads_binary_bools_text_and_times() {
        let zoned = ColumnType::Time { zoned: true };
        let naive = ColumnType::Time { zoned: false };
        assert_reads_binary(&[
            (ColumnType::Bool, vec![1], Datum::Bool(true)),
            (ColumnType::Bool, vec![0], Datum::Bool(false)),
            (
                ColumnType::Text,
                "Bø".as_bytes().to_vec(),
                Datum::Text("Bø".into()),
            ),
            (ColumnType::Text, vec![], Datum::Text("".into())),
            (zoned, micros(PG_EPOCH, 0), Datum::Int(PG_EPOCH)),
            (zoned, micros(PG_EPOCH, -1), Datum::Int(PG_EPOCH - 1)),
            (
                zoned,
                micros(1_705_314_600, 500_000),
                Datum::Int(1_705_314_600),
            ),
            (zoned, micros(-1, 500_000), Datum::Int(-1)),
            (
                naive,
                micros(1_705_314_600, 999_999),
                Datum::Int(1_705_314_600),
            ),
            (naive, micros(-1, 500_000), Datum::Int(-1)),
            (zoned, i64::MAX.to_be_bytes().to_vec(), Datum::Null),
            (zoned, i64::MIN.to_be_bytes().to_vec(), Datum::Null),
            (naive, i64::MIN.to_be_bytes().to_vec(), Datum::Null),
        ]);
    }

    #[test]
    fn reads_binary_dates_and_uuids() {
        assert_reads_binary(&[
            (
                ColumnType::Date,
                8_780_i32.to_be_bytes().to_vec(),
                Datum::Date(8_780),
            ),
            (
                ColumnType::Date,
                (-746_117_i32).to_be_bytes().to_vec(),
                Datum::Date(-746_117),
            ),
            (
                ColumnType::Date,
                i32::MAX.to_be_bytes().to_vec(),
                Datum::Date(i32::MAX),
            ),
            (
                ColumnType::Uuid,
                (0..16).collect(),
                Datum::Uuid([0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15]),
            ),
        ]);
    }

    #[test]
    fn binary_value_errors() {
        let cents = ColumnType::Numeric { scale: 2 };
        let whole = ColumnType::Numeric { scale: 0 };
        let mut short = numeric_bytes(0, NUMERIC_POS, &[1, 2]);
        short.pop();
        let cases = [
            (ColumnType::Int, vec![0; 3]),
            (ColumnType::Int, vec![]),
            (ColumnType::Int, vec![0; 9]),
            (cents, numeric_bytes(0, NUMERIC_POS, &[1, 2340])),
            (cents, numeric_bytes(-2, NUMERIC_POS, &[1])),
            (cents, numeric_bytes(0, 0xc000, &[])),
            (cents, numeric_bytes(0, 0xd000, &[])),
            (cents, numeric_bytes(0, 0xf000, &[])),
            (cents, short),
            (cents, numeric_bytes(0, NUMERIC_POS, &[1])[..5].to_vec()),
            (whole, numeric_bytes(10, NUMERIC_POS, &[9999])),
            (
                whole,
                numeric_bytes(4, NUMERIC_POS, &[922, 3372, 368, 5477, 5808]),
            ),
            (ColumnType::Bool, vec![2]),
            (ColumnType::Bool, vec![]),
            (ColumnType::Text, vec![0xff]),
            (ColumnType::Time { zoned: true }, vec![0; 4]),
            (ColumnType::Time { zoned: false }, vec![0; 9]),
            (ColumnType::Date, vec![0; 8]),
            (ColumnType::Date, vec![0; 3]),
            (ColumnType::Uuid, vec![0; 15]),
            (ColumnType::Uuid, vec![0; 17]),
        ];
        for (column_type, bytes) in cases {
            assert_eq!(
                read_binary(column_type, &bytes),
                Err(ValueError::binary(column_type, &bytes)),
                "{column_type} {bytes:?}"
            );
        }
        assert_eq!(
            ValueError::binary(ColumnType::Int, &[1, 0xab]).to_string(),
            r#"can't read "\\x01ab" as an integer"#
        );
    }

    #[test]
    fn error_display() {
        let cases = [
            (ColumnType::Int, "x", r#"can't read "x" as an integer"#),
            (
                ColumnType::Numeric { scale: 2 },
                "x",
                r#"can't read "x" as a numeric of scale 2"#,
            ),
            (ColumnType::Bool, "x", r#"can't read "x" as a boolean"#),
            (ColumnType::Text, "x", r#"can't read "x" as text"#),
            (
                ColumnType::Time { zoned: true },
                "x",
                r#"can't read "x" as a timestamptz"#,
            ),
            (
                ColumnType::Time { zoned: false },
                "x",
                r#"can't read "x" as a timestamp"#,
            ),
            (ColumnType::Date, "x", r#"can't read "x" as a date"#),
            (ColumnType::Uuid, "x", r#"can't read "x" as a uuid"#),
        ];
        for (column_type, text, message) in cases {
            assert_eq!(ValueError::new(column_type, text).to_string(), message);
        }
        let placed = ValueError::new(ColumnType::Int, "x")
            .at("public.trips", &Identifier::new("fare").unwrap());
        assert_eq!(
            placed.to_string(),
            r#"can't read "x" as an integer in column fare of public.trips"#
        );
    }

    #[test]
    fn scaled_boundaries_and_exponents() {
        // Exponents -4..=18, with a mantissa that fits u64.
        for exponent in -4_i32..=18_i32 {
            let (digits, weight, scale) = if exponent < 0 {
                // Single digit 10_000 divisible by 10^1..=10^4? Use 10^4 via [1, 0].
                let shift = exponent.unsigned_abs();
                let digit = u16::try_from(10_u64.pow(shift)).unwrap();
                (vec![digit], 0, 0_u32)
            } else {
                (vec![1], 0, u32::try_from(exponent).unwrap())
            };
            let actual = scaled(digits.iter().copied(), weight, false, scale);
            let expected = scaled_digit_by_digit(&digits, weight, false, scale);
            assert_eq!(actual, expected, "exponent {exponent}");
        }
        // Specialized negative exponents -1, -2, -3, -4 (exact and inexact).
        for (scale, digit, expected) in [
            (0, 1230, None),
            (3, 1230, Some(123)),
            (2, 1200, Some(12)),
            (1, 1000, Some(1)),
            (0, 0, Some(0)),
        ] {
            let digits = [digit];
            let actual = scaled(digits.into_iter(), -1, false, scale);
            assert_eq!(actual, expected, "scale {scale} digit {digit}");
            assert_eq!(actual, scaled_digit_by_digit(&digits, -1, false, scale));
        }
        // Inexact negative exponents -1..-4 return None.
        for scale in 0..=3 {
            assert_eq!(scaled([1234].into_iter(), -1, false, scale), None);
        }
        // Exact i64::MAX and i64::MIN for a mantissa that fits u64 (5 digits).
        let max_digits = [922, 3372, 368, 5477, 5807];
        assert_eq!(scaled(max_digits.into_iter(), 4, false, 0), Some(i64::MAX));
        let min_digits = [922, 3372, 368, 5477, 5808];
        assert_eq!(scaled(min_digits.into_iter(), 4, true, 0), Some(i64::MIN));
        assert_eq!(scaled(min_digits.into_iter(), 4, false, 0), None);
        // u128 overflow path: 6 digits with trailing zero divides back into i64::MIN.
        let wide_min = [922, 3372, 368, 5477, 5808, 0];
        assert_eq!(scaled(wide_min.into_iter(), 4, true, 0), Some(i64::MIN));
        assert_eq!(scaled(wide_min.into_iter(), 4, false, 0), None);
        // Wide value with exponent >= 0 cannot fit in i64.
        assert_eq!(scaled(wide_min.into_iter(), 5, false, 0), None);
        // Wide value with negative exponent < -4 (exact and inexact).
        let wide_div = [922, 3372, 368, 5477, 5807, 0, 0];
        assert_eq!(scaled(wide_div.into_iter(), 4, false, 0), Some(i64::MAX));
        let wide_inexact = [922, 3372, 368, 5477, 5807, 0, 1];
        assert_eq!(scaled(wide_inexact.into_iter(), 4, false, 0), None);
    }

    #[test]
    fn timestamp_iso_fast_path_and_general_edge_cases() {
        // Fast path: 4-digit AD ISO, with/without fraction, +00 and non-UTC offsets.
        let cases = [
            ("1970-01-01 00:00:00", false, Some(0)),
            ("1970-01-01 00:00:00+00", true, Some(0)),
            ("1970-01-01 00:00:00.999999+00", true, Some(0)),
            ("1970-01-01 00:00:00.5", false, Some(0)),
            ("2024-02-29 23:59:59+00", true, Some(1_709_251_199)),
            ("2024-02-29 23:59:60+00", true, Some(1_709_251_200)),
            ("2024-01-15 12:30:00+02:00", true, Some(1_705_314_600)),
            ("2024-01-15 08:30:00.25-02", true, Some(1_705_314_600)),
            ("2024-01-15 10:30:01+00:00:01", true, Some(1_705_314_600)),
            // General fallback: BC and >4-digit year.
            ("0001-01-01 00:00:00+00 BC", true, Some(-62_167_219_200)),
            ("10000-01-01 00:00:00+00", true, Some(253_402_300_800)),
            ("10000-01-01 00:00:00", false, Some(253_402_300_800)),
            // Invalid dates, times, and offset mismatches.
            ("2023-02-29 00:00:00+00", true, None),
            ("0000-01-01 00:00:00+00", true, None),
            ("2024-13-01 00:00:00+00", true, None),
            ("2024-04-31 00:00:00+00", true, None),
            ("2024-01-15 24:00:00+00", true, None),
            ("2024-01-15 10:60:00+00", true, None),
            ("2024-01-15 10:30:61+00", true, None),
            ("2024-01-15 10:30:00", true, None),
            ("2024-01-15 10:30:00.5", true, None),
            ("2024-01-15 10:30:00+00", false, None),
            ("2024-01-15 10:30:00.5+00", false, None),
            ("2024-01-15 10:30:00+02", false, None),
            ("2024-01-15 10:30:00+xx", true, None),
        ];
        for (text, zoned, expected) in cases {
            assert_eq!(timestamp(text, zoned), expected, "{text} (zoned={zoned})");
        }
    }

    #[test]
    fn decimal_pad_boundaries_i64_limits_and_invalid_inputs() {
        // pad == 0 and pad > 0 on u64 fast path.
        assert_eq!(decimal("123.45", 2), Some(12_345));
        assert_eq!(decimal("-123.45", 2), Some(-12_345));
        assert_eq!(decimal("123", 0), Some(123));
        assert_eq!(decimal("123", 4), Some(1_230_000));
        assert_eq!(decimal("123.4", 4), Some(1_234_000));
        assert_eq!(decimal("0", 18), Some(0));
        // i64::MIN and i64::MAX through read().
        let scale0 = ColumnType::Numeric { scale: 0 };
        assert_eq!(
            read(scale0, &i64::MIN.to_string()),
            Ok(Datum::Int(i64::MIN))
        );
        assert_eq!(
            read(scale0, &i64::MAX.to_string()),
            Ok(Datum::Int(i64::MAX))
        );
        assert!(read(scale0, "9223372036854775808").is_err());
        assert!(read(scale0, "-9223372036854775809").is_err());
        // pad > 0 pushing a u64-fitting mantissa into i128.
        assert_eq!(
            decimal("1", 30),
            Some(1_000_000_000_000_000_000_000_000_000_000)
        );
        // Invalid shapes.
        for bad in ["", "-", ".", ".5", "1.2.3", "1a", "1.2b", "+1", "1.234"] {
            assert_eq!(decimal(bad, 2), None, "bad decimal {bad:?}");
        }
    }
}
