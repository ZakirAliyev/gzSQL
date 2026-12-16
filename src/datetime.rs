//! Dates and times, in the calendar that is used today for all years.
//!
//! A date is the number of days since 1970-01-01, a timestamp the number of
//! microseconds since its midnight. Timestamps are in UTC: the time zones of
//! the world change by law, and a database from scratch has no list of them.

use std::time::SystemTime;

pub const MICROS_PER_SECOND: i64 = 1_000_000;
const MICROS_PER_HOUR: i64 = 3600 * MICROS_PER_SECOND;
pub const MICROS_PER_DAY: i64 = 24 * MICROS_PER_HOUR;

/// 0001-01-01 and 9999-12-31.
const FIRST_DAY: i64 = -719_162;
const LAST_DAY: i64 = 2_932_896;

pub fn now() -> i64 {
    let since_1970 = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH);
    since_1970.map_or(0, |time| time.as_micros() as i64) // fits for 292,000 years
}

pub fn valid_date(days: i64) -> Option<i32> {
    let valid = (FIRST_DAY..=LAST_DAY).contains(&days);
    i32::try_from(days).ok().filter(|_| valid)
}

pub fn valid_timestamp(micros: i64) -> Option<i64> {
    valid_date(micros.div_euclid(MICROS_PER_DAY)).map(|_| micros)
}

pub fn date_of(micros: i64) -> i32 {
    micros.div_euclid(MICROS_PER_DAY) as i32 // at most LAST_DAY
}

pub fn midnight(days: i32) -> i64 {
    i64::from(days) * MICROS_PER_DAY
}

fn is_leap(year: i64) -> bool {
    (year % 4 == 0 && year % 100 != 0) || year % 400 == 0
}

fn days_in_month(year: i64, month: i64) -> i64 {
    match month {
        2 => 28 + i64::from(is_leap(year)),
        4 | 6 | 9 | 11 => 30,
        _ => 31,
    }
}

// Both calculations count from 0000-03-01. Then a leap day is the last day of
// its year, and 400 years always have 146,097 days.

fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let year = year - i64::from(month <= 2);
    let era = year.div_euclid(400);
    let year_of_era = year.rem_euclid(400);
    let day_of_year = (153 * ((month + 9) % 12) + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era * 146_097 + day_of_era - 719_468
}

/// Year, month and day.
pub fn civil_from_days(days: i32) -> (i64, i64, i64) {
    let days = i64::from(days) + 719_468;
    let era = days.div_euclid(146_097);
    let day_of_era = days.rem_euclid(146_097);
    let year_of_era =
        (day_of_era - day_of_era / 1460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * month + 2) / 5 + 1;
    let month = if month < 10 { month + 3 } else { month - 9 };
    let year = year_of_era + era * 400 + i64::from(month <= 2);
    (year, month, day)
}

// ---- text ----

struct Text<'a>(&'a [u8]);

