//! Counters and processes on Linux, from /proc and /sys.

use anyhow::{Context, Result, bail};
use std::collections::BTreeMap;
use std::ffi::CString;
use std::fs;
use std::mem::zeroed;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::sync::OnceLock;
use std::time::Duration;

use super::{ProcInfo, Task, parse};
use crate::stats::{Core, Counters, CpuTime, Kind, Space, group_cores};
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
        let cmdline = full.then(|| self::cmdline(pid)).flatten();
        out.push(ProcInfo {
            pid,
            ppid,
            name,
            cmdline,
        });
    }
    Ok(out)
}

/// A process's command line, which kernel threads do not have.
pub fn cmdline(pid: u32) -> Option<String> {
    let raw = fs::read(format!("/proc/{pid}/cmdline")).ok()?;
    let line = String::from_utf8_lossy(&raw).replace('\0', " ");
    let line = line.trim();
    (!line.is_empty()).then(|| line.to_string())
}

/// When a process started, or None once it has ended.
pub fn started(pid: u32) -> Option<u64> {
    let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let (_, state, _) = parse::pid_stat(&stat)?;
    let (_, started) = parse::pid_times(&stat)?;
    (!matches!(state, 'Z' | 'X')).then_some(started)
}

pub fn tasks() -> Result<Vec<Task>> {
    let me = unsafe { libc::geteuid() };
    let per_second = unsafe { libc::sysconf(libc::_SC_CLK_TCK) }.max(1) as f64;
    let mut out = Vec::new();
    for ProcInfo {
        pid, ppid, name, ..
    } in processes(false)?
    {
        let folder = format!("/proc/{pid}");
        // A process can exit between the listing and the read.
        let (Ok(stat), Ok(meta)) = (
            fs::read_to_string(format!("{folder}/stat")),
            fs::metadata(&folder),
        ) else {
            continue;
        };
        let (Some((_, state, _)), Some((ticks, started))) =
            (parse::pid_stat(&stat), parse::pid_times(&stat))
        else {
            continue;
        };
        let path = fs::read_link(format!("{folder}/exe")).ok();
        out.push(Task {
            pid,
            ppid,
            name,
            started,
            cpu: Duration::from_secs_f64(ticks as f64 / per_second),
            mine: meta.uid() == me,
            stopped: matches!(state, 'T' | 't'),
            path: path.map(|p| p.to_string_lossy().into_owned()),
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
