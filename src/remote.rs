//! Checks on another machine. Each one runs `wait-arriba print --raw` there through ssh, or the
//! command in WAIT_ARRIBA_REMOTE, and reads back its JSON, so the waiting itself stays here.

use anyhow::{Context, Result, bail};
use std::io::Read;
use std::process::{Command, Output, Stdio};
use std::sync::mpsc::{Receiver, channel};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::probe::{self, Probes, Snapshot};
use crate::units::duration_text;
use crate::wait::{CannotRun, Source};

/// How another machine is reached, with {host} for its name.
pub const DEFAULT_REMOTE: &str = "ssh -o BatchMode=yes -o ConnectTimeout=10 {host} wait-arriba";

/// The longest one check may take before it counts as unanswered.
const CALL_LIMIT: Duration = Duration::from_secs(60);

pub struct Remote {
    host: String,
    argv: Vec<String>,
}

impl Remote {
    pub fn new(host: &str) -> Result<Remote> {
        let template =
            std::env::var("WAIT_ARRIBA_REMOTE").unwrap_or_else(|_| DEFAULT_REMOTE.into());
        Remote::with_template(host, &template)
    }

    fn with_template(host: &str, template: &str) -> Result<Remote> {
        let words = split_words(template).context("WAIT_ARRIBA_REMOTE has an unclosed quote")?;
        if !words.iter().any(|word| word.contains("{host}")) {
            bail!("WAIT_ARRIBA_REMOTE must name the machine as {{host}}, as in: {DEFAULT_REMOTE}");
        }
        Ok(Remote {
            host: host.to_string(),
            argv: words
                .into_iter()
                .map(|word| word.replace("{host}", host))
                .collect(),
        })
    }

    fn command(&self, probes: &Probes) -> Command {
        let mut command = Command::new(&self.argv[0]);
        command
            .args(&self.argv[1..])
            .args(["print", "--raw", "--probe", &probe::encode(probes)]);
        command
    }
}

impl Source for Remote {
    fn take(&mut self, probes: &Probes) -> Result<Snapshot> {
        let output = run_with_limit(self.command(probes), CALL_LIMIT)?;
        if !output.status.success() {
            let err = String::from_utf8_lossy(&output.stderr);
            // 127 is a Unix shell's status for this, and Windows shells only say it.
            if output.status.code() == Some(127) || err.contains("is not recognized") {
                let line = err.lines().find(|line| !line.trim().is_empty());
                return Err(CannotRun(format!(
                    "wait-arriba was not found on {}: {}. Install it there, or name its full path \
                     in WAIT_ARRIBA_REMOTE, as in: {}",
                    self.host,
                    line.map_or("status 127", |l| l.trim().trim_end_matches([',', '.'])),
                    DEFAULT_REMOTE.replace("wait-arriba", ".local/bin/wait-arriba")
                ))
                .into());
            }
            let last = err.lines().rev().find(|line| !line.trim().is_empty());
            bail!(
                "{} {}",
                self.argv.join(" "),
                last.map_or(format!("failed with {}", output.status), |line| format!(
                    "failed: {}",
                    line.trim()
                ))
            );
        }
        let text = String::from_utf8_lossy(&output.stdout);
        // A login banner may come first, so the reading is the last line that is a JSON object.
        let line = text
            .lines()
            .rev()
            .map(str::trim)
            .find(|line| line.starts_with('{'))
            .with_context(|| format!("{} printed no reading", self.argv.join(" ")))?;
        serde_json::from_str(line)
            .context("The other machine's reading is not one this version reads")
    }
}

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

/// Split a command into words at spaces, keeping single- or double-quoted text together. None
/// when a quote is left open.
pub fn split_words(line: &str) -> Option<Vec<String>> {
    let mut out = Vec::new();
    let mut word = String::new();
    let mut quote = None;
    let mut open = false;
    for c in line.chars() {
        match (quote, c) {
            (Some(q), c) if c == q => quote = None,
            (None, '\'' | '"') => (quote, open) = (Some(c), true),
            (None, c) if c.is_whitespace() => {
                if open {
                    out.push(std::mem::take(&mut word));
                }
                open = false;
            }
            (_, c) => {
                word.push(c);
                open = true;
            }
        }
    }
    if quote.is_some() {
        return None;
    }
    if open {
        out.push(word);
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn words_keep_quoted_text_together() {
        assert_eq!(
            split_words(r#"run --name 'a "b"' --path "C:\x y" ''"#).unwrap(),
            ["run", "--name", r#"a "b""#, "--path", r"C:\x y", ""]
        );
        assert_eq!(split_words("open 'quote"), None);
    }

    #[test]
    fn the_template_names_the_host_once_filled_in() {
        let remote = Remote::with_template("box", DEFAULT_REMOTE).unwrap();
        assert_eq!(remote.argv[..4], ["ssh", "-o", "BatchMode=yes", "-o"]);
        assert!(remote.argv.contains(&"box".to_string()));
        let command = remote.command(&Probes::default());
        let args: Vec<String> = command
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            args[args.len() - 4..],
            [
                "print",
                "--raw",
                "--probe",
                &probe::encode(&Probes::default())
            ]
        );

        let custom = Remote::with_template("box", "jump --to={host} -- wait-arriba").unwrap();
        assert_eq!(custom.argv, ["jump", "--to=box", "--", "wait-arriba"]);
        assert!(Remote::with_template("box", "ssh somewhere wait-arriba").is_err());
    }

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
