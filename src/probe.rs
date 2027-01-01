//! What one check reads: the counters, and the processes, units, containers, files, disks, log lines,
//! and URL a wait asks about. A check on another machine sends its probes there and reads back the
//! snapshot.

use anyhow::{Context, Result, bail};
use regex::Regex;
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::fs::File;
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom};
use std::process::Command;
use std::time::Duration;

use crate::docker::{self, ContainerState};
use crate::exec::{CannotRun, run_with_limit};
use crate::http::{self, Answer, HttpQuery};
use crate::os;
use crate::stats::{Counters, Draw, Energy, Gpu, Power, Space};

/// Processes whose name, or whole command line with `full`, matches a regular expression.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ProcQuery {
    pub pattern: String,
    #[serde(default)]
    pub full: bool,
}

impl ProcQuery {
    /// Whether the pattern spells out a whole name, so no script was meant.
    fn anchored(&self) -> bool {
        self.pattern.starts_with('^') && self.pattern.ends_with('$')
    }
}

/// A systemd unit, the user's own unless `system`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct UnitQuery {
    pub name: String,
    #[serde(default)]
    pub system: bool,
}

/// Lines matching `pattern` in the file at `path`, from byte `from`, or none but where its last
/// whole line ends when `from` is not set.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct LogQuery {
    pub path: String,
    pub pattern: String,
    pub from: Option<u64>,
}

/// What a check asks about.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Probes {
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub counters: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub gpus: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pids: Vec<u32>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub procs: Vec<ProcQuery>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub units: Vec<UnitQuery>,
    /// The names or IDs of Docker containers.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub containers: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub files: Vec<String>,
    /// Paths whose disk's space to read.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub disks: Vec<String>,
    /// Read the space on every disk.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub every_disk: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub power: bool,
    /// Read the power drawn by the machine, and with `gpus` by each of them.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub draw: bool,
    /// Read the energy the processor has used.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub energy: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub log: Option<LogQuery>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub http: Option<HttpQuery>,
    /// The time the wait has left, unset when it has no timeout.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub left: Option<Duration>,
}

impl Probes {
    /// The longest one systemctl or docker command, or one request, may take.
    fn command_limit(&self) -> Duration {
        let left = self.left.unwrap_or(COMMAND_LIMIT);
        left.clamp(LAST_COMMAND_LIMIT, COMMAND_LIMIT)
    }
}

/// systemctl gives up by itself after 25 s, and says why.
const COMMAND_LIMIT: Duration = Duration::from_secs(30);

/// The check at the timeout has no time left, but should still get its answer.
const LAST_COMMAND_LIMIT: Duration = Duration::from_secs(5);

/// A process a query matched.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Proc {
    pub pid: u32,
    pub name: String,
}

/// A systemd unit's state, as `systemctl show` reports it.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct UnitState {
    pub load: String,
    pub active: String,
    pub sub: String,
    pub result: String,
    pub status: Option<i32>,
    /// Whether the journal shows that a unit no longer loaded ever ran, unset when it can't tell.
    #[serde(default)]
    pub ran: Option<bool>,
}

impl UnitState {
    fn parse(text: &str) -> UnitState {
        let get = |key: &str| {
            text.lines()
                .find_map(|line| line.strip_prefix(key)?.strip_prefix('='))
                .unwrap_or_default()
                .to_string()
        };
        UnitState {
            load: get("LoadState"),
            active: get("ActiveState"),
            sub: get("SubState"),
            result: get("Result"),
            status: get("ExecMainStatus").parse().ok(),
            ran: None,
        }
    }

    /// Whether the unit is running, starting, stopping, or reloading.
    pub fn running(&self) -> bool {
        matches!(
            self.active.as_str(),
            "active" | "activating" | "deactivating" | "reloading"
        )
    }

    fn loaded(&self) -> bool {
        self.load != "not-found"
    }

    /// The state as people read it, as in `failed (exit-code, status 1)`.
    pub fn describe(&self) -> String {
        if !self.loaded() {
            return "gone".to_string();
        }
        let mut notes: Vec<String> = Vec::new();
        if !self.result.is_empty() && self.result != "success" {
            notes.push(self.result.clone());
        }
        if let Some(status) = self.status.filter(|_| !self.running()) {
            notes.push(format!("status {status}"));
        }
        match notes.is_empty() {
            true => self.active.clone(),
            false => format!("{} ({})", self.active, notes.join(", ")),
        }
    }
}

