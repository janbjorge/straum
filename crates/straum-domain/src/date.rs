//! Dates as PostgreSQL keeps them: days since 2000-01-01 in an `i32`, its
//! greatest and least values standing for `infinity` and `-infinity`.
//! Text comes in and goes out as PostgreSQL prints a date under
//! `DateStyle = ISO`: `2024-01-15`, `0044-03-15 BC`, `infinity`. The
//! stream reads a date's text with [`parse_date`], an ask's parameter is
//! read the same way, and an answer prints a date with [`format_date`].
//! [`parse_calendar_day`] holds the grammar of the day itself, so a
//! timestamp's date part reads by the same rules as a date.

/// `DATEVAL_NOEND` and `DATEVAL_NOBEGIN` in PostgreSQL's `date.h`.
const DATE_INFINITY: i32 = i32::MAX;
const DATE_MINUS_INFINITY: i32 = i32::MIN;
/// The first day a date holds, 4714-11-24 BC (Julian day 0), and the day
/// past the last, 5874898-01-01, both in days since 2000-01-01
/// (`IS_VALID_DATE`).
const FIRST_DAY: i64 = -2_451_545;
const END_DAY: i64 = 2_145_031_949;
/// Days from 1970-01-01 to 2000-01-01, PostgreSQL's epoch.
const PG_EPOCH_DAYS: i64 = 10_957;
/// Days from 0000-03-01 to 1970-01-01 in the proleptic Gregorian calendar.
const UNIX_EPOCH_DAYS: i64 = 719_468;
const DAYS_PER_ERA: i64 = 146_097;
const YEARS_PER_ERA: i64 = 400;
/// PostgreSQL pads a year to four digits, and the last year a date holds
/// has seven.
const LEAST_YEAR_DIGITS: usize = 4;
const MOST_YEAR_DIGITS: usize = 7;
/// Length of `-MM-DD` after the year.
const MONTH_DAY_SUFFIX: usize = 6;
/// Past this many years from year 0 the day count could overflow; no
/// date or timestamp PostgreSQL keeps comes near.
const FARTHEST_YEAR: i64 = 1_000_000_000;
const BEFORE_CHRIST: &str = " BC";

/// Which way a date's year counts: up from 1 AD, or back from 1 BC.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Era {
    AnnoDomini,
    BeforeChrist,
}

/// A day of the proleptic Gregorian calendar; year 0 is 1 BC.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Civil {
    year: i64,
    month: i64,
    day: i64,
}

/// A date's text as PostgreSQL prints it, in days since 2000-01-01.
/// `None` for any other spelling, such as `2024-1-5`, `20240115` or a
/// day the month lacks: one spelling per date, so a filter's value finds
/// the dates an answer prints so.
pub fn parse_date(text: &str) -> Option<i32> {
    match text {
        "infinity" => return Some(DATE_INFINITY),
        "-infinity" => return Some(DATE_MINUS_INFINITY),
        _ => {}
    }
    let (text, era) = match text.strip_suffix(BEFORE_CHRIST) {
        Some(text) => (text, Era::BeforeChrist),
        None => (text, Era::AnnoDomini),
    };
    let days = parse_calendar_day(text, era)? - PG_EPOCH_DAYS;
    if !(FIRST_DAY..END_DAY).contains(&days) {
        return None;
    }
    i32::try_from(days).ok()
}

/// A calendar day's text, `2024-01-15`, with the era its year counts in,
/// in days since 1970-01-01. `None` for any spelling PostgreSQL doesn't
/// print, for year 0, and for a day the calendar lacks. A year has four
/// to seven digits, which holds every date and timestamp PostgreSQL
/// keeps, and keeps a timestamp's seconds far inside an `i64`.
pub fn parse_calendar_day(text: &str, era: Era) -> Option<i64> {
    let bytes = text.as_bytes();
    let year_length = bytes.len().checked_sub(MONTH_DAY_SUFFIX)?;
    if !(LEAST_YEAR_DIGITS..=MOST_YEAR_DIGITS).contains(&year_length) {
        return None;
    }
    // Past four digits a year has no leading zero, as PostgreSQL prints it.
    if year_length > LEAST_YEAR_DIGITS && bytes[0] == b'0' {
        return None;
    }
    let (year, month_day) = bytes.split_at(year_length);
    if month_day[0] != b'-' || month_day[3] != b'-' {
        return None;
    }
    let year = digits(year)?;
    // 1 BC is year 0, 2 BC year -1; there is no year 0 either way.
    if year == 0 {
        return None;
    }
    let year = match era {
        Era::AnnoDomini => year,
        Era::BeforeChrist => 1 - year,
    };
    days_from_civil(year, digits(&month_day[1..3])?, digits(&month_day[4..])?)
}

