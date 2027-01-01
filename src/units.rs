//! Reading and writing durations, percentages, sizes, CPU lists, and HTTP statuses.

use serde::{Deserialize, Serialize};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// A duration such as `90`, `90s`, `500ms`, `5m`, `1h30m`, or `2d`. A bare number is seconds.
pub fn duration(text: &str) -> Result<Duration, String> {
    let wrong = || format!("{text} is not a duration such as 30s, 5m, or 1h30m");
    let text = text.trim();
    if let Ok(seconds) = text.parse::<f64>() {
        return seconds_to_duration(seconds).ok_or_else(wrong);
    }
    let mut seconds = 0.0;
    let mut rest = text;
    while !rest.is_empty() {
        let digits = rest
            .find(|c: char| !(c.is_ascii_digit() || c == '.'))
            .ok_or_else(wrong)?;
        let unit = rest[digits..]
            .find(|c: char| c.is_ascii_digit() || c == '.')
            .map_or(rest.len(), |at| digits + at);
        let value: f64 = rest[..digits].parse().map_err(|_| wrong())?;
        let scale = match &rest[digits..unit] {
            "ms" => 0.001,
            "s" => 1.0,
            "m" => 60.0,
            "h" => 3600.0,
            "d" => 86400.0,
            _ => return Err(wrong()),
        };
        seconds += value * scale;
        rest = &rest[unit..];
    }
    match text.is_empty() {
        true => Err(wrong()),
        false => seconds_to_duration(seconds).ok_or_else(wrong),
    }
}

fn seconds_to_duration(seconds: f64) -> Option<Duration> {
    Duration::try_from_secs_f64(seconds).ok()
}

/// A percentage from 0 to 100, as `10%` or `10`.
pub fn percent(text: &str) -> Result<f64, String> {
    let value: f64 = text
        .trim()
        .trim_end_matches('%')
        .parse()
        .map_err(|_| format!("{text} is not a percentage such as 10%"))?;
    match (0.0..=100.0).contains(&value) {
        true => Ok(value),
        false => Err(format!("{text} is not between 0% and 100%")),
    }
}

/// Power in watts, as `100W` or `100`.
pub fn watts(text: &str) -> Result<f64, String> {
    let number = text.trim().trim_end_matches(['W', 'w']).trim_end();
    let value = number.parse().ok();
    value
        .filter(|value: &f64| value.is_finite() && *value >= 0.0)
        .ok_or_else(|| format!("{text} is not a power such as 100W"))
}

/// A size in bytes, as `8GiB`, `8G`, `512MB`, or `4096`. K, M, G, and T alone are binary.
pub fn size(text: &str) -> Result<u64, String> {
    let wrong = || format!("{text} is not a size such as 8GiB or 512MB");
    let trimmed = text.trim();
    let digits = trimmed
        .find(|c: char| !(c.is_ascii_digit() || c == '.'))
        .unwrap_or(trimmed.len());
    let value: f64 = trimmed[..digits].parse().map_err(|_| wrong())?;
    let scale: f64 = match trimmed[digits..].trim() {
        "" | "B" => 1.0,
        "K" | "KiB" => 1024.0,
        "M" | "MiB" => 1024.0_f64.powi(2),
        "G" | "GiB" => 1024.0_f64.powi(3),
        "T" | "TiB" => 1024.0_f64.powi(4),
        "KB" => 1e3,
        "MB" => 1e6,
        "GB" => 1e9,
        "TB" => 1e12,
        _ => return Err(wrong()),
    };
    Ok((value * scale) as u64)
}

/// A threshold, either a share of the total or an amount.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Amount {
    Percent(f64),
    Bytes(u64),
    Watts(f64),
}

impl Amount {
    /// `value` bytes measured against this threshold, as a percentage or in bytes.
    pub fn measure(self, value: u64, total: u64) -> f64 {
        match self {
            Amount::Percent(_) => share(value, total),
            Amount::Bytes(_) | Amount::Watts(_) => value as f64,
        }
    }

    pub fn limit(self) -> f64 {
        match self {
            Amount::Percent(pct) => pct,
            Amount::Bytes(bytes) => bytes as f64,
            Amount::Watts(watts) => watts,
        }
    }
}

impl std::fmt::Display for Amount {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Amount::Percent(pct) => write!(f, "{pct}%"),
            Amount::Bytes(bytes) => f.write_str(&bytes_text(*bytes)),
            Amount::Watts(watts) => write!(f, "{watts} W"),
        }
    }
}