/// New lines a log query read.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct LogRead {
    /// Where the next read starts: after the last whole line.
    pub end: u64,
    pub exists: bool,
    pub matches: u64,
    /// The last matching lines, at most `KEEP` of them.
    pub lines: Vec<String>,
}

/// How many matching lines a read keeps.
const KEEP: usize = 10;

/// The answers to one check's probes.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Snapshot {
    /// What `os::boot` said. A wait-arriba from before this was read leaves it out.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub boot: Option<String>,
    #[serde(default)]
    pub counters: Option<Counters>,
    /// The GPUs whose use can be read. A wait-arriba from before the gpu wait leaves this out.
    #[serde(default)]
    pub gpus: Option<Vec<Gpu>>,
    /// The asked-about PIDs still running.
    #[serde(default)]
    pub alive: Vec<u32>,
    #[serde(default)]
    pub procs: Vec<(ProcQuery, Vec<Proc>)>,
    /// For a query that matches no name, the interpreters running a script it matches.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub scripts: Vec<(ProcQuery, Vec<Proc>)>,
    #[serde(default)]
    pub units: Vec<(UnitQuery, UnitState)>,
    #[serde(default)]
    pub containers: Vec<(String, ContainerState)>,
    #[serde(default)]
    pub files: Vec<(String, bool)>,
    #[serde(default)]
    pub disks: Vec<(String, Space)>,
    /// The space on every disk, by where it is mounted. An older wait-arriba leaves this out.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub every_disk: Option<Vec<(String, Space)>>,
    /// A wait-arriba from before the battery wait leaves this out.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub power: Option<Power>,
    /// A wait-arriba from before the power wait leaves this out.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub draw: Option<Draw>,
    /// None where this user can't read it. An older wait-arriba leaves it out.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub energy: Option<Energy>,
    #[serde(default)]
    pub log: Option<LogRead>,
    #[serde(default)]
    pub http: Option<Answer>,
}

impl Snapshot {
    pub fn procs_of(&self, query: &ProcQuery) -> &[Proc] {
        self.procs
            .iter()
            .find(|(q, _)| q == query)
            .map_or(&[], |(_, found)| found)
    }

    /// The error for a query that names a script, whose process is named for its interpreter.
    pub fn names_script(&self, query: &ProcQuery) -> Option<String> {
        let (_, found) = self.scripts.iter().find(|(q, _)| q == query)?;
        let first = found.first()?;
        Some(format!(
            "No process is named '{}', but {} ({}) runs a script that matches. Add --full to match \
             command lines, or anchor the pattern with ^ and $ to match only names",
            query.pattern, first.name, first.pid
        ))
    }

    pub fn unit_of(&self, query: &UnitQuery) -> Option<&UnitState> {
        self.units.iter().find(|(q, _)| q == query).map(|(_, s)| s)
    }

    /// The error for a unit that is not loaded and never ran, so its name is likely wrong.
    pub fn never_ran(&self, query: &UnitQuery) -> Option<String> {
        let state = self.unit_of(query)?;
        let hint = match query.system {
            true => "leave out --system for one of your own",
            false => "pass --system for one of the system's",
        };
        (!state.loaded() && state.ran == Some(false)).then(|| {
            format!(
                "Unit {} is not loaded, and the journal has no record of it. Check its name, or {hint}",
                query.name
            )
        })
    }

    pub fn container_of(&self, name: &str) -> Option<&ContainerState> {
        let mut found = self.containers.iter();
        found.find(|(n, _)| n == name).map(|(_, state)| state)
    }

    pub fn exists(&self, path: &str) -> bool {
        self.files.iter().any(|(p, exists)| p == path && *exists)
    }

    pub fn disk_of(&self, path: &str) -> Option<&Space> {
        self.disks.iter().find(|(p, _)| p == path).map(|(_, s)| s)
    }
}