/// A date, days since 2000-01-01, as PostgreSQL prints it.
pub fn format_date(days: i32) -> String {
    match days {
        DATE_INFINITY => return "infinity".to_owned(),
        DATE_MINUS_INFINITY => return "-infinity".to_owned(),
        _ => {}
    }
    let Civil { year, month, day } = civil_from_days(i64::from(days) + PG_EPOCH_DAYS);
    if year <= 0 {
        return format!("{:04}-{month:02}-{day:02}{BEFORE_CHRIST}", 1 - year);
    }
    format!("{year:04}-{month:02}-{day:02}")
}

/// Days in `month` of proleptic Gregorian `year` (year 0 is 1 BC).
fn days_in_month(year: i64, month: i64) -> i64 {
    match month {
        4 | 6 | 9 | 11 => 30,
        2 => {
            let leap = (year.trailing_zeros() >= 2 && year % 100 != 0) || year % 400 == 0;
            if leap { 29 } else { 28 }
        }
        _ => 31,
    }
}

/// Days since 1970-01-01, after Howard Hinnant's `days_from_civil`.
/// `None` for a month or day the calendar lacks, such as 2023-02-29, and
/// for a year too far out to count in days.
pub(crate) fn days_from_civil(year: i64, month: i64, day: i64) -> Option<i64> {
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }
    if !(-FARTHEST_YEAR..=FARTHEST_YEAR).contains(&year) {
        return None;
    }
    if day > 28 && day > days_in_month(year, month) {
        return None;
    }
    let year = if month <= 2 { year - 1 } else { year };
    let era = year.div_euclid(YEARS_PER_ERA);
    let year_of_era = year - era * YEARS_PER_ERA;
    let day_of_year = (153 * ((month + 9) % 12) + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    Some(era * DAYS_PER_ERA + day_of_era - UNIX_EPOCH_DAYS)
}

/// The calendar day of `days` since 1970-01-01, after Howard Hinnant's
/// `civil_from_days`.
fn civil_from_days(days: i64) -> Civil {
    let shifted = days + UNIX_EPOCH_DAYS;
    let era = shifted.div_euclid(DAYS_PER_ERA);
    let day_of_era = shifted - era * DAYS_PER_ERA;
    let year_of_era =
        (day_of_era - day_of_era / 1460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_from_march = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * month_from_march + 2) / 5 + 1;
    let month = if month_from_march < 10 {
        month_from_march + 3
    } else {
        month_from_march - 9
    };
    let year = year_of_era + era * YEARS_PER_ERA;
    let year = if month <= 2 { year + 1 } else { year };
    Civil { year, month, day }
}

