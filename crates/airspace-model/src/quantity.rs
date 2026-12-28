use std::borrow::Borrow;
use std::fmt::{self, Write as _};
use std::ops::RangeInclusive;
use std::str::FromStr;
use std::time::Duration;

use jiff::{Timestamp, ZonedDateTime, civil::Time, fmt::friendly::SpanParser, tz::AmbiguousOffset};
use serde::{Deserialize, Deserializer, Serialize, de};

// The first PRINTED_UNITS entries are the ones sizes are printed with, largest first.
const SIZE_UNITS: [(&str, u64); 12] = [
    ("GiB", 1 << 30),
    ("MiB", 1 << 20),
    ("KiB", 1 << 10),
    ("TiB", 1 << 40),
    ("Ti", 1 << 40),
    ("Gi", 1 << 30),
    ("Mi", 1 << 20),
    ("Ki", 1 << 10),
    ("T", 1 << 40),
    ("G", 1 << 30),
    ("M", 1 << 20),
    ("K", 1 << 10),
];
const PRINTED_UNITS: usize = 3;
const DECIMAL_UNITS: [&str; 4] = ["KB", "MB", "GB", "TB"];

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct QuantityError(Problem);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Problem {
    Invalid(&'static str),
    /// A size such as `400m`, which holds this number before its unit.
    Thousandths(u64),
}

impl QuantityError {
    const fn new(message: &'static str) -> Self {
        Self(Problem::Invalid(message))
    }
}

impl fmt::Display for QuantityError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.0 {
            Problem::Invalid(message) => f.write_str(message),
            Problem::Thousandths(number) => {
                let fraction = format!("{:03}", number % 1000);
                let bytes = format!("{}.{fraction}", number / 1000);
                let bytes = bytes.trim_end_matches('0').trim_end_matches('.');
                write!(
                    f,
                    "{number}m means {bytes} bytes in Kubernetes; write {number}MiB"
                )
            }
        }
    }
}

impl std::error::Error for QuantityError {}

pub fn parse_size(text: &str) -> Result<u64, QuantityError> {
    let text = text.trim();
    if DECIMAL_UNITS.iter().any(|unit| text.ends_with(unit)) {
        return Err(QuantityError::new(
            "KB, MB, GB and TB are powers of ten elsewhere; use GiB or G",
        ));
    }
    if let Some(number) = text.strip_suffix('m').and_then(parse_unsigned) {
        return Err(QuantityError(Problem::Thousandths(number)));
    }
    let (number, unit) = SIZE_UNITS
        .iter()
        .find_map(|(name, unit)| {
            text.strip_suffix(name)
                .map(|number| (number.trim_end(), *unit))
        })
        .unwrap_or((text, 1));
    let invalid =
        QuantityError::new("expected a byte count or a size with K, M, G, T, KiB, MiB, GiB or TiB");
    let (whole, fraction) = number.split_once('.').unwrap_or((number, ""));
    if !digits(whole) || (number.contains('.') && (unit == 1 || !digits(fraction))) {
        return Err(invalid);
    }

    // Decimal carry preserves byte precision even when the whole part exceeds f64's exact range.
    let mut carry = 0;
    for digit in fraction.bytes().rev() {
        carry = (u64::from(digit - b'0') * unit + carry) / 10;
    }

    whole
        .parse::<u64>()
        .ok()
        .and_then(|whole| whole.checked_mul(unit))
        .and_then(|bytes| bytes.checked_add(carry))
        .ok_or(QuantityError::new("size exceeds the maximum byte count"))
}

pub fn format_size(bytes: u64) -> String {
    for &(name, unit) in &SIZE_UNITS[..PRINTED_UNITS] {
        if bytes < unit {
            continue;
        }
        let whole = bytes / unit;
        let thousandths = bytes % unit * 1000;
        if thousandths == 0 {
            return format!("{whole}{name}");
        }
        if thousandths.is_multiple_of(unit) {
            let fraction = format!("{:03}", thousandths / unit);
            return format!("{whole}.{}{name}", fraction.trim_end_matches('0'));
        }
    }
    bytes.to_string()
}

pub fn parse_percent(text: &str) -> Result<f64, QuantityError> {
    let invalid = QuantityError::new("expected a percentage from 0% through 100%");
    let percent = text.trim().strip_suffix('%').ok_or(invalid)?;
    let value: f64 = percent.trim_end().parse().map_err(|_| invalid)?;
    if (0.0..=100.0).contains(&value) {
        Ok(value / 100.0)
    } else {
        Err(invalid)
    }
}

pub fn parse_duration(text: &str) -> Result<Duration, QuantityError> {
    const PARSER: SpanParser = SpanParser::new();
    let invalid = QuantityError::new("expected a nonnegative duration with units up to hours");
    let duration = PARSER.parse_duration(text.trim()).map_err(|_| invalid)?;
    Duration::try_from(duration).map_err(|_| invalid)
}

pub fn parse_until(
    text: &str,
    now: impl Borrow<ZonedDateTime>,
) -> Result<ZonedDateTime, QuantityError> {
    let now = now.borrow();
    let text = text.trim();
    let invalid = QuantityError::new("expected HH:MM or an RFC 3339 timestamp");
    let past = QuantityError::new("end time is before now");
    let until = if let [h1, h2, b':', m1, m2] = text.as_bytes() {
        let hour = digit_pair(*h1, *h2).ok_or(invalid)?;
        let minute = digit_pair(*m1, *m2).ok_or(invalid)?;
        let time = Time::new(hour, minute, 0, 0).map_err(|_| invalid)?;
        let zone = now.time_zone();
        let date = now.date();
        let today = zone.to_ambiguous_zoned_datetime(date.to_datetime(time));
        let first = today.clone().compatible().map_err(|_| invalid)?;
        if &first >= now {
            first
        } else if matches!(today.offset(), AmbiguousOffset::Fold { .. })
            && let Ok(second) = today.later()
            && &second >= now
        {
            second
        } else {
            let tomorrow = date.tomorrow().map_err(|_| invalid)?;
            zone.to_zoned_datetime(tomorrow.to_datetime(time))
                .map_err(|_| invalid)?
        }
    } else {
        if !is_rfc3339(text.as_bytes()) {
            return Err(invalid);
        }
        let timestamp = text.parse::<Timestamp>().map_err(|_| invalid)?;
        timestamp.to_zoned_datetime(now.time_zone().clone())
    };
    if &until < now {
        return Err(past);
    }
    Ok(until)
}

