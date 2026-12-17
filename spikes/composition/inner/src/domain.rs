//! Filing month rules and their values.

use std::fmt;
use std::str::FromStr;

/// The date printed on a Document. Filing needs only its year and month; the day is validated.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DocumentDate {
    year: u16,
    month: u8,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct InvalidDate;

impl DocumentDate {
    pub fn new(year: u16, month: u8, day: u8) -> Result<Self, InvalidDate> {
        let leap =
            year.is_multiple_of(4) && (!year.is_multiple_of(100) || year.is_multiple_of(400));
        let days = match month {
            1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
            4 | 6 | 9 | 11 => 30,
            2 if leap => 29,
            2 => 28,
            _ => return Err(InvalidDate),
        };
        if !(1..=9999).contains(&year) || !(1..=days).contains(&day) {
            return Err(InvalidDate);
        }
        Ok(Self { year, month })
    }
}

/// Parses `YYYY-MM-DD`.
impl FromStr for DocumentDate {
    type Err = InvalidDate;

    fn from_str(text: &str) -> Result<Self, InvalidDate> {
        let mut parts = text.split('-');
        let mut next = |len: usize| {
            parts
                .next()
                .filter(|part| part.len() == len && part.bytes().all(|b| b.is_ascii_digit()))
                .and_then(|part| part.parse::<u16>().ok())
                .ok_or(InvalidDate)
        };
        let (year, month, day) = (next(4)?, next(2)?, next(2)?);
        if parts.next().is_some() {
            return Err(InvalidDate);
        }
        Self::new(year, month as u8, day as u8)
    }
}

/// When the Intake carrying a Document was received, in whole seconds since the Unix epoch (UTC).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ReceivedAt(i64);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct InvalidReceivedAt;

impl ReceivedAt {
    /// 1970-01-01T00:00:00Z up to 9999-12-31T23:59:59Z.
    pub fn from_unix_seconds(seconds: i64) -> Result<Self, InvalidReceivedAt> {
        (0..=253_402_300_799)
            .contains(&seconds)
            .then_some(Self(seconds))
            .ok_or(InvalidReceivedAt)
    }
}

/// The configured time zone's offset from UTC, used only for the received-date fallback.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct UtcOffset(i32);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct InvalidUtcOffset;

impl UtcOffset {
    pub fn from_minutes(minutes: i32) -> Result<Self, InvalidUtcOffset> {
        (-14 * 60..=14 * 60)
            .contains(&minutes)
            .then_some(Self(minutes))
            .ok_or(InvalidUtcOffset)
    }
}

/// The `YYYY-MM` folder a Document is filed under.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FilingMonth {
    year: i64,
    month: u8,
}

impl fmt::Display for FilingMonth {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:04}-{:02}", self.year, self.month)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FilingBasis {
    DocumentDate,
    ReceivedDate,
}

/// Files by the Document date; only a genuinely absent one falls back to the received date in
/// the configured time zone. A failed extraction never reaches this rule.
pub fn filing_month(
    document_date: Option<DocumentDate>,
    received_at: ReceivedAt,
    offset: UtcOffset,
) -> (FilingMonth, FilingBasis) {
    match document_date {
        Some(date) => (
            FilingMonth {
                year: date.year.into(),
                month: date.month,
            },
            FilingBasis::DocumentDate,
        ),
        None => {
            let local_days = (received_at.0 + i64::from(offset.0) * 60).div_euclid(86_400);
            let (year, month) = civil_year_month(local_days);
            (FilingMonth { year, month }, FilingBasis::ReceivedDate)
        }
    }
}

/// Proleptic Gregorian year and month of a day count since 1970-01-01 (Howard Hinnant's
/// `civil_from_days`).
fn civil_year_month(days: i64) -> (i64, u8) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let day_of_era = z.rem_euclid(146_097);
    let year_of_era =
        (day_of_era - day_of_era / 1_460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let shifted_month = (5 * day_of_year + 2) / 153;
    let month = if shifted_month < 10 {
        shifted_month + 3
    } else {
        shifted_month - 9
    };
    let year = year_of_era + era * 400 + i64::from(month <= 2);
    (year, month as u8)
}
