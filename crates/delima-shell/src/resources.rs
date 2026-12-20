//! Process resource helpers for the preview HUD.

/// Resident set size in MiB, read from `/proc/self/statm`.
///
/// Pages are assumed to be 4 KiB, which holds for the architectures DELIMA
/// targets (x86_64, aarch64).
pub fn rss_mb() -> Option<f64> {
    let statm = std::fs::read_to_string("/proc/self/statm").ok()?;
    let pages: u64 = statm.split_whitespace().nth(1)?.parse().ok()?;
    Some(pages as f64 * 4096.0 / (1024.0 * 1024.0))
}

#[cfg(test)]
mod tests {
    use super::rss_mb;

    #[test]
    fn reads_a_plausible_rss() {
        let rss = rss_mb().expect("/proc/self/statm readable");
        assert!(rss > 0.5 && rss < 100_000.0, "unexpected RSS: {rss}");
    }
}
