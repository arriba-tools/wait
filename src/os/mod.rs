//! What each operating system reports: CPU time, cores, memory, GPUs, the battery, the power drawn, and
//! processes.
//!
//! Each backend offers the same calls:
//!
//! - `counters()`, a reading of every CPU's time, the cores, and memory
//! - `gpus(limit, watts)`, every GPU whose use this user can read, with `limit` for a program it may run,
//!   and `watts` to also run one only for the power they draw
//! - `processes(full)`, every process with its parent and name, and its command line when `full`
//! - `alive(pid)`, whether a process is still running
//! - `boot()`, text that changes when the machine or container restarts, or None where it is unknown
//! - `disk(path)`, the size of the disk holding a path and the space left on it
//! - `mounts()`, the path of every disk this machine can write to, without network drives
//! - `power()`, whether the machine is plugged in, and the charge of its battery if it has one
//! - `draw()`, the watts the whole machine draws, or None where nothing measures all of it
//! - `energy()`, the energy the processor has used, or None where this user can't read it
//! - `PidWatch`, which sleeps until a watched process exits

use std::path::PathBuf;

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

/// What NVIDIA's own program says of its GPUs, as nothing else gives all of it.
#[cfg(not(target_os = "macos"))]
fn nvidia(limit: std::time::Duration) -> Vec<crate::stats::Gpu> {
    let mut command = std::process::Command::new("nvidia-smi");
    command.args([
        "--query-gpu=name,utilization.gpu,memory.used,memory.total,power.draw",
        "--format=csv,noheader,nounits",
    ]);
    match crate::exec::run_with_limit(command, limit) {
        Ok(output) => parse::nvidia_smi(&String::from_utf8_lossy(&output.stdout)),
        Err(_) => Vec::new(),
    }
}

/// One running process.
pub struct ProcInfo {
    pub pid: u32,
    pub ppid: u32,
    pub name: String,
    /// The whole command line, when asked for and readable.
    pub cmdline: Option<String>,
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
