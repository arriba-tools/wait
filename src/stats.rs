//! The counters the CPU and memory waits compare against: CPU time per logical CPU, the cores
//! those CPUs belong to, and memory. Also GPUs, the space on a disk, the battery, and the power
//! drawn, for the waits on those.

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

/// What the machine runs on.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct Power {
    pub plugged_in: bool,
    /// None on a machine without one.
    pub battery: Option<Battery>,
}

/// The machine's own battery, or all of them together when it has more than one.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct Battery {
    /// The charge left, as a percentage of what it holds when full.
    pub percent: f64,
    /// False on a machine that is plugged in but holds the charge where it is.
    pub charging: bool,
}

/// The power the whole machine draws.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct Draw {
    /// None where nothing measures all of it.
    pub watts: Option<f64>,
}

/// The energy the processor has used, counted from some moment before. Only its change means anything.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct Energy {
    pub joules: f64,
    pub seconds: f64,
}

impl Energy {
    /// The average watts since the reading `before`, or None when the count did not go on from it.
    pub fn watts(&self, before: &Energy) -> Option<f64> {
        let joules = self.joules - before.joules;
        let seconds = self.seconds - before.seconds;
        (joules >= 0.0 && seconds > 0.0).then_some(joules / seconds)
    }
}

/// What a GPU's driver says of how busy it is.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Load {
    /// The percentage of the last moment it was busy, over a time the driver chooses.
    Percent(f64),
    /// The time each of its engines has been busy, with the time now on the same clock. Only their
    /// changes mean anything, since NVIDIA's driver on Windows can count from below zero.
    Engines(Vec<(i64, i64)>),
}

/// One reading of a GPU.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Gpu {
    pub name: String,
    pub load: Load,
    /// Memory of its own, or none when it shares the machine's.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory: Option<Memory>,
    /// The power it draws, or none where its driver does not say.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub watts: Option<f64>,
}

impl Gpu {
    /// The percentage of the time since the reading `before` it was busy. Engines work side by side,
    /// so the busiest one counts.
    fn busy(&self, before: Option<&Gpu>) -> Option<f64> {
        let now = match &self.load {
            Load::Percent(percent) => return Some(*percent),
            Load::Engines(engines) => engines,
        };
        let Load::Engines(then) = &before?.load else {
            return None;
        };
        // One that could not be read shifts those after it.
        if now.len() != then.len() {
            return None;
        }
        let shares = now.iter().zip(then).map(|(now, then)| {
            let change = |now: i64, then: i64| u64::try_from(now.saturating_sub(then)).unwrap_or(0);
            crate::units::share(change(now.0, then.0), change(now.1, then.1)).min(100.0)
        });
        shares.max_by(f64::total_cmp)
    }
}

/// How busy each GPU was between two readings, without those that cannot be compared. Only its place
/// in the list tells a GPU from another of the same name, so no counters are once one comes or goes.
pub fn gpu_use<'a>(before: &[Gpu], after: &'a [Gpu]) -> Vec<(&'a Gpu, f64)> {
    let used = after.iter().enumerate().filter_map(|(index, gpu)| {
        let same = before.get(index);
        let same = same.filter(|then| before.len() == after.len() && then.name == gpu.name);
        Some((gpu, gpu.busy(same)?))
    });
    used.collect()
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

    /// Whether the counters of these CPUs, or of any, moved at all. They tick some 100 times a second.
    pub fn counted(&self, cpus: Option<&[usize]>) -> bool {
        let among = |cpu: &usize| cpus.is_none_or(|cpus| cpus.contains(cpu));
        let mut ticks = self.ticks.iter().filter(|(cpu, _)| among(cpu));
        ticks.any(|(_, (_, total))| *total > 0)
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
    fn a_gpu_is_as_busy_as_its_busiest_engine() {
        let gpu = |name: &str, load| Gpu {
            name: name.to_string(),
            load,
            memory: None,
            watts: None,
        };
        let before = [
            gpu("a", Load::Engines(vec![(100, 1000), (-50, 1000)])),
            gpu("b", Load::Percent(1.0)),
            gpu("c", Load::Engines(vec![(0, 0)])),
        ];
        let after = [
            gpu("a", Load::Engines(vec![(110, 1100), (25, 1100)])),
            gpu("b", Load::Percent(40.0)),
            gpu("another", Load::Engines(vec![(5, 10)])),
        ];
        let used: Vec<(&str, f64)> = gpu_use(&before, &after)
            .into_iter()
            .map(|(gpu, busy)| (gpu.name.as_str(), busy))
            .collect();
        assert_eq!(used, [("a", 75.0), ("b", 40.0)]);
        // Only a percentage needs no earlier reading.
        assert_eq!(gpu_use(&[], &after).len(), 1);
        let twins = [
            gpu("twin", Load::Engines(vec![(900, 1000)])),
            gpu("twin", Load::Engines(vec![(100, 1000)])),
        ];
        let one_left = [gpu("twin", Load::Engines(vec![(200, 1100)]))];
        assert!(gpu_use(&twins, &one_left).is_empty());
        let one_engine_more = [gpu("twin", Load::Engines(vec![(0, 1100), (200, 1100)]))];
        assert!(gpu_use(&one_left, &one_engine_more).is_empty());
    }

    #[test]
    fn energy_gives_the_average_watts_between_readings() {
        let at = |joules, seconds| Energy { joules, seconds };
        assert_eq!(at(700.0, 12.0).watts(&at(500.0, 10.0)), Some(100.0));
        assert_eq!(at(500.0, 12.0).watts(&at(500.0, 10.0)), Some(0.0));
        assert_eq!(at(500.0, 10.0).watts(&at(500.0, 10.0)), None);
        assert_eq!(at(3.0, 1.0).watts(&at(500.0, 10.0)), None);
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
