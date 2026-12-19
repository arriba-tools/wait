//! What each operating system reports: CPU time, cores, memory, and processes.
//!
//! Each backend offers the same calls:
//!
//! - `counters()`, a reading of every CPU's time, the cores, and memory
//! - `processes(full)`, every process with its parent and name, and its command line when `full`
//! - `alive(pid)`, whether a process is still running
//! - `disk(path)`, the size of the disk holding a path and the space left on it
//! - `PidWatch`, which sleeps until a watched process exits

pub mod parse;

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
pub use linux::*;

#[cfg(target_os = "macos")]
mod macos;
#[cfg(target_os = "macos")]
pub use macos::*;

#[cfg(windows)]
mod windows;
#[cfg(windows)]
pub use windows::*;

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
compile_error!("wait-arriba reads counters on Linux, macOS, and Windows only");

/// One running process.
pub struct ProcInfo {
    pub pid: u32,
    pub ppid: u32,
    pub name: String,
    /// The whole command line, when asked for and readable.
    pub cmdline: Option<String>,
}