impl Text<'_> {
    /// Reads exactly `count` digits.
    fn number(&mut self, count: usize) -> Option<i64> {
        let (digits, rest) = self.0.split_at_checked(count)?;
        self.0 = rest;
        digits.iter().try_fold(0, |sum, c| {
            c.is_ascii_digit().then(|| sum * 10 + i64::from(c - b'0'))
        })
    }

    fn eat(&mut self, choices: &[u8]) -> Option<u8> {
        let first = *self.0.first()?;
        let found = choices.contains(&first).then_some(first)?;
        self.0 = &self.0[1..];
        Some(found)
    }

    fn date(&mut self) -> Option<i32> {
        let year = self.number(4)?;
        self.eat(b"-")?;
        let month = self.number(2)?;
        self.eat(b"-")?;
        let day = self.number(2)?;
        let valid = year >= 1
            && (1..=12).contains(&month)
            && (1..=days_in_month(year, month)).contains(&day);
        valid.then(|| days_from_civil(year, month, day) as i32)
    }

    /// Reads `10:30`, `10:30:15` or `10:30:15.5`.
    fn time(&mut self) -> Option<i64> {
        let hour = self.number(2).filter(|n| *n < 24)?;
        self.eat(b":")?;
        let minute = self.number(2).filter(|n| *n < 60)?;
        let mut micros = (hour * 60 + minute) * 60 * MICROS_PER_SECOND;
        if self.eat(b":").is_some() {
            micros += self.number(2).filter(|n| *n < 60)? * MICROS_PER_SECOND;
            if self.eat(b".").is_some() {
                let count = self.0.iter().take_while(|c| c.is_ascii_digit()).count();
                let (digits, rest) = self.0.split_at(count);
                // Digits after the sixth are left out.
                for (i, c) in digits.iter().take(6).enumerate() {
                    micros += i64::from(c - b'0') * 10_i64.pow(5 - i as u32);
                }
                self.0 = rest;
                (count > 0).then_some(())?;
            }
        }
        Some(micros)
    }

    /// Reads `Z`, `+04`, `+04:00` or `+0400`, or nothing, which means UTC.
    fn offset(&mut self) -> Option<i64> {
        if self.0.is_empty() || self.eat(b"Zz").is_some() {
            return Some(0);
        }
        let sign = if self.eat(b"+-")? == b'-' { -1 } else { 1 };
        let hours = self.number(2).filter(|n| *n < 24)?;
        let colon = self.eat(b":").is_some();
        let minutes = if colon || !self.0.is_empty() {
            self.number(2).filter(|n| *n < 60)?
        } else {
            0
        };
        Some(sign * (hours * 60 + minutes) * 60 * MICROS_PER_SECOND)
    }
}

/// Reads `2026-12-14`. If a time follows, it must be right but is left out.
pub fn parse_date(text: &str) -> Option<i32> {
    let mut rest = Text(text.trim().as_bytes());
    let date = rest.date()?;
    (rest.0.is_empty() || parse_timestamp(text).is_some()).then_some(date)
}

pub fn is_plain_date(text: &str) -> bool {
    let mut rest = Text(text.trim().as_bytes());
    rest.date().is_some() && rest.0.is_empty()
}

/// Reads `2026-12-14 10:30:15.5+04:00`; only the date is needed. A time with an
/// offset is turned into UTC.
pub fn parse_timestamp(text: &str) -> Option<i64> {
    let mut rest = Text(text.trim().as_bytes());
    let date = midnight(rest.date()?);
    if rest.0.is_empty() {
        return Some(date);
    }
    rest.eat(b" Tt")?;
    let time = rest.time()?;
    let offset = rest.offset()?;
    let micros = date + time - offset;
    rest.0.is_empty().then(|| valid_timestamp(micros))?
}

pub fn show_date(days: i32) -> String {
    let (year, month, day) = civil_from_days(days);
    format!("{year:04}-{month:02}-{day:02}")
}

pub fn show_timestamp(micros: i64) -> String {
    let seconds = micros.rem_euclid(MICROS_PER_DAY) / MICROS_PER_SECOND;
    let (hour, minute, second) = (seconds / 3600, seconds / 60 % 60, seconds % 60);
    let date = show_date(date_of(micros));
    let mut text = format!("{date} {hour:02}:{minute:02}:{second:02}");
    let fraction = micros.rem_euclid(MICROS_PER_SECOND);
    if fraction > 0 {
        text.push_str(format!(".{fraction:06}").trim_end_matches('0'));
    }
    text
}

// ---- calculating ----

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Unit {
    Second,
    Minute,
    Hour,
    Day,
    Week,
    Month,
    Quarter,
    Year,
}

impl Unit {
    pub fn parse(name: &str) -> Option<Unit> {
        Some(match name.to_lowercase().as_str() {
            "second" => Unit::Second,
            "minute" => Unit::Minute,
            "hour" => Unit::Hour,
            "day" => Unit::Day,
            "week" => Unit::Week,
            "month" => Unit::Month,
            "quarter" => Unit::Quarter,
            "year" => Unit::Year,
            _ => return None,
        })
    }

