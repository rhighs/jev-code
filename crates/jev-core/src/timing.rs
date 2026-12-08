pub fn format_duration(ms: u64) -> String {
    if ms < 1000 {
        return format!("{ms} ms");
    }
    if ms < 60_000 {
        return format!("{:.1} s", ms as f64 / 1000.0);
    }
    format!("{} min {:.1} s", ms / 60_000, (ms % 60_000) as f64 / 1000.0)
}

pub async fn timed<T>(
    label: &str,
    run: impl std::future::Future<Output = T>,
    log: Option<&dyn Fn(&str)>,
) -> T {
    let started = std::time::Instant::now();
    let result = run.await;
    let elapsed = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
    let line = format!("{label}: {}", format_duration(elapsed));
    match log {
        Some(log) => log(&line),
        None => eprintln!("{line}"),
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn logs_elapsed_time_for_success_and_failure_without_changing_the_result() {
        let lines = std::cell::RefCell::new(Vec::new());
        let log = |line: &str| lines.borrow_mut().push(line.to_owned());
        assert_eq!(
            timed("success", async { Ok::<_, &str>(7) }, Some(&log)).await,
            Ok(7)
        );
        assert_eq!(
            timed("failure", async { Err::<(), _>("failed") }, Some(&log)).await,
            Err("failed")
        );
        let lines = lines.borrow();
        assert_eq!(lines.len(), 2);
        assert!(lines[0].starts_with("success: "));
        assert!(lines[1].starts_with("failure: "));
        assert!(lines.iter().all(|line| line.ends_with(" ms")));
    }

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