fn digit_pair(first: u8, second: u8) -> Option<i8> {
    let first = i8::try_from(first.checked_sub(b'0')?).ok()?;
    let second = i8::try_from(second.checked_sub(b'0')?).ok()?;
    (first <= 9 && second <= 9).then(|| first * 10 + second)
}

fn is_rfc3339(text: &[u8]) -> bool {
    let [
        _,
        _,
        _,
        _,
        b'-',
        _,
        _,
        b'-',
        _,
        _,
        b'T' | b't',
        h1,
        h2,
        b':',
        m1,
        m2,
        b':',
        s1,
        s2,
        zone @ ..,
    ] = text
    else {
        return false;
    };
    if digit_pair(*h1, *h2).is_none()
        || digit_pair(*m1, *m2).is_none()
        || digit_pair(*s1, *s2).is_none()
    {
        return false;
    }
    let zone = if let Some(fraction) = zone.strip_prefix(b".") {
        let digits = fraction
            .iter()
            .take_while(|byte| byte.is_ascii_digit())
            .count();
        if digits == 0 {
            return false;
        }
        &fraction[digits..]
    } else {
        zone
    };
    match zone {
        [b'Z' | b'z'] => true,
        [b'+' | b'-', h1, h2, b':', m1, m2] => {
            digit_pair(*h1, *h2).is_some() && digit_pair(*m1, *m2).is_some()
        }
        _ => false,
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
pub struct ThreadRange {
    pub min: u32,
    pub max: u32,
}

impl ThreadRange {
    pub fn new(min: u32, max: u32) -> Result<Self, QuantityError> {
        if min == 0 || min > max {
            return Err(QuantityError::new("thread range requires 1 <= min <= max"));
        }
        Ok(Self { min, max })
    }
}

impl<'de> Deserialize<'de> for ThreadRange {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(rename = "ThreadRange", deny_unknown_fields)]
        struct Bounds {
            min: u32,
            max: u32,
        }

        let Bounds { min, max } = Bounds::deserialize(deserializer)?;
        Self::new(min, max).map_err(de::Error::custom)
    }
}

impl FromStr for ThreadRange {
    type Err = QuantityError;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        let text = text.trim();
        let (min, max) = text.split_once("..").unwrap_or((text, text));
        let invalid = QuantityError::new("expected a thread count N or a range A..B");
        Self::new(
            parse_unsigned(min).ok_or(invalid)?,
            parse_unsigned(max).ok_or(invalid)?,
        )
    }
}

#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct CpuList(Vec<RangeInclusive<u32>>);

impl CpuList {
    pub fn parse(text: &str) -> Result<Self, QuantityError> {
        text.parse()
    }

    pub fn count(&self) -> u64 {
        self.0
            .iter()
            .map(|range| u64::from(*range.end() - *range.start()) + 1)
            .sum()
    }

    pub fn contains(&self, cpu: u32) -> bool {
        self.0.iter().any(|range| range.contains(&cpu))
    }

    pub fn iter(&self) -> impl Iterator<Item = u32> + '_ {
        self.0.iter().flat_map(Clone::clone)
    }
}

impl FromStr for CpuList {
    type Err = QuantityError;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        let text = text.trim();
        if text.is_empty() {
            return Ok(Self::default());
        }
        let invalid =
            QuantityError::new("expected a comma-separated list of CPU numbers or ranges");
        let mut parts: Vec<(u32, u32)> = Vec::new();
        for part in text.split(',') {
            let (start, end) = part.split_once('-').unwrap_or((part, part));
            let start = parse_unsigned(start).ok_or(invalid)?;
            let end = parse_unsigned(end).ok_or(invalid)?;
            if end < start {
                return Err(invalid);
            }
            parts.push((start, end));
        }
        parts.sort_unstable();

        let mut ranges: Vec<RangeInclusive<u32>> = Vec::new();
        for (start, end) in parts {
            if let Some(previous) = ranges.last_mut()
                && start <= previous.end().saturating_add(1)
            {
                *previous = *previous.start()..=end.max(*previous.end());
            } else {
                ranges.push(start..=end);
            }
        }
        Ok(Self(ranges))
    }
}

impl fmt::Display for CpuList {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (index, range) in self.0.iter().enumerate() {
            if index > 0 {
                f.write_char(',')?;
            }
            write!(f, "{}", range.start())?;
            if range.start() != range.end() {
                write!(f, "-{}", range.end())?;
            }
        }
        Ok(())
    }
}

impl TryFrom<String> for CpuList {
    type Error = QuantityError;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        Self::parse(&value)
    }
}

impl From<CpuList> for String {
    fn from(value: CpuList) -> Self {
        value.to_string()
    }
}

fn parse_unsigned<T: FromStr>(text: &str) -> Option<T> {
    let text = text.trim();
    if !digits(text) {
        return None;
    }
    text.parse().ok()
}

fn digits(text: &str) -> bool {
    !text.is_empty() && text.bytes().all(|byte| byte.is_ascii_digit())
}