    /// `None` for a month and more, which are not always equally long.
    pub fn micros(self) -> Option<i64> {
        match self.length() {
            Length::Micros(length) => Some(length),
            Length::Months(_) => None,
        }
    }

    /// Whether it is shorter than a day, so that a date cannot use it.
    pub fn is_time(self) -> bool {
        matches!(self, Unit::Second | Unit::Minute | Unit::Hour)
    }

    /// Its length: in microseconds, or in months, which have no fixed length.
    fn length(self) -> Length {
        match self {
            Unit::Second => Length::Micros(MICROS_PER_SECOND),
            Unit::Minute => Length::Micros(60 * MICROS_PER_SECOND),
            Unit::Hour => Length::Micros(MICROS_PER_HOUR),
            Unit::Day => Length::Micros(MICROS_PER_DAY),
            Unit::Week => Length::Micros(7 * MICROS_PER_DAY),
            Unit::Month => Length::Months(1),
            Unit::Quarter => Length::Months(3),
            Unit::Year => Length::Months(12),
        }
    }
}

enum Length {
    Micros(i64),
    Months(i64),
}

/// A month after January 31 is the last day of February. `None` outside the
/// years 1 to 9999.
pub fn add(micros: i64, unit: Unit, count: i64) -> Option<i64> {
    let months = match unit.length() {
        Length::Micros(length) => {
            return valid_timestamp(micros.checked_add(count.checked_mul(length)?)?);
        }
        Length::Months(length) => count.checked_mul(length)?,
    };
    let (year, month, day) = civil_from_days(date_of(micros));
    let months = (year * 12 + month - 1).checked_add(months)?;
    let (year, month) = (months.div_euclid(12), months.rem_euclid(12) + 1);
    if !(1..=9999).contains(&year) {
        return None;
    }
    let day = day.min(days_in_month(year, month));
    let date = days_from_civil(year, month, day) * MICROS_PER_DAY;
    Some(date + micros.rem_euclid(MICROS_PER_DAY))
}

/// How many whole units lie between two times.
pub fn difference(from: i64, to: i64, unit: Unit) -> i64 {
    if from > to {
        return -difference(to, from, unit);
    }
    let length = match unit.length() {
        Length::Micros(length) => return (to - from) / length,
        Length::Months(length) => length,
    };
    let months = |micros| {
        let (year, month, _) = civil_from_days(date_of(micros));
        year * 12 + month
    };
    let mut count = months(to) - months(from);
    // From January 31 to February 10 is not a whole month yet.
    if add(from, Unit::Month, count).is_none_or(|reached| reached > to) {
        count -= 1;
    }
    count / length
}

/// The start of the unit that contains the time. Weeks start on Monday.
pub fn truncate(micros: i64, unit: Unit) -> Option<i64> {
    let days = date_of(micros);
    let (year, month, _) = civil_from_days(days);
    let start_of = |month| days_from_civil(year, month, 1) * MICROS_PER_DAY;
    valid_timestamp(match unit {
        Unit::Second => micros - micros.rem_euclid(MICROS_PER_SECOND),
        Unit::Minute => micros - micros.rem_euclid(60 * MICROS_PER_SECOND),
        Unit::Hour => micros - micros.rem_euclid(MICROS_PER_HOUR),
        Unit::Day => midnight(days),
        Unit::Week => midnight(days) - (weekday(days) - 1) * MICROS_PER_DAY,
        Unit::Month => start_of(month),
        Unit::Quarter => start_of((month - 1) / 3 * 3 + 1),
        Unit::Year => start_of(1),
    })
}

/// 1 for Monday to 7 for Sunday.
fn weekday(days: i32) -> i64 {
    // 1970-01-01 was a Thursday.
    (i64::from(days) + 3).rem_euclid(7) + 1
}

