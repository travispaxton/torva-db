use crate::value::{DATES, DAY, TIMESTAMPS};

pub const SECOND: i64 = 1_000_000;
pub const MINUTE: i64 = 60 * SECOND;
pub const HOUR: i64 = 60 * MINUTE;

pub fn weekday(days: i32) -> i32 {
    torva_base::time::weekday(days.into()) as i32
}

pub fn date(year: i64, month: i64, day: i64) -> Option<i32> {
    let valid = (1..=9999).contains(&year)
        && (1..=12).contains(&month)
        && (1..=torva_base::time::days_in_month(year, month)).contains(&day);
    valid.then(|| torva_base::time::days_from_civil(year, month, day) as i32)
}

pub fn civil(days: i32) -> (i64, i64, i64) {
    torva_base::time::civil_from_days(days.into())
}

pub fn date_text(days: i32) -> String {
    torva_base::time::date_str(days.into())
}

pub fn time_text(micros: i64) -> String {
    torva_base::time::clock(micros)
}

pub fn timestamp_text(micros: i64) -> String {
    format!("{}+00:00", torva_base::time::format_time(micros, 1))
}

struct Text<'a>(&'a [u8]);

impl Text<'_> {
    fn number(&mut self, count: usize) -> Option<i64> {
        let (digits, rest) = self.0.split_at_checked(count)?;
        if !digits.iter().all(u8::is_ascii_digit) {
            return None;
        }
        self.0 = rest;
        Some(
            digits
                .iter()
                .fold(0, |n, digit| n * 10 + i64::from(digit - b'0')),
        )
    }

    fn accept(&mut self, wanted: u8) -> bool {
        let found = self.0.first() == Some(&wanted);
        self.0 = &self.0[usize::from(found)..];
        found
    }
}

fn week_date(year: i64, week: i64, day: i64) -> Option<i32> {
    let fourth = torva_base::time::days_from_civil(year, 1, 4) as i32;
    let first = fourth - weekday(fourth);
    let next = torva_base::time::days_from_civil(year + 1, 1, 4) as i32;
    let weeks = i64::from(next - weekday(next) - first) / 7;
    let valid = (1..=9999).contains(&year) && (1..=weeks).contains(&week) && (1..=7).contains(&day);
    let days = first + ((week - 1) * 7 + day - 1) as i32;
    (valid && DATES.contains(&days)).then_some(days)
}

pub fn read_date(text: &str) -> Option<i32> {
    if !matches!(text.len(), 7 | 8 | 10) {
        return None;
    }
    let mut text = Text(text.as_bytes());
    let year = text.number(4)?;
    let dashed = text.accept(b'-');
    let found = if text.accept(b'W') {
        let week = text.number(2)?;
        let day = if text.0.is_empty() {
            1
        } else {
            if text.accept(b'-') != dashed {
                return None;
            }
            text.number(1)?
        };
        week_date(year, week, day)
    } else {
        let month = text.number(2)?;
        if text.accept(b'-') != dashed {
            return None;
        }
        date(year, month, text.number(2)?)
    };
    found.filter(|_| text.0.is_empty())
}

fn clock(text: &[u8]) -> Option<(i64, bool)> {
    let mut text = Text(text);
    let mut parts = [text.number(2)?, 0, 0];
    let colons = text.0.first() == Some(&b':');
    let mut micros = 0;
    for part in &mut parts[1..] {
        if text.0.is_empty() {
            break;
        }
        if colons && !text.accept(b':') {
            return None;
        }
        *part = text.number(2)?;
    }
    if text.accept(b'.') || text.accept(b',') {
        let digits = text.0;
        if digits.is_empty() || !digits.iter().all(u8::is_ascii_digit) {
            return None;
        }
        let kept = digits
            .iter()
            .copied()
            .chain(std::iter::repeat(b'0'))
            .take(6);
        micros = kept.fold(0, |n, digit| n * 10 + i64::from(digit - b'0'));
        text.0 = &[];
    }
    let [hours, minutes, seconds] = parts;
    let midnight = hours == 24 && minutes == 0 && seconds == 0 && micros == 0;
    let valid = (hours < 24 || midnight) && minutes < 60 && seconds < 60;
    let total = hours * HOUR + minutes * MINUTE + seconds * SECOND + micros;
    (text.0.is_empty() && valid).then_some((total, midnight))
}

fn zoned(text: &str) -> Option<(i64, bool, Option<i64>)> {
    let split = text.find(['Z', '+', '-']);
    let (time, zone) = text.split_at(split.unwrap_or(text.len()));
    let fraction = time.find(['.', ',']);
    let seconds = time[..fraction.unwrap_or(time.len())].len();
    if fraction.is_some() && !matches!(seconds, 6 | 8) {
        return None;
    }
    let (time, midnight) = clock(time.as_bytes())?;
    let offset = match zone.split_at_checked(1) {
        None => None,
        Some(("Z", "")) => Some(0),
        Some(("Z", _)) => return None,
        Some((sign, offset)) => {
            let (offset, midnight) = clock(offset.as_bytes())?;
            if midnight {
                return None;
            }
            Some(if sign == "-" { -offset } else { offset })
        }
    };
    Some((time, midnight, offset))
}

pub fn read_time(text: &str) -> Option<(i64, bool)> {
    let text = text.strip_prefix('T').unwrap_or(text);
    let (time, midnight, offset) = zoned(text)?;
    Some((if midnight { 0 } else { time }, offset.is_some()))
}

pub enum Read {
    Naive(i64),
    Aware(i64),
}

pub fn read_timestamp(text: &str) -> Option<Read> {
    let bytes = text.as_bytes();
    if bytes.len() < 7 {
        return None;
    }
    let ends = if bytes[4] == b'-' {
        if bytes.get(5) == Some(&b'W') {
            if bytes.get(8) == Some(&b'-') { 10 } else { 8 }
        } else {
            10
        }
    } else if bytes[4] == b'W' {
        let digits = bytes[5..].iter().take_while(|b| b.is_ascii_digit()).count();
        if digits < 9 {
            if digits % 2 == 0 { 7 } else { 8 }
        } else {
            8
        }
    } else {
        8
    };
    let (days, rest) = text.split_at_checked(ends.min(text.len()))?;
    let days = i64::from(read_date(days)?);
    if rest.is_empty() {
        return Some(Read::Naive(days * DAY));
    }
    let (time, midnight, offset) = zoned(rest.strip_prefix(['T', 't', ' '])?)?;
    let local = days * DAY + time;
    if midnight && !TIMESTAMPS.contains(&local) {
        return None;
    }
    Some(match offset {
        None => Read::Naive(local),
        Some(offset) => Read::Aware(local - offset),
    })
}

pub fn iso_text(micros: i64) -> String {
    format!("{}+00:00", torva_base::time::format_time(micros, 0))
}

pub fn duration_text(micros: i128) -> String {
    let day = i128::from(DAY);
    let (days, time) = (micros.div_euclid(day), micros.rem_euclid(day));
    torva_base::time::timedelta_str(days as i64, time as i64)
}
