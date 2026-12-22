//! Runs other programs, each within a time limit.

use anyhow::{Context, Result, bail};
use std::io::Read;
use std::process::{Command, Output, Stdio};
use std::sync::mpsc::{Receiver, channel};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::units::duration_text;

/// A check that failed because its program is missing or may not be run, which trying again does not
/// fix.
#[derive(Debug)]
pub struct CannotRun(pub String);

impl std::fmt::Display for CannotRun {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for CannotRun {}

/// Run a command, and stop it if it takes longer than `limit`.
pub fn run_with_limit(mut command: Command, limit: Duration) -> Result<Output> {
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| {
            let text = format!(
                "Failed to run {}: {e}",
                command.get_program().to_string_lossy()
            );
            match e.kind() {
                std::io::ErrorKind::NotFound | std::io::ErrorKind::PermissionDenied => {
                    anyhow::Error::new(CannotRun(text))
                }
                _ => anyhow::Error::msg(text),
            }
        })?;
    // The pipes are drained as the command runs, so a full pipe never stalls it.
    let stdout = Drain::new(child.stdout.take().context("No stdout")?);
    let stderr = Drain::new(child.stderr.take().context("No stderr")?);
    let start = Instant::now();
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        if start.elapsed() >= limit {
            let _ = child.kill();
            let _ = child.wait();
            bail!("no answer within {}", duration_text(limit));
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    // A process the command left behind can hold the pipes open for good, so what the command itself
    // wrote gets a second to arrive.
    let until = Instant::now() + Duration::from_secs(1);
    Ok(Output {
        status,
        stdout: stdout.finish(until),
        stderr: stderr.finish(until),
    })
}

/// What a pipe has carried so far, read in a thread of its own.
struct Drain {
    read: Arc<Mutex<Vec<u8>>>,
    /// Disconnects once the pipe closes.
    closed: Receiver<()>,
}

impl Drain {
    fn new(mut pipe: impl Read + Send + 'static) -> Drain {
        let read = Arc::new(Mutex::new(Vec::new()));
        let (open, closed) = channel();
        let shared = Arc::clone(&read);
        std::thread::spawn(move || {
            let _open: std::sync::mpsc::Sender<()> = open;
            let mut chunk = [0; 8192];
            loop {
                match pipe.read(&mut chunk) {
                    Ok(0) => return,
                    Ok(n) => shared.lock().unwrap().extend_from_slice(&chunk[..n]),
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                    Err(_) => return,
                }
            }
        });
        Drain { read, closed }
    }

    /// Everything read by the time the pipe closes, or by `until`.
    fn finish(self, until: Instant) -> Vec<u8> {
        let left = until.saturating_duration_since(Instant::now());
        let _ = self.closed.recv_timeout(left);
        std::mem::take(&mut *self.read.lock().unwrap())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn a_process_left_holding_the_output_does_not_stall_a_check() {
        let mut command = Command::new("sh");
        command.args(["-c", "sleep 10 & echo out; echo err >&2"]);
        let start = Instant::now();
        let output = run_with_limit(command, Duration::from_secs(5)).unwrap();
        assert!(start.elapsed() < Duration::from_secs(4));
        assert_eq!(output.stdout, b"out\n");
        assert_eq!(output.stderr, b"err\n");
    }

    #[test]
    fn a_long_output_is_read_whole() {
        let mut command = Command::new(std::env::current_exe().unwrap());
        command.args(["--list", "--format", "terse"]);
        let expected = Command::new(std::env::current_exe().unwrap())
            .args(["--list", "--format", "terse"])
            .output()
            .unwrap();
        let output = run_with_limit(command, Duration::from_secs(30)).unwrap();
        assert_eq!(output.stdout, expected.stdout);
    }

    #[test]
    fn a_check_that_runs_too_long_is_stopped() {
        let mut command = match cfg!(windows) {
            true => Command::new("powershell"),
            false => Command::new("sleep"),
        };
        match cfg!(windows) {
            true => command.args(["-NoProfile", "-Command", "Start-Sleep -Seconds 30"]),
            false => command.arg("30"),
        };
        let start = Instant::now();
        let err = run_with_limit(command, Duration::from_millis(300)).unwrap_err();
        assert!(err.to_string().contains("no answer within 300ms"), "{err}");
        assert!(start.elapsed() < Duration::from_secs(10));
    }
}
