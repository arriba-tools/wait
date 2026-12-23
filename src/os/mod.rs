//! What each operating system reports: CPU time, cores, memory, and processes.
//!
//! Each backend offers the same calls:
//!
//! - `counters()`, a reading of every CPU's time, the cores, and memory
//! - `processes(full)`, every process with its parent and name, and its command line when `full`
//! - `alive(pid)`, whether a process is still running
//! - `disk(path)`, the size of the disk holding a path and the space left on it
//! - `PidWatch`, which sleeps until a watched process exits
//! - `tasks()`, every process with its owner, start, and CPU time, and `cmdline(pid)`
//! - `started(pid)`, when a running process started
//! - `suspend(pid)` and `resume(pid)`, and `detach(command)`, which starts one that outlives this
//! - `catch_signals()`, `caught_signal()`, `pass_on(signal, pid)`, and `exit_as(status)`

use std::path::PathBuf;
use std::time::Duration;

pub mod parse;

#[cfg(unix)]
mod unix;
#[cfg(unix)]
pub use unix::*;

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

/// One process, as a pause looks at it.
pub struct Task {
    pub pid: u32,
    pub ppid: u32,
    pub name: String,
    /// When it started, in the units each OS counts in.
    pub started: u64,
    /// The CPU time it has used, zero for another user's process where that is not readable.
    pub cpu: Duration,
    /// Whether it runs as this user.
    pub mine: bool,
    pub stopped: bool,
    /// The program's path, when readable.
    pub path: Option<String>,
}

/// A path with a leading `~` as the home folder, which a shell leaves alone inside quotes.
pub fn home_path(path: &str) -> PathBuf {
    let rest = path.strip_prefix('~');
    let rest = rest.filter(|rest| rest.is_empty() || rest.starts_with(std::path::is_separator));
    match rest.zip(std::env::home_dir()) {
        Some((rest, home)) => {
            let mut full = home.into_os_string();
            full.push(rest);
            full.into()
        }
        None => path.into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_leading_tilde_alone_is_the_home_folder() {
        let home = std::env::home_dir().unwrap();
        assert_eq!(home_path("~"), home);
        assert_eq!(home_path("~/run.log"), home.join("run.log"));
        for path in ["~me/run.log", "./~/run.log", "/tmp/~", "run.log", ""] {
            assert_eq!(home_path(path), PathBuf::from(path));
        }
    }
}
