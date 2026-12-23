//! Readers for the text and buffers the kernel hands out, kept apart from the calls that fetch
//! them so their tests run on every OS.

use anyhow::{Context, Result};

use crate::stats::{CpuTime, Memory};

/// Per-CPU time from /proc/stat. The fields are user, nice, system, idle, iowait, irq, softirq,
/// and steal, and guest time is already counted in user.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub fn proc_stat(text: &str) -> Vec<CpuTime> {
    text.lines()
        .filter_map(|line| {
            let mut fields = line.split_whitespace();
            // The line for all CPUs together is plain `cpu`, which this skips.
            let cpu = fields.next()?.strip_prefix("cpu")?.parse().ok()?;
            let ticks: Vec<u64> = fields.map(|f| f.parse().unwrap_or(0)).collect();
            let at = |i: usize| ticks.get(i).copied().unwrap_or(0);
            Some(CpuTime {
                cpu,
                busy: at(0) + at(1) + at(2) + at(5) + at(6) + at(7),
                idle: at(3) + at(4),
            })
        })
        .collect()
}

/// Memory from /proc/meminfo, whose sizes are in KiB.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub fn meminfo(text: &str) -> Result<Memory> {
    let field = |name: &str| {
        text.lines().find_map(|line| {
            let value = line.strip_prefix(name)?.strip_prefix(':')?;
            let kib: u64 = value.trim().strip_suffix("kB")?.trim().parse().ok()?;
            Some(kib * 1024)
        })
    };
    let total = field("MemTotal").context("/proc/meminfo has no MemTotal")?;
    // Kernels before 3.14 have no MemAvailable, and free memory plus caches comes close to it.
    let available = field("MemAvailable").unwrap_or_else(|| {
        ["MemFree", "Buffers", "Cached"]
            .iter()
            .filter_map(|name| field(name))
            .sum()
    });
    Ok(Memory { total, available })
}

/// The name, state, and parent of a process from /proc/PID/stat. The name sits in parentheses and
/// may hold spaces and parentheses itself, so it ends at the last one.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub fn pid_stat(text: &str) -> Option<(String, char, u32)> {
    let open = text.find('(')?;
    let close = text.rfind(')')?;
    let name = text.get(open + 1..close)?.to_string();
    let mut rest = text.get(close + 1..)?.split_whitespace();
    let state = rest.next()?.chars().next()?;
    let ppid = rest.next()?.parse().ok()?;
    Some((name, state, ppid))
}

/// The CPU time a process has used and when it started, in clock ticks, from /proc/PID/stat.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub fn pid_times(text: &str) -> Option<(u64, u64)> {
    let fields: Vec<&str> = text
        .get(text.rfind(')')? + 1..)?
        .split_whitespace()
        .collect();
    let at = |i: usize| fields.get(i)?.parse::<u64>().ok();
    Some((at(11)? + at(12)?, at(19)?))
}

/// The arguments in a macOS KERN_PROCARGS2 buffer: the argument count, the executable's path,
/// NUL padding, then the arguments, each ending in a NUL.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub fn procargs2(buf: &[u8]) -> Option<String> {
    let argc = i32::from_ne_bytes(buf.get(..4)?.try_into().ok()?);
    let rest = &buf[4..];
    let mut at = rest.iter().position(|&b| b == 0)?;
    while rest.get(at) == Some(&0) {
        at += 1;
    }
    let args: Vec<String> = rest[at..]
        .split(|&b| b == 0)
        .take(usize::try_from(argc).ok()?)
        .map(|arg| String::from_utf8_lossy(arg).into_owned())
        .collect();
    (!args.is_empty()).then(|| args.join(" "))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn proc_stat_reads_each_cpu_and_skips_the_total() {
        let text = "cpu  10 0 10 100 0 0 0 0 0 0\n\
                    cpu0 4 1 2 50 5 1 1 1 9 0\n\
                    cpu2 3 0 1 40\n\
                    intr 12345 0 0\n";
        let cpus = proc_stat(text);
        assert_eq!(
            cpus,
            [
                CpuTime {
                    cpu: 0,
                    busy: 10,
                    idle: 55
                },
                CpuTime {
                    cpu: 2,
                    busy: 4,
                    idle: 40
                }
            ]
        );
    }

    #[test]
    fn meminfo_prefers_mem_available() {
        let text = "MemTotal:       32768 kB\nMemFree:  1024 kB\nMemAvailable:   16384 kB\n\
                    Buffers: 512 kB\nCached: 2048 kB\n";
        let memory = meminfo(text).unwrap();
        assert_eq!(memory.total, 32 << 20);
        assert_eq!(memory.available, 16 << 20);
        let old = "MemTotal: 32768 kB\nMemFree: 1024 kB\nBuffers: 512 kB\nCached: 2048 kB\n";
        assert_eq!(meminfo(old).unwrap().available, 3584 << 10);
        assert!(meminfo("MemFree: 1 kB\n").is_err());
    }

    #[test]
    fn pid_stat_handles_parentheses_in_names() {
        let text = "4242 (my (odd) prog) S 17 4242 4242 0 -1 4194560";
        assert_eq!(pid_stat(text), Some(("my (odd) prog".to_string(), 'S', 17)));
        assert_eq!(pid_stat("garbage"), None);
    }

    #[test]
    fn pid_times_adds_user_and_system_time() {
        let text = "42 (a) b) R 1 42 42 0 -1 4194304 9 8 7 6 300 45 3 2 39 19 4 0 987654 1 2";
        assert_eq!(pid_times(text), Some((345, 987654)));
        assert_eq!(pid_times("42 (a) R 1"), None);
    }

    #[test]
    fn procargs2_joins_the_arguments_after_the_path() {
        let mut buf = 3i32.to_ne_bytes().to_vec();
        buf.extend(b"/usr/bin/python3\0\0\0\0python3\0run.py\0--fast\0PATH=/bin\0");
        assert_eq!(procargs2(&buf).as_deref(), Some("python3 run.py --fast"));
        assert_eq!(procargs2(&[1, 0]), None);
    }
}
