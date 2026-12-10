//! Stable human-readable elapsed time shared by live work and saved results.
pub fn elapsed(value: std::time::Duration) -> String {
    seconds(value.as_secs())
}
pub fn milliseconds(value: u64) -> String {
    seconds(value / 1000)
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