/// A memory threshold, as `50%` or `8GiB`.
pub fn amount(text: &str) -> Result<Amount, String> {
    match text.trim().ends_with('%') {
        true => percent(text).map(Amount::Percent),
        false => size(text).map(Amount::Bytes),
    }
}

/// `part` as a percentage of `whole`, or 0 when `whole` is 0.
pub fn share(part: u64, whole: u64) -> f64 {
    match whole {
        0 => 0.0,
        _ => part as f64 * 100.0 / whole as f64,
    }
}

/// A CPU list such as `2`, `0-3`, or `0-3,8,10-11`, as taskset takes it.
pub fn cpu_list(text: &str) -> Result<Vec<usize>, String> {
    let wrong = || format!("{text} is not a CPU list such as 2 or 0-3,8");
    let mut cpus = Vec::new();
    for part in text.trim().split(',') {
        let (first, last) = part.split_once('-').unwrap_or((part, part));
        let first: usize = first.trim().parse().map_err(|_| wrong())?;
        let last: usize = last.trim().parse().map_err(|_| wrong())?;
        if last < first {
            return Err(wrong());
        }
        cpus.extend(first..=last);
    }
    cpus.sort_unstable();
    cpus.dedup();
    Ok(cpus)
}

/// A CPU list given as one option value.
#[derive(Clone, Debug, PartialEq)]
pub struct CpuSet(pub Vec<usize>);

pub fn cpu_set(text: &str) -> Result<CpuSet, String> {
    cpu_list(text).map(CpuSet)
}

/// HTTP statuses, each a first and a last one.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Statuses(Vec<(u16, u16)>);

impl Statuses {
    pub fn holds(&self, status: u16) -> bool {
        self.0
            .iter()
            .any(|&(first, last)| (first..=last).contains(&status))
    }

    pub fn holds_redirects(&self) -> bool {
        (300..400).any(|status| self.holds(status))
    }
}

impl std::fmt::Display for Statuses {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let texts: Vec<String> = self
            .0
            .iter()
            .map(|&(first, last)| match first == last {
                true => first.to_string(),
                false => format!("{}xx", first / 100),
            })
            .collect();
        f.write_str(&texts.join(" or "))
    }
}

/// HTTP statuses, as `200`, `5xx`, or `200,404`.
pub fn statuses(text: &str) -> Result<Statuses, String> {
    let wrong = || format!("{text} is not an HTTP status such as 200, 5xx, or 200,404");
    let status = |part: &str| {
        let (first, last) = match part.to_ascii_lowercase().strip_suffix("xx") {
            Some(class) => {
                let class: u16 = class.parse().ok().filter(|class| *class < 10)?;
                (class * 100, class * 100 + 99)
            }
            None => part.parse().ok().map(|status: u16| (status, status))?,
        };
        (first >= 100 && last < 600).then_some((first, last))
    };
    let found: Option<Vec<_>> = text.split(',').map(|part| status(part.trim())).collect();
    found.map(Statuses).ok_or_else(wrong)
}

/// CPUs as a comma-separated list, as taskset -c takes them.
pub fn cpus_text(cpus: &[usize]) -> String {
    cpus.iter()
        .map(usize::to_string)
        .collect::<Vec<_>>()
        .join(",")
}

/// CPUs as a hexadecimal affinity mask, as `start /affinity` on Windows takes them.
pub fn cpus_mask(cpus: &[usize]) -> String {
    let words = cpus.iter().max().map_or(1, |&top| top / 64 + 1);
    let mut mask = vec![0u64; words];
    for &cpu in cpus {
        mask[cpu / 64] |= 1 << (cpu % 64);
    }
    let mut hex: String = mask
        .iter()
        .rev()
        .map(|word| format!("{word:016x}"))
        .collect();
    let digits = hex.trim_start_matches('0').len().max(1);
    hex.drain(..hex.len() - digits);
    format!("0x{hex}")
}

/// A duration as people read it, as in `45s`, `2m13s`, or `1h02m`.
pub fn duration_text(d: Duration) -> String {
    if d < Duration::from_secs(1) && !d.is_zero() {
        return format!("{}ms", d.subsec_millis());
    }
    let seconds = d.as_secs_f64().round() as u64;
    match seconds {
        0..60 => format!("{seconds}s"),
        60..3600 => format!("{}m{:02}s", seconds / 60, seconds % 60),
        _ => format!("{}h{:02}m", seconds / 3600, seconds % 3600 / 60),
    }
}

