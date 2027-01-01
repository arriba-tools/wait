//! Counters and processes on Windows, from the native system information calls, the graphics
//! kernel, and Toolhelp.

use anyhow::{Result, bail};
use std::mem::{size_of, zeroed};
use std::os::windows::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use windows_sys::Wdk::Graphics::Direct3D::{
    D3DKMT_ADAPTERINFO, D3DKMT_ADAPTERREGISTRYINFO, D3DKMT_CLOSEADAPTER, D3DKMT_ENUMADAPTERS2,
    D3DKMT_QUERYADAPTERINFO, D3DKMT_QUERYSTATISTICS, D3DKMT_QUERYSTATISTICS_ADAPTER,
    D3DKMT_QUERYSTATISTICS_NODE, D3DKMT_QUERYSTATISTICS_QUERY_NODE,
    D3DKMT_QUERYSTATISTICS_QUERY_SEGMENT, D3DKMT_QUERYSTATISTICS_RESULT,
    D3DKMT_QUERYSTATISTICS_SEGMENT, D3DKMT_QUERYSTATISTICS_TYPE, D3DKMTCloseAdapter,
    D3DKMTEnumAdapters2, D3DKMTQueryAdapterInfo, D3DKMTQueryStatistics,
    KMTQAITYPE_ADAPTERREGISTRYINFO, KMTQAITYPE_ADAPTERTYPE, KMTQUERYADAPTERINFOTYPE,
};
use windows_sys::Wdk::System::SystemInformation::{
    NtQuerySystemInformation, SystemProcessorPerformanceInformation,
};
use windows_sys::Wdk::System::Threading::{
    NtQueryInformationProcess, ProcessCommandLineInformation,
};
use windows_sys::Win32::Foundation::{
    CloseHandle, ERROR_ACCESS_DENIED, GetLastError, HANDLE, INVALID_HANDLE_VALUE,
    STATUS_INFO_LENGTH_MISMATCH, STILL_ACTIVE, UNICODE_STRING, WAIT_FAILED, WAIT_OBJECT_0,
};
use windows_sys::Win32::Storage::FileSystem::{
    GetDiskFreeSpaceExW, GetDriveTypeW, GetLogicalDrives, GetVolumeInformationW,
};
use windows_sys::Win32::System::Diagnostics::Debug::{SEM_FAILCRITICALERRORS, SetThreadErrorMode};
use windows_sys::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW, TH32CS_SNAPPROCESS,
};
use windows_sys::Win32::System::Performance::{
    PDH_CSTATUS_NEW_DATA, PDH_CSTATUS_VALID_DATA, PDH_HCOUNTER, PDH_HQUERY, PDH_MORE_DATA,
    PDH_RAW_COUNTER_ITEM_W, PdhAddEnglishCounterW, PdhCloseQuery, PdhCollectQueryData,
    PdhGetRawCounterArrayW, PdhOpenQueryW, QueryPerformanceCounter, QueryPerformanceFrequency,
};
use windows_sys::Win32::System::Power::{
    CallNtPowerInformation, GetSystemPowerStatus, SYSTEM_BATTERY_STATE, SYSTEM_POWER_STATUS,
    SystemBatteryState,
};
use windows_sys::Win32::System::SystemInformation::{
    GetLogicalProcessorInformationEx, GlobalMemoryStatusEx, MEMORYSTATUSEX, RelationProcessorCore,
    SYSTEM_LOGICAL_PROCESSOR_INFORMATION_EX,
};
use windows_sys::Win32::System::SystemServices::FILE_READ_ONLY_VOLUME;
use windows_sys::Win32::System::Threading::{
    GetExitCodeProcess, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE,
    WaitForMultipleObjects, WaitForSingleObject,
};
use windows_sys::Win32::System::WindowsProgramming::{
    DRIVE_FIXED, DRIVE_RAMDISK, DRIVE_REMOVABLE, SYSTEM_PROCESSOR_PERFORMANCE_INFORMATION,
};
use windows_sys::w;

use super::ProcInfo;
use crate::stats::{
    Battery, Core, Counters, CpuTime, Energy, Gpu, Kind, Load, Memory, Power, Space, group_cores,
};

pub fn counters() -> Result<Counters> {
    let cpus = cpu_times()?;
    let cores = cores(cpus.len());
    Ok(Counters {
        cpus,
        cores,
        memory: memory()?,
    })
}

