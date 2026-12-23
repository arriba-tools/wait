//! Pausing the jobs that keep a machine busy while a command runs.
//!
//! A shell with job control stops waiting for a child that is stopped, reports status 128 plus the
//! signal, and goes on or exits, which can end the job. So a job's shell is paused before the job
//! and resumed after it, and a job whose shell does not stay stopped is left running.
//!
//! Every process is written to a ledger before it is stopped. A second wait-arriba watches the
//! first and resumes what the ledger lists if the first dies, and `resume` does the same by hand. A
//! lock keeps them apart, so a process is never stopped once its ledger is gone.

use anyhow::{Context, Result, bail};
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::cli::{PauseArgs, ResumeArgs};
use crate::os::{self, PidWatch, Task};
use crate::output;
use crate::units::duration_text;

/// The time each search for busy jobs measures CPU use over before the command starts.
const MEASURE: Duration = Duration::from_secs(1);

/// The time between searches while the command runs, long enough not to disturb it.
const SEARCH: Duration = Duration::from_secs(5);

/// Pausing some jobs makes others busier, so the search repeats until it finds none, at most this
/// often.
const ROUNDS: usize = 5;

/// The time a stopped shell gets to show that something resumes it.
const SETTLE: Duration = Duration::from_millis(100);

/// How long past its deadline a pause has to resume its jobs before the watcher does.
const GRACE: Duration = Duration::from_secs(30);

const SHELLS: [&str; 10] = [
    "sh", "bash", "zsh", "dash", "ash", "ksh", "mksh", "fish", "tcsh", "csh",
];

/// Programs that resume the process of a window as soon as it stops.
const RESUMERS: [&str; 2] = ["screen", "tmux"];

/// Programs that hold sessions, terminals, connections, or the desktop, rather than jobs.
const SESSIONS: &[&str] = &[
    "alacritty",
    "chrome",
    "chromium",
    "claude",
    "code",
    "codex",
    "conhost",
    "cursor",
    "dbus-broker",
    "dbus-daemon",
    "explorer",
    "firefox",
    "foot",
    "ghostty",
    "gnome-terminal-",
    "gnome-shell",
    "hc",
    "herdr",
    "herdr-core",
    "kitty",
    "konsole",
    "kwin_wayland",
    "kwin_x11",
    "mosh-server",
    "opencode",
    "openconsole",
    "pipewire",
    "plasmashell",
    "ptyxis",
    "ptyxis-agent",
    "pulseaudio",
    "screen",
    "ssh",
    "sshd",
    "sshd-session",
    "sway",
    "systemd",
    "tmux",
    "wait-arriba",
    "wezterm-gui",
    "windowsterminal",
    "wireplumber",
    "xorg",
    "xterm",
    "xwayland",
    "zellij",
];

/// Whether a program belongs to the system or is an installed app.
fn is_system(path: &str) -> bool {
    let path = path.to_lowercase();
    let folders: &[&str] = match std::env::consts::OS {
        "macos" => &["/system/", "/usr/libexec/", "/usr/sbin/", "/library/"],
        // Compilers share Program Files with apps, so only these are known to be apps.
        "windows" => &[
            "c:\\windows\\",
            "c:\\program files\\common files\\",
            "c:\\program files\\microsoft office",
            "c:\\program files\\microsoft onedrive\\",
        ],
        _ => &["/usr/lib/systemd/", "/opt/google/"],
    };
    folders.iter().any(|folder| path.starts_with(folder)) || path.contains("/applications/")
}

/// A process ID with its start time, which tells it from a later process given the same ID.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
struct Id {
    pid: u32,
    started: u64,
}

impl Id {
    fn runs(self) -> bool {
        os::started(self.pid) == Some(self.started)
    }
}

