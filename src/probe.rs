//! What one check reads: the counters, and the processes, units, containers, files, disks, and log
//! lines a wait asks about. A check on another machine sends its probes there and reads back the snapshot.

use anyhow::{Context, Result, bail};
use regex::Regex;
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::fs::File;
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom};
use std::process::Command;
use std::time::Duration;

use crate::os;
use crate::remote::run_with_limit;
use crate::stats::{Counters, Space};
use crate::wait::CannotRun;

/// Processes whose name, or whole command line with `full`, matches a regular expression.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ProcQuery {
    pub pattern: String,
    #[serde(default)]
    pub full: bool,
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub log: Option<LogQuery>,
    /// The time the wait has left, unset when it has no timeout.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub left: Option<Duration>,
}

impl Probes {
    /// The longest one systemctl or docker command may take.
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
        }
    }

    /// Whether the unit is running, starting, stopping, or reloading.
    pub fn running(&self) -> bool {
        matches!(
            self.active.as_str(),
            "active" | "activating" | "deactivating" | "reloading"
        )
    }

    /// The state as people read it, as in `failed (exit-code, status 1)`.
    pub fn describe(&self) -> String {
        if self.load == "not-found" {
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

/// What Docker says of a container.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ContainerState {
    Found(Container),
    Gone,
    /// Docker is not running, or is still starting.
    NoAnswer(String),
    /// Docker cannot be asked, as when it is not installed.
    Failed(String),
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Container {
    pub status: String,
    pub exit_code: i64,
    pub out_of_memory: bool,
    /// Set only for a container with a health check.
    pub health: Option<String>,
}

impl Container {
    /// Whether it ran and stopped, or failed to start.
    pub fn ended(&self) -> bool {
        matches!(self.status.as_str(), "exited" | "dead") || self.failed_to_start()
    }

    /// Docker leaves a container it could not start as created, with the status of the failure.
    fn failed_to_start(&self) -> bool {
        self.status == "created" && self.exit_code != 0
    }
}

impl ContainerState {
    /// What `docker inspect` said, from whether it succeeded and what it printed.
    fn parse(ok: bool, stdout: &str, stderr: &str) -> ContainerState {
        if ok {
            let state: serde_json::Value = serde_json::from_str(stdout.trim()).unwrap_or_default();
            let Some(status) = state["Status"].as_str() else {
                let text = format!("docker inspect printed no state: {}", stdout.trim());
                return ContainerState::Failed(text);
            };
            return ContainerState::Found(Container {
                status: status.to_string(),
                exit_code: state["ExitCode"].as_i64().unwrap_or_default(),
                out_of_memory: state["OOMKilled"].as_bool().unwrap_or_default(),
                health: state["Health"]["Status"]
                    .as_str()
                    .filter(|health| !matches!(*health, "" | "none"))
                    .map(str::to_string),
            });
        }
        let error = stderr.trim().to_string();
        let lower = error.to_lowercase();
        let says = |texts: &[&str]| texts.iter().any(|text| lower.contains(text));
        // The error for a missing socket also says "no such file".
        if says(&["no such container", "no such object"]) {
            return ContainerState::Gone;
        }
        let down = says(&[
            "cannot connect to the docker daemon",
            "failed to connect to the docker api",
            "error during connect",
            "request returned 5",
        ]);
        match down && !says(&["permission denied", "access is denied"]) {
            true => ContainerState::NoAnswer(error),
            false => ContainerState::Failed(format!("docker inspect failed: {error}")),
        }
    }

    /// The state of container `name` as people read it, as in `db exited (status 1)`.
    pub fn describe(&self, name: &str) -> String {
        let container = match self {
            ContainerState::Found(container) => container,
            ContainerState::Gone => return format!("{name} is gone"),
            ContainerState::NoAnswer(e) => return format!("Docker is not answering: {e}"),
            ContainerState::Failed(e) => return e.clone(),
        };
        let memory = match container.out_of_memory {
            true => ", out of memory",
            false => "",
        };
        let ending = format!("(status {}{memory})", container.exit_code);
        match (container.status.as_str(), &container.health) {
            _ if container.failed_to_start() => format!("{name} did not start {ending}"),
            _ if container.ended() => format!("{name} exited {ending}"),
            ("restarting", _) => format!("{name} is restarting {ending}"),
            (status, Some(health)) => format!("{name} is {status} ({health})"),
            (status, None) => format!("{name} is {status}"),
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
    #[serde(default)]
    pub counters: Option<Counters>,
    /// The asked-about PIDs still running.
    #[serde(default)]
    pub alive: Vec<u32>,
    #[serde(default)]
    pub procs: Vec<(ProcQuery, Vec<Proc>)>,
    #[serde(default)]
    pub units: Vec<(UnitQuery, UnitState)>,
    #[serde(default)]
    pub containers: Vec<(String, ContainerState)>,
    #[serde(default)]
    pub files: Vec<(String, bool)>,
    #[serde(default)]
    pub disks: Vec<(String, Space)>,
    #[serde(default)]
    pub log: Option<LogRead>,
}

impl Snapshot {
    pub fn procs_of(&self, query: &ProcQuery) -> &[Proc] {
        self.procs
            .iter()
            .find(|(q, _)| q == query)
            .map_or(&[], |(_, found)| found)
    }

    pub fn unit_of(&self, query: &UnitQuery) -> Option<&UnitState> {
        self.units.iter().find(|(q, _)| q == query).map(|(_, s)| s)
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
    if !probes.procs.is_empty() {
        let full = probes.procs.iter().any(|q| q.full);
        let list = os::processes(full)?;
        for query in &probes.procs {
            procs.push((query.clone(), matching(query, &list, std::process::id())?));
        }
    }
    let mut units = Vec::new();
    for query in &probes.units {
        units.push((query.clone(), unit_state(query, probes.command_limit())?));
    }
    let containers = container_states(&probes.containers, probes.command_limit());
    let files = probes
        .files
        .iter()
        .map(|path| (path.clone(), std::path::Path::new(path).exists()))
        .collect();
    let disks = probes
        .disks
        .iter()
        .map(|path| Ok((path.clone(), os::disk(path)?)))
        .collect::<Result<_>>()?;
    let log = probes.log.as_ref().map(read_log).transpose()?;
    let counters = probes.counters.then(os::counters).transpose()?;
    Ok(Snapshot {
        counters,
        alive,
        procs,
        units,
        containers,
        files,
        disks,
        log,
    })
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
const CALL: &str = r#"wait-arriba(\.exe)?['"]?\s+(--json\s+)?['"]?(log|file|pid|proc|unit|docker|cores|idle|cpu|mem|disk)['"]?\s"#;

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

fn container_states(names: &[String], limit: Duration) -> Vec<(String, ContainerState)> {
    let mut states: Vec<(String, ContainerState)> = Vec::new();
    for name in names {
        let state = match states.last() {
            // The next container would only wait out the same limit.
            Some((_, silent @ ContainerState::NoAnswer(_))) => silent.clone(),
            _ => container_state(name, limit),
        };
        states.push((name.clone(), state));
    }
    states
}

fn container_state(name: &str, limit: Duration) -> ContainerState {
    let mut command = Command::new("docker");
    command.args(["inspect", "--type", "container"]);
    command.args(["--format", "{{json .State}}", "--", name]);
    match run_with_limit(command, limit) {
        Ok(output) => ContainerState::parse(
            output.status.success(),
            &String::from_utf8_lossy(&output.stdout),
            &String::from_utf8_lossy(&output.stderr),
        ),
        Err(e) if e.is::<CannotRun>() => {
            ContainerState::Failed(format!("{e}. Is docker installed and on the PATH?"))
        }
        Err(e) => ContainerState::NoAnswer(format!("{e:#}")),
    }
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
    Ok(UnitState::parse(&String::from_utf8_lossy(&output.stdout)))
}

fn read_log(query: &LogQuery) -> Result<LogRead> {
    let pattern = Regex::new(&query.pattern)
        .with_context(|| format!("{} is not a regular expression", query.pattern))?;
    let mut file = match File::open(&query.path) {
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
    fn containers_report_their_state() {
        let found = |json: &str| ContainerState::parse(true, json, "");
        let ended = |state: &ContainerState| match state {
            ContainerState::Found(container) => container.ended(),
            other => panic!("{other:?}"),
        };
        for (json, text, over) in [
            (
                r#"{"Status":"exited","OOMKilled":true,"ExitCode":137}"#,
                "db exited (status 137, out of memory)",
                true,
            ),
            (
                r#"{"Status":"created","ExitCode":127,"Error":"runc create failed"}"#,
                "db did not start (status 127)",
                true,
            ),
            (
                r#"{"Status":"created","ExitCode":0}"#,
                "db is created",
                false,
            ),
            (
                r#"{"Status":"restarting","Running":true,"ExitCode":4}"#,
                "db is restarting (status 4)",
                false,
            ),
            (
                r#"{"Status":"running","ExitCode":0,"Health":{"Status":"starting","Log":[]}}"#,
                "db is running (starting)",
                false,
            ),
            (
                r#"{"Status":"running","ExitCode":0,"Health":{"Status":"none"}}"#,
                "db is running",
                false,
            ),
        ] {
            let state = found(json);
            assert_eq!(state.describe("db"), text);
            assert_eq!(ended(&state), over, "{json}");
        }
        assert!(matches!(found("[]"), ContainerState::Failed(_)));
    }

    #[test]
    fn docker_errors_tell_a_missing_container_from_a_missing_docker() {
        let failed = |stderr: &str| ContainerState::parse(false, "\n", stderr);
        assert_eq!(
            failed("Error response from daemon: No such container: db\n"),
            ContainerState::Gone
        );
        for down in [
            "failed to connect to the docker API at unix:///x.sock; check if the path is correct \
             and if the daemon is running: dial unix /x.sock: connect: no such file or directory",
            "Cannot connect to the Docker daemon at tcp://127.0.0.1:1. Is the docker daemon running?",
        ] {
            assert_eq!(failed(down), ContainerState::NoAnswer(down.into()));
        }
        // Waiting does not fix these.
        for denied in [
            "permission denied while trying to connect to the docker API at \
             unix:///var/run/docker.sock",
            "error during connect: Get \"http://%2F%2F.%2Fpipe%2Fdocker_engine/v1.48/info\": open \
             //./pipe/docker_engine: Access is denied.",
        ] {
            assert!(matches!(failed(denied), ContainerState::Failed(_)));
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
