// `date`, `date-time`, `time` and `duration`: the RFC 3339 and ISO 8601 forms, as TypeBox checks them.

/// `date`: `YYYY-MM-DD`, with a real day for that month and year (a leap year has a 29th of February).
pub fn is_date(value: &str) -> bool {
    let Some(rest) = value.as_bytes().strip_prefix(b"") else {
        return false;
    };
    let bytes = rest;
    // Exactly ten characters, `dddd-dd-dd`, and every position an ASCII digit.
    if bytes.len() != 10 || bytes[4] != b'-' || bytes[7] != b'-' {
        return false;
    }
    let digits = |range: std::ops::Range<usize>| -> Option<u32> {
        let mut number = 0u32;
        for &byte in &bytes[range] {
            if !byte.is_ascii_digit() {
                return None;
            }
            number = number * 10 + u32::from(byte - b'0');
        }
        Some(number)
    };
    let (Some(year), Some(month), Some(day)) = (digits(0..4), digits(5..7), digits(8..10)) else {
        return false;
    };
    if !(1..=12).contains(&month) || day == 0 {
        return false;
    }
    // TypeBox's month table: index 0 is unused, February's 28 is widened for a leap year below.
    const DAYS: [u32; 13] = [0, 31, 28, 31, 30, 31, 30, 31, 31, 30, 31, 30, 31];
    let longest = if month == 2 && is_leap_year(year) {
        29
    } else {
        DAYS[month as usize]
    };
    day <= longest
}

fn is_leap_year(year: u32) -> bool {
    year % 4 == 0 && (year % 100 != 0 || year % 400 == 0)
}

/// `time`: `HH:MM:SS`, an optional fraction, and a mandatory `Z` or offset unless `strict` is waived.
///
/// A leap second is accepted only where it can occur: `23:59:60` in UTC, which for an offset means the
/// local time whose UTC reading is 23:59.
pub fn is_time(value: &str) -> bool {
    let bytes = value.as_bytes();
    if bytes.len() < 8 {
        return false;
    }
    let digits = |offset: usize| -> Option<u32> {
        let high = *bytes.get(offset)?;
        let low = *bytes.get(offset + 1)?;
        if !high.is_ascii_digit() || !low.is_ascii_digit() {
            return None;
        }
        Some(u32::from(high - b'0') * 10 + u32::from(low - b'0'))
    };
    let (Some(hour), Some(minute), Some(second)) = (digits(0), digits(3), digits(6)) else {
        return false;
    };
    if bytes[2] != b':' || bytes[5] != b':' {
        return false;
    }
    let mut index = 8;
    // A fraction of any length.
    if bytes.get(index) == Some(&b'.') {
        index += 1;
        let start = index;
        while bytes.get(index).is_some_and(u8::is_ascii_digit) {
            index += 1;
        }
        if index == start {
            return false;
        }
    }
    let mut offset_sign = 1i64;
    let mut offset_hour = 0u32;
    let mut offset_minute = 0u32;
    let has_offset = match bytes.get(index) {
        Some(b'Z' | b'z') => {
            index += 1;
            true
        }
        Some(b'+' | b'-') => {
            offset_sign = if bytes[index] == b'-' { -1 } else { 1 };
            index += 1;
            let (Some(h), Some(m)) = (digits(index), digits(index + 3)) else {
                return false;
            };
            if bytes.get(index + 2) != Some(&b':') {
                return false;
            }
            offset_hour = h;
            offset_minute = m;
            index += 5;
            true
        }
        _ => false,
    };
    // The whole string must be consumed, and `strict` requires an offset.
    if index != bytes.len() || (!has_offset) {
        return false;
    }
    if hour > 23 || minute > 59 || second > 60 || offset_hour > 23 || offset_minute > 59 {
        return false;
    }
    if second < 60 {
        return true;
    }
    // A leap second must normalize to 23:59:60 UTC.
    let total = i64::from(hour) * 60 + i64::from(minute)
        - offset_sign * (i64::from(offset_hour) * 60 + i64::from(offset_minute));
    total.rem_euclid(1440) == 1439
}

/// `date-time`: a `date`, a `T` (any case), and a `time`.
pub fn is_date_time(value: &str) -> bool {
    let mut parts = value.split(['T', 't']);
    let (Some(date), Some(time), None) = (parts.next(), parts.next(), parts.next()) else {
        return false;
    };
    is_date(date) && is_time(time)
}

/// `duration`: an ISO 8601 duration, as TypeBox's pattern reads it.
///
/// `P` then either a date part (`nY n M n D`, each optional but in order), a time part after `T`, or a
/// bare week count `nW`.
pub fn is_duration(value: &str) -> bool {
    let Some(rest) = value.strip_prefix('P') else {
        return false;
    };
    if rest.is_empty() {
        return false;
    }
    // A week form stands alone.
    if let Some(weeks) = rest.strip_suffix('W') {
        return !weeks.is_empty() && weeks.bytes().all(|byte| byte.is_ascii_digit());
    }
    let (date, time) = match rest.split_once('T') {
        Some((date, time)) => (date, Some(time)),
        None => (rest, None),
    };
    // `PT…` has no date part, which the pattern allows; `P` alone and `PT` alone do not.
    if !date.is_empty() && !parse_date_duration(date) {
        return false;
    }
    match time {
        None => !date.is_empty(),
        Some(time) => !time.is_empty() && parse_time_duration(time),
    }
}

