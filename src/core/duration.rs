//! Stable human-readable elapsed time shared by live work and saved results.
pub fn elapsed(value: std::time::Duration) -> String {
    seconds(value.as_secs())
}
pub fn milliseconds(value: u64) -> String {
    seconds(value / 1000)
}
/// Telemetry durations retain useful subsecond precision and share the same
/// seconds/minutes/hours display as approvals, saved work and background tasks.
pub fn measured_milliseconds(value: f64) -> Option<String> {
    if !value.is_finite() || value < 0.0 || value >= u64::MAX as f64 {
        return None;
    }
    let rounded = value.round() as u64;
    Some(if rounded < 1000 {
        format!("{rounded} ms")
    } else {
        milliseconds(rounded)
    })
}
pub fn seconds(value: u64) -> String {
    if value < 60 {
        format!("{value}s")
    } else if value < 3600 {
        format!("{}m {}s", value / 60, value % 60)
    } else {
        format!("{}h {}m {}s", value / 3600, (value % 3600) / 60, value % 60)
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn measured_stats_durations_cover_subsecond_minutes_hours_and_unreported() {
        for (value, expected) in [
            (0.0, "0 ms"),
            (3.5, "4 ms"),
            (999.0, "999 ms"),
            (104704.0, "1m 44s"),
            (61796.0, "1m 1s"),
            (3661000.0, "1h 1m 1s"),
        ] {
            assert_eq!(measured_milliseconds(value).as_deref(), Some(expected));
        }
        for value in [f64::NAN, f64::INFINITY, -1.0] {
            assert_eq!(measured_milliseconds(value), None);
        }
    }
    #[test]
    fn elapsed_boundaries() {
        for (n, want) in [
            (0, "0s"),
            (59, "59s"),
            (60, "1m 0s"),
            (61, "1m 1s"),
            (3599, "59m 59s"),
            (3600, "1h 0m 0s"),
            (3661, "1h 1m 1s"),
            (90061, "25h 1m 1s"),
        ] {
            assert_eq!(seconds(n), want);
        }
        assert_eq!(milliseconds(59999), "59s");
        assert_eq!(milliseconds(60000), "1m 0s");
    }
}
