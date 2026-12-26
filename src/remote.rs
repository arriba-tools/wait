//! Checks on another machine. Each one runs `wait-arriba print --raw` there through ssh, the
//! command in WAIT_ARRIBA_REMOTE, or fly for a Fly.io sprite, and reads back its JSON, so the
//! waiting itself stays here.

use anyhow::{Context, Result, bail};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use crate::exec::{CannotRun, run_with_limit};
use crate::probe::{self, Probes, Snapshot};
use crate::units::duration_text;
use crate::wait::{Clock, SLEPT, Source};

/// How another machine is reached, with {host} for its name.
pub const DEFAULT_REMOTE: &str = "ssh -o BatchMode=yes -o ConnectTimeout=10 {host} wait-arriba";

/// What a sprite's name follows in --on.
const SPRITE: &str = "sprite:";

/// How a sprite is reached, which runs no SSH server.
const SPRITE_REMOTE: &str =
    "fly sprites exec -s {host} --no-port-forward --no-stdin -- wait-arriba";

/// A session that lasts until its input closes, so it also ends when this process is killed.
const SPRITE_SESSION: &str = "fly sprites exec -s {host} --no-port-forward --stdin -- cat";

/// Installs wait-arriba on a sprite.
const SPRITE_INSTALL: &str = "fly sprites exec -s {host} -- sh -c 'mkdir -p ~/.local/bin && \
curl -fsSL https://github.com/arriba-tools/wait/releases/latest/download/wait-arriba-linux-amd64 \
-o ~/.local/bin/wait-arriba && chmod 755 ~/.local/bin/wait-arriba'";

/// How soon a dropped session is opened again, before the sprite pauses its processes.
const REOPEN: Duration = Duration::from_secs(5);

/// The longest one check may take before it counts as unanswered.
const CALL_LIMIT: Duration = Duration::from_secs(60);

pub struct Remote {
    host: String,
    argv: Vec<String>,
    awake: Option<Awake>,
}

impl Remote {
    pub fn new(host: &str) -> Result<Remote> {
        if let Some(name) = host.strip_prefix(SPRITE) {
            if name.is_empty() || name.starts_with('-') {
                bail!(
                    "--on {host} names no sprite. Use {SPRITE}NAME, as `fly sprites list` shows it"
                );
            }
            let mut remote = Remote::with_template(name, SPRITE_REMOTE)?;
            remote.awake = Some(Awake {
                argv: Remote::with_template(name, SPRITE_SESSION)?.argv,
                session: None,
                opened: None,
                warned: false,
            });
            return Ok(remote);
        }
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
            awake: None,
        })
    }

    fn command(&self, probes: &Probes) -> Command {
        let mut command = Command::new(&self.argv[0]);
        command
            .args(&self.argv[1..])
            .args(["print", "--raw", "--probe", &probe::encode(probes)]);
        command
    }

    fn ask(&self, probes: &Probes) -> Result<Snapshot> {
        let output = run_with_limit(self.command(probes), CALL_LIMIT)?;
        if !output.status.success() {
            let err = String::from_utf8_lossy(&output.stderr);
            // 127 is a Unix shell's status for this. Windows shells and fly only say it.
            if output.status.code() == Some(127)
                || err.contains("is not recognized")
                || err.contains("not found in $PATH")
            {
                let line = err.lines().find(|line| !line.trim().is_empty());
                let fix = match self.awake {
                    Some(_) => format!(
                        "Install it there with: {}",
                        SPRITE_INSTALL.replace("{host}", &self.host)
                    ),
                    None => format!(
                        "Install it there, or name its full path in WAIT_ARRIBA_REMOTE, as in: {}",
                        DEFAULT_REMOTE.replace("wait-arriba", ".local/bin/wait-arriba")
                    ),
                };
                return Err(CannotRun(format!(
                    "wait-arriba was not found on {}: {}. {fix}",
                    self.host,
                    line.map_or("status 127", |l| l.trim().trim_end_matches([',', '.'])),
                ))
                .into());
            }
            let refused = err.lines().find(|line| {
                line.contains("sprite not found") || line.contains("no access token available")
            });
            if let Some(line) = refused.filter(|_| self.awake.is_some()) {
                let line = line.trim().trim_start_matches("Error: ");
                return Err(CannotRun(format!("fly can't reach {}: {line}", self.host)).into());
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

impl Source for Remote {
    fn take(&mut self, probes: &Probes) -> Result<Snapshot> {
        let answer = self.ask(probes);
        if let Some(awake) = self.awake.as_mut().filter(|_| answer.is_err()) {
            awake.close();
        }
        answer
    }

    fn pause(&mut self, d: Duration, clock: &dyn Clock) {
        let Some(awake) = &mut self.awake else {
            return clock.sleep(d);
        };
        let mut left = d;
        loop {
            awake.keep();
            let wall = clock.wall();
            let part = left.min(REOPEN);
            clock.sleep(part);
            // A connection seldom survives this machine sleeping, and may not show that it is dead.
            if clock.wall().saturating_sub(wall) > part + SLEPT {
                awake.close();
            }
            left -= part;
            if left.is_zero() {
                return;
            }
        }
    }
}

/// A session held open on a sprite, which pauses its processes seconds after the last one ends.
struct Awake {
    argv: Vec<String>,
    session: Option<Child>,
    opened: Option<Instant>,
    warned: bool,
}

impl Awake {
    /// Open the session, or open it again once fly has dropped it.
    fn keep(&mut self) {
        if let Some(child) = &mut self.session {
            if matches!(child.try_wait(), Ok(None)) {
                return;
            }
            // Fly drops a session about once an hour. One that ends at once never opened.
            let short = self.opened.is_some_and(|at| at.elapsed() < 2 * REOPEN);
            if short && !self.warned {
                self.warned = true;
                eprintln!(
                    "The session that keeps the sprite awake ended early, so its processes may \
                     pause. It is tried again every {}",
                    duration_text(REOPEN)
                );
            }
        }
        self.opened = Some(Instant::now());
        self.session = Command::new(&self.argv[0])
            .args(&self.argv[1..])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .ok();
    }

    /// Closing the input ends the session on the sprite too, which killing fly does only later.
    fn close(&mut self) {
        let Some(mut child) = self.session.take() else {
            return;
        };
        drop(child.stdin.take());
        let start = Instant::now();
        while start.elapsed() < Duration::from_secs(2) {
            if !matches!(child.try_wait(), Ok(None)) {
                return;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        let _ = child.kill();
        let _ = child.wait();
    }
}

impl Drop for Awake {
    fn drop(&mut self) {
        self.close();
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
}
