//! Counters and processes on Linux, from /proc and /sys.

use anyhow::{Context, Result, bail};
use std::collections::BTreeMap;
use std::ffi::CString;
use std::fs;
use std::mem::zeroed;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::OnceLock;
use std::time::Duration;

use super::{ProcInfo, parse};
use crate::exec::run_with_limit;
use crate::stats::{Core, Counters, CpuTime, Gpu, Kind, Load, Memory, Power, Space, group_cores};
use crate::units::cpu_list;

pub fn counters() -> Result<Counters> {
    let stat = fs::read_to_string("/proc/stat").context("Failed to read /proc/stat")?;
    let meminfo = fs::read_to_string("/proc/meminfo").context("Failed to read /proc/meminfo")?;
    let cpus = parse::proc_stat(&stat);
    Ok(Counters {
        cores: cores(&cpus).clone(),
        cpus,
        memory: parse::meminfo(&meminfo)?,
    })
}

fn read_list(path: &str) -> Option<Vec<usize>> {
    cpu_list(fs::read_to_string(path).ok()?.trim()).ok()
}

/// The cores of the CPUs online at the first reading, which stay the same while a wait runs.
fn cores(cpus: &[CpuTime]) -> &'static Vec<Core> {
    static CORES: OnceLock<Vec<Core>> = OnceLock::new();
    CORES.get_or_init(|| {
        let online: Vec<usize> = cpus.iter().map(|t| t.cpu).collect();
        let kinds = kinds(&online);
        group_cores(online.iter().map(|&cpu| {
            let path = format!("/sys/devices/system/cpu/cpu{cpu}/topology/thread_siblings_list");
            let mut siblings = read_list(&path).unwrap_or_else(|| vec![cpu]);
            siblings.retain(|sibling| online.contains(sibling));
            (siblings, kinds[&cpu])
        }))
    })
}

/// The kind of each CPU. Hybrid Intel parts list their performance cores under cpu_core, and Arm
/// parts give their slower cores a lower cpu_capacity.
fn kinds(online: &[usize]) -> BTreeMap<usize, Kind> {
    let kind = |fast: bool| match fast {
        true => Kind::Performance,
        false => Kind::Efficiency,
    };
    if let Some(fast) = read_list("/sys/devices/cpu_core/cpus") {
        return online
            .iter()
            .map(|&cpu| (cpu, kind(fast.contains(&cpu))))
            .collect();
    }
    let capacity = |cpu: usize| {
        let path = format!("/sys/devices/system/cpu/cpu{cpu}/cpu_capacity");
        fs::read_to_string(path).ok()?.trim().parse::<u64>().ok()
    };
    let capacities: Vec<Option<u64>> = online.iter().map(|&cpu| capacity(cpu)).collect();
    let top = capacities.iter().flatten().max().copied();
    online
        .iter()
        .zip(&capacities)
        .map(|(&cpu, &have)| (cpu, kind(have.is_none() || have == top)))
        .collect()
}

pub fn gpus(limit: Duration) -> Vec<Gpu> {
    let entries = fs::read_dir("/sys/class/drm").into_iter().flatten();
    let mut cards: Vec<(u32, PathBuf)> = entries
        .filter_map(|entry| {
            let path = entry.ok()?.path();
            // The connectors of a card are listed beside it, as in card0-DP-1.
            let number = path.file_name()?.to_str()?.strip_prefix("card")?;
            Some((number.parse().ok()?, path))
        })
        .collect();
    cards.sort();
    let mut gpus: Vec<Gpu> = cards.iter().filter_map(|(_, path)| card(path)).collect();
    if Path::new("/proc/driver/nvidia/version").exists() {
        gpus.extend(nvidia(limit));
    }
    gpus
}

/// A GPU whose driver says how busy it is in /sys, as amdgpu, i915, and v3d do.
fn card(path: &Path) -> Option<Gpu> {
    let read = |file: &str| fs::read_to_string(path.join(file)).ok();
    let number = |file: &str| read(file)?.trim().parse::<u64>().ok();
    let load = if let Some(percent) = number("device/gpu_busy_percent") {
        Load::Percent(percent as f64)
    } else if let Some(stats) = read("device/gpu_stats") {
        Load::Engines(parse::v3d_stats(&stats))
    } else {
        Load::Engines(awake(path))
    };
    if load == Load::Engines(Vec::new()) {
        return None;
    }
    let total = number("device/mem_info_vram_total");
    let used = number("device/mem_info_vram_used");
    Some(Gpu {
        name: card_name(path),
        load,
        memory: total.zip(used).map(|(total, used)| Memory {
            total,
            available: total.saturating_sub(used),
        }),
    })
}

