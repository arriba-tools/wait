//! Stopping and resuming processes, and passing signals on, on Linux and macOS.

use std::io;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::process::{Command, ExitCode, ExitStatus};
use std::sync::atomic::{AtomicI32, Ordering};

fn send(pid: u32, signal: libc::c_int) -> io::Result<()> {
    match unsafe { libc::kill(pid as libc::pid_t, signal) } {
        0 => Ok(()),
        _ => Err(io::Error::last_os_error()),
    }
}

pub fn suspend(pid: u32) -> io::Result<()> {
    send(pid, libc::SIGSTOP)
}

/// Resume a process, where one that has just exited needs nothing.
pub fn resume(pid: u32) -> io::Result<()> {
    match send(pid, libc::SIGCONT) {
        Err(e) if e.raw_os_error() == Some(libc::ESRCH) => Ok(()),
        sent => sent,
    }
}

/// Start a command in a session of its own, so closing this terminal does not end it.
pub fn detach(command: &mut Command) -> io::Result<()> {
    unsafe {
        command.pre_exec(|| match libc::setsid() {
            -1 => Err(io::Error::last_os_error()),
            _ => Ok(()),
        });
    }
    command.spawn().map(|_| ())
}

static CAUGHT: AtomicI32 = AtomicI32::new(0);

extern "C" fn catch(signal: libc::c_int) {
    CAUGHT.store(signal, Ordering::Relaxed);
}

/// Note the signals that ask this process to end, rather than end before the jobs are resumed. A
/// command it starts gets the default handling back. A signal that is ignored, as under nohup, stays
/// ignored.
pub fn catch_signals() {
    let handler = catch as extern "C" fn(libc::c_int);
    for signal in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP] {
        unsafe {
            let mut action: libc::sigaction = std::mem::zeroed();
            libc::sigaction(signal, std::ptr::null(), &mut action);
            if action.sa_sigaction == libc::SIG_IGN {
                continue;
            }
            action = std::mem::zeroed();
            action.sa_sigaction = handler as libc::sighandler_t;
            libc::sigaction(signal, &action, std::ptr::null_mut());
        }
    }
}

pub fn caught_signal() -> Option<i32> {
    Some(CAUGHT.swap(0, Ordering::Relaxed)).filter(|&signal| signal != 0)
}

/// Pass a signal on to the command. A terminal already sends Ctrl-C to both.
pub fn pass_on(signal: i32, pid: u32) {
    if signal != libc::SIGINT || unsafe { libc::isatty(libc::STDIN_FILENO) } == 0 {
        let _ = send(pid, signal);
    }
}

/// The exit code for a command's status, 128 plus the signal when one ended it, as in a shell.
pub fn exit_as(status: ExitStatus) -> ExitCode {
    let code = status.code().unwrap_or(128 + status.signal().unwrap_or(0));
    ExitCode::from(code as u8)
}