/// Answer `probes` on this machine. Processes, units, and containers are read before files and logs,
/// so a line a process wrote just before it exited is seen in the same check as its exit.
pub fn take(probes: &Probes) -> Result<Snapshot> {
    let alive = probes
        .pids
        .iter()
        .copied()
        .filter(|&pid| os::alive(pid))
        .collect();
    let mut procs = Vec::new();
    let mut scripts = Vec::new();
    if !probes.procs.is_empty() {
        let full = probes.procs.iter().any(|q| q.full);
        let list = os::processes(full)?;
        let me = std::process::id();
        for query in &probes.procs {
            let found = matching(query, &list, me)?;
            if found.is_empty() && !query.full && !query.anchored() {
                let running = running_script(query, &os::processes(true)?, me)?;
                if !running.is_empty() {
                    scripts.push((query.clone(), running));
                }
            }
            procs.push((query.clone(), found));
        }
    }
    let mut units = Vec::new();
    for query in &probes.units {
        units.push((query.clone(), unit_state(query, probes.command_limit())?));
    }
    let containers = docker::states(&probes.containers, probes.command_limit());
    let files = probes
        .files
        .iter()
        .map(|path| (path.clone(), os::home_path(path).exists()))
        .collect();
    let disks = probes
        .disks
        .iter()
        .map(|path| Ok((path.clone(), os::disk(&os::home_path(path))?)))
        .collect::<Result<_>>()?;
    let every_disk = probes.every_disk.then(every_disk);
    let power = probes.power.then(os::power);
    let draw = probes.draw.then(|| Draw { watts: os::draw() });
    let energy = probes.energy.then(os::energy).flatten();
    let log = probes.log.as_ref().map(read_log).transpose()?;
    let http = probes.http.as_ref();
    let http = http.map(|query| http::ask(query, probes.command_limit()));
    let gpus = probes.gpus;
    let gpus = gpus.then(|| os::gpus(probes.command_limit(), probes.draw));
    let counters = probes.counters.then(os::counters).transpose()?;
    Ok(Snapshot {
        boot: os::boot(),
        counters,
        gpus,
        alive,
        procs,
        scripts,
        units,
        containers,
        files,
        disks,
        every_disk,
        power,
        draw,
        energy,
        log,
        http,
    })
}

/// The space on each disk. One unplugged since it was listed, or with no card in it, is left out.
fn every_disk() -> Vec<(String, Space)> {
    let space = |at: String| Some((at.clone(), os::disk(at.as_ref()).ok()?));
    os::mounts().into_iter().filter_map(space).collect()
}

/// A process and its ancestors.
fn lineage(list: &[os::ProcInfo], mut pid: u32) -> HashSet<u32> {
    let mut found = HashSet::new();
    while pid != 0 && found.insert(pid) {
        pid = list.iter().find(|p| p.pid == pid).map_or(0, |p| p.ppid);
    }
    found
}

fn text_of(proc: &os::ProcInfo, full: bool) -> &str {
    match full {
        true => proc.cmdline.as_deref().unwrap_or(&proc.name),
        false => &proc.name,
    }
}

fn is_waiter(proc: &os::ProcInfo) -> bool {
    proc.name == "wait-arriba" || proc.name.eq_ignore_ascii_case("wait-arriba.exe")
}

/// A command line that calls wait-arriba. The subcommand after the name tells a call from a path such
/// as /src/wait-arriba/bench.py.
const CALL: &str = r#"wait-arriba(\.exe)?['"]?\s+(--json\s+)?['"]?(log|file|pid|proc|unit|docker|http|cores|idle|cpu|mem|gpu|disk|battery|power)['"]?\s"#;

/// The processes that match only because of a wait: `me` and its ancestors, every other
/// wait-arriba, and the shells whose command lines hold the wait.
fn waiting(list: &[os::ProcInfo], pattern: &Regex, full: bool, me: u32) -> HashSet<u32> {
    let mut skip = lineage(list, me);
    skip.extend(list.iter().filter(|p| is_waiter(p)).map(|p| p.pid));
    if !full {
        return skip;
    }
    // A script that calls wait-arriba does not name it on its command line, so it still matches.
    let call = Regex::new(CALL).expect("a valid pattern");
    let shells: Vec<&os::ProcInfo> = list
        .iter()
        .filter(|p| p.cmdline.as_deref().is_some_and(|c| call.is_match(c)))
        .collect();
    for waiter in list.iter().filter(|p| is_waiter(p)) {
        if pattern.is_match(text_of(waiter, full)) {
            let above = lineage(list, waiter.pid);
            skip.extend(shells.iter().map(|p| p.pid).filter(|p| above.contains(p)));
        }
    }
    // A subshell, such as a loop reading the wait's output, keeps its parent's command line.
    loop {
        let forks: Vec<u32> = shells
            .iter()
            .filter(|p| !skip.contains(&p.pid) && skip.contains(&p.ppid))
            .filter(|p| {
                list.iter()
                    .any(|parent| parent.pid == p.ppid && parent.cmdline == p.cmdline)
            })
            .map(|p| p.pid)
            .collect();
        if forks.is_empty() {
            return skip;
        }
        skip.extend(forks);
    }
}

