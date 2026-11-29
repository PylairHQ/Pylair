//! RFC3339 UTC formatting with no date dependency: the crate carries no
//! chrono/time crate and the writer needs nothing beyond civil-from-days
//! arithmetic (Howard Hinnant's algorithm, inverted).

/// Format milliseconds since the unix epoch as `2026-11-29T00:00:00.000Z`.
pub fn rfc3339_ms(ms: u64) -> String {
    let secs = ms / 1000;
    let millis = ms % 1000;
    let days = (secs / 86400) as i64;
    let rem = secs % 86400;
    let (h, mi, s) = (rem / 3600, (rem % 3600) / 60, rem % 60);

    // civil-from-days: z is days since 1970-01-01 shifted so the civil
    // epoch (0000-03-01) is day 0; leap years end on Feb 29.
    let z = days + 719468;
    let era = if z >= 0 { z } else { z - 146096 } / 146097;
    let doe = z - era * 146097; // [0, 146096]
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365; // [0, 399]
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100); // [0, 365]
    let mp = (5 * doy + 2) / 153; // [0, 11]
    let d = doy - (153 * mp + 2) / 5 + 1; // [1, 31]
    let m = if mp < 10 { mp + 3 } else { mp - 9 }; // [1, 12]
    let y = if m <= 2 { y + 1 } else { y };
    format!("{y:04}-{m:02}-{d:02}T{h:02}:{mi:02}:{s:02}.{millis:03}Z")
}

/// Now in epoch milliseconds, zero on clock-before-epoch (never fatal).
pub fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// The write timestamp stamped on every record.
pub fn now_rfc3339() -> String {
    rfc3339_ms(now_ms())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn epoch_zero_is_1970() {
        assert_eq!(rfc3339_ms(0), "1970-01-01T00:00:00.000Z");
    }

    #[test]
    fn known_date_formats() {
        // 2026-11-29T00:00:00Z: 20786 days since epoch (20454 to
        // 2026-01-01, +332 to Nov 29), 20786 * 86400 = 1795910400.
        assert_eq!(rfc3339_ms(1795910400000), "2026-11-29T00:00:00.000Z");
        // Leap day: 2024-02-29T12:34:56.789Z.
        assert_eq!(rfc3339_ms(1709210096789), "2024-02-29T12:34:56.789Z");
        // 2000-02-29 (year divisible by 400 is leap).
        assert_eq!(rfc3339_ms(951782400000), "2000-02-29T00:00:00.000Z");
        // 2100-03-01 (year divisible by 100 but not 400 is NOT leap).
        assert_eq!(rfc3339_ms(4107542400000), "2100-03-01T00:00:00.000Z");
    }

    #[test]
    fn millis_carry_three_digits() {
        assert_eq!(rfc3339_ms(5), "1970-01-01T00:00:00.005Z");
        assert_eq!(rfc3339_ms(999), "1970-01-01T00:00:00.999Z");
    }
}
