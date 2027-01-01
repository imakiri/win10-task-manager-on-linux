/* Copyright 2026 Mission Center Developers
 * SPDX-License-Identifier: GPL-3.0-or-later
 */

//! Shared by the readers of kernel counters that grow since boot.

/// `total=` of the `some` and `full` lines of /proc/pressure/memory, in microseconds.
pub fn parse_pressure(pressure: &str) -> (Option<u64>, Option<u64>) {
    let total = |kind: &str| {
        pressure
            .lines()
            .find(|line| line.split_whitespace().next() == Some(kind))?
            .split_whitespace()
            .find_map(|field| field.strip_prefix("total="))?
            .parse()
            .ok()
    };
    (total("some"), total("full"))
}

pub fn monotonic_us() -> u64 {
    static START: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
    START
        .get_or_init(std::time::Instant::now)
        .elapsed()
        .as_micros() as u64
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pressure_takes_the_totals() {
        let text = "some avg10=0.00 avg60=0.12 avg300=0.05 total=123456\n\
                    full avg10=0.00 avg60=0.10 avg300=0.04 total=65432\n";
        assert_eq!(parse_pressure(text), (Some(123456), Some(65432)));
        assert_eq!(parse_pressure("some avg10=0.00\n"), (None, None));
    }
}
