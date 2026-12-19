//! The counters the CPU and memory waits compare against: CPU time per logical CPU, the cores
//! those CPUs belong to, and memory. Also the space on a disk, for the disk wait.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// Time one logical CPU has spent busy and idle since boot, in the OS's own ticks.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct CpuTime {
    pub cpu: usize,
    pub busy: u64,
    pub idle: u64,
}

/// Whether a core is of the fastest kind on the machine. Machines with one kind call them all
/// performance cores.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    Performance,
    Efficiency,
}

/// A physical core and the logical CPUs that share it, more than one with hyperthreading.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Core {
    pub cpus: Vec<usize>,
    pub kind: Kind,
}

/// Physical memory in bytes. Available memory is what programs can get without swapping.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct Memory {
    pub total: u64,
    pub available: u64,
}

impl Memory {
    pub fn used(&self) -> u64 {
        self.total.saturating_sub(self.available)
    }
}

/// A disk's size and the space a program without special rights can still write, in bytes.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct Space {
    pub total: u64,
    pub available: u64,
}

/// One reading of every counter.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Counters {
    pub cpus: Vec<CpuTime>,
    pub cores: Vec<Core>,
    pub memory: Memory,
}

/// How busy each CPU was between two readings.
pub struct Usage {
    /// Busy and total ticks per CPU over the span.
    ticks: BTreeMap<usize, (u64, u64)>,
}

impl Usage {
    pub fn between(before: &Counters, after: &Counters) -> Usage {
        let earlier: BTreeMap<usize, &CpuTime> = before.cpus.iter().map(|t| (t.cpu, t)).collect();
        let ticks = after
            .cpus
            .iter()
            .filter_map(|now| {
                let then = earlier.get(&now.cpu)?;
                // A counter that went backwards, as after a wrap, counts as no time passing.
                let busy = now.busy.saturating_sub(then.busy);
                let idle = now.idle.saturating_sub(then.idle);
                Some((now.cpu, (busy, busy + idle)))
            })
            .collect();
        Usage { ticks }
    }

    /// The percentage of the span `cpu` was busy, or 0 when no time passed on it.
    pub fn cpu(&self, cpu: usize) -> f64 {
        self.over(&[cpu])
    }

    /// The percentage of the span `cpus` were busy together, where 100% is all of them busy.
    pub fn over(&self, cpus: &[usize]) -> f64 {
        let (busy, total) = cpus
            .iter()
            .filter_map(|cpu| self.ticks.get(cpu))
            .fold((0, 0), |(b, t), &(busy, total)| (b + busy, t + total));
        crate::units::share(busy, total)
    }

    /// The percentage of the span every CPU was busy together.
    pub fn all(&self) -> f64 {
        let cpus: Vec<usize> = self.ticks.keys().copied().collect();
        self.over(&cpus)
    }

    /// The busiest CPU and its percentage, if any time passed.
    pub fn busiest(&self) -> Option<(usize, f64)> {
        self.ticks
            .keys()
            .map(|&cpu| (cpu, self.cpu(cpu)))
            .max_by(|a, b| a.1.total_cmp(&b.1))
    }
}

/// Group logical CPUs into cores by the sibling set each one reports, ordered by their first CPU.
#[cfg_attr(target_os = "macos", allow(dead_code))]
pub fn group_cores(siblings: impl IntoIterator<Item = (Vec<usize>, Kind)>) -> Vec<Core> {
    let mut cores: Vec<Core> = Vec::new();
    for (mut cpus, kind) in siblings {
        cpus.sort_unstable();
        if !cores.iter().any(|core| core.cpus == cpus) {
            cores.push(Core { cpus, kind });
        }
    }
    cores.sort_by_key(|core| core.cpus[0]);
    cores
}

#[cfg(test)]
mod tests {
    use super::*;

    fn counters(ticks: &[(u64, u64)]) -> Counters {
        Counters {
            cpus: ticks
                .iter()
                .enumerate()
                .map(|(cpu, &(busy, idle))| CpuTime { cpu, busy, idle })
                .collect(),
            cores: Vec::new(),
            memory: Memory {
                total: 100,
                available: 25,
            },
        }
    }

    #[test]
    fn usage_is_the_busy_share_of_the_ticks_between_readings() {
        let before = counters(&[(100, 900), (500, 500), (0, 0)]);
        let after = counters(&[(150, 1850), (600, 500), (0, 0)]);
        let usage = Usage::between(&before, &after);
        assert_eq!(usage.cpu(0), 5.0);
        assert_eq!(usage.cpu(1), 100.0);
        // No time passed on CPU 2, and CPU 3 is not there.
        assert_eq!(usage.cpu(2), 0.0);
        assert_eq!(usage.cpu(3), 0.0);
        assert_eq!(usage.over(&[0, 1]), 150.0 * 100.0 / 1100.0);
        assert_eq!(usage.all(), usage.over(&[0, 1, 2]));
        assert_eq!(usage.busiest(), Some((1, 100.0)));
        assert_eq!(before.memory.used(), 75);
    }

    #[test]
    fn a_counter_going_backwards_counts_as_idle_time_not_negative() {
        let usage = Usage::between(&counters(&[(100, 100)]), &counters(&[(50, 200)]));
        assert_eq!(usage.cpu(0), 0.0);
    }

    #[test]
    fn cores_group_siblings_once_in_cpu_order() {
        let p = Kind::Performance;
        let cores = group_cores([
            (vec![1, 5], p),
            (vec![0, 4], p),
            (vec![5, 1], p),
            (vec![4, 0], p),
            (vec![8], Kind::Efficiency),
        ]);
        let cpus: Vec<&[usize]> = cores.iter().map(|c| c.cpus.as_slice()).collect();
        assert_eq!(cpus, [&[0, 4][..], &[1, 5], &[8]]);
        assert_eq!(cores[2].kind, Kind::Efficiency);
    }
}
