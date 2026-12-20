//! Pure-Rust Gregorian civil-date, weekday, ISO-week and clock math.
//!
//! No external date crate is used. Every calculation is driven by the
//! proleptic Gregorian calendar over the supported range `0001-01-01` through
//! `9999-12-31`, with days counted from the Unix epoch (`1970-01-01`).

use std::fmt;
use std::time::{SystemTime, UNIX_EPOCH};

/// Days per 400-year Gregorian era.
const DAYS_PER_ERA: i64 = 146_097;
/// Days from `0000-03-01` to `1970-01-01` in the civil-from-days algorithm.
const EPOCH_OFFSET: i64 = 719_468;
/// Minimum supported year.
pub const MIN_YEAR: i32 = 1;
/// Maximum supported year.
pub const MAX_YEAR: i32 = 9999;

/// Day of the week, Monday-first (ISO 8601).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Weekday {
    Monday,
    Tuesday,
    Wednesday,
    Thursday,
    Friday,
    Saturday,
    Sunday,
}

impl Weekday {
    /// Every weekday in Monday-to-Sunday order.
    pub const ALL: [Self; 7] = [
        Self::Monday,
        Self::Tuesday,
        Self::Wednesday,
        Self::Thursday,
        Self::Friday,
        Self::Saturday,
        Self::Sunday,
    ];

    /// Index in the Monday-first week (`Monday` = 0 … `Sunday` = 6).
    #[must_use]
    pub const fn index_monday(self) -> usize {
        match self {
            Self::Monday => 0,
            Self::Tuesday => 1,
            Self::Wednesday => 2,
            Self::Thursday => 3,
            Self::Friday => 4,
            Self::Saturday => 5,
            Self::Sunday => 6,
        }
    }

    /// Weekday at a Monday-first index; `None` when out of range.
    #[must_use]
    pub const fn from_index_monday(index: usize) -> Option<Self> {
        match index {
            0 => Some(Self::Monday),
            1 => Some(Self::Tuesday),
            2 => Some(Self::Wednesday),
            3 => Some(Self::Thursday),
            4 => Some(Self::Friday),
            5 => Some(Self::Saturday),
            6 => Some(Self::Sunday),
            _ => None,
        }
    }

    /// Three-letter English abbreviation (`Mon`, `Tue`, …).
    #[must_use]
    pub const fn short_name(self) -> &'static str {
        match self {
            Self::Monday => "Mon",
            Self::Tuesday => "Tue",
            Self::Wednesday => "Wed",
            Self::Thursday => "Thu",
            Self::Friday => "Fri",
            Self::Saturday => "Sat",
            Self::Sunday => "Sun",
        }
    }

    /// Single-letter initial used by the compact sidebar navigator.
    #[must_use]
    pub const fn initial(self) -> &'static str {
        match self {
            Self::Monday => "M",
            Self::Tuesday => "T",
            Self::Wednesday => "W",
            Self::Thursday => "T",
            Self::Friday => "F",
            Self::Saturday => "S",
            Self::Sunday => "S",
        }
    }

    /// Full English weekday name.
    #[must_use]
    pub const fn long_name(self) -> &'static str {
        match self {
            Self::Monday => "Monday",
            Self::Tuesday => "Tuesday",
            Self::Wednesday => "Wednesday",
            Self::Thursday => "Thursday",
            Self::Friday => "Friday",
            Self::Saturday => "Saturday",
            Self::Sunday => "Sunday",
        }
    }

    /// The following weekday.
    #[must_use]
    pub const fn next(self) -> Self {
        Self::ALL[(self.index_monday() + 1) % 7]
    }

    /// The preceding weekday.
    #[must_use]
    pub const fn previous(self) -> Self {
        Self::ALL[(self.index_monday() + 6) % 7]
    }
}

/// Full English month names, January through December.
pub const MONTH_NAMES: [&str; 12] = [
    "January",
    "February",
    "March",
    "April",
    "May",
    "June",
    "July",
    "August",
    "September",
    "October",
    "November",
    "December",
];

/// Short English month names, January through December.
pub const MONTH_SHORT_NAMES: [&str; 12] = [
    "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
];

/// Returns `true` when `year` is a Gregorian leap year.
#[must_use]
pub const fn is_leap_year(year: i32) -> bool {
    (year % 4 == 0 && year % 100 != 0) || year % 400 == 0
}

