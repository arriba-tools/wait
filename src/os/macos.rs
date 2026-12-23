//! Counters and processes on macOS, from Mach host statistics, sysctl, and libproc.

use anyhow::{Context, Result, bail};
use std::ffi::{CStr, CString};
use std::mem::{size_of, zeroed};
use std::os::unix::ffi::OsStrExt;
use std::path::Path;
use std::sync::OnceLock;
use std::time::Duration;

use super::{ProcInfo, Task};
use crate::stats::{Core, Counters, CpuTime, Kind, Memory, Space};

unsafe extern "C" {
    fn mach_host_self() -> libc::mach_port_t;
    static mach_task_self_: libc::mach_port_t;
    fn mach_timebase_info(info: *mut MachTimebase) -> libc::c_int;
}

#[repr(C)]
struct MachTimebase {
    numer: u32,
    denom: u32,
}

/// The host port, asked for once since each call adds a reference to it.
fn host() -> libc::mach_port_t {
    static HOST: OnceLock<libc::mach_port_t> = OnceLock::new();
    *HOST.get_or_init(|| unsafe { mach_host_self() })
}

pub fn counters() -> Result<Counters> {
    let cpus = cpu_times()?;
    let cores = cores(cpus.len());
    Ok(Counters {
        cpus,
        cores,
        memory: memory()?,
    })
}

fn cpu_times() -> Result<Vec<CpuTime>> {
    let mut count: libc::natural_t = 0;
    let mut info: libc::processor_info_array_t = std::ptr::null_mut();
    let mut len: libc::mach_msg_type_number_t = 0;
    let status = unsafe {
        libc::host_processor_info(
            host(),
            libc::PROCESSOR_CPU_LOAD_INFO,
            &mut count,
            &mut info,
            &mut len,
        )
    };
    if status != libc::KERN_SUCCESS {
        bail!("host_processor_info failed with {status}");
    }
    let ticks = unsafe { std::slice::from_raw_parts(info as *const u32, len as usize) };
    let (per_cpu, _) = ticks.as_chunks::<{ libc::CPU_STATE_MAX as usize }>();
    let cpus = per_cpu
        .iter()
        .enumerate()
        .map(|(cpu, t)| CpuTime {
            cpu,
            busy: [
                libc::CPU_STATE_USER,
                libc::CPU_STATE_SYSTEM,
                libc::CPU_STATE_NICE,
            ]
            .iter()
            .map(|&state| u64::from(t[state as usize]))
            .sum(),
            idle: u64::from(t[libc::CPU_STATE_IDLE as usize]),
        })
        .collect();
    unsafe {
        libc::vm_deallocate(
            mach_task_self_,
            info as libc::vm_address_t,
            len as usize * size_of::<libc::integer_t>(),
        );
    }
    Ok(cpus)
}

