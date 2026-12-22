//! Checks on another machine. Each one runs `wait-arriba print --raw` there through ssh, or the
//! command in WAIT_ARRIBA_REMOTE, and reads back its JSON, so the waiting itself stays here.

use anyhow::{Context, Result, bail};
use std::process::Command;
use std::time::Duration;

use crate::exec::{CannotRun, run_with_limit};
use crate::probe::{self, Probes, Snapshot};
use crate::wait::Source;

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