/// Number of days in `month` of `year`, or `0` when `month` is not 1–12.
#[must_use]
pub const fn days_in_month(year: i32, month: u32) -> u32 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => {
            if is_leap_year(year) {
                29
            } else {
                28
            }
        }
        _ => 0,
    }
}

/// Full English month name, or `""` for an invalid month.
#[must_use]
pub fn month_name(month: u32) -> &'static str {
    month
        .checked_sub(1)
        .and_then(|index| MONTH_NAMES.get(index as usize).copied())
        .unwrap_or("")
}

/// Short English month name, or `""` for an invalid month.
#[must_use]
pub fn month_short_name(month: u32) -> &'static str {
    month
        .checked_sub(1)
        .and_then(|index| MONTH_SHORT_NAMES.get(index as usize).copied())
        .unwrap_or("")
}

/// Converts a validated civil date to days since `1970-01-01`.
fn days_from_civil(year: i32, month: u32, day: u32) -> i64 {
    let m = month as i64;
    let d = day as i64;
    let y = i64::from(year) - if m <= 2 { 1 } else { 0 };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * DAYS_PER_ERA + doe - EPOCH_OFFSET
}

/// Converts days since `1970-01-01` to `(year, month, day)` without bounds
/// clamping. The algorithm is valid for the full proleptic Gregorian range.
pub(crate) fn civil_from_days_raw(days: i64) -> (i32, u32, u32) {
    let z = days + EPOCH_OFFSET;
    let era = if z >= 0 { z } else { z - DAYS_PER_ERA + 1 } / DAYS_PER_ERA;
    let doe = z - era * DAYS_PER_ERA;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = y + if m <= 2 { 1 } else { 0 };
    (year as i32, m as u32, d as u32)
}

/// A validated proleptic Gregorian calendar date.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct CivilDate {
    year: i32,
    month: u8,
    day: u8,
}

impl CivilDate {
    /// Builds a date, rejecting out-of-range years, months and days.
    #[must_use]
    pub fn new(year: i32, month: i32, day: i32) -> Option<Self> {
        if !(MIN_YEAR..=MAX_YEAR).contains(&year) || !(1..=12).contains(&month) {
            return None;
        }
        let month_u = month as u32;
        if day < 1 || day as u32 > days_in_month(year, month_u) {
            return None;
        }
        Some(Self {
            year,
            month: month as u8,
            day: day as u8,
        })
    }

    /// Formats and parses a date from strict `YYYY-MM-DD`.
    #[must_use]
    pub fn parse(input: &str) -> Option<Self> {
        let input = input.trim();
        let bytes = input.as_bytes();
        if bytes.len() != 10 || bytes[4] != b'-' || bytes[7] != b'-' {
            return None;
        }
        if !bytes[..4].iter().all(u8::is_ascii_digit)
            || !bytes[5..7].iter().all(u8::is_ascii_digit)
            || !bytes[8..].iter().all(u8::is_ascii_digit)
        {
            return None;
        }
        let year = i32::from(bytes[0] - b'0') * 1000
            + i32::from(bytes[1] - b'0') * 100
            + i32::from(bytes[2] - b'0') * 10
            + i32::from(bytes[3] - b'0');
        let month = i32::from(bytes[5] - b'0') * 10 + i32::from(bytes[6] - b'0');
        let day = i32::from(bytes[8] - b'0') * 10 + i32::from(bytes[9] - b'0');
        Self::new(year, month, day)
    }

    /// Calendar year (`1..=9999`).
    #[must_use]
    pub const fn year(self) -> i32 {
        self.year
    }

    /// Calendar month (`1..=12`).
    #[must_use]
    pub const fn month(self) -> u32 {
        self.month as u32
    }

    /// Day of the month (`1..=31`).
    #[must_use]
    pub const fn day(self) -> u32 {
        self.day as u32
    }

    /// Number of days in this date's month.
    #[must_use]
    pub const fn days_in_month(self) -> u32 {
        days_in_month(self.year, self.month())
    }

    /// Days since `1970-01-01` (negative before the epoch).
    #[must_use]
    pub fn to_days_since_epoch(self) -> i64 {
        days_from_civil(self.year, self.month(), self.day())
    }

