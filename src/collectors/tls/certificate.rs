use anyhow::Result;
use jiff::{civil::DateTime, tz::TimeZone};

/// Parse an SSL certificate timestamp as `MariaDB` reports it.
///
/// `MariaDB` prints `OpenSSL`'s `notBefore`/`notAfter` format, always in GMT, with the day
/// padded by a space rather than a zero: `"Nov 28 05:59:29 2035 GMT"`,
/// `"Dec  1 07:30:40 2026 GMT"`. Runs of whitespace are collapsed before parsing.
///
/// # Errors
///
/// Returns an error if the timestamp string cannot be parsed.
pub fn parse_ssl_timestamp(timestamp_str: &str) -> Result<f64> {
    let normalized = timestamp_str.split_whitespace().collect::<Vec<_>>().join(" ");
    let civil = normalized.strip_suffix(" GMT").unwrap_or(&normalized);

    let seconds = DateTime::strptime("%b %d %H:%M:%S %Y", civil)
        .and_then(|dt| TimeZone::UTC.to_timestamp(dt))
        .map(jiff::Timestamp::as_second)
        .map_err(|e| anyhow::anyhow!("Failed to parse timestamp '{timestamp_str}': {e}"))?;

    // Certificate dates are whole seconds within years 1..=9999, far below 2^53, so the
    // conversion is exact.
    #[allow(clippy::cast_precision_loss)]
    Ok(seconds as f64)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[allow(clippy::unwrap_used)]
    fn test_parse_ssl_timestamp() {
        let ts = parse_ssl_timestamp("Nov 28 05:59:29 2035 GMT").unwrap();
        assert!(ts > 0.0);

        let ts2 = parse_ssl_timestamp("May 24 11:46:23 2020 GMT").unwrap();
        assert!(ts2 > 0.0);
        assert!(ts > ts2); // 2035 should be after 2020

        assert!(parse_ssl_timestamp("invalid").is_err());
        assert!(parse_ssl_timestamp("").is_err());
    }

    #[test]
    #[allow(clippy::unwrap_used, clippy::float_cmp)]
    fn test_ssl_timestamp_conversion() {
        // 2020-01-01 00:00:00 UTC = 1577836800
        assert_eq!(
            parse_ssl_timestamp("Jan 01 00:00:00 2020 GMT").unwrap(),
            1_577_836_800.0
        );
        // Without the GMT suffix the time is still UTC.
        assert_eq!(
            parse_ssl_timestamp("Jan 01 00:00:00 2020").unwrap(),
            1_577_836_800.0
        );
    }

    /// `OpenSSL` pads single-digit days with a space, as `MariaDB` 11.4 reports
    /// `Ssl_server_not_before`.
    #[test]
    #[allow(clippy::unwrap_used, clippy::float_cmp)]
    fn test_space_padded_day() {
        // 2026-12-01 07:30:40 UTC = 1796110240
        assert_eq!(
            parse_ssl_timestamp("Dec  1 07:30:40 2026 GMT").unwrap(),
            1_796_110_240.0
        );
    }
}