/// Time per CPU in 100 ns units. Kernel time includes idle time. Windows reports the CPUs of the
/// calling thread's processor group, which holds every CPU on machines with 64 or fewer.
fn cpu_times() -> Result<Vec<CpuTime>> {
    type Info = SYSTEM_PROCESSOR_PERFORMANCE_INFORMATION;
    let mut info = vec![Info::default(); 256];
    let mut len = 0u32;
    let status = unsafe {
        NtQuerySystemInformation(
            SystemProcessorPerformanceInformation,
            info.as_mut_ptr().cast(),
            (info.len() * size_of::<Info>()) as u32,
            &mut len,
        )
    };
    if status < 0 {
        bail!("NtQuerySystemInformation failed with {status:#x}");
    }
    info.truncate(len as usize / size_of::<Info>());
    Ok(info
        .iter()
        .enumerate()
        .map(|(cpu, t)| {
            let idle = t.IdleTime as u64;
            CpuTime {
                cpu,
                busy: (t.KernelTime as u64 + t.UserTime as u64).saturating_sub(idle),
                idle,
            }
        })
        .collect())
}

/// Cores and their CPUs. On hybrid parts the performance cores have the highest efficiency class.
fn cores(cpus: usize) -> Vec<Core> {
    let alone = || {
        (0..cpus)
            .map(|cpu| Core {
                cpus: vec![cpu],
                kind: Kind::Performance,
            })
            .collect()
    };
    let mut len = 0u32;
    unsafe {
        GetLogicalProcessorInformationEx(RelationProcessorCore, std::ptr::null_mut(), &mut len)
    };
    // Whole words keep each entry aligned.
    let mut buf = vec![0u64; (len as usize).div_ceil(8)];
    let got = unsafe {
        GetLogicalProcessorInformationEx(RelationProcessorCore, buf.as_mut_ptr().cast(), &mut len)
    };
    if got == 0 {
        return alone();
    }
    let base = buf.as_ptr().cast::<u8>();
    let mut found: Vec<(Vec<usize>, u8)> = Vec::new();
    let mut at = 0usize;
    while at < len as usize {
        let entry = unsafe {
            &*base
                .add(at)
                .cast::<SYSTEM_LOGICAL_PROCESSOR_INFORMATION_EX>()
        };
        let core = unsafe { &entry.Anonymous.Processor };
        let masks = unsafe {
            std::slice::from_raw_parts(core.GroupMask.as_ptr(), core.GroupCount as usize)
        };
        let ids: Vec<usize> = masks
            .iter()
            .flat_map(|m| {
                (0..usize::BITS as usize)
                    .filter(move |bit| (m.Mask >> bit) & 1 == 1)
                    .map(move |bit| usize::from(m.Group) * 64 + bit)
            })
            .filter(|&cpu| cpu < cpus)
            .collect();
        if !ids.is_empty() {
            found.push((ids, core.EfficiencyClass));
        }
        if entry.Size == 0 {
            break;
        }
        at += entry.Size as usize;
    }
    if found.is_empty() {
        return alone();
    }
    let top = found.iter().map(|f| f.1).max().unwrap_or(0);
    group_cores(found.into_iter().map(|(ids, class)| {
        let kind = match class == top {
            true => Kind::Performance,
            false => Kind::Efficiency,
        };
        (ids, kind)
    }))
}

fn memory() -> Result<Memory> {
    let mut status: MEMORYSTATUSEX = unsafe { zeroed() };
    status.dwLength = size_of::<MEMORYSTATUSEX>() as u32;
    if unsafe { GlobalMemoryStatusEx(&mut status) } == 0 {
        bail!(
            "GlobalMemoryStatusEx failed: {}",
            std::io::Error::last_os_error()
        );
    }
    Ok(Memory {
        total: status.ullTotalPhys,
        available: status.ullAvailPhys,
    })
}

