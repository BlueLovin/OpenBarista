//! Small shared helpers.

/// Minimum plausible wall-clock timestamp (2020-01-01T00:00:00Z).
///
/// Before SNTP syncs the RTC, SystemTime::now() on the ESP32 returns the
/// device uptime in seconds (a few hundred at most), which looks like a date
/// in early 1970 in the history UI. Any timestamp below this sentinel is
/// treated as "unsynced" and clamped to 0 so the UI shows "Unknown time"
/// rather than a nonsensical 1970 date.
pub const MIN_PLAUSIBLE_UNIX_TS: u64 = 1_577_836_800;

/// Clamps a raw UNIX timestamp: values before 2020 are treated as unsynced
/// and become 0.
pub fn plausible_unix_ts(raw: u64) -> u64 {
    if raw < MIN_PLAUSIBLE_UNIX_TS {
        0
    } else {
        raw
    }
}

/// Current wall-clock UNIX seconds, clamped via [`plausible_unix_ts`].
///
/// Shared by the main loop's shot recorder and the HTTP shot endpoints so
/// they cannot drift apart again.
pub fn unix_timestamp() -> u64 {
    plausible_unix_ts(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0),
    )
}

/// Seconds since the start of the process (monotonic).
///
/// Used by both the health monitor (heartbeat) and the crash log (flush
/// throttle) so they share one clock instead of duplicating the boilerplate.
pub fn uptime_secs() -> u32 {
    use std::sync::OnceLock;
    static START: OnceLock<std::time::Instant> = OnceLock::new();
    let start = START.get_or_init(std::time::Instant::now);
    start.elapsed().as_secs() as u32
}

/// Escape a string for safe inclusion in a JSON string value.
///
/// Shared by every JSON endpoint (telemetry, logs, scale, provisioning…).
pub fn json_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c.is_control() => {
                out.push_str(&format!("\\u{:04x}", c as u32));
            }
            c => out.push(c),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn json_escape_handles_quotes_and_control_chars() {
        assert_eq!(json_escape("say \"hi\""), "say \\\"hi\\\"");
        assert_eq!(json_escape("a\nb\tc\\d"), "a\\nb\\tc\\\\d");
        assert_eq!(json_escape("nul\u{0}x"), "nul\\u0000x");
    }

    #[test]
    fn json_escape_passes_printable_unicode_through() {
        assert_eq!(json_escape("café ☕"), "café ☕");
    }

    #[test]
    fn plausible_unix_ts_clamps_unsynced_clock() {
        assert_eq!(plausible_unix_ts(0), 0);
        // Uptime-as-clock values look like early 1970 and are clamped.
        assert_eq!(plausible_unix_ts(1_234), 0);
        assert_eq!(plausible_unix_ts(MIN_PLAUSIBLE_UNIX_TS - 1), 0);
        assert_eq!(
            plausible_unix_ts(MIN_PLAUSIBLE_UNIX_TS),
            MIN_PLAUSIBLE_UNIX_TS
        );
    }

    #[test]
    fn unix_timestamp_is_plausible_or_zero() {
        let ts = unix_timestamp();
        assert!(ts == 0 || ts >= MIN_PLAUSIBLE_UNIX_TS);
    }
}