fn sysctl_u64(name: &CStr) -> Option<u64> {
    let mut value = 0u64;
    let mut len = size_of::<u64>();
    let status = unsafe {
        libc::sysctlbyname(
            name.as_ptr(),
            (&raw mut value).cast(),
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    };
    // Some values are 32 bits wide, and the lower half comes first on every Mac.
    (status == 0 && (len == 4 || len == 8)).then_some(value)
}

/// Each CPU is its own core, since Apple silicon has no hyperthreads. The kernel numbers the
/// slowest kind of core first, so CPUs are dealt out from the last performance level to the first.
/// Intel Macs do not say which CPUs share a core.
fn cores(cpus: usize) -> Vec<Core> {
    let levels = sysctl_u64(c"hw.nperflevels").unwrap_or(1);
    let mut kinds = Vec::with_capacity(cpus);
    for level in (0..levels).rev() {
        let name = std::ffi::CString::new(format!("hw.perflevel{level}.logicalcpu")).unwrap();
        let count = sysctl_u64(&name).unwrap_or(0) as usize;
        let kind = match level {
            0 => Kind::Performance,
            _ => Kind::Efficiency,
        };
        kinds.extend(std::iter::repeat_n(kind, count));
    }
    kinds.resize(cpus, Kind::Performance);
    kinds
        .into_iter()
        .enumerate()
        .map(|(cpu, kind)| Core {
            cpus: vec![cpu],
            kind,
        })
        .collect()
}

/// Used memory as Activity Monitor counts it: app memory, wired, and compressed.
fn memory() -> Result<Memory> {
    let total = sysctl_u64(c"hw.memsize").unwrap_or(0);
    let mut stats: libc::vm_statistics64 = unsafe { zeroed() };
    let mut count = libc::HOST_VM_INFO64_COUNT;
    let status = unsafe {
        libc::host_statistics64(
            host(),
            libc::HOST_VM_INFO64,
            (&raw mut stats).cast(),
            &mut count,
        )
    };
    if status != libc::KERN_SUCCESS {
        bail!("host_statistics64 failed with {status}");
    }
    let page = unsafe { libc::sysconf(libc::_SC_PAGESIZE) } as u64;
    let app = u64::from(stats.internal_page_count).saturating_sub(u64::from(stats.purgeable_count));
    let used = (app + u64::from(stats.wire_count) + u64::from(stats.compressor_page_count)) * page;
    Ok(Memory {
        total,
        available: total.saturating_sub(used),
    })
}

/// The BSD info of a process, which carries its parent, name, and state.
fn bsd_info(pid: u32) -> Option<libc::proc_bsdinfo> {
    let mut info: libc::proc_bsdinfo = unsafe { zeroed() };
    let size = size_of::<libc::proc_bsdinfo>() as libc::c_int;
    let read = unsafe {
        libc::proc_pidinfo(
            pid as libc::c_int,
            libc::PROC_PIDTBSDINFO,
            0,
            (&raw mut info).cast(),
            size,
        )
    };
    (read == size).then_some(info)
}

/// The state of a process that has exited but not been reaped.
const SZOMB: u32 = 5;

pub fn processes(full: bool) -> Result<Vec<ProcInfo>> {
    let room = unsafe { libc::proc_listallpids(std::ptr::null_mut(), 0) };
    if room <= 0 {
        bail!("proc_listallpids failed");
    }
    // Room for processes that start between the two calls.
    let mut pids = vec![0 as libc::c_int; room as usize + 64];
    let bytes = (pids.len() * size_of::<libc::c_int>()) as libc::c_int;
    let found = unsafe { libc::proc_listallpids(pids.as_mut_ptr().cast(), bytes) };
    if found <= 0 {
        bail!("proc_listallpids failed");
    }
    pids.truncate(found as usize);
    let mut out = Vec::new();
    for pid in pids
        .into_iter()
        .filter(|&pid| pid > 0)
        .map(|pid| pid as u32)
    {
        let Some(info) = bsd_info(pid) else { continue };
        if info.pbi_status == SZOMB {
            continue;
        }
        // The longer name, when the kernel kept one, then the 16-byte command name.
        let name = match info.pbi_name[0] {
            0 => c_chars(&info.pbi_comm),
            _ => c_chars(&info.pbi_name),
        };
        out.push(ProcInfo {
            pid,
            ppid: info.pbi_ppid,
            name,
            cmdline: full.then(|| cmdline(pid)).flatten(),
        });
    }
    Ok(out)
}

fn c_chars(chars: &[libc::c_char]) -> String {
    let bytes: Vec<u8> = chars
        .iter()
        .take_while(|&&c| c != 0)
        .map(|&c| c as u8)
        .collect();
    String::from_utf8_lossy(&bytes).into_owned()
}

/// The state of a process that a signal has stopped.
const SSTOP: u32 = 4;

fn start_of(info: &libc::proc_bsdinfo) -> u64 {
    info.pbi_start_tvsec * 1_000_000 + info.pbi_start_tvusec
}

/// When a process started, or None once it has ended.
pub fn started(pid: u32) -> Option<u64> {
    let info = bsd_info(pid)?;
    (info.pbi_status != SZOMB).then(|| start_of(&info))
}

pub fn tasks() -> Result<Vec<Task>> {
    let me = unsafe { libc::geteuid() };
    let mut out = Vec::new();
    for ProcInfo {
        pid, ppid, name, ..
    } in processes(false)?
    {
        let Some(info) = bsd_info(pid) else { continue };
        let mine = info.pbi_uid == me;
        out.push(Task {
            pid,
            ppid,
            name,
            started: start_of(&info),
            cpu: mine.then(|| cpu_time(pid)).flatten().unwrap_or_default(),
            mine,
            stopped: info.pbi_status == SSTOP,
            path: mine.then(|| program(pid)).flatten(),
        });
    }
    Ok(out)
}

/// Nanoseconds per tick of the clock that times processes, 125/3 on Apple silicon.
fn tick() -> f64 {
    static TICK: OnceLock<f64> = OnceLock::new();
    *TICK.get_or_init(|| {
        let mut base = MachTimebase { numer: 1, denom: 1 };
        unsafe { mach_timebase_info(&mut base) };
        f64::from(base.numer) / f64::from(base.denom.max(1))
    })
}

fn cpu_time(pid: u32) -> Option<Duration> {
    let mut info: libc::proc_taskinfo = unsafe { zeroed() };
    let size = size_of::<libc::proc_taskinfo>() as libc::c_int;
    let read = unsafe {
        libc::proc_pidinfo(
            pid as libc::c_int,
            libc::PROC_PIDTASKINFO,
            0,
            (&raw mut info).cast(),
            size,
        )
    };
    let ticks = info.pti_total_user + info.pti_total_system;
    (read == size).then(|| Duration::from_nanos((ticks as f64 * tick()) as u64))
}

/// The path of a process's program.
fn program(pid: u32) -> Option<String> {
    let mut buf = [0u8; libc::PROC_PIDPATHINFO_MAXSIZE as usize];
    let len = unsafe {
        libc::proc_pidpath(
            pid as libc::c_int,
            buf.as_mut_ptr().cast(),
            buf.len() as u32,
        )
    };
    (len > 0).then(|| String::from_utf8_lossy(&buf[..len as usize]).into_owned())
}

/// A process's arguments from KERN_PROCARGS2, readable for the user's own processes.
pub fn cmdline(pid: u32) -> Option<String> {
    let mut mib = [libc::CTL_KERN, libc::KERN_PROCARGS2, pid as libc::c_int];
    let mut size = 0usize;
    let sizing = unsafe {
        libc::sysctl(
            mib.as_mut_ptr(),
            3,
            std::ptr::null_mut(),
            &mut size,
            std::ptr::null_mut(),
            0,
        )
    };
    if sizing != 0 || size < 4 {
        return None;
    }
    let mut buf = vec![0u8; size];
    let read = unsafe {
        libc::sysctl(
            mib.as_mut_ptr(),
            3,
            buf.as_mut_ptr().cast(),
            &mut size,
            std::ptr::null_mut(),
            0,
        )
    };
    if read != 0 {
        return None;
    }
    super::parse::procargs2(&buf[..size])
}

/// The space on the disk holding `path`, from statfs, whose block counts are 64 bits wide where
/// statvfs's are 32.
pub fn disk(path: &Path) -> Result<Space> {
    let c_path = CString::new(path.as_os_str().as_bytes())
        .with_context(|| format!("{} holds a NUL byte", path.display()))?;
    let mut stat: libc::statfs = unsafe { zeroed() };
    if unsafe { libc::statfs(c_path.as_ptr(), &mut stat) } != 0 {
        return Err(std::io::Error::last_os_error())
            .with_context(|| format!("Failed to read the space on {}", path.display()));
    }
    let block = u64::from(stat.f_bsize);
    Ok(Space {
        total: stat.f_blocks * block,
        available: stat.f_bavail * block,
    })
}

pub fn alive(pid: u32) -> bool {
    // Zero and negative IDs name process groups, not processes.
    let Some(pid_t) = libc::pid_t::try_from(pid).ok().filter(|&p| p > 0) else {
        return false;
    };
    let exists = unsafe { libc::kill(pid_t, 0) } == 0
        || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM);
    exists && bsd_info(pid).is_none_or(|info| info.pbi_status != SZOMB)
}