pub fn gpus(limit: Duration, watts: bool) -> Vec<Gpu> {
    let mut list = D3DKMT_ENUMADAPTERS2 {
        NumAdapters: 0,
        pAdapters: std::ptr::null_mut(),
    };
    // Without room for any, the call gives how many there can be.
    if unsafe { D3DKMTEnumAdapters2(&mut list) } < 0 {
        return Vec::new();
    }
    let mut adapters: Vec<D3DKMT_ADAPTERINFO> = Vec::new();
    adapters.resize_with(list.NumAdapters as usize, || unsafe { zeroed() });
    list.pAdapters = adapters.as_mut_ptr();
    if unsafe { D3DKMTEnumAdapters2(&mut list) } < 0 {
        return Vec::new();
    }
    adapters.truncate(list.NumAdapters as usize);
    let mut gpus: Vec<Gpu> = adapters.iter().filter_map(adapter).collect();
    for adapter in &adapters {
        let close = D3DKMT_CLOSEADAPTER {
            hAdapter: adapter.hAdapter,
        };
        unsafe { D3DKMTCloseAdapter(&close) };
    }
    if watts && gpus.iter().any(|gpu| gpu.name.starts_with("NVIDIA")) {
        let said = super::nvidia(limit);
        let names: Vec<String> = gpus.iter().map(|gpu| gpu.name.clone()).collect();
        for gpu in &mut gpus {
            // Nothing says which of two of the same model is which.
            if names.iter().filter(|&name| *name == gpu.name).count() == 1 {
                let same = said.iter().find(|other| other.name == gpu.name);
                gpu.watts = same.and_then(|other| other.watts);
            }
        }
    }
    gpus
}

/// A GPU with the time each of its engines has run, in units of 100 ns.
fn adapter(info: &D3DKMT_ADAPTERINFO) -> Option<Gpu> {
    const RENDERS: u32 = 1;
    const SOFTWARE: u32 = 1 << 2;
    let mut kind = 0u32;
    query_adapter(info, KMTQAITYPE_ADAPTERTYPE, &mut kind)?;
    if kind & (RENDERS | SOFTWARE) != RENDERS {
        return None;
    }
    let mut registry: D3DKMT_ADAPTERREGISTRYINFO = unsafe { zeroed() };
    query_adapter(info, KMTQAITYPE_ADAPTERREGISTRYINFO, &mut registry)?;
    let wide = registry.AdapterString;
    let end = wide.iter().position(|&c| c == 0).unwrap_or(wide.len());
    let all = unsafe { statistics(info, D3DKMT_QUERYSTATISTICS_ADAPTER, 0)?.AdapterInformation };
    let engines = (0..all.NodeCount).filter_map(|node| {
        let node = statistics(info, D3DKMT_QUERYSTATISTICS_NODE, node)?;
        let busy = unsafe { node.NodeInformation.GlobalInformation.RunningTime };
        Some((busy, uptime()))
    });
    let engines = engines.collect();
    let (mut total, mut used) = (0, 0);
    for segment in 0..all.NbSegments {
        let Some(segment) = statistics(info, D3DKMT_QUERYSTATISTICS_SEGMENT, segment) else {
            continue;
        };
        let segment = unsafe { segment.SegmentInformation };
        // An aperture is a window onto the machine's memory.
        if segment.Aperture == 0 {
            total += segment.CommitLimit;
            used += segment.BytesResident;
        }
    }
    Some(Gpu {
        name: String::from_utf16_lossy(&wide[..end]),
        load: Load::Engines(engines),
        memory: (total > 0).then(|| Memory {
            total,
            available: total.saturating_sub(used),
        }),
        watts: None,
    })
}

fn query_adapter<T>(
    adapter: &D3DKMT_ADAPTERINFO,
    kind: KMTQUERYADAPTERINFOTYPE,
    answer: &mut T,
) -> Option<()> {
    let mut query = D3DKMT_QUERYADAPTERINFO {
        hAdapter: adapter.hAdapter,
        Type: kind,
        pPrivateDriverData: std::ptr::from_mut(answer).cast(),
        PrivateDriverDataSize: size_of::<T>() as u32,
    };
    (unsafe { D3DKMTQueryAdapterInfo(&mut query) } >= 0).then_some(())
}

