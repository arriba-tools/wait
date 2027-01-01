//! Counters and processes on macOS, from Mach host statistics, sysctl, IOKit, and libproc.

use anyhow::{Context, Result, bail};
use std::ffi::{CStr, CString, c_char, c_void};
use std::mem::{size_of, zeroed};
use std::os::unix::ffi::OsStrExt;
use std::path::Path;
use std::sync::OnceLock;
use std::time::Duration;

use super::{ProcInfo, parse};
use crate::stats::{
    Battery, Core, Counters, CpuTime, Energy, Gpu, Kind, Load, Memory, Power, Space,
};

unsafe extern "C" {
    fn mach_host_self() -> libc::mach_port_t;
    static mach_task_self_: libc::mach_port_t;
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

pub fn boot() -> Option<String> {
    let mut text = [0u8; 64];
    let mut len = text.len();
    let status = unsafe {
        libc::sysctlbyname(
            c"kern.bootsessionuuid".as_ptr(),
            text.as_mut_ptr().cast(),
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    };
    let id = CStr::from_bytes_until_nul(&text).ok()?.to_str().ok()?;
    (status == 0 && !id.is_empty()).then(|| id.to_string())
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

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    fn CFRelease(value: *const c_void);
    fn CFGetTypeID(value: *const c_void) -> usize;
    fn CFDictionaryGetTypeID() -> usize;
    fn CFNumberGetTypeID() -> usize;
    fn CFStringGetTypeID() -> usize;
    fn CFBooleanGetTypeID() -> usize;
    fn CFBooleanGetValue(boolean: *const c_void) -> u8;
    fn CFArrayGetCount(array: *const c_void) -> isize;
    fn CFArrayGetValueAtIndex(array: *const c_void, index: isize) -> *const c_void;
    fn CFDictionaryGetValue(dictionary: *const c_void, key: *const c_void) -> *const c_void;
    fn CFNumberGetValue(number: *const c_void, kind: isize, value: *mut c_void) -> u8;
    fn CFStringCreateWithCString(
        allocator: *const c_void,
        text: *const c_char,
        encoding: u32,
    ) -> *const c_void;
    fn CFStringGetCString(
        string: *const c_void,
        buffer: *mut c_char,
        size: isize,
        encoding: u32,
    ) -> u8;
}

type CopyChannels =
    unsafe extern "C" fn(*const c_void, *const c_void, u64, u64, u64) -> *const c_void;
type Subscribe = unsafe extern "C" fn(
    *const c_void,
    *const c_void,
    *mut *const c_void,
    u64,
    *const c_void,
) -> *const c_void;
type Sample = unsafe extern "C" fn(*const c_void, *const c_void, *const c_void) -> *const c_void;
type NameOf = unsafe extern "C" fn(*const c_void) -> *const c_void;
type CountStates = unsafe extern "C" fn(*const c_void) -> i32;
type NameState = unsafe extern "C" fn(*const c_void, i32) -> *const c_void;
type TimeIn = unsafe extern "C" fn(*const c_void, i32) -> i64;

/// The kernel's count of the time the GPU has spent in each power state. It comes from a private
/// library, so nothing here fails when a macOS lacks it.
struct PowerStates {
    subscription: Owned,
    channels: Owned,
    sample: Sample,
    name: NameOf,
    count: CountStates,
    state: NameState,
    time: TimeIn,
}

impl PowerStates {
    fn open() -> Option<PowerStates> {
        let library =
            unsafe { libc::dlopen(c"/usr/lib/libIOReport.dylib".as_ptr(), libc::RTLD_LAZY) };
        if library.is_null() {
            return None;
        }
        let find = |name: &CStr| {
            let found = unsafe { libc::dlsym(library, name.as_ptr()) };
            (!found.is_null()).then_some(found)
        };
        let copy = find(c"IOReportCopyChannelsInGroup")?;
        let subscribe = find(c"IOReportCreateSubscription")?;
        let (group, kind) = (
            Owned::text(c"GPU Stats")?,
            Owned::text(c"GPU Performance States")?,
        );
        let mut channels = std::ptr::null();
        let subscription = unsafe {
            let copy = std::mem::transmute::<*mut c_void, CopyChannels>(copy);
            let subscribe = std::mem::transmute::<*mut c_void, Subscribe>(subscribe);
            let wanted = Owned::new(copy(group.0, kind.0, 0, 0, 0))?;
            Owned::new(subscribe(
                std::ptr::null(),
                wanted.0,
                &mut channels,
                0,
                std::ptr::null(),
            ))?
        };
        unsafe {
            Some(PowerStates {
                subscription,
                channels: Owned::new(channels)?,
                sample: std::mem::transmute::<*mut c_void, Sample>(find(c"IOReportCreateSamples")?),
                name: std::mem::transmute::<*mut c_void, NameOf>(find(
                    c"IOReportChannelGetChannelName",
                )?),
                count: std::mem::transmute::<*mut c_void, CountStates>(find(
                    c"IOReportStateGetCount",
                )?),
                state: std::mem::transmute::<*mut c_void, NameState>(find(
                    c"IOReportStateGetNameForIndex",
                )?),
                time: std::mem::transmute::<*mut c_void, TimeIn>(find(
                    c"IOReportStateGetResidency",
                )?),
            })
        }
    }

    /// The time the GPU has been awake, with the time in every state together.
    fn awake(&self) -> Option<(i64, i64)> {
        let key = Owned::text(c"IOReportChannels")?;
        unsafe {
            let sample = (self.sample)(self.subscription.0, self.channels.0, std::ptr::null());
            let sample = Owned::new(sample)?;
            let channels = CFDictionaryGetValue(sample.0, key.0);
            if channels.is_null() {
                return None;
            }
            let channel = (0..CFArrayGetCount(channels))
                .map(|index| CFArrayGetValueAtIndex(channels, index))
                .find(|&channel| text((self.name)(channel)).as_deref() == Some("GPUPH"))?;
            let (mut awake, mut all) = (0, 0);
            for index in 0..(self.count)(channel) {
                let time = (self.time)(channel, index);
                all += time;
                let state = text((self.state)(channel, index));
                if !matches!(state.as_deref(), Some("OFF" | "IDLE" | "DOWN")) {
                    awake += time;
                }
            }
            (all > 0).then_some((awake, all))
        }
    }
}

thread_local! {
    static POWER_STATES: Option<PowerStates> = PowerStates::open();
}

#[link(name = "IOKit", kind = "framework")]
unsafe extern "C" {
    fn IOServiceMatching(class: *const c_char) -> *mut c_void;
    fn IOServiceGetMatchingService(port: u32, matching: *mut c_void) -> u32;
    fn IOServiceOpen(service: u32, task: u32, kind: u32, connection: *mut u32) -> i32;
    fn IOConnectCallStructMethod(
        connection: u32,
        selector: u32,
        input: *const c_void,
        input_size: usize,
        output: *mut c_void,
        output_size: *mut usize,
    ) -> i32;
    fn IOServiceGetMatchingServices(port: u32, matching: *mut c_void, found: *mut u32) -> i32;
    fn IOIteratorNext(iterator: u32) -> u32;
    fn IOObjectRelease(object: u32) -> i32;
    fn IORegistryEntryCreateCFProperty(
        entry: u32,
        key: *const c_void,
        allocator: *const c_void,
        options: u32,
    ) -> *const c_void;
    fn IOPSCopyPowerSourcesInfo() -> *const c_void;
    fn IOPSCopyPowerSourcesList(info: *const c_void) -> *const c_void;
    fn IOPSGetPowerSourceDescription(info: *const c_void, source: *const c_void) -> *const c_void;
    fn IOPSGetProvidingPowerSourceType(info: *const c_void) -> *const c_void;
}

const UTF8: u32 = 0x0800_0100;
const CF_NUMBER_DOUBLE: isize = 13;

/// A Core Foundation value this process owns, released when it is dropped.
struct Owned(*const c_void);

impl Owned {
    fn new(value: *const c_void) -> Option<Owned> {
        (!value.is_null()).then(|| Owned(value))
    }

    fn text(text: &CStr) -> Option<Owned> {
        Owned::new(unsafe { CFStringCreateWithCString(std::ptr::null(), text.as_ptr(), UTF8) })
    }
}

impl Drop for Owned {
    fn drop(&mut self) {
        unsafe { CFRelease(self.0) };
    }
}

/// A Core Foundation string, if that is what `value` is.
fn text(value: *const c_void) -> Option<String> {
    let mut buffer = [0 as c_char; 256];
    let read = unsafe {
        !value.is_null()
            && CFGetTypeID(value) == CFStringGetTypeID()
            && CFStringGetCString(value, buffer.as_mut_ptr(), buffer.len() as isize, UTF8) != 0
    };
    read.then(|| c_chars(&buffer))
}

/// Every GPU, which on Apple silicon shares the machine's memory.
pub fn gpus(_: Duration, _: bool) -> Vec<Gpu> {
    let mut found = 0;
    let status = unsafe {
        let matching = IOServiceMatching(c"IOAccelerator".as_ptr());
        IOServiceGetMatchingServices(0, matching, &mut found)
    };
    if status != libc::KERN_SUCCESS {
        return Vec::new();
    }
    let mut gpus = Vec::new();
    loop {
        let service = unsafe { IOIteratorNext(found) };
        if service == 0 {
            break;
        }
        gpus.extend(accelerator(service));
        unsafe { IOObjectRelease(service) };
    }
    unsafe { IOObjectRelease(found) };
    gpus
}

fn accelerator(service: u32) -> Option<Gpu> {
    let property = |name: &CStr| {
        let key = Owned::text(name)?;
        Owned::new(unsafe { IORegistryEntryCreateCFProperty(service, key.0, std::ptr::null(), 0) })
    };
    let awake = POWER_STATES.with(|states| states.as_ref()?.awake());
    let load = match awake {
        Some(time) => Load::Engines(vec![time]),
        // It covers the time since any program last read it, so reading it disturbs the others.
        None => Load::Percent(utilization(&property(c"PerformanceStatistics")?)?),
    };
    let name = property(c"model").and_then(|model| text(model.0));
    Some(Gpu {
        name: name.unwrap_or_else(|| "GPU".to_string()),
        load,
        memory: None,
        watts: None,
    })
}

fn utilization(statistics: &Owned) -> Option<f64> {
    number(entry(statistics.0, c"Device Utilization %")?)
}

/// The value at `key`, if `dictionary` is a Core Foundation dictionary that has one.
fn entry(dictionary: *const c_void, key: &CStr) -> Option<*const c_void> {
    let key = Owned::text(key)?;
    let value = unsafe {
        if dictionary.is_null() || CFGetTypeID(dictionary) != CFDictionaryGetTypeID() {
            return None;
        }
        CFDictionaryGetValue(dictionary, key.0)
    };
    (!value.is_null()).then_some(value)
}

/// A Core Foundation number, if that is what `value` is.
fn number(value: *const c_void) -> Option<f64> {
    let mut number = 0f64;
    let read = unsafe {
        CFGetTypeID(value) == CFNumberGetTypeID()
            && CFNumberGetValue(value, CF_NUMBER_DOUBLE, (&raw mut number).cast()) != 0
    };
    read.then_some(number)
}

pub fn power() -> Power {
    let info = Owned::new(unsafe { IOPSCopyPowerSourcesInfo() });
    let source = |info: &Owned| text(unsafe { IOPSGetProvidingPowerSourceType(info.0) });
    Power {
        plugged_in: info.as_ref().and_then(source).as_deref() == Some("AC Power"),
        battery: info.as_ref().and_then(battery),
    }
}

fn battery(info: &Owned) -> Option<Battery> {
    let sources = Owned::new(unsafe { IOPSCopyPowerSourcesList(info.0) })?;
    let count = unsafe { CFArrayGetCount(sources.0) };
    let mut described = (0..count).map(|index| unsafe {
        IOPSGetPowerSourceDescription(info.0, CFArrayGetValueAtIndex(sources.0, index))
    });
    // An uninterruptible power supply is listed too.
    let own = described.find(|&source| {
        entry(source, c"Type").and_then(text).as_deref() == Some("InternalBattery")
    })?;
    let left = number(entry(own, c"Current Capacity")?)?;
    let full = number(entry(own, c"Max Capacity")?)?;
    let charging = entry(own, c"Is Charging").is_some_and(|value| unsafe {
        CFGetTypeID(value) == CFBooleanGetTypeID() && CFBooleanGetValue(value) != 0
    });
    (full > 0.0).then_some(Battery {
        percent: left * 100.0 / full,
        charging,
    })
}

/// What the driver of the power controller, the SMC, takes and gives back.
#[repr(C)]
#[derive(Clone, Copy, Default)]
struct Smc {
    key: u32,
    _version_and_limits: [u8; 24],
    size: u32,
    kind: u32,
    _attributes: [u8; 4],
    result: u8,
    _status: u8,
    command: u8,
    _number: u32,
    bytes: [u8; 32],
}

impl Smc {
    const READ: u8 = 5;
    const DESCRIBE: u8 = 9;

    /// The controller's answer, or None when it has no such key.
    fn ask(self) -> Option<Smc> {
        const CALL: u32 = 2;
        static CONNECTION: OnceLock<Option<u32>> = OnceLock::new();
        let connection = *CONNECTION.get_or_init(|| unsafe {
            let service = IOServiceGetMatchingService(0, IOServiceMatching(c"AppleSMC".as_ptr()));
            let mut connection = 0;
            let opened = IOServiceOpen(service, mach_task_self_, 0, &mut connection);
            IOObjectRelease(service);
            (opened == libc::KERN_SUCCESS).then_some(connection)
        });
        let mut answer = Smc::default();
        let mut size = size_of::<Smc>();
        let status = unsafe {
            IOConnectCallStructMethod(
                connection?,
                CALL,
                (&raw const self).cast(),
                size,
                (&raw mut answer).cast(),
                &mut size,
            )
        };
        (status == libc::KERN_SUCCESS && answer.result == 0).then_some(answer)
    }
}

/// The controller's own total for the machine, on battery or not.
pub fn draw() -> Option<f64> {
    let total = Smc {
        key: u32::from_be_bytes(*b"PSTR"),
        command: Smc::DESCRIBE,
        ..Smc::default()
    };
    let described = total.ask()?;
    let read = Smc {
        size: described.size,
        command: Smc::READ,
        ..total
    };
    let watts = parse::smc_number(described.kind.to_be_bytes(), &read.ask()?.bytes)?;
    (watts.is_finite() && watts > 0.0).then_some(watts)
}

pub fn energy() -> Option<Energy> {
    None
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

/// A process's arguments from KERN_PROCARGS2, readable for the user's own processes.
fn cmdline(pid: u32) -> Option<String> {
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
    parse::procargs2(&buf[..size])
}

/// Where every disk Finder shows is mounted, with the root first. Read-only volumes, such as mounted
/// disk images, and network drives are left out.
pub fn mounts() -> Vec<String> {
    let mut found = vec!["/".to_string()];
    let count = unsafe { libc::getfsstat(std::ptr::null_mut(), 0, libc::MNT_NOWAIT) };
    let mut list: Vec<libc::statfs> = vec![unsafe { zeroed() }; count.max(0) as usize];
    let size = std::mem::size_of_val(list.as_slice()) as libc::c_int;
    let count = unsafe { libc::getfsstat(list.as_mut_ptr(), size, libc::MNT_NOWAIT) };
    list.truncate(count.max(0) as usize);
    let hidden = (libc::MNT_DONTBROWSE | libc::MNT_RDONLY) as u32;
    let text = |chars: &[c_char]| {
        let text = unsafe { CStr::from_ptr(chars.as_ptr()) };
        text.to_string_lossy().into_owned()
    };
    for stat in &list {
        let local = stat.f_flags & libc::MNT_LOCAL as u32 != 0;
        let at = text(&stat.f_mntonname);
        if local
            && stat.f_flags & hidden == 0
            && at != "/"
            && text(&stat.f_mntfromname).starts_with("/dev/")
        {
            found.push(at);
        }
    }
    found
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_missing_core_foundation_value_is_none() {
        assert!(Owned::new(std::ptr::null()).is_none());
    }
}