/// A byte count in GiB or MiB with one decimal, as in `9.8 GiB`.
pub fn bytes_text(bytes: u64) -> String {
    let mib = bytes as f64 / 1024.0 / 1024.0;
    match mib >= 1024.0 {
        true => format!("{:.1} GiB", mib / 1024.0),
        false => format!("{mib:.1} MiB"),
    }
}

/// The time now in UTC, as in `14:03 UTC`.
pub fn clock_text() -> String {
    let seconds = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    format!("{:02}:{:02} UTC", seconds / 3600 % 24, seconds / 60 % 60)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn durations_take_units_and_combinations() {
        let secs = |s: f64| Duration::from_secs_f64(s);
        assert_eq!(duration("90").unwrap(), secs(90.0));
        assert_eq!(duration("1.5").unwrap(), secs(1.5));
        assert_eq!(duration("500ms").unwrap(), secs(0.5));
        assert_eq!(duration("30s").unwrap(), secs(30.0));
        assert_eq!(duration("5m").unwrap(), secs(300.0));
        assert_eq!(duration("1h30m").unwrap(), secs(5400.0));
        assert_eq!(duration("2d").unwrap(), secs(172800.0));
        for bad in ["", "m", "5x", "5 m", "-5s", "1h-3m", "s5"] {
            assert!(duration(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn percentages_stay_between_0_and_100() {
        assert_eq!(percent("10%").unwrap(), 10.0);
        assert_eq!(percent("2.5").unwrap(), 2.5);
        assert!(percent("101%").is_err());
        assert!(percent("-1").is_err());
        assert!(percent("ten").is_err());
    }

    #[test]
    fn sizes_read_binary_and_decimal_units() {
        assert_eq!(size("4096").unwrap(), 4096);
        assert_eq!(size("8G").unwrap(), 8 << 30);
        assert_eq!(size("8GiB").unwrap(), 8 << 30);
        assert_eq!(size("1.5 MiB").unwrap(), 3 << 19);
        assert_eq!(size("2GB").unwrap(), 2_000_000_000);
        assert!(size("8 parsecs").is_err());
        assert_eq!(amount("50%").unwrap(), Amount::Percent(50.0));
        assert_eq!(amount("1K").unwrap(), Amount::Bytes(1024));
        assert_eq!(Amount::Bytes(8 << 30).to_string(), "8.0 GiB");
    }

    #[test]
    fn cpu_lists_expand_ranges_in_order() {
        assert_eq!(cpu_list("2").unwrap(), [2]);
        assert_eq!(cpu_list("8,0-3,2").unwrap(), [0, 1, 2, 3, 8]);
        assert!(cpu_list("3-1").is_err());
        assert!(cpu_list("a").is_err());
        assert_eq!(cpus_text(&[2, 6]), "2,6");
    }

    #[test]
    fn masks_set_one_bit_per_cpu() {
        assert_eq!(cpus_mask(&[2, 6]), "0x44");
        assert_eq!(cpus_mask(&[0]), "0x1");
        assert_eq!(cpus_mask(&[]), "0x0");
        assert_eq!(cpus_mask(&[64, 1]), "0x10000000000000002");
    }

    #[test]
    fn durations_and_bytes_print_short() {
        assert_eq!(duration_text(Duration::from_millis(250)), "250ms");
        assert_eq!(duration_text(Duration::from_secs(45)), "45s");
        assert_eq!(duration_text(Duration::from_millis(1990)), "2s");
        assert_eq!(duration_text(Duration::ZERO), "0s");
        assert_eq!(duration_text(Duration::from_secs(133)), "2m13s");
        assert_eq!(duration_text(Duration::from_secs(3720)), "1h02m");
        assert_eq!(bytes_text(512 << 20), "512.0 MiB");
        assert_eq!(bytes_text(10 << 30), "10.0 GiB");
    }

    #[test]
    fn statuses_are_single_or_whole_classes() {
        let some = statuses("204, 5XX").unwrap();
        assert!(some.holds(204) && some.holds(500) && some.holds(599));
        assert!(!some.holds(200) && !some.holds(499) && !some.holds_redirects());
        assert_eq!(some.to_string(), "204 or 5xx");
        assert!(statuses("301").unwrap().holds_redirects());
        assert!(statuses("3xx").unwrap().holds_redirects());
        for bad in ["", "xx", "0xx", "6xx", "99", "600", "2x", "200,", "200-299"] {
            assert!(statuses(bad).is_err(), "{bad}");
        }
    }
}