/// The statistics of an adapter, or of its engine or memory segment `index`.
fn statistics(
    adapter: &D3DKMT_ADAPTERINFO,
    kind: D3DKMT_QUERYSTATISTICS_TYPE,
    index: u32,
) -> Option<D3DKMT_QUERYSTATISTICS_RESULT> {
    let mut query: D3DKMT_QUERYSTATISTICS = unsafe { zeroed() };
    query.Type = kind;
    query.AdapterLuid = adapter.AdapterLuid;
    if kind == D3DKMT_QUERYSTATISTICS_NODE {
        query.Anonymous.QueryNode = D3DKMT_QUERYSTATISTICS_QUERY_NODE { NodeId: index };
    } else if kind == D3DKMT_QUERYSTATISTICS_SEGMENT {
        query.Anonymous.QuerySegment = D3DKMT_QUERYSTATISTICS_QUERY_SEGMENT { SegmentId: index };
    }
    (unsafe { D3DKMTQueryStatistics(&raw mut query) } >= 0).then_some(query.QueryResult)
}

/// The time since the machine started, in units of 100 ns.
fn uptime() -> i64 {
    let (mut now, mut frequency) = (0i64, 0i64);
    unsafe {
        QueryPerformanceCounter(&mut now);
        QueryPerformanceFrequency(&mut frequency);
    }
    (i128::from(now) * 10_000_000 / i128::from(frequency.max(1))) as i64
}

pub fn processes(full: bool) -> Result<Vec<ProcInfo>> {
    let snapshot = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) };
    if snapshot == INVALID_HANDLE_VALUE {
        bail!(
            "CreateToolhelp32Snapshot failed: {}",
            std::io::Error::last_os_error()
        );
    }
    let mut entry: PROCESSENTRY32W = unsafe { zeroed() };
    entry.dwSize = size_of::<PROCESSENTRY32W>() as u32;
    let mut out = Vec::new();
    let mut more = unsafe { Process32FirstW(snapshot, &mut entry) } != 0;
    while more {
        let end = entry
            .szExeFile
            .iter()
            .position(|&c| c == 0)
            .unwrap_or(entry.szExeFile.len());
        let pid = entry.th32ProcessID;
        out.push(ProcInfo {
            pid,
            ppid: entry.th32ParentProcessID,
            name: String::from_utf16_lossy(&entry.szExeFile[..end]),
            cmdline: full.then(|| cmdline(pid)).flatten(),
        });
        more = unsafe { Process32NextW(snapshot, &mut entry) } != 0;
    }
    unsafe { CloseHandle(snapshot) };
    Ok(out)
}

/// A process's command line, readable for processes the user may query.
fn cmdline(pid: u32) -> Option<String> {
    let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
    if handle.is_null() {
        return None;
    }
    let query = |buf: &mut Vec<u64>, len: &mut u32| unsafe {
        NtQueryInformationProcess(
            handle,
            ProcessCommandLineInformation,
            buf.as_mut_ptr().cast(),
            (buf.len() * 8) as u32,
            len,
        )
    };
    let mut buf = vec![0u64; 512];
    let mut len = 0u32;
    let mut status = query(&mut buf, &mut len);
    if status == STATUS_INFO_LENGTH_MISMATCH {
        buf = vec![0u64; (len as usize).div_ceil(8)];
        status = query(&mut buf, &mut len);
    }
    unsafe { CloseHandle(handle) };
    if status < 0 {
        return None;
    }
    // The buffer starts with a UNICODE_STRING that points into the rest of it.
    let text = unsafe { &*buf.as_ptr().cast::<UNICODE_STRING>() };
    if text.Buffer.is_null() {
        return None;
    }
    let chars = unsafe { std::slice::from_raw_parts(text.Buffer, text.Length as usize / 2) };
    Some(String::from_utf16_lossy(chars))
}

/// The space on the disk holding `path`. The call takes a folder, so a file is measured by the
/// folder holding it, after following links.
pub fn disk(path: &Path) -> Result<Space> {
    let mut folder = PathBuf::from(path);
    if folder.is_file() {
        let file = std::fs::canonicalize(&folder).unwrap_or(folder);
        folder = file
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .map_or_else(|| PathBuf::from("."), Path::to_path_buf);
    }
    // A share such as \\server\share needs the trailing backslash, and other folders take one.
    let mut wide: Vec<u16> = folder.as_os_str().encode_wide().collect();
    if !matches!(wide.last(), Some(&c) if c == u16::from(b'\\') || c == u16::from(b'/')) {
        wide.push(u16::from(b'\\'));
    }
    wide.push(0);
    let (mut available, mut total) = (0u64, 0u64);
    let read = unsafe {
        GetDiskFreeSpaceExW(
            wide.as_ptr(),
            &mut available,
            &mut total,
            std::ptr::null_mut(),
        )
    };
    if read == 0 {
        bail!(
            "Failed to read the space on {}: {}",
            path.display(),
            std::io::Error::last_os_error()
        );
    }
    Ok(Space { total, available })
}