fn id(task: &Task) -> Id {
    Id {
        pid: task.pid,
        started: task.started,
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct Entry {
    #[serde(flatten)]
    id: Id,
    name: String,
}

/// The processes a pause has stopped, in the order it stopped them.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct Ledger {
    owner: Id,
    /// When the pause ends at the latest, in seconds since 1970.
    until: u64,
    paused: Vec<Entry>,
}

fn unix_now() -> u64 {
    let since = SystemTime::now().duration_since(UNIX_EPOCH);
    since.map_or(0, |d| d.as_secs())
}

fn ledger_path() -> Result<PathBuf> {
    let var = |name: &str| std::env::var_os(name).filter(|v| !v.is_empty());
    let state = match cfg!(windows) {
        true => var("LOCALAPPDATA").map(PathBuf::from),
        false => var("XDG_STATE_HOME")
            .map(PathBuf::from)
            .or_else(|| var("HOME").map(|home| PathBuf::from(home).join(".local/state"))),
    };
    let state =
        state.context("No folder to keep the list of paused jobs in, since HOME is unset")?;
    Ok(state.join("wait-arriba").join("pause.json"))
}

fn read_ledger(path: &Path) -> Result<Option<Ledger>> {
    match fs::read(path) {
        Ok(bytes) => serde_json::from_slice(&bytes)
            .map(Some)
            .with_context(|| format!("Failed to read {}", path.display())),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e).with_context(|| format!("Failed to read {}", path.display())),
    }
}

fn write_ledger(path: &Path, ledger: &Ledger) -> Result<()> {
    let new = path.with_extension("new");
    fs::write(&new, serde_json::to_vec(ledger)?)
        .and_then(|()| fs::rename(&new, path))
        .with_context(|| format!("Failed to write {}", path.display()))
}

/// Keep every other wait-arriba from the ledger and the processes on it until the file is dropped.
fn lock(path: &Path) -> Result<fs::File> {
    let folder = path.parent().expect("the ledger sits in a folder");
    let path = path.with_extension("lock");
    fs::create_dir_all(folder)
        .and_then(|()| fs::File::create(&path))
        .and_then(|file| file.lock().map(|()| file))
        .with_context(|| format!("Failed to lock {}", path.display()))
}

/// What came of resuming a ledger's processes.
#[derive(Default)]
struct Resumed {
    running: usize,
    /// Those that ended while they were paused.
    ended: Vec<Entry>,
}

impl Resumed {
    fn report(&self, after: &str) {
        eprintln!("Resumed {}{after}", counted(self.running, "process"));
        for entry in &self.ended {
            eprintln!("  {} {} ended while paused", entry.id.pid, entry.name);
        }
    }
}

fn counted(count: usize, what: &str) -> String {
    match count {
        1 => format!("1 {what}"),
        _ => format!("{count} {what}es"),
    }
}

/// Resume every process still running, each job before the shell that started it. One that cannot be
/// resumed does not keep the others stopped.
fn resume_all<'a>(paused: impl DoubleEndedIterator<Item = &'a Entry>) -> Result<Resumed> {
    let mut resumed = Resumed::default();
    let mut failed = Vec::new();
    for entry in paused.rev() {
        if !entry.id.runs() {
            resumed.ended.push(entry.clone());
        } else if let Err(e) = os::resume(entry.id.pid) {
            failed.push(format!("{} {}: {e}", entry.id.pid, entry.name));
        } else {
            resumed.running += 1;
        }
    }
    match failed.is_empty() {
        true => Ok(resumed),
        false => bail!("Failed to resume {}", failed.join(", ")),
    }
}

/// Resume what a ledger lists, then remove it. Once another pause has replaced it, that ledger stays,
/// and so do the processes on it. The caller holds the lock.
fn settle(path: &Path, ledger: &Ledger) -> Result<Resumed> {
    let other = read_ledger(path)?.filter(|now| now.owner != ledger.owner);
    let theirs: HashSet<Id> = other.iter().flat_map(|o| &o.paused).map(|e| e.id).collect();
    let resumed = resume_all(ledger.paused.iter().filter(|e| !theirs.contains(&e.id)))?;
    if other.is_some() {
        return Ok(resumed);
    }
    match fs::remove_file(path) {
        Err(e) if e.kind() != ErrorKind::NotFound => {
            Err(e).with_context(|| format!("Failed to remove {}", path.display()))
        }
        _ => Ok(resumed),
    }
}

