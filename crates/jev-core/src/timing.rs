pub fn format_duration(ms: u64) -> String {
    if ms < 1000 {
        return format!("{ms} ms");
    }
    if ms < 60_000 {
        return format!("{:.1} s", ms as f64 / 1000.0);
    }
    format!("{} min {:.1} s", ms / 60_000, (ms % 60_000) as f64 / 1000.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_milliseconds_seconds_and_minutes_at_boundaries() {
        for (ms, expected) in [
            (0, "0 ms"),
            (999, "999 ms"),
            (1000, "1.0 s"),
            (59_900, "59.9 s"),
            (60_000, "1 min 0.0 s"),
            (61_200, "1 min 1.2 s"),
        ] {
            assert_eq!(format_duration(ms), expected);
        }
    }
}