    /// Builds a date from days since `1970-01-01`, returning `None` when the
    /// result would fall outside the supported year range.
    #[must_use]
    pub fn from_days_since_epoch(days: i64) -> Option<Self> {
        let (year, month, day) = civil_from_days_raw(days);
        Self::new(year, month as i32, day as i32)
    }

    /// Adds `delta` days, returning `None` when the result leaves the range.
    #[must_use]
    pub fn add_days(self, delta: i64) -> Option<Self> {
        Self::from_days_since_epoch(self.to_days_since_epoch().checked_add(delta)?)
    }

    /// The following day.
    #[must_use]
    pub fn next_day(self) -> Option<Self> {
        self.add_days(1)
    }

    /// The preceding day.
    #[must_use]
    pub fn previous_day(self) -> Option<Self> {
        self.add_days(-1)
    }

    /// Adds `delta` months, clamping the day to the target month's length.
    #[must_use]
    pub fn add_months(self, delta: i32) -> Option<Self> {
        let total = self.year
            .checked_mul(12)?
            .checked_add(i32::from(self.month) - 1)?
            .checked_add(delta)?;
        let year = total.div_euclid(12);
        let month = total.rem_euclid(12) + 1;
        let day = i32::from(self.day).min(days_in_month(year, month as u32) as i32);
        Self::new(year, month, day)
    }

    /// First day of this date's month.
    #[must_use]
    pub fn first_of_month(self) -> Self {
        Self {
            year: self.year,
            month: self.month,
            day: 1,
        }
    }

    /// Last day of this date's month.
    #[must_use]
    pub fn last_of_month(self) -> Self {
        Self {
            year: self.year,
            month: self.month,
            day: days_in_month(self.year, u32::from(self.month)) as u8,
        }
    }

    /// Weekday of this date (Monday-first).
    #[must_use]
    pub fn weekday(self) -> Weekday {
        // 1970-01-01 was a Thursday (Monday-first index 3).
        let index = (self.to_days_since_epoch().rem_euclid(7) + 3).rem_euclid(7) as usize;
        Weekday::ALL[index]
    }

    /// ISO 8601 week-year and week number.
    #[must_use]
    pub fn iso_week(self) -> IsoWeek {
        let days = self.to_days_since_epoch();
        let monday_days = days - self.weekday().index_monday() as i64;
        let thursday_days = monday_days + 3;
        let (iso_year, _, _) = civil_from_days_raw(thursday_days);
        let jan1_days = days_from_civil(iso_year, 1, 1);
        let week = ((thursday_days - jan1_days) / 7 + 1).clamp(1, 53) as u8;
        IsoWeek {
            year: iso_year,
            week,
        }
    }

    /// Today's date in UTC, used only as a fallback when no local clock is
    /// available.
    #[must_use]
    pub fn today_utc() -> Self {
        let days = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|elapsed| (elapsed.as_secs() / 86_400) as i64)
            .unwrap_or(0);
        Self::from_days_since_epoch(days)
            .or_else(|| Self::new(1970, 1, 1))
            .unwrap_or(Self {
                year: 1970,
                month: 1,
                day: 1,
            })
    }
}

impl fmt::Display for CivilDate {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:04}-{:02}-{:02}", self.year, self.month, self.day)
    }
}

/// An ISO 8601 week-year pair, such as `2026-W51`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct IsoWeek {
    /// ISO week-year (may differ from the calendar year at year boundaries).
    pub year: i32,
    /// ISO week number `1..=53`.
    pub week: u8,
}

impl fmt::Display for IsoWeek {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:04}-W{:02}", self.year, self.week)
    }
}

/// A validated wall-clock time of day (`00:00` through `23:59`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct TimeOfDay {
    minutes: u16,
}

impl TimeOfDay {
    /// Builds a time from hour and minute, rejecting invalid values.
    #[must_use]
    pub fn new(hour: u32, minute: u32) -> Option<Self> {
        if hour >= 24 || minute >= 60 {
            return None;
        }
        Some(Self {
            minutes: (hour * 60 + minute) as u16,
        })
    }

    /// Builds a time from minutes since midnight (`0..1440`).
    #[must_use]
    pub fn from_minutes(minutes: u16) -> Option<Self> {
        (minutes < 1440).then_some(Self { minutes })
    }

