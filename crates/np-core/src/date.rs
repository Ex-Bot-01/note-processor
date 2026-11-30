//! Calendar days without a date crate: the conversions between Unix days and `(year, month, day)`.
//!
//! This workspace depends on no date crate, and what it needs from dates is small: name the day an
//! instant falls on, in UTC. The civil-from-days conversion is Howard Hinnant's public-domain algorithm.

/// The calendar date `z` days after 1970-01-01.
pub(crate) fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let day_of_era = z - era * 146_097;
    let year_of_era =
        (day_of_era - day_of_era / 1_460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let year = year_of_era + era * 400;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let shifted_month = (5 * day_of_year + 2) / 153;
    let day = (day_of_year - (153 * shifted_month + 2) / 5 + 1) as u32;
    let month = if shifted_month < 10 {
        shifted_month + 3
    } else {
        shifted_month - 9
    } as u32;
    (if month <= 2 { year + 1 } else { year }, month, day)
}

/// `(year, month, day)` for a `YYYY-MM-DD` that names a real day, or nothing.
///
/// Exactly ten ASCII characters, digits where digits belong, and a day the month has: `2026-02-29` is
/// not a day and neither is `2026-13-01`. A string that is almost a date is refused rather than rounded,
/// because a client compares these and a wrong day is worse than none.
pub fn parse_day(text: &str) -> Option<(i64, u32, u32)> {
    let bytes = text.as_bytes();
    if bytes.len() != 10 || bytes[4] != b'-' || bytes[7] != b'-' {
        return None;
    }
    let digits = |range: std::ops::Range<usize>| -> Option<u32> {
        let part = &text[range];
        part.bytes()
            .all(|b| b.is_ascii_digit())
            .then(|| part.parse().ok())
            .flatten()
    };
    let (year, month, day) = (digits(0..4)?, digits(5..7)?, digits(8..10)?);
    let leap = (year % 4 == 0 && year % 100 != 0) || year % 400 == 0;
    let days_in_month = match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if leap => 29,
        2 => 28,
        _ => return None,
    };
    (1..=days_in_month)
        .contains(&day)
        .then_some((i64::from(year), month, day))
}

/// The UTC calendar day, as `YYYY-MM-DD`, that an instant `seconds` after the Unix epoch falls on.
pub(crate) fn day_of_epoch_secs(seconds: i64) -> String {
    let (year, month, day) = civil_from_days(seconds.div_euclid(86_400));
    format!("{year:04}-{month:02}-{day:02}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_day_is_parsed_only_when_the_calendar_has_it() {
        assert_eq!(parse_day("2026-11-30"), Some((2026, 11, 30)));
        assert_eq!(parse_day("2024-02-29"), Some((2024, 2, 29)), "a leap day");
        assert_eq!(
            parse_day("2000-02-29"),
            Some((2000, 2, 29)),
            "a 400-year leap day"
        );
        for refused in [
            "2026-02-29",
            "1900-02-29",
            "2026-13-01",
            "2026-00-10",
            "2026-04-31",
            "2026-11-00",
            "2026-1-30",
            "2026/11/30",
            "2026-11-30x",
            "+026-11-30",
            "２０２６-11-30",
            "",
        ] {
            assert_eq!(parse_day(refused), None, "{refused:?} is not a day");
        }
    }

    #[test]
    fn an_instant_names_its_utc_day() {
        assert_eq!(day_of_epoch_secs(0), "1970-01-01");
        assert_eq!(
            day_of_epoch_secs(86_399),
            "1970-01-01",
            "the last second of a day"
        );
        assert_eq!(day_of_epoch_secs(1_763_124_715), "2025-11-14");
        assert_eq!(day_of_epoch_secs(-1), "1969-12-31", "before the epoch");
    }
}