/// Digits only, no sign. Callers pass at most [`MOST_YEAR_DIGITS`] bytes.
fn digits(bytes: &[u8]) -> Option<i64> {
    let mut value: i64 = 0;
    for &byte in bytes {
        let digit = byte.wrapping_sub(b'0');
        if digit > 9 {
            return None;
        }
        value = value * 10 + i64::from(digit);
    }
    Some(value)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_dates_as_postgresql_prints_them() {
        // Expected days from `SELECT d - date '2000-01-01'` in PostgreSQL.
        let cases = [
            ("2000-01-01", 0),
            ("2024-01-15", 8_780),
            ("1999-12-31", -1),
            ("1970-01-01", -10_957),
            ("2024-02-29", 8_825),
            ("0001-01-01", -730_119),
            ("0001-12-31 BC", -730_120),
            ("0044-03-15 BC", -746_117),
            ("4714-11-24 BC", -2_451_545),
            ("12345-06-07", 3_778_591),
            ("5874897-12-31", 2_145_031_948),
            ("infinity", DATE_INFINITY),
            ("-infinity", DATE_MINUS_INFINITY),
        ];
        for (text, days) in cases {
            assert_eq!(parse_date(text), Some(days), "{text}");
            assert_eq!(format_date(days), text, "{days}");
        }
    }

    #[test]
    fn refuses_other_spellings_and_days_no_date_holds() {
        let cases = [
            "",
            "2024-1-15",
            "2024-01-5",
            "24-01-15",
            "02024-01-15",
            "20240115",
            "2024/01/15",
            "2024-01-15 00:00:00",
            "2024-01-15 AD",
            "2024-01-15 bc",
            "2023-02-29",
            "2024-04-31",
            "2024-13-01",
            "2024-00-01",
            "2024-01-00",
            "2024-01-32",
            "0000-01-01",
            "0000-01-01 BC",
            "4714-11-23 BC",
            "5874898-01-01",
            "99999999-01-01",
            "+2024-01-15",
            "-2024-01-15",
            "2024-+1-15",
            "Infinity",
            "+infinity",
        ];
        for text in cases {
            assert_eq!(parse_date(text), None, "{text}");
        }
    }

    /// Every day from 600 BC to 2600 AD goes to text and back, one day
    /// after the one before.
    #[test]
    fn every_day_reads_back_as_written() {
        let first = parse_date("0600-01-01 BC").unwrap();
        let last = parse_date("2600-12-31").unwrap();
        let mut previous = format_date(first - 1);
        for days in first..=last {
            let text = format_date(days);
            assert_eq!(parse_date(&text), Some(days), "{text}");
            assert_ne!(text, previous);
            previous = text;
        }
    }

    /// Years of five and six digits, which a timestamp prints, read in
    /// both eras. Expected days from Howard Hinnant's `days_from_civil`
    /// run in Python.
    #[test]
    fn reads_calendar_days_of_long_years_in_both_eras() {
        let cases = [
            ("12345-06-07", Era::AnnoDomini, 3_789_548),
            ("294276-12-31", Era::AnnoDomini, 106_762_939),
            ("12345-06-07", Era::BeforeChrist, -5_227_923),
            ("4714-11-24", Era::BeforeChrist, -2_440_588),
            ("0001-01-01", Era::BeforeChrist, -719_528),
        ];
        for (text, era, days) in cases {
            assert_eq!(parse_calendar_day(text, era), Some(days), "{text} {era:?}");
        }
        let refused = [
            "0000-01-01",
            "00000-01-01",
            "012345-06-07",
            "123-06-07",
            "12345678-01-01",
            "12345-6-07",
            "12345-06-7",
            "12345-02-30",
            "2024-01-15 BC",
        ];
        for text in refused {
            for era in [Era::AnnoDomini, Era::BeforeChrist] {
                assert_eq!(parse_calendar_day(text, era), None, "{text} {era:?}");
            }
        }
    }

    #[test]
    fn days_from_civil_refuses_what_no_calendar_holds() {
        assert_eq!(days_from_civil(1970, 1, 1), Some(0));
        assert_eq!(days_from_civil(2000, 2, 29), Some(11_016));
        assert_eq!(days_from_civil(2024, 2, 29), Some(19_782));
        assert_eq!(days_from_civil(1900, 2, 29), None);
        assert_eq!(days_from_civil(2100, 2, 29), None);
        assert_eq!(days_from_civil(2023, 2, 29), None);
        assert_eq!(days_from_civil(2024, 2, 30), None);
        assert_eq!(days_from_civil(0, 2, 29), Some(-719_469));
        assert_eq!(days_from_civil(-1, 2, 29), None);
        assert_eq!(days_from_civil(-100, 2, 29), None);
        assert_eq!(days_from_civil(-400, 2, 29), Some(-865_566));
        assert_eq!(days_from_civil(2024, 1, 0), None);
        assert_eq!(days_from_civil(2024, 1, 32), None);
        assert_eq!(days_from_civil(i64::MIN, 1, 1), None);
        assert_eq!(days_from_civil(i64::MAX, 3, 1), None);

        let month_lengths = [31, 28, 31, 30, 31, 30, 31, 31, 30, 31, 30, 31];
        for (index, &last_day) in month_lengths.iter().enumerate() {
            let month = i64::try_from(index + 1).unwrap();
            assert!(
                days_from_civil(2023, month, last_day).is_some(),
                "2023-{month}-{last_day}"
            );
            assert_eq!(
                days_from_civil(2023, month, last_day + 1),
                None,
                "2023-{month}-{}",
                last_day + 1
            );
        }
    }
}