/// What EXTRACT can take out of a time.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Part {
    Unit(Unit),
    /// 0 for Sunday to 6 for Saturday.
    WeekDay,
    /// The same with 7 for Sunday.
    IsoWeekDay,
    DayOfYear,
    /// Seconds since 1970.
    Epoch,
}

impl Part {
    pub fn parse(name: &str) -> Option<Part> {
        Some(match name.to_lowercase().as_str() {
            "dow" => Part::WeekDay,
            "isodow" => Part::IsoWeekDay,
            "doy" => Part::DayOfYear,
            "epoch" => Part::Epoch,
            name => Part::Unit(Unit::parse(name)?),
        })
    }

    pub fn of(self, micros: i64) -> i64 {
        let days = date_of(micros);
        let (year, month, day) = civil_from_days(days);
        let seconds = micros.rem_euclid(MICROS_PER_DAY) / MICROS_PER_SECOND;
        let day_of_year = |days: i64, year| days - days_from_civil(year, 1, 1) + 1;
        match self {
            Part::Unit(Unit::Second) => seconds % 60,
            Part::Unit(Unit::Minute) => seconds / 60 % 60,
            Part::Unit(Unit::Hour) => seconds / 3600,
            Part::Unit(Unit::Day) => day,
            Part::Unit(Unit::Week) => {
                // A week belongs to the year of its Thursday.
                let thursday = days + 4 - weekday(days) as i32;
                let (year, ..) = civil_from_days(thursday);
                (day_of_year(thursday.into(), year) - 1) / 7 + 1
            }
            Part::Unit(Unit::Month) => month,
            Part::Unit(Unit::Quarter) => (month - 1) / 3 + 1,
            Part::Unit(Unit::Year) => year,
            Part::WeekDay => weekday(days) % 7,
            Part::IsoWeekDay => weekday(days),
            Part::DayOfYear => day_of_year(days.into(), year),
            Part::Epoch => micros.div_euclid(MICROS_PER_SECOND),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn t(text: &str) -> i64 {
        parse_timestamp(text).unwrap_or_else(|| panic!("{text}"))
    }

    /// Walks through every day of all years and counts along.
    #[test]
    fn every_day_has_its_date() {
        let (mut year, mut month, mut day) = (1, 1, 1);
        for days in FIRST_DAY as i32..=LAST_DAY as i32 {
            assert_eq!(civil_from_days(days), (year, month, day));
            assert_eq!(days_from_civil(year, month, day), i64::from(days));
            day += 1;
            if day > days_in_month(year, month) {
                (month, day) = (month + 1, 1);
            }
            if month > 12 {
                (year, month) = (year + 1, 1);
            }
        }
        assert_eq!((year, month, day), (10_000, 1, 1));
        assert_eq!(civil_from_days(0), (1970, 1, 1));
    }

    #[test]
    fn reads_and_writes_times() {
        for (text, wanted) in [
            ("2026-12-14", "2026-12-14 00:00:00"),
            ("2026-12-14 10:30", "2026-12-14 10:30:00"),
            ("2026-12-14T10:30:15.25Z", "2026-12-14 10:30:15.25"),
            ("2026-12-14 01:00:00+04", "2026-12-13 21:00:00"),
            ("2026-12-31 23:30:00-01:30", "2027-01-01 01:00:00"),
            (
                "2026-12-14 10:30:15.1234567+0400",
                "2026-12-14 06:30:15.123456",
            ),
            (" 0001-01-01 00:00:00.000001 ", "0001-01-01 00:00:00.000001"),
        ] {
            assert_eq!(show_timestamp(t(text)), wanted, "{text}");
        }
        for text in [
            "",
            "2026",
            "2026-13-01",
            "2026-02-29",
            "2026-00-10",
            "0000-01-01",
            "2026-1-1",
            "2026-12-14 25:00",
            "2026-12-14 10",
            "2026-12-14 10:60",
            "2026-12-14 10:30:15.",
            "2026-12-14 10:30 x",
            "2026-12-14x",
            "0001-01-01 00:00+01",
            "20ə6-12-14",
        ] {
            assert!(parse_timestamp(text).is_none(), "{text}");
            assert!(parse_date(text).is_none(), "{text}");
        }
        assert_eq!(
            parse_date("2024-02-29").map(show_date).unwrap(),
            "2024-02-29"
        );
        assert!(parse_date("2026-12-14 10:30").is_some());
        assert!(!is_plain_date("2026-12-14 10:30"));
    }

    #[test]
    fn adds_units_and_counts_them() {
        for (from, unit, count, wanted) in [
            ("2026-01-31", Unit::Month, 1, "2026-02-28 00:00:00"),
            ("2024-02-29 08:00", Unit::Year, -1, "2023-02-28 08:00:00"),
            ("2026-01-15", Unit::Month, -1, "2025-12-15 00:00:00"),
            ("2026-12-14", Unit::Quarter, 1, "2027-03-14 00:00:00"),
            ("2026-12-31 23:00", Unit::Hour, 2, "2027-01-01 01:00:00"),
            ("1969-12-31", Unit::Week, 1, "1970-01-07 00:00:00"),
        ] {
            assert_eq!(show_timestamp(add(t(from), unit, count).unwrap()), wanted);
        }
        assert!(add(t("9999-12-31"), Unit::Day, 1).is_none());
        assert!(add(t("2026-01-01"), Unit::Year, i64::MAX).is_none());
        assert!(add(t("2026-01-01"), Unit::Second, i64::MAX).is_none());

        for (from, to, unit, wanted) in [
            ("2026-01-31", "2026-02-27", Unit::Month, 0),
            ("2026-01-31", "2026-02-28", Unit::Month, 1),
            ("2026-01-15 10:00", "2026-03-15 09:59", Unit::Month, 1),
            ("2026-03-15", "2026-01-15", Unit::Month, -2),
            ("2000-05-20", "2026-05-19", Unit::Year, 25),
            ("2026-01-01", "2026-01-03 23:00", Unit::Day, 2),
            ("2026-01-03", "2026-01-01 01:00", Unit::Day, -1),
        ] {
            assert_eq!(difference(t(from), t(to), unit), wanted, "{from} {to}");
        }
    }

    #[test]
    fn takes_times_apart() {
        let time = t("2026-12-14 10:45:30.5"); // a Monday
        for (name, wanted) in [
            ("year", 2026),
            ("quarter", 4),
            ("month", 12),
            ("week", 51),
            ("day", 14),
            ("hour", 10),
            ("minute", 45),
            ("SECOND", 30),
            ("dow", 1),
            ("doy", 348),
            ("epoch", 1_797_245_130),
        ] {
            assert_eq!(Part::parse(name).unwrap().of(time), wanted, "{name}");
        }
        let week = |date| Part::Unit(Unit::Week).of(t(date));
        assert_eq!((week("2027-01-03"), week("2027-01-04")), (53, 1));
        assert_eq!(week("2024-12-30"), 1);
        assert_eq!(Part::WeekDay.of(t("2026-12-13")), 0);
        assert_eq!(Part::IsoWeekDay.of(t("2026-12-13")), 7);

        for (unit, wanted) in [
            (Unit::Minute, "2026-12-14 10:45:00"),
            (Unit::Week, "2026-12-14 00:00:00"),
            (Unit::Quarter, "2026-10-01 00:00:00"),
            (Unit::Year, "2026-01-01 00:00:00"),
        ] {
            assert_eq!(show_timestamp(truncate(time, unit).unwrap()), wanted);
        }
        let before_1970 = truncate(t("1969-12-31 23:59:59.9"), Unit::Hour).unwrap();
        assert_eq!(show_timestamp(before_1970), "1969-12-31 23:00:00");
    }
}