fn matching(query: &ProcQuery, list: &[os::ProcInfo], me: u32) -> Result<Vec<Proc>> {
    let pattern = Regex::new(&query.pattern)
        .with_context(|| format!("{} is not a regular expression", query.pattern))?;
    let skip = waiting(list, &pattern, query.full, me);
    Ok(list
        .iter()
        .filter(|p| !skip.contains(&p.pid) && pattern.is_match(text_of(p, query.full)))
        .map(|p| Proc {
            pid: p.pid,
            name: p.name.clone(),
        })
        .collect())
}

/// Programs that run a script and are named for themselves: their names, the options that take code
/// to run instead of a script, and the options that take some other value.
const INTERPRETERS: [(&str, &str, &str); 3] = [
    (r"^(ba|z|da|k|fi)?sh(\.exe)?$", "c", "oO"),
    (r"(?i)^(python|pypy)[\d.]*(\.exe)?$", "c", "WX"),
    (r"(?i)^(node|bun)(\.exe)?$", "ep", "rC"),
];

/// Whether a process runs a script from a file, rather than code on its command line as with `-c`.
fn runs_script(proc: &os::ProcInfo) -> bool {
    let known = INTERPRETERS
        .iter()
        .find(|(names, ..)| Regex::new(names).is_ok_and(|names| names.is_match(&proc.name)));
    let Some((_, code, value)) = known else {
        return false;
    };
    let mut words = proc
        .cmdline
        .iter()
        .flat_map(|line| line.split_whitespace().skip(1));
    while let Some(word) = words.next() {
        let Some(option) = word.strip_prefix('-') else {
            return true;
        };
        if let Some(long) = option.strip_prefix('-') {
            if matches!(long.split('=').next(), Some("eval" | "print")) {
                return false;
            }
            continue;
        }
        let mut letters = option.chars();
        match letters.find(|&c| code.contains(c) || value.contains(c)) {
            Some(letter) if code.contains(letter) => return false,
            // A value not joined to its option is the next word.
            Some(_) if letters.as_str().is_empty() => words.next(),
            _ => None,
        };
    }
    false
}

/// The interpreters that run a script `query` matches.
fn running_script(query: &ProcQuery, list: &[os::ProcInfo], me: u32) -> Result<Vec<Proc>> {
    let full = ProcQuery {
        full: true,
        ..query.clone()
    };
    let mut found = matching(&full, list, me)?;
    found.retain(|p| list.iter().any(|q| q.pid == p.pid && runs_script(q)));
    Ok(found)
}

/// Whether the journal holds a line from a unit, or nothing when it could not be read in full.
fn ran(query: &UnitQuery, limit: Duration) -> Option<bool> {
    let mut command = Command::new("journalctl");
    match query.system {
        true => command.arg(format!("--unit={}", query.name)),
        false => command.args(["--user", &format!("--user-unit={}", query.name)]),
    };
    // --output=cat would hide the notice on stderr that some entries may not be read.
    command.args(["--lines=1", "--no-pager"]);
    let output = run_with_limit(command, limit).ok()?;
    let text = String::from_utf8_lossy(&output.stdout);
    // Lines such as `-- No entries --` are journalctl's own.
    if text.lines().any(|line| !line.starts_with("-- ")) {
        return Some(true);
    }
    (output.status.success() && output.stderr.is_empty()).then_some(false)
}

