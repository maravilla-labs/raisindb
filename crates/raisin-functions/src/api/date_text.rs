// SPDX-License-Identifier: BSL-1.1
//
// RaisinDB - Git-like hierarchical multi model database
// Copyright (C) 2019-2025 SOLUTAS GmbH, Switzerland

//! `date.parse` without a format: the ONE rule every runtime shares.
//!
//! Starlark (`raisin.date.parse`), the Rust/WASM SDK (`raisin_sdk::date::parse`,
//! host method `date_parse`) and the mock API all land here. JavaScript is not
//! routed through it (JS uses its native `Date`).
//!
//! Accepted (date and time separated by `T`, `t` or one space):
//! - `YYYY-MM-DD`                                   midnight UTC
//! - `YYYY-MM-DDTHH:MM`, `YYYY-MM-DDTHH:MM:SS[.fff]` naive = UTC
//! - any of the above with `Z` or an offset (`+01:00`, `+0100`, `+01`)

use chrono::{DateTime, FixedOffset, NaiveDate, NaiveDateTime, TimeZone, Utc};
use raisin_error::Result;

const NAIVE: &[&str] = &["%Y-%m-%dT%H:%M:%S%.f", "%Y-%m-%dT%H:%M"];
const WITH_OFFSET: &[&str] = &[
    "%Y-%m-%dT%H:%M:%S%.f%:z",
    "%Y-%m-%dT%H:%M:%S%.f%z",
    "%Y-%m-%dT%H:%M%:z",
    "%Y-%m-%dT%H:%M%z",
];

/// Parse an ISO 8601 / RFC 3339 date or date-time into Unix seconds.
pub(crate) fn parse_iso(text: &str) -> Result<i64> {
    parse_iso_datetime(text)
        .map(|dt| dt.timestamp())
        .ok_or_else(|| {
            raisin_error::Error::Validation(format!(
                "Invalid ISO date: {text:?} (expected YYYY-MM-DD, YYYY-MM-DDTHH:MM[:SS[.fff]] with optional Z or offset)"
            ))
        })
}

fn parse_iso_datetime(text: &str) -> Option<DateTime<Utc>> {
    let s = text.trim();
    if let Ok(dt) = DateTime::parse_from_rfc3339(s) {
        return Some(dt.with_timezone(&Utc));
    }
    if s.len() == 10 {
        return NaiveDate::parse_from_str(s, "%Y-%m-%d")
            .ok()
            .and_then(|d| d.and_hms_opt(0, 0, 0))
            .map(|n| Utc.from_utc_datetime(&n));
    }
    // Normalise the separator and a trailing Z; everything else is chrono's.
    let mut norm: String = s
        .char_indices()
        .map(|(i, c)| {
            if i == 10 && (c == ' ' || c == 't') {
                'T'
            } else {
                c
            }
        })
        .collect();
    if norm.ends_with('Z') || norm.ends_with('z') {
        norm.pop();
        norm.push_str("+00:00");
    }
    // A bare hour offset (`+01`): widen it to `+01:00`.
    if let Some(pos) = norm.rfind(['+', '-']) {
        if pos > 10 && norm.len() - pos == 3 && norm[pos + 1..].bytes().all(|b| b.is_ascii_digit())
        {
            norm.push_str(":00");
        }
    }
    for fmt in WITH_OFFSET {
        if let Ok(dt) = DateTime::<FixedOffset>::parse_from_str(&norm, fmt) {
            return Some(dt.with_timezone(&Utc));
        }
    }
    for fmt in NAIVE {
        if let Ok(n) = NaiveDateTime::parse_from_str(&norm, fmt) {
            return Some(Utc.from_utc_datetime(&n));
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::parse_iso;

    // 2026-12-07T09:30:00Z
    const T0930: i64 = 1_796_635_800;

    #[test]
    fn full_rfc3339_still_parses() {
        assert_eq!(parse_iso("2026-12-07T09:30:00Z").unwrap(), T0930);
        assert_eq!(parse_iso("2026-12-07T10:30:00+01:00").unwrap(), T0930);
        assert_eq!(parse_iso("2026-12-07T09:30:00.250Z").unwrap(), T0930);
    }

    #[test]
    fn a_bare_date_is_midnight_utc() {
        assert_eq!(parse_iso("2026-12-07").unwrap(), T0930 - 9 * 3600 - 1800);
    }

    #[test]
    fn naive_date_times_are_utc() {
        for s in [
            "2026-12-07T09:30",
            "2026-12-07T09:30:00",
            "2026-12-07 09:30",
            "2026-12-07 09:30:00",
            "2026-12-07t09:30",
            "2026-12-07T09:30:00.5",
            "2026-12-07 09:30:00.123456",
            "  2026-12-07T09:30  ",
        ] {
            assert_eq!(parse_iso(s).unwrap(), T0930, "{s}");
        }
    }

    #[test]
    fn zones_and_offsets_without_seconds_or_with_a_space() {
        for s in [
            "2026-12-07T09:30Z",
            "2026-12-07 09:30Z",
            "2026-12-07 09:30:00Z",
            "2026-12-07T10:30+01:00",
            "2026-12-07T10:30+0100",
            "2026-12-07T10:30+01",
            "2026-12-07 10:30:00+01:00",
            "2026-12-07T04:30:00.75-05:00",
            "2026-12-07T09:30:00z",
        ] {
            assert_eq!(parse_iso(s).unwrap(), T0930, "{s}");
        }
    }

    #[test]
    fn garbage_is_refused() {
        for s in [
            "",
            "2026-12-07T",
            "2026-12-07T9",
            "2026-13-07",
            "2026-12-07T25:00",
            "07.12.2026",
            "2026-12-07T09:30 Europe/Zurich",
            "2026-12-07X09:30",
        ] {
            assert!(parse_iso(s).is_err(), "{s} must be refused");
        }
    }
}