// The date part TypeBox's pattern accepts: `nY`, optionally then `nM`, optionally then `nD`; or `nM`
// then optionally `nD`; or `nD`. A field may not be skipped, so `P1Y1D` is not a duration.
fn parse_date_duration(text: &str) -> bool {
    if let Some((years, rest)) = split_field(text, 'Y') {
        if !is_digits(years) {
            return false;
        }
        if rest.is_empty() {
            return true;
        }
        let Some((months, rest)) = split_field(rest, 'M') else {
            return false;
        };
        if !is_digits(months) {
            return false;
        }
        return rest.is_empty()
            || split_field(rest, 'D')
                .is_some_and(|(days, rest)| is_digits(days) && rest.is_empty());
    }
    if let Some((months, rest)) = split_field(text, 'M') {
        if !is_digits(months) {
            return false;
        }
        return rest.is_empty()
            || split_field(rest, 'D')
                .is_some_and(|(days, rest)| is_digits(days) && rest.is_empty());
    }
    match split_field(text, 'D') {
        Some((days, rest)) => is_digits(days) && rest.is_empty(),
        None => false,
    }
}

// The same rule for the time part: `nH` then optionally `nM` then optionally `nS`; or `nM` then `nS`; or
// `nS`. `PT1H1S` is not a duration.
fn parse_time_duration(text: &str) -> bool {
    if let Some((hours, rest)) = split_field(text, 'H') {
        if !is_digits(hours) {
            return false;
        }
        if rest.is_empty() {
            return true;
        }
        let Some((minutes, rest)) = split_field(rest, 'M') else {
            return false;
        };
        if !is_digits(minutes) {
            return false;
        }
        return rest.is_empty()
            || split_field(rest, 'S')
                .is_some_and(|(seconds, rest)| is_digits(seconds) && rest.is_empty());
    }
    if let Some((minutes, rest)) = split_field(text, 'M') {
        if !is_digits(minutes) {
            return false;
        }
        return rest.is_empty()
            || split_field(rest, 'S')
                .is_some_and(|(seconds, rest)| is_digits(seconds) && rest.is_empty());
    }
    match split_field(text, 'S') {
        Some((seconds, rest)) => is_digits(seconds) && rest.is_empty(),
        None => false,
    }
}

/// Splits `text` at its first `suffix`.
fn split_field(text: &str, suffix: char) -> Option<(&str, &str)> {
    let index = text.find(suffix)?;
    let (head, tail) = text.split_at(index);
    Some((head, &tail[suffix.len_utf8()..]))
}

fn is_digits(text: &str) -> bool {
    !text.is_empty() && text.bytes().all(|byte| byte.is_ascii_digit())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dates_check_calendar_days() {
        assert!(is_date("2020-12-12"));
        assert!(is_date("2020-02-29"));
        assert!(!is_date("2021-02-29"));
        assert!(!is_date("2021-13-01"));
        assert!(!is_date("2021-00-01"));
        assert!(!is_date("2021-01-00"));
        assert!(!is_date("2021-1-01"));
        assert!(!is_date("1963-06-19T08:30:06.283185Z"));
    }

    #[test]
    fn times_need_an_offset() {
        assert!(is_time("08:30:06Z"));
        assert!(is_time("08:30:06.283185Z"));
        assert!(is_time("08:30:06+00:20"));
        assert!(!is_time("08:30:06"));
        assert!(!is_time("24:00:00Z"));
        // No offset means tzSign +1, so this normalises to UTC 23:59 and is a leap second.
        assert!(is_time("23:59:60Z"));
        assert!(is_time("23:59:60+00:00"));
        assert!(!is_time("22:59:60Z"));
    }

    #[test]
    fn durations_follow_the_pattern() {
        assert!(is_duration("P4Y"));
        assert!(is_duration("PT1H"));
        assert!(is_duration("P1W"));
        assert!(is_duration("P4Y1M1DT1H1M1S"));
        assert!(!is_duration("P"));
        assert!(!is_duration("PT"));
        assert!(!is_duration("P1Y1S"));
        assert!(!is_duration("P1Y1D"));
        assert!(!is_duration("PT1H1S"));
        assert!(is_duration("P1Y1M1D"));
        assert!(is_duration("PT1H1M1S"));
    }

    #[test]
    fn date_times_split_on_a_t() {
        assert!(is_date_time("1963-06-19T08:30:06.283185Z"));
        assert!(is_date_time("1963-06-19t08:30:06z"));
        assert!(!is_date_time("1963-06-19"));
        assert!(!is_date_time("1963-06-19T08:30:06"));
    }
}