/// A unit's state from `systemctl show`, which knows every unit, loaded or not.
fn unit_state(query: &UnitQuery, limit: Duration) -> Result<UnitState> {
    let mut command = Command::new("systemctl");
    if !query.system {
        command.arg("--user");
    }
    command.args([
        "show",
        "--property=LoadState,ActiveState,SubState,Result,ExecMainStatus",
        "--",
        &query.name,
    ]);
    let output = match run_with_limit(command, limit) {
        Ok(output) => output,
        Err(e) if e.is::<CannotRun>() => bail!("{e}. Systemd units exist on Linux only"),
        Err(e) => return Err(e).with_context(|| format!("systemctl show {} failed", query.name)),
    };
    if !output.status.success() {
        let err = String::from_utf8_lossy(&output.stderr);
        bail!("systemctl show {} failed: {}", query.name, err.trim());
    }
    let mut state = UnitState::parse(&String::from_utf8_lossy(&output.stdout));
    if !state.loaded() {
        state.ran = ran(query, limit);
    }
    Ok(state)
}

fn read_log(query: &LogQuery) -> Result<LogRead> {
    let pattern = Regex::new(&query.pattern)
        .with_context(|| format!("{} is not a regular expression", query.pattern))?;
    let mut file = match File::open(os::home_path(&query.path)) {
        Ok(file) => file,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(LogRead::default()),
        Err(e) => return Err(e).with_context(|| format!("Failed to open {}", query.path)),
    };
    let len = file.metadata()?.len();
    let from = match query.from {
        None => {
            return Ok(LogRead {
                end: last_line_end(&mut file, len)?,
                exists: true,
                ..LogRead::default()
            });
        }
        // A shorter file was truncated or replaced, so it is read again from the start.
        Some(from) if from > len => 0,
        Some(from) => from,
    };
    file.seek(SeekFrom::Start(from))?;
    let mut reader = BufReader::new(file.take(len - from));
    let mut read = LogRead {
        end: from,
        exists: true,
        ..LogRead::default()
    };
    let mut line = Vec::new();
    loop {
        line.clear();
        let n = reader.read_until(b'\n', &mut line)?;
        // A line still being written is read whole next time.
        if n == 0 || line.last() != Some(&b'\n') {
            break;
        }
        read.end += n as u64;
        let text = String::from_utf8_lossy(&line);
        let text = text.trim_end_matches(['\n', '\r']);
        if pattern.is_match(text) {
            read.matches += 1;
            if read.lines.len() == KEEP {
                read.lines.remove(0);
            }
            read.lines.push(text.to_string());
        }
    }
    Ok(read)
}

/// Where the last whole line of a file ends, looking back at most 64 KiB.
fn last_line_end(file: &mut File, len: u64) -> Result<u64> {
    let start = len.saturating_sub(64 << 10);
    file.seek(SeekFrom::Start(start))?;
    let mut tail = Vec::new();
    file.take(len - start).read_to_end(&mut tail)?;
    Ok(match tail.iter().rposition(|&b| b == b'\n') {
        Some(at) => start + at as u64 + 1,
        None if start == 0 => 0,
        None => len,
    })
}

/// Probes as hexadecimal JSON, which passes through any shell unquoted.
pub fn encode(probes: &Probes) -> String {
    let json = serde_json::to_vec(probes).unwrap_or_default();
    json.iter().map(|byte| format!("{byte:02x}")).collect()
}