    /// Parses `HH:MM` (also accepting a single-digit hour like `9:05`).
    #[must_use]
    pub fn parse(input: &str) -> Option<Self> {
        let input = input.trim();
        let (hour_text, minute_text) = input.split_once(':')?;
        if hour_text.is_empty()
            || hour_text.len() > 2
            || minute_text.len() != 2
            || !hour_text.bytes().all(|b| b.is_ascii_digit())
            || !minute_text.bytes().all(|b| b.is_ascii_digit())
        {
            return None;
        }
        let hour: u32 = hour_text.parse().ok()?;
        let minute: u32 = minute_text.parse().ok()?;
        Self::new(hour, minute)
    }

    /// Minutes since midnight.
    #[must_use]
    pub const fn minutes(self) -> u16 {
        self.minutes
    }

    /// Hour (`0..=23`).
    #[must_use]
    pub const fn hour(self) -> u32 {
        (self.minutes / 60) as u32
    }

    /// Minute (`0..=59`).
    #[must_use]
    pub const fn minute(self) -> u32 {
        (self.minutes % 60) as u32
    }

    /// `HH:MM` 24-hour spelling.
    #[must_use]
    pub fn format_24h(self) -> String {
        format!("{:02}:{:02}", self.hour(), self.minute())
    }

    /// 12-hour spelling such as `9:05 AM` or `12:00 PM`.
    #[must_use]
    pub fn format_12h(self) -> String {
        let hour = self.hour();
        let display_hour = match hour % 12 {
            0 => 12,
            other => other,
        };
        let suffix = if hour < 12 { "AM" } else { "PM" };
        format!("{display_hour}:{:02} {suffix}", self.minute())
    }

    /// Formats using the user's `Appearance::clock_24h` preference.
    #[must_use]
    pub fn format_clock(self, clock_24h: bool) -> String {
        if clock_24h {
            self.format_24h()
        } else {
            self.format_12h()
        }
    }
}

impl fmt::Display for TimeOfDay {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.format_24h())
    }
}

/// The fixed 6×7 (42-cell) month grid starting on the Monday on or before the
/// first day of `month`. Returns an empty vector for an invalid month/year.
#[must_use]
pub fn month_grid(year: i32, month: u32) -> Vec<CivilDate> {
    let Some(first) = CivilDate::new(year, month as i32, 1) else {
        return Vec::new();
    };
    let offset = first.weekday().index_monday() as i64;
    let Some(start) = first.add_days(-offset) else {
        return Vec::new();
    };
    let mut cells = Vec::with_capacity(42);
    let mut cursor = start;
    for _ in 0..42 {
        cells.push(cursor);
        match cursor.next_day() {
            Some(next) => cursor = next,
            None => break,
        }
    }
    cells
}

/// `December 2026`.
#[must_use]
pub fn format_month_year(year: i32, month: u32) -> String {
    format!("{} {year}", month_name(month))
}

/// `Friday, 18 December 2026`.
#[must_use]
pub fn format_long_date(date: CivilDate) -> String {
    format!(
        "{}, {} {} {}",
        date.weekday().long_name(),
        date.day(),
        month_name(date.month()),
        date.year()
    )
}

