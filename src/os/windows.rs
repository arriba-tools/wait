//! Counters and processes on Windows, from the native system information calls and Toolhelp.

use anyhow::{Result, bail};
use std::mem::{size_of, zeroed};
use std::os::windows::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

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
use windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;
use windows_sys::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW, TH32CS_SNAPPROCESS,
};
use windows_sys::Win32::System::SystemInformation::{
    GetLogicalProcessorInformationEx, GlobalMemoryStatusEx, MEMORYSTATUSEX, RelationProcessorCore,
    SYSTEM_LOGICAL_PROCESSOR_INFORMATION_EX,
};
use windows_sys::Win32::System::Threading::{
    GetExitCodeProcess, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE,
    WaitForMultipleObjects, WaitForSingleObject,
};
use windows_sys::Win32::System::WindowsProgramming::SYSTEM_PROCESSOR_PERFORMANCE_INFORMATION;

use super::ProcInfo;
use crate::stats::{Core, Counters, CpuTime, Kind, Memory, Space, group_cores};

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