/// The processes stopped so far, resumed when this is dropped.
struct Held {
    path: PathBuf,
    ledger: Ledger,
    /// The busy jobs that go on running.
    left: HashSet<Id>,
    began: Instant,
    released: bool,
}

impl Held {
    /// Start a ledger, after resuming what a pause that died left stopped.
    fn new(at_most: Duration) -> Result<Held> {
        let path = ledger_path()?;
        let _lock = lock(&path)?;
        let pid = std::process::id();
        let started = os::started(pid).context("Failed to read when this process started")?;
        if let Some(old) = read_ledger(&path)? {
            if old.owner.runs() {
                bail!(
                    "wait-arriba {} already has jobs paused. Wait for it, or run wait-arriba resume",
                    old.owner.pid
                );
            }
            settle(&path, &old)?.report(", which an earlier pause left stopped");
        }
        let ledger = Ledger {
            owner: Id { pid, started },
            until: unix_now() + at_most.as_secs(),
            paused: Vec::new(),
        };
        write_ledger(&path, &ledger)?;
        Ok(Held {
            path,
            ledger,
            left: HashSet::new(),
            began: Instant::now(),
            released: false,
        })
    }

    /// Start a wait-arriba of its own session that resumes the jobs if this one dies.
    fn watch(&self) -> Result<()> {
        let mut watcher = Command::new(std::env::current_exe()?);
        watcher
            .args(["resume", "--watch"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        os::detach(&mut watcher)
            .context("Failed to start the process that resumes the jobs if this one dies")
    }

    fn holds(&self, id: Id) -> bool {
        self.ledger.paused.iter().any(|entry| entry.id == id)
    }

    /// Leave a job running, and say why once.
    fn leave(&mut self, job: &Job, why: &str) {
        if self.left.insert(job.id) {
            eprintln!("  Left running, since {why}: {}", job.describe());
        }
    }

    /// Stop the busy jobs, and say which go on running. Whether any was stopped.
    fn stop(&mut self, jobs: Vec<Job>) -> Result<bool> {
        let mut jobs = jobs;
        jobs.retain(|job| {
            let held = self.holds(job.id);
            // Windows does not say which processes are suspended, so there it may still be stopped.
            if held && cfg!(unix) {
                self.leave(job, "something resumed it");
            } else if job.stops.is_empty() {
                self.leave(job, "its shell cannot be paused");
            }
            !held && !self.left.contains(&job.id)
        });
        let before = self.ledger.paused.len();
        // Each process stops only after every shell above it has stayed stopped.
        for depth in 0.. {
            let mut deeper = Vec::new();
            for job in jobs {
                if !job.stops[depth].id.runs() {
                    continue;
                }
                match self.stop_one(&job, depth)? {
                    Err(e) => self.leave(&job, &e.to_string()),
                    Ok(()) if depth + 1 < job.stops.len() => deeper.push(job),
                    Ok(()) => {}
                }
            }
            if deeper.is_empty() {
                break;
            }
            std::thread::sleep(SETTLE);
            let list = os::tasks()?;
            let stopped: HashSet<Id> = list.iter().filter(|t| t.stopped).map(id).collect();
            deeper.retain(|job| {
                let stays = stopped.contains(&job.stops[depth].id);
                if !stays {
                    self.leave(job, "something resumed its shell");
                }
                stays
            });
            jobs = deeper;
        }
        Ok(self.ledger.paused.len() > before)
    }

    /// Stop the process of a job at `depth`, a shell above it or the job itself, once it is in the
    /// ledger.
    fn stop_one(&mut self, job: &Job, depth: usize) -> Result<std::io::Result<()>> {
        let entry = &job.stops[depth];
        if self.holds(entry.id) {
            return Ok(Ok(()));
        }
        let _lock = lock(&self.path)?;
        if self.taken() {
            return Ok(Err(std::io::Error::other("the pause has ended")));
        }
        self.ledger.paused.push(entry.clone());
        write_ledger(&self.path, &self.ledger)?;
        if let Err(e) = os::suspend(entry.id.pid) {
            self.ledger.paused.pop();
            write_ledger(&self.path, &self.ledger)?;
            return Ok(Err(e));
        }
        match depth + 1 == job.stops.len() {
            true => eprintln!("  Paused {}", job.describe()),
            false => eprintln!(
                "  Paused {} {}, the shell that started {}",
                entry.id.pid, entry.name, job.id.pid
            ),
        }
        Ok(Ok(()))
    }

    /// Whether `resume` ended this pause early.
    fn taken(&self) -> bool {
        !matches!(read_ledger(&self.path), Ok(Some(now)) if now.owner == self.ledger.owner)
    }

    fn release(&mut self) -> Result<()> {
        if !std::mem::replace(&mut self.released, true) {
            let after = format!(" after {}", duration_text(self.began.elapsed()));
            let _lock = lock(&self.path)?;
            settle(&self.path, &self.ledger)?.report(&after);
        }
        Ok(())
    }
}

impl Drop for Held {
    fn drop(&mut self) {
        if let Err(e) = self.release() {
            eprintln!("error: Failed to resume the paused jobs: {e:#}");
        }
    }
}

/// A busy job, and what to stop for it.
#[derive(Clone, Debug, PartialEq)]
struct Job {
    id: Id,
    name: String,
    /// The share of one CPU it used, so a job on four CPUs is at 400%.
    share: f64,
    /// The shells above it, outermost first, then the job. Empty when it has to go on running.
    stops: Vec<Entry>,
}

impl Job {
    fn describe(&self) -> String {
        let line = os::cmdline(self.id.pid).unwrap_or_else(|| self.name.clone());
        let mut line: String = line.split_whitespace().collect::<Vec<_>>().join(" ");
        if let Some((cut, _)) = line.char_indices().nth(100) {
            line.truncate(cut);
            line.push('…');
        }
        format!("{} at {:.0}% CPU: {line}", self.id.pid, self.share)
    }
}

/// Which busy processes count as jobs.
struct Rules {
    pattern: Option<Regex>,
    except: Vec<Regex>,
    full: bool,
    above: f64,
}

impl Rules {
    fn new(args: &PauseArgs) -> Result<Rules> {
        let regex =
            |text: &String| Regex::new(text).with_context(|| format!("{text} is not a pattern"));
        Ok(Rules {
            pattern: args.pattern.as_ref().map(regex).transpose()?,
            except: args.except.iter().map(regex).collect::<Result<_>>()?,
            full: args.full,
            above: args.above,
        })
    }

    fn text(&self, task: &Task) -> String {
        let line = self.full.then(|| os::cmdline(task.pid)).flatten();
        line.unwrap_or_else(|| task.name.clone())
    }

    fn excepts(&self, task: &Task) -> bool {
        !self.except.is_empty() && {
            let text = self.text(task);
            self.except.iter().any(|pattern| pattern.is_match(&text))
        }
    }

    fn picks(&self, task: &Task) -> bool {
        let pattern = self.pattern.as_ref();
        task.mine
            && !task.stopped
            && !goes_by(task, SESSIONS)
            && task.path.as_deref().is_some_and(|path| !is_system(path))
            && pattern.is_none_or(|pattern| pattern.is_match(&self.text(task)))
            && !self.excepts(task)
    }
}

/// A program's name without the dash of a login shell, the extension Windows adds, or what follows a
/// colon, as in `tmux: server`.
fn plain_name(name: &str) -> String {
    let name = name.trim_start_matches('-').to_lowercase();
    let name = name.split(':').next().unwrap_or_default();
    name.strip_suffix(".exe").unwrap_or(name).to_string()
}

/// What a process may go by: its name, its program's, which a script run by itself hides, and the
/// folder of a program named for its version, as in `claude/versions/2.1.0`.
fn names(task: &Task) -> impl Iterator<Item = String> {
    let parts = task.path.as_deref().map(|path| path.rsplit(['/', '\\']));
    let mut parts = parts.into_iter().flatten();
    let program = parts.next();
    let folder = parts.next().filter(|&folder| folder == "versions");
    [Some(task.name.as_str()), program, folder.and(parts.next())]
        .into_iter()
        .flatten()
        .map(plain_name)
}

fn goes_by(task: &Task, known: &[&str]) -> bool {
    names(task).any(|name| known.contains(&name.as_str()))
}

/// Finds busy jobs from the CPU time processes use between two readings.
struct Finder {
    rules: Rules,
    last: HashMap<Id, Duration>,
    read: Instant,
    /// The processes the command started, kept since one whose parent exits loses its place.
    ours: HashSet<Id>,
}

impl Finder {
    fn new(rules: Rules) -> Result<Finder> {
        let mut finder = Finder {
            rules,
            last: HashMap::new(),
            read: Instant::now(),
            ours: HashSet::new(),
        };
        let list = os::tasks()?;
        finder.shares(&list);
        Ok(finder)
    }

    /// The share of one CPU each process used since the last reading.
    fn shares(&mut self, list: &[Task]) -> HashMap<u32, f64> {
        let now = Instant::now();
        let passed = (now - self.read).as_secs_f64().max(0.001);
        self.read = now;
        let last = std::mem::take(&mut self.last);
        list.iter()
            .map(|task| {
                self.last.insert(id(task), task.cpu);
                let before = last.get(&id(task)).copied().unwrap_or_default();
                let used = task.cpu.saturating_sub(before).as_secs_f64();
                (task.pid, used / passed * 100.0)
            })
            .collect()
    }

    fn find(&mut self) -> Result<Vec<Job>> {
        let list = os::tasks()?;
        let shares = self.shares(&list);
        self.ours.extend(descendants(&list, std::process::id()));
        Ok(jobs(
            &list,
            &shares,
            &self.ours,
            std::process::id(),
            &self.rules,
        ))
    }
}

/// `root` and every process below it.
fn descendants(list: &[Task], root: u32) -> HashSet<Id> {
    let mut children: HashMap<u32, Vec<&Task>> = HashMap::new();
    for task in list {
        children.entry(task.ppid).or_default().push(task);
    }
    let mut found: HashSet<Id> = HashSet::new();
    let mut open: Vec<&Task> = list.iter().filter(|t| t.pid == root).collect();
    while let Some(task) = open.pop() {
        if found.insert(id(task)) {
            let below = children.get(&task.pid).into_iter().flatten();
            // A process older than its parent has the ID of a parent that is gone.
            open.extend(below.filter(|child| child.started >= task.started));
        }
    }
    found
}

/// The busy jobs, the busiest first, with the shells to stop before each.
fn jobs(
    list: &[Task],
    shares: &HashMap<u32, f64>,
    ours: &HashSet<Id>,
    me: u32,
    rules: &Rules,
) -> Vec<Job> {
    let by_pid: HashMap<u32, &Task> = list.iter().map(|t| (t.pid, t)).collect();
    let mut above_me = HashSet::new();
    let mut at = me;
    while let Some(task) = by_pid.get(&at)
        && above_me.insert(at)
    {
        at = task.ppid;
    }
    let share = |task: &Task| shares.get(&task.pid).copied().unwrap_or(0.0);
    let mut found: Vec<Job> = list
        .iter()
        .filter(|t| share(t) > rules.above && !ours.contains(&id(t)) && !above_me.contains(&t.pid))
        .filter(|t| rules.picks(t))
        .map(|task| Job {
            id: id(task),
            name: task.name.clone(),
            share: share(task),
            stops: stops(task, &by_pid, &above_me, rules),
        })
        .collect();
    found.sort_by(|a, b| b.share.total_cmp(&a.share));
    found
}

/// What to stop for a job: the shells above it, outermost first, then the job. Nothing when one of
/// those shells cannot be stopped, as when it runs this pause, or would be resumed at once.
fn stops(
    job: &Task,
    by_pid: &HashMap<u32, &Task>,
    above_me: &HashSet<u32>,
    rules: &Rules,
) -> Vec<Entry> {
    let mut chain = vec![job];
    // Windows tells no parent that a child was suspended.
    while cfg!(unix)
        && let Some(parent) = by_pid.get(&chain[chain.len() - 1].ppid)
        && goes_by(parent, &SHELLS)
        && !parent.stopped
    {
        if above_me.contains(&parent.pid) || !parent.mine || rules.excepts(parent) {
            return Vec::new();
        }
        chain.push(parent);
    }
    if let Some(parent) = by_pid.get(&chain[chain.len() - 1].ppid)
        && goes_by(parent, &RESUMERS)
    {
        return Vec::new();
    }
    let entry = |task: &&Task| Entry {
        id: id(task),
        name: task.name.clone(),
    };
    chain.iter().rev().map(entry).collect()
}

pub fn run(args: &PauseArgs, json: bool) -> Result<ExitCode> {
    let mut finder = Finder::new(Rules::new(args)?)?;
    if args.dry_run {
        std::thread::sleep(MEASURE);
        return print_jobs(&finder.find()?, json).map(|()| ExitCode::SUCCESS);
    }
    os::catch_signals();
    let mut held = Held::new(args.at_most)?;
    held.watch()?;
    eprintln!(
        "Pausing jobs above {:.0}% CPU while {} runs",
        args.above, args.command[0]
    );
    for _ in 0..ROUNDS {
        std::thread::sleep(MEASURE);
        if let Some(signal) = os::caught_signal() {
            return Ok(ExitCode::from(128 + signal as u8));
        }
        if held.began.elapsed() >= args.at_most || !held.stop(finder.find()?)? {
            break;
        }
    }

    let mut child = match Command::new(&args.command[0])
        .args(&args.command[1..])
        .spawn()
    {
        Ok(child) => child,
        Err(e) => return Ok(crate::failed_to_run(&args.command[0], &e)),
    };
    let mut watch = PidWatch::new(&[child.id()])?;
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        let left = args.at_most.saturating_sub(held.began.elapsed());
        watch.wait(if held.released {
            SEARCH
        } else {
            SEARCH.min(left)
        })?;
        if let Some(signal) = os::caught_signal() {
            os::pass_on(signal, child.id());
            // The command may take its time to end, or not end at all.
            if let Err(e) = held.release() {
                eprintln!("error: {e:#}");
            }
        }
        if held.released {
            continue;
        }
        let ended = if held.taken() {
            Some("wait-arriba resume ended the pause".to_string())
        } else if held.began.elapsed() >= args.at_most {
            Some("--at-most passed".to_string())
        } else if child.try_wait()?.is_none() {
            let searched = finder.find().and_then(|jobs| held.stop(jobs));
            searched.err().map(|e| format!("The pause failed: {e:#}"))
        } else {
            None
        };
        if let Some(why) = ended {
            eprintln!("{why}, and the command goes on");
            // After a resume too, since a job stopped while it ran may not have been on its list.
            if let Err(e) = held.release() {
                eprintln!("error: {e:#}");
            }
        }
    };
    drop(held);
    Ok(os::exit_as(status))
}

fn print_jobs(jobs: &[Job], json: bool) -> Result<()> {
    if json {
        let jobs: Vec<_> = jobs
            .iter()
            .map(|job| {
                json!({
                    "pid": job.id.pid,
                    "name": job.name,
                    "cpu_percent": job.share,
                    "command": os::cmdline(job.id.pid),
                    "stops": job.stops.iter().map(|e| e.id.pid).collect::<Vec<_>>(),
                })
            })
            .collect();
        return output::print_json(&json!({ "jobs": jobs }));
    }
    if jobs.is_empty() {
        println!("No job to pause");
    }
    for job in jobs {
        let shells = match job.stops.split_last() {
            None => ", left running since its shell cannot be paused".to_string(),
            Some((_, [])) => String::new(),
            Some((_, shells)) => {
                let pids: Vec<String> = shells.iter().map(|e| e.id.pid.to_string()).collect();
                format!(", after its shell {}", pids.join(" and "))
            }
        };
        println!("{}{shells}", job.describe());
    }
    Ok(())
}

pub fn resume(args: &ResumeArgs, json: bool) -> Result<()> {
    let path = ledger_path()?;
    if args.watch {
        return watch(&path);
    }
    let _lock = lock(&path)?;
    let resumed = match read_ledger(&path)? {
        Some(ledger) => settle(&path, &ledger)?,
        None => Resumed::default(),
    };
    if json {
        return output::print_json(&json!({
            "resumed": resumed.running,
            "ended": resumed.ended,
        }));
    }
    resumed.report("");
    Ok(())
}

/// Resume the jobs once the pause that owns the ledger dies or is long past its deadline.
fn watch(path: &Path) -> Result<()> {
    let Some(first) = read_ledger(path)? else {
        return Ok(());
    };
    let mut owner = PidWatch::new(&[first.owner.pid])?;
    loop {
        // The pause removes its ledger once it has resumed the jobs itself.
        let Some(ledger) = read_ledger(path)?.filter(|l| l.owner == first.owner) else {
            return Ok(());
        };
        if !first.owner.runs() || unix_now() > ledger.until + GRACE.as_secs() {
            // The pause may have stopped one more since the ledger was read.
            let _lock = lock(path)?;
            let ledger = read_ledger(path)?.unwrap_or(ledger);
            return match ledger.owner == first.owner {
                true => settle(path, &ledger).map(|_| ()),
                false => Ok(()),
            };
        }
        owner.wait(Duration::from_secs(10))?;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn task(pid: u32, ppid: u32, name: &str) -> Task {
        Task {
            pid,
            ppid,
            name: name.to_string(),
            started: u64::from(pid),
            cpu: Duration::ZERO,
            mine: true,
            stopped: false,
            path: Some(format!("/home/me/bin/{name}")),
        }
    }

    fn rules() -> Rules {
        Rules {
            pattern: None,
            except: Vec::new(),
            full: false,
            above: 20.0,
        }
    }

    /// The jobs found when `busy` use a whole CPU each and wait-arriba is process 10, as the IDs to
    /// stop for each.
    fn found(list: &[Task], busy: &[u32], rules: &Rules) -> Vec<Vec<u32>> {
        let shares = busy.iter().map(|&pid| (pid, 100.0)).collect();
        jobs(list, &shares, &descendants(list, 10), 10, rules)
            .iter()
            .map(|job| job.stops.iter().map(|e| e.id.pid).collect())
            .collect()
    }

    #[cfg(unix)]
    #[test]
    fn the_shells_above_a_job_are_stopped_before_it() {
        let list = [
            task(2, 1, "claude"),
            task(3, 2, "bash"),
            task(4, 3, "sh"),
            task(5, 4, "python3"),
        ];
        assert_eq!(found(&list, &[5], &rules()), [[3, 4, 5]]);
        let login = [task(3, 1, "-zsh"), task(5, 3, "python3")];
        assert_eq!(found(&login, &[5], &rules()), [[3, 5]]);
    }

    #[cfg(unix)]
    #[test]
    fn a_job_goes_on_when_its_shell_runs_the_pause() {
        let list = [
            task(3, 1, "bash"),
            task(5, 3, "python3"),
            task(10, 3, "wait-arriba"),
        ];
        assert_eq!(found(&list, &[5], &rules()), [Vec::<u32>::new()]);
        let mut other = [task(3, 1, "bash"), task(5, 3, "python3")];
        other[0].mine = false;
        assert_eq!(found(&other, &[5], &rules()), [Vec::<u32>::new()]);
    }

    #[cfg(unix)]
    #[test]
    fn a_job_goes_on_when_its_window_would_resume_the_shell() {
        for window in ["tmux: server", "SCREEN"] {
            let list = [
                task(2, 1, window),
                task(3, 2, "bash"),
                task(5, 3, "python3"),
                task(6, 2, "rustc"),
            ];
            let none = Vec::<u32>::new();
            assert_eq!(found(&list, &[2, 5, 6], &rules()), [none.clone(), none]);
        }
    }

    #[test]
    fn a_shell_goes_by_its_program_when_it_runs_a_script() {
        let mut script = task(5, 1, "job.sh");
        assert!(!goes_by(&script, &SHELLS));
        script.path = Some("/usr/bin/bash".to_string());
        assert!(goes_by(&script, &SHELLS));
    }

    #[test]
    fn a_program_named_for_its_version_goes_by_its_folder() {
        let mut claude = task(5, 1, "2.1.346");
        for path in [
            "/home/me/.local/share/claude/versions/2.1.346",
            r"C:\Users\me\claude\versions\2.1.346",
        ] {
            claude.path = Some(path.to_string());
            assert!(!rules().picks(&claude), "{path}");
        }
        claude.path = Some("/home/me/bench/versions/2.1.346".to_string());
        assert!(rules().picks(&claude));
    }

    #[test]
    fn only_busy_jobs_of_this_user_are_picked() {
        let mut list = vec![
            task(5, 1, "python3"),
            task(6, 1, "python3"),
            task(7, 1, "claude"),
            task(8, 1, "WindowsTerminal.exe"),
            task(9, 1, "daemon"),
            task(11, 1, "stopped"),
            task(12, 1, "kernel"),
        ];
        list[4].mine = false;
        list[5].stopped = true;
        list[6].path = None;
        let busy = [5, 7, 8, 9, 11, 12];
        assert_eq!(found(&list, &busy, &rules()), [[5]]);
    }

    #[test]
    fn what_the_command_started_is_never_paused() {
        let list = [
            task(10, 1, "wait-arriba"),
            task(20, 10, "make"),
            task(21, 20, "bench"),
            // Older than process 10, so its parent was an earlier process with that ID.
            task(9, 10, "python3"),
        ];
        assert_eq!(found(&list, &[9, 20, 21], &rules()), [[9]]);
    }

    #[cfg(windows)]
    #[test]
    fn office_is_an_app_and_a_compiler_is_not() {
        let office = r"C:\Program Files\Microsoft Office\root\Office16\SDXHelper.exe";
        assert!(is_system(office));
        assert!(!is_system(r"C:\Program Files\LLVM\bin\clang.exe"));
    }

    #[test]
    fn patterns_choose_and_spare_jobs() {
        let list = [task(5, 1, "python3"), task(6, 1, "rustc")];
        let only = Rules {
            pattern: Some(Regex::new("^python").unwrap()),
            ..rules()
        };
        assert_eq!(found(&list, &[5, 6], &only), [[5]]);
        let except = Rules {
            except: vec![Regex::new("^python").unwrap()],
            ..rules()
        };
        assert_eq!(found(&list, &[5, 6], &except), [[6]]);
    }

    #[test]
    fn a_ledger_reads_back_as_written() {
        let entry = Entry {
            id: Id { pid: 5, started: 7 },
            name: "python3".to_string(),
        };
        let ledger = Ledger {
            owner: Id {
                pid: 10,
                started: 9,
            },
            until: 1,
            paused: vec![entry],
        };
        let text = serde_json::to_string(&ledger).unwrap();
        assert_eq!(serde_json::from_str::<Ledger>(&text).unwrap(), ledger);
    }
}