/// Every drive letter but those of network, optical, and read-only drives.
pub fn mounts() -> Vec<String> {
    // Reading a card reader with no card in it would otherwise open a dialog.
    unsafe { SetThreadErrorMode(SEM_FAILCRITICALERRORS, std::ptr::null_mut()) };
    let letters = unsafe { GetLogicalDrives() };
    ('A'..='Z')
        .enumerate()
        .filter(|(bit, _)| letters & (1 << bit) != 0)
        .map(|(_, letter)| format!("{letter}:\\"))
        .filter(|root| {
            let wide: Vec<u16> = root.encode_utf16().chain([0]).collect();
            let kind = unsafe { GetDriveTypeW(wide.as_ptr()) };
            matches!(kind, DRIVE_FIXED | DRIVE_REMOVABLE | DRIVE_RAMDISK) && !read_only(&wide)
        })
        .collect()
}

/// Whether the volume at `root`, which ends in a NUL, can't be written to.
fn read_only(root: &[u16]) -> bool {
    let mut flags = 0u32;
    let read = unsafe {
        GetVolumeInformationW(
            root.as_ptr(),
            std::ptr::null_mut(),
            0,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &mut flags,
            std::ptr::null_mut(),
            0,
        )
    };
    read != 0 && flags & FILE_READ_ONLY_VOLUME != 0
}

pub fn power() -> Power {
    /// Set in `BatteryFlag` while the battery charges, and on a machine that has none.
    const CHARGING: u8 = 8;
    const NO_BATTERY: u8 = 128;
    const UNKNOWN: u8 = 255;
    let mut status = SYSTEM_POWER_STATUS::default();
    let read = unsafe { GetSystemPowerStatus(&mut status) } != 0;
    let flags = status.BatteryFlag;
    let known =
        read && flags != UNKNOWN && flags & NO_BATTERY == 0 && status.BatteryLifePercent != UNKNOWN;
    Power {
        plugged_in: read && status.ACLineStatus == 1,
        battery: known.then(|| Battery {
            percent: f64::from(status.BatteryLifePercent),
            charging: flags & CHARGING != 0,
        }),
    }
}

/// What the battery gives off. Plugged in, the machine draws from the outlet, which nothing measures.
pub fn draw() -> Option<f64> {
    let mut state = SYSTEM_BATTERY_STATE::default();
    let status = unsafe {
        CallNtPowerInformation(
            SystemBatteryState,
            std::ptr::null(),
            0,
            (&raw mut state).cast(),
            size_of::<SYSTEM_BATTERY_STATE>() as u32,
        )
    };
    // The rate is a signed number of milliwatts, below zero while the battery drains.
    let rate = state.Rate as i32;
    let known = status >= 0 && state.AcOnLine == 0 && rate < 0 && rate != i32::MIN;
    known.then(|| -f64::from(rate) / 1000.0)
}

/// What the meters in the processor's packages have counted.
pub fn energy() -> Option<Energy> {
    let mut query: PDH_HQUERY = std::ptr::null_mut();
    if unsafe { PdhOpenQueryW(std::ptr::null(), 0, &mut query) } != 0 {
        return None;
    }
    let add = |path| {
        let mut counter: PDH_HCOUNTER = std::ptr::null_mut();
        let added = unsafe { PdhAddEnglishCounterW(query, path, 0, &mut counter) };
        (added == 0).then_some(counter)
    };
    let read = || {
        let used = add(w!("\\Energy Meter(*)\\Energy"))?;
        let time = add(w!("\\Energy Meter(*)\\Time"))?;
        if unsafe { PdhCollectQueryData(query) } != 0 {
            return None;
        }
        // In trillionths of a watt-hour, and in milliseconds.
        let used: i64 = packages(used)?.iter().sum();
        let time = packages(time)?.into_iter().max()?;
        Some(Energy {
            joules: used as f64 * 3.6e-9,
            seconds: time as f64 / 1e3,
        })
    };
    let energy = read();
    unsafe { PdhCloseQuery(query) };
    energy
}

