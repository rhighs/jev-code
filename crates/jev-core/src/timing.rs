use time::OffsetDateTime;

pub fn format_duration(ms: u64) -> String {
    if ms < 1000 {
        return format!("{ms} ms");
    }
    if ms < 60_000 {
        return format!("{:.1} s", ms as f64 / 1000.0);
    }
    format!("{} min {:.1} s", ms / 60_000, (ms % 60_000) as f64 / 1000.0)
}

#[must_use]
pub fn utc_now_rfc3339() -> String {
    let now = OffsetDateTime::now_utc();
    format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}.{:03}Z",
        now.year(),
        u8::from(now.month()),
        now.day(),
        now.hour(),
        now.minute(),
        now.second(),
        now.millisecond()
    )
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

    #[test]
    fn utc_now_formats_rfc3339_millis_z() {
        let stamp = utc_now_rfc3339();
        assert_eq!(stamp.len(), 24);
        assert!(stamp.ends_with('Z'));
        assert_eq!(&stamp[4..5], "-");
        assert_eq!(&stamp[7..8], "-");
        assert_eq!(&stamp[10..11], "T");
        assert_eq!(&stamp[13..14], ":");
        assert_eq!(&stamp[16..17], ":");
        assert_eq!(&stamp[19..20], ".");
    }
}