/// Processes watched through a kqueue, which reports each one's exit.
pub struct PidWatch {
    kq: libc::c_int,
    left: usize,
}

impl PidWatch {
    /// A watch over `pids`. Another user's processes cannot be watched, and are left to polling.
    pub fn new(pids: &[u32]) -> Result<PidWatch> {
        let kq = unsafe { libc::kqueue() };
        if kq < 0 {
            bail!("kqueue failed: {}", std::io::Error::last_os_error());
        }
        let mut watch = PidWatch { kq, left: 0 };
        for &pid in pids {
            let mut change: libc::kevent = unsafe { zeroed() };
            change.ident = pid as libc::uintptr_t;
            change.filter = libc::EVFILT_PROC;
            change.flags = libc::EV_ADD | libc::EV_ONESHOT;
            change.fflags = libc::NOTE_EXIT;
            let added =
                unsafe { libc::kevent(kq, &change, 1, std::ptr::null_mut(), 0, std::ptr::null()) };
            if added == 0 {
                watch.left += 1;
            }
        }
        Ok(watch)
    }

    /// Sleep up to `timeout`, or until a watched process exits, and return those that exited.
    pub fn wait(&mut self, timeout: Duration) -> Result<Vec<u32>> {
        if self.left == 0 {
            std::thread::sleep(timeout);
            return Ok(Vec::new());
        }
        let mut events: [libc::kevent; 16] = unsafe { zeroed() };
        let limit = libc::timespec {
            tv_sec: timeout.as_secs() as libc::time_t,
            tv_nsec: timeout.subsec_nanos() as libc::c_long,
        };
        let fired = unsafe {
            libc::kevent(
                self.kq,
                std::ptr::null(),
                0,
                events.as_mut_ptr(),
                events.len() as libc::c_int,
                &limit,
            )
        };
        if fired < 0 {
            let err = std::io::Error::last_os_error();
            if err.kind() == std::io::ErrorKind::Interrupted {
                return Ok(Vec::new());
            }
            bail!("kevent failed: {err}");
        }
        // Each event was added once only, so it never fires again.
        let exited: Vec<u32> = events[..fired as usize]
            .iter()
            .map(|event| event.ident as u32)
            .collect();
        self.left = self.left.saturating_sub(exited.len());
        Ok(exited)
    }
}

impl Drop for PidWatch {
    fn drop(&mut self) {
        unsafe { libc::close(self.kq) };
    }
}