/// The value a counter has for each package. Its other instances are parts of one, or a total that
/// counts some parts twice.
fn packages(counter: PDH_HCOUNTER) -> Option<Vec<i64>> {
    let (mut size, mut count) = (0, 0);
    let none = std::ptr::null_mut();
    // Without room for any, the call gives how much they need.
    if unsafe { PdhGetRawCounterArrayW(counter, &mut size, &mut count, none) } != PDH_MORE_DATA {
        return None;
    }
    // Whole words keep each item aligned.
    let mut buffer = vec![0u64; (size as usize).div_ceil(8)];
    let items = buffer.as_mut_ptr().cast::<PDH_RAW_COUNTER_ITEM_W>();
    if unsafe { PdhGetRawCounterArrayW(counter, &mut size, &mut count, items) } != 0 {
        return None;
    }
    let items = unsafe { std::slice::from_raw_parts(items, count as usize) };
    let value = |item: &PDH_RAW_COUNTER_ITEM_W| {
        let name = unsafe {
            let length = (0..).take_while(|&at| *item.szName.add(at) != 0).count();
            String::from_utf16_lossy(std::slice::from_raw_parts(item.szName, length))
        };
        let known = [PDH_CSTATUS_VALID_DATA, PDH_CSTATUS_NEW_DATA].contains(&item.RawValue.CStatus);
        (known && name.ends_with("_PKG")).then_some(item.RawValue.FirstValue)
    };
    let values: Vec<i64> = items.iter().filter_map(value).collect();
    (!values.is_empty()).then_some(values)
}

pub fn boot() -> Option<String> {
    None
}

pub fn alive(pid: u32) -> bool {
    let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
    if handle.is_null() {
        // A protected process cannot be opened, but it exists.
        return unsafe { GetLastError() } == ERROR_ACCESS_DENIED;
    }
    let mut code = 0u32;
    let read = unsafe { GetExitCodeProcess(handle, &mut code) } != 0;
    unsafe { CloseHandle(handle) };
    !read || code == STILL_ACTIVE as u32
}

/// Process handles, which become signaled when their process exits.
pub struct PidWatch {
    handles: Vec<(u32, HANDLE)>,
}

/// The most handles one wait takes.
const MAXIMUM_WAIT_OBJECTS: usize = 64;

impl PidWatch {
    /// A watch over `pids`. Those that cannot be opened, or past the first 64, are left to polling.
    pub fn new(pids: &[u32]) -> Result<PidWatch> {
        let handles = pids
            .iter()
            .map(|&pid| (pid, unsafe { OpenProcess(PROCESS_SYNCHRONIZE, 0, pid) }))
            .filter(|(_, handle)| !handle.is_null())
            .take(MAXIMUM_WAIT_OBJECTS)
            .collect();
        Ok(PidWatch { handles })
    }

    /// Sleep up to `timeout`, or until a watched process exits, and return those that exited.
    pub fn wait(&mut self, timeout: Duration) -> Result<Vec<u32>> {
        if self.handles.is_empty() {
            std::thread::sleep(timeout);
            return Ok(Vec::new());
        }
        let ms = timeout.as_millis().min(u128::from(u32::MAX - 1)) as u32;
        let handles: Vec<HANDLE> = self.handles.iter().map(|(_, handle)| *handle).collect();
        let got = unsafe { WaitForMultipleObjects(handles.len() as u32, handles.as_ptr(), 0, ms) };
        if got == WAIT_FAILED {
            bail!(
                "WaitForMultipleObjects failed: {}",
                std::io::Error::last_os_error()
            );
        }
        // A handle stays signaled once its process exits, so it is closed after it fires.
        let mut exited = Vec::new();
        self.handles.retain(|&(pid, handle)| {
            let done = unsafe { WaitForSingleObject(handle, 0) } == WAIT_OBJECT_0;
            if done {
                unsafe { CloseHandle(handle) };
                exited.push(pid);
            }
            !done
        });
        Ok(exited)
    }
}

impl Drop for PidWatch {
    fn drop(&mut self) {
        for &(_, handle) in &self.handles {
            unsafe { CloseHandle(handle) };
        }
    }
}