/// The milliseconds each part of an Intel GPU has been awake, with the time now. Reading its engines
/// takes special rights, but it sleeps as soon as it has nothing to do.
fn awake(path: &Path) -> Vec<(i64, i64)> {
    let mut parts: Vec<PathBuf> = fs::read_dir(path.join("gt"))
        .into_iter()
        .flatten()
        .filter_map(|entry| Some(entry.ok()?.path().join("rc6_residency_ms")))
        .collect();
    parts.sort();
    let part = |file: &PathBuf| {
        let asleep: i64 = fs::read_to_string(file).ok()?.trim().parse().ok()?;
        let mut now: libc::timespec = unsafe { zeroed() };
        unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut now) };
        let now = Duration::new(now.tv_sec as u64, now.tv_nsec as u32).as_millis() as i64;
        Some((parse::awake_ms(now, asleep), now))
    };
    parts.iter().filter_map(part).collect()
}

fn card_name(path: &Path) -> String {
    let id = |file: &str| {
        let text = fs::read_to_string(path.join("device").join(file)).ok()?;
        Some(text.trim().strip_prefix("0x")?.to_string())
    };
    let vendor = id("vendor");
    let maker = match vendor.as_deref() {
        Some("1002") => Some("AMD"),
        Some("8086") => Some("Intel"),
        _ => None,
    };
    let device = vendor.zip(id("device")).and_then(|(vendor, device)| {
        ["/usr/share/hwdata/pci.ids", "/usr/share/misc/pci.ids"]
            .iter()
            .find_map(|file| parse::pci_name(&fs::read_to_string(file).ok()?, &vendor, &device))
    });
    let driver = fs::read_link(path.join("device/driver")).ok();
    let driver = driver.as_deref().and_then(Path::file_name);
    match (maker, device) {
        (Some(maker), Some(device)) => format!("{maker} {device}"),
        (Some(maker), None) => format!("{maker} GPU"),
        (None, Some(device)) => device,
        (None, None) => format!("{} GPU", driver.unwrap_or_default().to_string_lossy()),
    }
}

/// NVIDIA's driver tells only its own program how busy a GPU is.
fn nvidia(limit: Duration) -> Vec<Gpu> {
    let mut command = Command::new("nvidia-smi");
    command.args([
        "--query-gpu=name,utilization.gpu,memory.used,memory.total",
        "--format=csv,noheader,nounits",
    ]);
    match run_with_limit(command, limit) {
        Ok(output) => parse::nvidia_smi(&String::from_utf8_lossy(&output.stdout)),
        Err(_) => Vec::new(),
    }
}

pub fn processes(full: bool) -> Result<Vec<ProcInfo>> {
    let mut out = Vec::new();
    for entry in fs::read_dir("/proc").context("Failed to read /proc")? {
        let Some(pid) = entry?
            .file_name()
            .to_str()
            .and_then(|n| n.parse::<u32>().ok())
        else {
            continue;
        };
        // A process can exit between the listing and the read.
        let Ok(stat) = fs::read_to_string(format!("/proc/{pid}/stat")) else {
            continue;
        };
        let Some((name, state, ppid)) = parse::pid_stat(&stat) else {
            continue;
        };
        if matches!(state, 'Z' | 'X') {
            continue;
        }
        let cmdline = full
            .then(|| fs::read(format!("/proc/{pid}/cmdline")).ok())
            .flatten()
            .map(|raw| {
                String::from_utf8_lossy(&raw)
                    .replace('\0', " ")
                    .trim()
                    .to_string()
            })
            // Kernel threads have no command line.
            .filter(|line| !line.is_empty());
        out.push(ProcInfo {
            pid,
            ppid,
            name,
            cmdline,
        });
    }
    Ok(out)
}

