//! Small shared helpers: UTC time formatting, number formatting, free space.

use std::path::Path;
use std::time::Duration;

use time::format_description::FormatItem;
use time::macros::format_description;
use time::OffsetDateTime;

/// `YYYYMMDDTHHMMSSZ`, used in dump and log file names (SPEC §9 P2, §12).
const COMPACT: &[FormatItem<'static>] =
    format_description!("[year][month][day]T[hour][minute][second]Z");

/// `YYYY-MM-DDTHH:MM:SSZ`, used in the sidecar file (SPEC §8.6).
const RFC3339_SECS: &[FormatItem<'static>] =
    format_description!("[year]-[month]-[day]T[hour]:[minute]:[second]Z");

/// The current time in UTC.
pub fn now_utc() -> OffsetDateTime {
    OffsetDateTime::now_utc()
}

/// Format as `YYYYMMDDTHHMMSSZ`.
pub fn fmt_compact(t: OffsetDateTime) -> String {
    t.to_offset(time::UtcOffset::UTC)
        .format(COMPACT)
        .expect("formatting a UTC timestamp cannot fail")
}

/// Format as `YYYY-MM-DDTHH:MM:SSZ`.
pub fn fmt_rfc3339(t: OffsetDateTime) -> String {
    t.to_offset(time::UtcOffset::UTC)
        .replace_nanosecond(0)
        .expect("0 is a valid nanosecond")
        .format(RFC3339_SECS)
        .expect("formatting a UTC timestamp cannot fail")
}

/// Parse `YYYY-MM-DDTHH:MM:SSZ` (and the fuller RFC 3339 forms).
pub fn parse_rfc3339(s: &str) -> Option<OffsetDateTime> {
    OffsetDateTime::parse(s, &time::format_description::well_known::Rfc3339)
        .ok()
        .map(|t| t.to_offset(time::UtcOffset::UTC))
}

/// Build a UTC timestamp from Unix seconds.
pub fn from_unix_secs(secs: i64) -> Option<OffsetDateTime> {
    OffsetDateTime::from_unix_timestamp(secs).ok()
}

/// Group digits in threes: `164012345` -> `164,012,345`.
pub fn fmt_thousands(n: u64) -> String {
    let s = n.to_string();
    let digits = s.as_bytes();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (i, b) in digits.iter().enumerate() {
        if i > 0 && (digits.len() - i) % 3 == 0 {
            out.push(',');
        }
        out.push(*b as char);
    }
    out
}

/// Format satoshis as BTC with eight decimals and grouped integer digits:
/// `1987654321000000` -> `19,876,543.21000000`.
pub fn fmt_btc(sats: u64) -> String {
    let whole = sats / 100_000_000;
    let frac = sats % 100_000_000;
    format!("{}.{:08}", fmt_thousands(whole), frac)
}

/// Human-readable duration, as used in the summary line (SPEC §12).
pub fn fmt_duration(d: Duration) -> String {
    let total = d.as_secs();
    if total < 60 {
        return format!("{}s", total);
    }
    let minutes = total / 60;
    if minutes < 60 {
        return format!("{}m", minutes);
    }
    format!("{}h {}m", minutes / 60, minutes % 60)
}

/// Format a byte count with a binary unit.
pub fn fmt_bytes(n: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
    let mut v = n as f64;
    let mut unit = 0usize;
    while v >= 1024.0 && unit + 1 < UNITS.len() {
        v /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{} B", n)
    } else {
        format!("{:.2} {}", v, UNITS[unit])
    }
}

/// Free bytes on the filesystem holding `path`, via `statvfs`.
pub fn free_bytes(path: &Path) -> std::io::Result<u64> {
    let st = nix::sys::statvfs::statvfs(path)
        .map_err(|e| std::io::Error::from_raw_os_error(e as i32))?;
    // `f_bavail` counts blocks of `f_frsize` available to unprivileged users.
    Ok((st.blocks_available() as u64) * (st.fragment_size() as u64))
}

/// `true` when both paths are on the same filesystem (same `st_dev`).
pub fn same_filesystem(a: &Path, b: &Path) -> std::io::Result<bool> {
    use std::os::unix::fs::MetadataExt;
    let da = std::fs::metadata(a)?.dev();
    let db = std::fs::metadata(b)?.dev();
    Ok(da == db)
}

/// Gibibytes as bytes.
pub fn gb_to_bytes(gb: u64) -> u64 {
    gb.saturating_mul(1024 * 1024 * 1024)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compact_and_rfc3339_formatting() {
        let t = OffsetDateTime::from_unix_timestamp(1_796_000_000).unwrap();
        let compact = fmt_compact(t);
        assert_eq!(compact.len(), 16);
        assert!(compact.ends_with('Z'));
        assert!(compact.contains('T'));
        let rfc = fmt_rfc3339(t);
        assert_eq!(rfc.len(), 20);
        assert_eq!(parse_rfc3339(&rfc).unwrap().unix_timestamp(), 1_796_000_000);
    }

    #[test]
    fn known_timestamp_renders_exactly() {
        // 2026-12-13T03:00:00Z
        let t = parse_rfc3339("2026-12-13T03:00:00Z").unwrap();
        assert_eq!(fmt_compact(t), "20261213T030000Z");
        assert_eq!(fmt_rfc3339(t), "2026-12-13T03:00:00Z");
        // Sub-second parts are dropped.
        let t = parse_rfc3339("2026-12-13T03:00:00.987654321Z").unwrap();
        assert_eq!(fmt_rfc3339(t), "2026-12-13T03:00:00Z");
        assert_eq!(fmt_compact(t), "20261213T030000Z");
    }

    #[test]
    fn parse_rfc3339_accepts_offsets_and_rejects_junk() {
        let t = parse_rfc3339("2026-12-13T05:00:00+02:00").unwrap();
        assert_eq!(fmt_rfc3339(t), "2026-12-13T03:00:00Z");
        assert!(parse_rfc3339("not a time").is_none());
        assert!(parse_rfc3339("20261213T030000Z").is_none());
    }

    #[test]
    fn thousands_grouping() {
        assert_eq!(fmt_thousands(0), "0");
        assert_eq!(fmt_thousands(1), "1");
        assert_eq!(fmt_thousands(12), "12");
        assert_eq!(fmt_thousands(123), "123");
        assert_eq!(fmt_thousands(1234), "1,234");
        assert_eq!(fmt_thousands(12345), "12,345");
        assert_eq!(fmt_thousands(123456), "123,456");
        assert_eq!(fmt_thousands(1234567), "1,234,567");
        assert_eq!(fmt_thousands(164_012_345), "164,012,345");
        assert_eq!(fmt_thousands(u64::MAX), "18,446,744,073,709,551,615");
    }

    #[test]
    fn btc_formatting() {
        assert_eq!(fmt_btc(0), "0.00000000");
        assert_eq!(fmt_btc(1), "0.00000001");
        assert_eq!(fmt_btc(100_000_000), "1.00000000");
        assert_eq!(fmt_btc(1_987_654_321_000_000), "19,876,543.21000000");
        assert_eq!(fmt_btc(2_100_000_000_000_000), "21,000,000.00000000");
    }

    #[test]
    fn duration_formatting() {
        assert_eq!(fmt_duration(Duration::from_secs(0)), "0s");
        assert_eq!(fmt_duration(Duration::from_secs(59)), "59s");
        assert_eq!(fmt_duration(Duration::from_secs(60)), "1m");
        assert_eq!(fmt_duration(Duration::from_secs(14 * 60 + 30)), "14m");
        assert_eq!(fmt_duration(Duration::from_secs(41 * 60)), "41m");
        assert_eq!(fmt_duration(Duration::from_secs(3600)), "1h 0m");
        assert_eq!(fmt_duration(Duration::from_secs(3600 + 5 * 60)), "1h 5m");
    }

    #[test]
    fn byte_formatting() {
        assert_eq!(fmt_bytes(0), "0 B");
        assert_eq!(fmt_bytes(1023), "1023 B");
        assert_eq!(fmt_bytes(1024), "1.00 KiB");
        assert_eq!(fmt_bytes(10 * 1024 * 1024 * 1024), "10.00 GiB");
    }

    #[test]
    fn gb_conversion() {
        assert_eq!(gb_to_bytes(0), 0);
        assert_eq!(gb_to_bytes(1), 1_073_741_824);
        assert_eq!(gb_to_bytes(40), 40 * 1_073_741_824);
    }

    #[test]
    fn free_space_and_device_checks_work_on_tmp() {
        let dir = tempfile::tempdir().unwrap();
        let free = free_bytes(dir.path()).unwrap();
        assert!(free > 0, "a writable temp dir should report free space");
        assert!(same_filesystem(dir.path(), dir.path()).unwrap());
        let sub = dir.path().join("sub");
        std::fs::create_dir(&sub).unwrap();
        assert!(same_filesystem(dir.path(), &sub).unwrap());
    }

    #[test]
    fn unix_seconds_round_trip() {
        let t = from_unix_secs(1_231_006_505).unwrap();
        assert_eq!(t.unix_timestamp(), 1_231_006_505);
    }
}