pub fn decode(hex: &str) -> Result<Probes> {
    let bytes = (0..hex.len())
        .step_by(2)
        .map(|at| u8::from_str_radix(hex.get(at..at + 2).unwrap_or("x"), 16))
        .collect::<Result<Vec<u8>, _>>()
        .context("--probe is not hexadecimal")?;
    serde_json::from_slice(&bytes).context("--probe holds no probes")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn log_query(path: &std::path::Path, from: Option<u64>) -> LogQuery {
        LogQuery {
            path: path.to_string_lossy().into_owned(),
            pattern: "^done".into(),
            from,
        }
    }

    #[test]
    fn a_log_read_counts_whole_new_lines_only() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("run.log");
        let missing = read_log(&log_query(&path, None)).unwrap();
        assert_eq!(missing, LogRead::default());

        std::fs::write(&path, "done before\nhalf").unwrap();
        let start = read_log(&log_query(&path, None)).unwrap();
        // The baseline sits after the last whole line, so the half line is read once it ends.
        assert_eq!((start.end, start.matches), (12, 0));

        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap();
        file.write_all(b" line\ndone 1\r\ndone 2\nnot done\ndone 3")
            .unwrap();
        let read = read_log(&log_query(&path, Some(start.end))).unwrap();
        assert_eq!(read.matches, 2);
        assert_eq!(read.lines, ["done 1", "done 2"]);
        assert_eq!(read.end, std::fs::metadata(&path).unwrap().len() - 6);

        // A truncated log is read from its start.
        std::fs::write(&path, "done again\n").unwrap();
        let again = read_log(&log_query(&path, Some(read.end))).unwrap();
        assert_eq!((again.matches, again.end), (1, 11));
    }

    #[test]
    fn a_log_read_keeps_the_last_matches() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("run.log");
        let text: String = (0..15).map(|i| format!("done {i}\n")).collect();
        std::fs::write(&path, text).unwrap();
        let read = read_log(&log_query(&path, Some(0))).unwrap();
        assert_eq!(read.matches, 15);
        assert_eq!(read.lines.len(), KEEP);
        assert_eq!(read.lines.last().map(String::as_str), Some("done 14"));
    }

    #[test]
    fn units_report_their_state() {
        let failed = UnitState::parse(
            "LoadState=loaded\nActiveState=failed\nSubState=failed\nResult=exit-code\n\
             ExecMainStatus=1\n",
        );
        assert!(!failed.running());
        assert_eq!(failed.describe(), "failed (exit-code, status 1)");
        let running = UnitState::parse("LoadState=loaded\nActiveState=active\nResult=success\n");
        assert!(running.running());
        assert_eq!(running.describe(), "active");
        let gone = UnitState::parse("LoadState=not-found\nActiveState=inactive\n");
        assert!(!gone.running());
        assert_eq!(gone.describe(), "gone");
    }

    #[test]
    fn every_wait_counts_as_a_call() {
        use clap::CommandFactory;
        let call = Regex::new(CALL).unwrap();
        for command in crate::cli::Cli::command().get_subcommands() {
            let name = command.get_name();
            let waits = !matches!(name, "print" | "upgrade");
            assert_eq!(call.is_match(&format!("wait-arriba {name} x")), waits);
        }
    }

    #[test]
    fn probes_survive_hex() {
        let probes = Probes {
            counters: true,
            pids: vec![42],
            procs: vec![ProcQuery {
                pattern: "py.*'run'".into(),
                full: true,
            }],
            log: Some(LogQuery {
                path: "C:\\runs\\a b.log".into(),
                pattern: "^done$".into(),
                from: Some(7),
            }),
            ..Probes::default()
        };
        let hex = encode(&probes);
        assert!(hex.bytes().all(|b| b.is_ascii_hexdigit()));
        assert_eq!(decode(&hex).unwrap(), probes);
        assert!(decode("7b0").is_err());
        assert!(decode("zz").is_err());
    }

    #[test]
    fn this_process_is_never_its_own_match() {
        let me = std::process::id();
        let list = os::processes(true).unwrap();
        assert!(list.iter().any(|p| p.pid == me));
        let anything = ProcQuery {
            pattern: ".".into(),
            full: true,
        };
        let found = matching(&anything, &list, me).unwrap();
        assert!(found.iter().all(|p| p.pid != me));
        assert!(!found.is_empty());
    }

    #[test]
    fn a_wait_never_matches_a_process_that_only_waits() {
        let proc = |pid, ppid, name: &str, cmdline: &str| os::ProcInfo {
            pid,
            ppid,
            name: name.into(),
            cmdline: Some(cmdline.into()),
        };
        let shell = "zsh -c wait-arriba proc --full bench.py | while read l; do :; done";
        let wait = "wait-arriba proc --full bench.py";
        let list = [
            proc(1, 0, "init", "init"),
            // This wait, its shell, and the shell's forked reader.
            proc(10, 1, "zsh", shell),
            proc(11, 10, "wait-arriba", wait),
            proc(12, 10, "zsh", shell),
            // Another session's wait for the same thing.
            proc(20, 1, "zsh", shell),
            proc(21, 20, "wait-arriba", wait),
            proc(22, 20, "zsh", shell),
            // A script that matches and waits for something else inside.
            proc(30, 1, "bash", "bash run_bench.py.sh"),
            proc(31, 30, "wait-arriba", "wait-arriba idle"),
            // A shell that waits for something else before it runs a match.
            proc(40, 1, "sh", "sh -c wait-arriba idle; python bench.py"),
            proc(41, 40, "wait-arriba", "wait-arriba idle"),
            proc(50, 1, "python", "python bench.py"),
            // A script under a folder named wait-arriba, waiting for a file it matches.
            proc(60, 1, "python", "python /src/wait-arriba/bench.py"),
            proc(61, 60, "wait-arriba", "wait-arriba file bench.py.done"),
            proc(62, 1, "python", "python /src/wait-arriba bench.py"),
            proc(63, 62, "wait-arriba", "wait-arriba file bench.py.done"),
            // A wait whose subcommand is quoted.
            proc(70, 1, "sh", "sh -c wait-arriba 'proc' --full bench.py; :"),
            proc(71, 70, "wait-arriba", wait),
        ];
        let pids = |pattern: &str, full| -> Vec<u32> {
            let query = ProcQuery {
                pattern: pattern.into(),
                full,
            };
            let found = matching(&query, &list, 11).unwrap();
            found.iter().map(|p| p.pid).collect()
        };
        assert_eq!(pids(r"bench\.py", true), [30, 40, 50, 60, 62]);
        assert!(pids("wait-arriba", false).is_empty());
        assert_eq!(pids("python", false), [50, 60, 62]);
    }

    #[test]
    fn a_script_is_found_by_its_interpreter() {
        let script = |name: &str, cmdline: &str| {
            let list = [os::ProcInfo {
                pid: 5,
                ppid: 1,
                name: name.into(),
                cmdline: Some(cmdline.into()),
            }];
            let query = ProcQuery {
                pattern: r"runq".into(),
                full: false,
            };
            !running_script(&query, &list, 1).unwrap().is_empty()
        };
        for (name, cmdline) in [
            ("Python", "/opt/Python -I -B runq.py"),
            ("python3.14", "python3.14 -m runq"),
            ("python.exe", "python.exe runq.py"),
            ("bash", "/bin/bash ./runq.sh"),
            ("sh", "sh -e runq.sh"),
            ("bash", "bash --norc -eo pipefail runq.sh"),
            ("node", "node --max-old-space-size=9 -r hook runq.js"),
        ] {
            assert!(script(name, cmdline), "{cmdline}");
        }
        for (name, cmdline) in [
            ("tail", "tail -f runq.log"),
            ("zsh", "zsh -lic python runq.py"),
            ("bash", "bash -eo pipefail -c ./runq"),
            ("Python", "python3 -I -c import runq"),
            ("python3", "python3 -W ignore -Xdev -c import runq"),
            ("node", "node --eval runq()"),
            ("bash", "bash other.sh"),
        ] {
            assert!(!script(name, cmdline), "{cmdline}");
        }
    }

    #[test]
    fn a_local_snapshot_answers_what_was_asked() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("there");
        std::fs::write(&file, "").unwrap();
        let there = file.to_string_lossy().into_owned();
        let missing = dir.path().join("missing").to_string_lossy().into_owned();
        let folder = dir.path().to_string_lossy().into_owned();
        let snapshot = take(&Probes {
            counters: true,
            pids: vec![std::process::id(), 999_999_999],
            files: vec![there.clone(), missing.clone()],
            disks: vec![there.clone(), folder.clone()],
            ..Probes::default()
        })
        .unwrap();
        assert_eq!(snapshot.alive, [std::process::id()]);
        assert!(snapshot.exists(&there));
        assert!(!snapshot.exists(&missing));
        // A file is measured by the disk holding it.
        let space = snapshot.disk_of(&there).unwrap();
        assert!(space.total >= space.available && space.available > 0);
        assert_eq!(space.total, snapshot.disk_of(&folder).unwrap().total);
        let err = take(&Probes {
            disks: vec![missing.clone()],
            ..Probes::default()
        })
        .unwrap_err();
        assert!(
            format!("{err:#}").contains("Failed to read the space on"),
            "{err:#}"
        );
        let counters = snapshot.counters.unwrap();
        assert!(!counters.cpus.is_empty());
        assert!(counters.memory.total >= counters.memory.available);
        assert!(counters.memory.available > 0);
        // Every CPU belongs to exactly one core.
        let mut cpus: Vec<usize> = counters.cores.iter().flat_map(|c| c.cpus.clone()).collect();
        cpus.sort_unstable();
        let mut listed: Vec<usize> = counters.cpus.iter().map(|t| t.cpu).collect();
        listed.sort_unstable();
        assert_eq!(cpus, listed);
    }
}