/// The space on the disk holding `path`, from statvfs.
pub fn disk(path: &Path) -> Result<Space> {
    let c_path = CString::new(path.as_os_str().as_bytes())
        .with_context(|| format!("{} holds a NUL byte", path.display()))?;
    let mut stat: libc::statvfs = unsafe { zeroed() };
    if unsafe { libc::statvfs(c_path.as_ptr(), &mut stat) } != 0 {
        return Err(std::io::Error::last_os_error())
            .with_context(|| format!("Failed to read the space on {}", path.display()));
    }
    let block = stat.f_frsize as u64;
    Ok(Space {
        total: stat.f_blocks as u64 * block,
        available: stat.f_bavail as u64 * block,
    })
}

pub fn power() -> Power {
    let entries = fs::read_dir("/sys/class/power_supply");
    let supply = |entry: std::io::Result<fs::DirEntry>| {
        let path = entry.ok()?.path();
        let kind = fs::read_to_string(path.join("type")).ok()?;
        // A battery's serial number may not be UTF-8.
        let fields = fs::read(path.join("uevent")).ok()?;
        let fields = String::from_utf8_lossy(&fields).into_owned();
        Some((kind.trim().to_string(), fields))
    };
    let supplies = entries.into_iter().flatten().filter_map(supply);
    parse::power(&supplies.collect::<Vec<_>>())
}

/// Where every disk is mounted.
pub fn mounts() -> Vec<String> {
    // A folder on a disk may have a name that is not UTF-8.
    let info = fs::read("/proc/self/mountinfo").unwrap_or_default();
    parse::mounts(&String::from_utf8_lossy(&info), |at| Path::new(at).is_dir())
}

/// A restarted container keeps the boot ID, but its first process has a new start time.
pub fn boot() -> Option<String> {
    let id = fs::read_to_string("/proc/sys/kernel/random/boot_id").ok()?;
    // A process may give itself a name that is not UTF-8.
    let init = fs::read("/proc/1/stat").ok()?;
    let started = parse::start_time(&String::from_utf8_lossy(&init))?;
    Some(format!("{} {started}", id.trim()))
}

pub fn alive(pid: u32) -> bool {
    fs::read_to_string(format!("/proc/{pid}/stat"))
        .ok()
        .and_then(|stat| parse::pid_stat(&stat))
        .is_some_and(|(_, state, _)| !matches!(state, 'Z' | 'X'))
}

/// Processes watched through pidfds, which become readable when their process exits.
pub struct PidWatch {
    fds: Vec<(u32, OwnedFd)>,
}

impl PidWatch {
    /// A watch over `pids`. Those without a pidfd, on kernels before 5.3, are left to polling.
    pub fn new(pids: &[u32]) -> Result<PidWatch> {
        let mut fds = Vec::new();
        for &pid in pids {
            let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid as libc::pid_t, 0) };
            if fd >= 0 {
                fds.push((pid, unsafe { OwnedFd::from_raw_fd(fd as libc::c_int) }));
            }
        }
        Ok(PidWatch { fds })
    }

    /// Sleep up to `timeout`, or until a watched process exits, and return those that exited.
    pub fn wait(&mut self, timeout: Duration) -> Result<Vec<u32>> {
        if self.fds.is_empty() {
            std::thread::sleep(timeout);
            return Ok(Vec::new());
        }
        let mut polls: Vec<libc::pollfd> = self
            .fds
            .iter()
            .map(|(_, fd)| libc::pollfd {
                fd: fd.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            })
            .collect();
        let ms = timeout.as_millis().min(i32::MAX as u128) as libc::c_int;
        let ready = unsafe { libc::poll(polls.as_mut_ptr(), polls.len() as libc::nfds_t, ms) };
        if ready < 0 {
            let err = std::io::Error::last_os_error();
            if err.kind() == std::io::ErrorKind::Interrupted {
                return Ok(Vec::new());
            }
            bail!("poll failed: {err}");
        }
        // A pidfd stays readable once its process exits, so it is dropped after it fires.
        let mut fired = polls.iter().map(|poll| poll.revents != 0);
        let mut exited = Vec::new();
        self.fds.retain(|(pid, _)| {
            let done = fired.next().unwrap_or(false);
            if done {
                exited.push(*pid);
            }
            !done
        });
        Ok(exited)
    }
}