/// `18 Dec 2026`.
#[must_use]
pub fn format_short_date(date: CivilDate) -> String {
    format!(
        "{} {} {}",
        date.day(),
        month_short_name(date.month()),
        date.year()
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn d(year: i32, month: i32, day: i32) -> CivilDate {
        CivilDate::new(year, month, day).expect("valid test date")
    }

    #[test]
    fn leap_years_follow_gregorian_rules() {
        assert!(is_leap_year(2000));
        assert!(is_leap_year(2024));
        assert!(is_leap_year(2400));
        assert!(!is_leap_year(1900));
        assert!(!is_leap_year(2100));
        assert!(!is_leap_year(2026));
        assert_eq!(days_in_month(2024, 2), 29);
        assert_eq!(days_in_month(2026, 2), 28);
        assert_eq!(days_in_month(2026, 4), 30);
        assert_eq!(days_in_month(2026, 12), 31);
        assert_eq!(days_in_month(2026, 0), 0);
        assert_eq!(days_in_month(2026, 13), 0);
    }

    #[test]
    fn date_validation_rejects_impossible_dates() {
        assert!(CivilDate::new(2023, 2, 29).is_none());
        assert!(CivilDate::new(2024, 2, 30).is_none());
        assert!(CivilDate::new(2026, 13, 1).is_none());
        assert!(CivilDate::new(2026, 0, 1).is_none());
        assert!(CivilDate::new(2026, 4, 31).is_none());
        assert!(CivilDate::new(0, 1, 1).is_none());
        assert!(CivilDate::new(10_000, 1, 1).is_none());
        assert!(CivilDate::parse("2026-2-18").is_none());
        assert!(CivilDate::parse("2026/12/18").is_none());
        assert!(CivilDate::parse("2026-12-18x").is_none());
        assert!(CivilDate::parse("").is_none());
    }

    #[test]
    fn parse_format_roundtrip() {
        let date = d(2026, 12, 18);
        assert_eq!(date.to_string(), "2026-12-18");
        assert_eq!(CivilDate::parse("2026-12-18"), Some(date));
        assert_eq!(CivilDate::parse(" 2026-12-18 "), Some(date));
        assert_eq!(d(2024, 2, 29).to_string(), "2024-02-29");
        assert_eq!(d(1, 1, 1).to_string(), "0001-01-01");
        assert_eq!(d(9999, 12, 31).to_string(), "9999-12-31");
    }

    #[test]
    fn weekday_matches_known_dates() {
        assert_eq!(d(1970, 1, 1).weekday(), Weekday::Thursday);
        assert_eq!(d(2000, 1, 1).weekday(), Weekday::Saturday);
        assert_eq!(d(2024, 1, 1).weekday(), Weekday::Monday);
        assert_eq!(d(2026, 1, 1).weekday(), Weekday::Thursday);
        assert_eq!(d(2026, 12, 18).weekday(), Weekday::Friday);
        assert_eq!(d(2026, 12, 21).weekday(), Weekday::Monday);
        assert_eq!(d(2026, 12, 20).weekday(), Weekday::Sunday);
        assert_eq!(Weekday::Sunday.next(), Weekday::Monday);
        assert_eq!(Weekday::Monday.previous(), Weekday::Sunday);
        assert_eq!(Weekday::Saturday.index_monday(), 5);
        assert_eq!(Weekday::from_index_monday(6), Some(Weekday::Sunday));
        assert_eq!(Weekday::from_index_monday(7), None);
    }

    #[test]
    fn day_arithmetic_roundtrips_across_month_and_year_boundaries() {
        assert_eq!(d(2024, 2, 28).next_day(), Some(d(2024, 2, 29)));
        assert_eq!(d(2024, 2, 29).next_day(), Some(d(2024, 3, 1)));
        assert_eq!(d(2023, 2, 28).next_day(), Some(d(2023, 3, 1)));
        assert_eq!(d(2026, 12, 31).next_day(), Some(d(2027, 1, 1)));
        assert_eq!(d(2026, 12, 18).previous_day(), Some(d(2026, 12, 17)));
        assert_eq!(d(2024, 1, 1).previous_day(), Some(d(2023, 12, 31)));
        assert_eq!(d(1970, 1, 1).to_days_since_epoch(), 0);
        assert_eq!(d(1969, 12, 31).to_days_since_epoch(), -1);
        assert_eq!(d(2000, 1, 1).to_days_since_epoch(), 10_957);
        assert_eq!(CivilDate::from_days_since_epoch(10_957), Some(d(2000, 1, 1)));

        let mut date = d(2024, 1, 1);
        // 2024 is a leap year (366 days), 2025 has 365, then 31 days in Jan.
        for _ in 0..(366 + 365 + 31) {
            let next = date.next_day().expect("next day");
            assert_eq!(next.previous_day(), Some(date));
            date = next;
        }
        assert_eq!(date, d(2026, 2, 1));
    }

    #[test]
    fn add_months_clamps_to_month_length() {
        assert_eq!(d(2024, 1, 31).add_months(1), Some(d(2024, 2, 29)));
        assert_eq!(d(2023, 1, 31).add_months(1), Some(d(2023, 2, 28)));
        assert_eq!(d(2026, 12, 15).add_months(1), Some(d(2027, 1, 15)));
        assert_eq!(d(2026, 1, 15).add_months(-1), Some(d(2025, 12, 15)));
        assert_eq!(d(2026, 3, 31).add_months(-1), Some(d(2026, 2, 28)));
        assert_eq!(d(2026, 5, 4).add_months(-17), Some(d(2024, 12, 4)));
        assert_eq!(d(2026, 5, 4).first_of_month(), d(2026, 5, 1));
        assert_eq!(d(2024, 2, 10).last_of_month(), d(2024, 2, 29));
    }

    #[test]
    fn iso_week_numbers_match_iso_8601_examples() {
        assert_eq!(
            d(2026, 1, 1).iso_week(),
            IsoWeek {
                year: 2026,
                week: 1
            }
        );
        assert_eq!(
            d(2026, 12, 18).iso_week(),
            IsoWeek {
                year: 2026,
                week: 51
            }
        );
        assert_eq!(
            d(2020, 12, 31).iso_week(),
            IsoWeek {
                year: 2020,
                week: 53
            }
        );
        assert_eq!(
            d(2021, 1, 1).iso_week(),
            IsoWeek {
                year: 2020,
                week: 53
            }
        );
        assert_eq!(
            d(2021, 1, 4).iso_week(),
            IsoWeek {
                year: 2021,
                week: 1
            }
        );
        assert_eq!(
            d(2024, 12, 30).iso_week(),
            IsoWeek {
                year: 2025,
                week: 1
            }
        );
        assert_eq!(
            d(2025, 12, 29).iso_week(),
            IsoWeek {
                year: 2026,
                week: 1
            }
        );
        assert_eq!(d(2020, 12, 31).iso_week().to_string(), "2020-W53");
        assert_eq!(d(2026, 12, 18).iso_week().to_string(), "2026-W51");
    }

    #[test]
    fn month_grid_is_42_monday_first_days() {
        let grid = month_grid(2026, 12);
        assert_eq!(grid.len(), 42);
        // 2026-12-01 is a Tuesday, so the grid starts on Monday 2026-11-30.
        assert_eq!(grid[0], d(2026, 11, 30));
        assert_eq!(grid[0].weekday(), Weekday::Monday);
        assert_eq!(grid[1], d(2026, 12, 1));
        assert_eq!(grid[6].weekday(), Weekday::Sunday);
        assert_eq!(grid[31], d(2026, 12, 31));
        assert_eq!(grid[41], d(2027, 1, 10));
        // A month starting on Monday begins exactly on the first.
        let monday_start = month_grid(2024, 1);
        assert_eq!(monday_start[0], d(2024, 1, 1));
        assert!(month_grid(2026, 13).is_empty());
    }

    #[test]
    fn time_of_day_parsing_and_clock_formatting() {
        let midnight = TimeOfDay::new(0, 0).unwrap();
        assert_eq!(midnight.format_24h(), "00:00");
        assert_eq!(midnight.format_12h(), "12:00 AM");
        assert_eq!(midnight.format_clock(true), "00:00");
        assert_eq!(midnight.format_clock(false), "12:00 AM");

        let morning = TimeOfDay::parse("9:05").unwrap();
        assert_eq!(morning.format_24h(), "09:05");
        assert_eq!(morning.format_12h(), "9:05 AM");
        assert_eq!(TimeOfDay::parse("09:05"), Some(morning));

        let noon = TimeOfDay::new(12, 0).unwrap();
        assert_eq!(noon.format_12h(), "12:00 PM");
        let afternoon = TimeOfDay::new(13, 5).unwrap();
        assert_eq!(afternoon.format_24h(), "13:05");
        assert_eq!(afternoon.format_12h(), "1:05 PM");
        assert_eq!(TimeOfDay::new(23, 59).unwrap().format_12h(), "11:59 PM");

        assert!(TimeOfDay::new(24, 0).is_none());
        assert!(TimeOfDay::new(12, 60).is_none());
        assert!(TimeOfDay::parse("24:00").is_none());
        assert!(TimeOfDay::parse("12:5").is_none());
        assert!(TimeOfDay::parse("12-00").is_none());
        assert_eq!(afternoon.minutes(), 785);
        assert_eq!(TimeOfDay::from_minutes(785), Some(afternoon));
        assert!(TimeOfDay::from_minutes(1440).is_none());
        assert!(afternoon > noon);
    }

    #[test]
    fn human_readable_date_labels() {
        let date = d(2026, 12, 18);
        assert_eq!(format_month_year(2026, 12), "December 2026");
        assert_eq!(format_long_date(date), "Friday, 18 December 2026");
        assert_eq!(format_short_date(date), "18 Dec 2026");
        assert_eq!(month_name(1), "January");
        assert_eq!(month_short_name(12), "Dec");
        assert_eq!(month_name(0), "");
        assert_eq!(month_name(13), "");
    }
}
