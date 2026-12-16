//! The time of an event, as the log writes it.

use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Deserializer, Serialize, Serializer, de};

/// Milliseconds since 1970, written as RFC 3339 UTC with milliseconds:
/// `2026-12-03T10:15:02.123Z`. Reads only what it writes.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Timestamp(u64);

impl Timestamp {
    /// The last millisecond of year 9999, the latest instant RFC 3339 can write.
    pub const MAX: Timestamp = Timestamp(253_402_300_799_999);

    /// `ms` milliseconds since 1970. A later instant than [`MAX`](Self::MAX)
    /// is `MAX`.
    pub fn from_ms(ms: u64) -> Timestamp {
        Timestamp(ms.min(Self::MAX.0))
    }

    /// Milliseconds since 1970.
    pub fn as_ms(self) -> u64 {
        self.0
    }
}

impl fmt::Display for Timestamp {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let (days, rem) = (self.0 / 86_400_000, self.0 % 86_400_000);
        // Howard Hinnant's civil_from_days.
        let z = days + 719_468;
        let (era, doe) = (z / 146_097, z % 146_097);
        let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
        let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
        let mp = (5 * doy + 2) / 153;
        let d = doy - (153 * mp + 2) / 5 + 1;
        let m = if mp < 10 { mp + 3 } else { mp - 9 };
        let y = yoe + era * 400 + u64::from(m <= 2);
        write!(
            f,
            "{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}.{:03}Z",
            rem / 3_600_000,
            rem / 60_000 % 60,
            rem / 1_000 % 60,
            rem % 1_000
        )
    }
}

/// Refuses anything [`Display`](fmt::Display) would not write for that
/// instant, so no out-of-range field rolls over into the next day or month.
impl FromStr for Timestamp {
    type Err = String;

    fn from_str(ts: &str) -> Result<Self, Self::Err> {
        epoch_ms(ts)
            .map(Timestamp)
            .filter(|t| t.to_string() == ts)
            .ok_or_else(|| format!("`{ts}` is not RFC 3339 UTC with milliseconds"))
    }
}

/// The instant `ts` names if it is well formed, unchecked for range.
fn epoch_ms(ts: &str) -> Option<u64> {
    let b = ts.as_bytes();
    if !ts.is_ascii() || b.len() != 24 || &ts[4..5] != "-" || &ts[7..8] != "-" || &ts[10..11] != "T"
    {
        return None;
    }
    if &ts[13..14] != ":" || &ts[16..17] != ":" || &ts[19..20] != "." || &ts[23..] != "Z" {
        return None;
    }
    let n = |r: std::ops::Range<usize>| -> Option<u64> {
        let s = &ts[r];
        s.bytes()
            .all(|c| c.is_ascii_digit())
            .then(|| s.parse().ok())?
    };
    let (y, m, d) = (n(0..4)?, n(5..7)?, n(8..10)?);
    // Keeps the arithmetic below from underflowing; the round trip checks the rest.
    if !(1..=12).contains(&m) || !(1..=31).contains(&d) || y < 1970 {
        return None;
    }
    // Howard Hinnant's days_from_civil.
    let y = if m <= 2 { y - 1 } else { y };
    let (era, yoe) = (y / 400, y % 400);
    let doy = (153 * ((m + 9) % 12) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    let secs = n(11..13)? * 3_600 + n(14..16)? * 60 + n(17..19)?;
    Some((days * 86_400 + secs) * 1_000 + n(20..23)?)
}

impl Serialize for Timestamp {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for Timestamp {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        String::deserialize(d)?.parse().map_err(de::Error::custom)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rfc3339(ms: u64) -> String {
        Timestamp::from_ms(ms).to_string()
    }

    fn epoch_ms(ts: &str) -> Option<u64> {
        ts.parse::<Timestamp>().ok().map(Timestamp::as_ms)
    }

    #[test]
    fn rfc3339_formats_known_instants() {
        assert_eq!(rfc3339(0), "1970-01-01T00:00:00.000Z");
        assert_eq!(rfc3339(951_782_400_000), "2000-02-29T00:00:00.000Z");
        assert_eq!(rfc3339(1_796_000_102_123), "2026-11-30T00:55:02.123Z");
        assert_eq!(rfc3339(Timestamp::MAX.0), "9999-12-31T23:59:59.999Z");
    }

    #[test]
    fn a_later_instant_than_max_is_max() {
        assert_eq!(Timestamp::from_ms(u64::MAX), Timestamp::MAX);
        assert_eq!(rfc3339(u64::MAX), "9999-12-31T23:59:59.999Z");
    }

    #[test]
    fn epoch_ms_reads_known_instants() {
        assert_eq!(epoch_ms("1970-01-01T00:00:00.000Z"), Some(0));
        assert_eq!(epoch_ms("2000-02-29T00:00:00.000Z"), Some(951_782_400_000));
        assert_eq!(
            epoch_ms("2024-02-29T23:59:59.999Z"),
            Some(1_709_251_199_999)
        );
        assert_eq!(
            epoch_ms("2026-11-30T00:55:02.123Z"),
            Some(1_796_000_102_123)
        );
        assert_eq!(epoch_ms("9999-12-31T23:59:59.999Z"), Some(Timestamp::MAX.0));
    }

    /// A field out of its range is refused, not rolled over into the next
    /// minute, hour, day or month.
    #[test]
    fn epoch_ms_refuses_out_of_range_fields() {
        for ts in [
            "2026-02-31T99:99:99.999Z",
            "2026-02-29T00:00:00.000Z",
            "1900-02-29T00:00:00.000Z",
            "2026-04-31T00:00:00.000Z",
            "2026-00-10T00:00:00.000Z",
            "2026-13-10T00:00:00.000Z",
            "2026-01-00T00:00:00.000Z",
            "2026-01-32T00:00:00.000Z",
            "2026-01-01T24:00:00.000Z",
            "2026-01-01T00:60:00.000Z",
            "2026-01-01T00:00:60.000Z",
            "1969-12-31T23:59:59.999Z",
            "9999-12-31T99:59:59.999Z",
        ] {
            assert_eq!(epoch_ms(ts), None, "{ts}");
        }
    }

    #[test]
    fn epoch_ms_refuses_other_formats() {
        for ts in [
            "",
            "2026-11-30 00:55:02.123Z",
            "2026-11-30T00:55:02.123",
            "2026-11-30T00:55:02.123+00:00",
            "2026-11-30T00:55:02.12Z",
            "2026-11-30T00:55:02Z",
            "2026-11-30t00:55:02.123Z",
            "+026-11-30T00:55:02.123Z",
            "2026-1a-30T00:55:02.123Z",
            "2026-11-30T00:55:02.1 3Z",
            "2026é12-03T10:15:02.12Z",
        ] {
            assert_eq!(epoch_ms(ts), None, "{ts:?}");
        }
    }

    proptest::proptest! {
        /// Every instant RFC 3339 can write reads back as itself.
        #[test]
        fn epoch_ms_reads_what_rfc3339_writes(ms in 0..=Timestamp::MAX.0) {
            proptest::prop_assert_eq!(epoch_ms(&rfc3339(ms)), Some(ms));
        }
    }
}
