use clap::{ArgGroup, Args, Parser, Subcommand};
use std::time::Duration;

use crate::http;
use crate::units::{self, Amount, Statuses};

#[derive(Parser)]
#[command(
    name = "wait-arriba",
    about = "Wait for log lines, files, processes, Docker containers, URLs, idle cores, and CPU, GPU, memory, disk space, battery, and power thresholds, here or on another machine",
    version,
    after_help = EXIT_STATUS
)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Command,

    /// Print a guide for AI agents, or the bundled skills with `list`, `show ID`, or `export ID`
    #[arg(long, num_args = 0..=2, value_names = ["REQUEST", "ID"])]
    pub skill: Option<Vec<String>>,

    /// Print machine-readable JSON
    #[arg(long, global = true)]
    pub json: bool,
}

/// What each exit status means, after the top-level help since scripts branch on it.
const EXIT_STATUS: &str = "\
Exit status:
  0  The wait ended as asked
  1  wait-arriba failed
  2  Bad arguments
  3  --timeout passed first
  4  The --on machine did not answer for --unanswered-for
  5  What --while-pid, --while-proc, or --while-unit named stopped first, or a container did
     before it was ready

A command after -- runs once the wait ends as asked, and its status becomes wait-arriba's.";

#[derive(Subcommand)]
pub enum Command {
    /// Wait for lines matching a pattern to be added to a log
    Log(LogArgs),
    /// Wait for a file to exist, or with --gone to be removed
    File(FileArgs),
    /// Wait for processes to exit, by their IDs
    Pid(PidArgs),
    /// Wait until no process matches a pattern, or with --started until one does
    Proc(ProcArgs),
    /// Wait for a systemd unit to stop, on Linux
    Unit(UnitArgs),
    /// Wait for Docker containers to stop, or with --started or --healthy to be ready
    Docker(DockerArgs),
    /// Wait for a URL to answer, or with --changed or --gone to answer differently
    Http(HttpArgs),
    /// Wait for physical cores with every CPU idle, and name their CPUs
    Cores(CoresArgs),
    /// Wait for every CPU to go idle
    Idle(IdleArgs),
    /// Wait for CPU use to cross a threshold and stay there
    Cpu(CpuArgs),
    /// Wait for memory use to cross a threshold and stay there
    Mem(MemArgs),
    /// Wait for GPU use to cross a threshold and stay there
    Gpu(GpuArgs),
    /// Wait for the available space on a disk to cross a threshold and stay there
    Disk(DiskArgs),
    /// Wait for the battery's charge to cross a threshold and stay there
    Battery(BatteryArgs),
    /// Wait for the power the machine draws to cross a threshold and stay there
    Power(PowerArgs),
    /// Print the CPU, memory, disk, GPU, battery, and power numbers the waits compare against
    Print(PrintArgs),
    /// Replace wait-arriba with its latest release, then export the installed skills again
    Upgrade(UpgradeArgs),
}

/// The options every wait takes.
#[derive(Args)]
pub struct Common {
    /// Give up after this long, as in 30m or 2h, and exit 3
    #[arg(long, value_name = "DURATION", value_parser = units::duration, help_heading = "Waiting")]
    pub timeout: Option<Duration>,

    /// Time between checks [default: 1s, or 10s with --on or for a URL not on localhost]
    #[arg(long, value_name = "DURATION", value_parser = units::duration, help_heading = "Waiting")]
    pub interval: Option<Duration>,

    /// Stop with exit 5 once this process exits
    #[arg(long, value_name = "PID", value_parser = pid, help_heading = "Waiting")]
    pub while_pid: Vec<u32>,

    /// Stop with exit 5 once no process matches this pattern
    #[arg(long, value_name = "PATTERN", help_heading = "Waiting")]
    pub while_proc: Vec<String>,

    /// Stop with exit 5 once this systemd unit stops, on Linux
    #[arg(long, value_name = "UNIT", help_heading = "Waiting")]
    pub while_unit: Vec<String>,

    /// Match process patterns against whole command lines, as pgrep -f does, not only names
    #[arg(long, help_heading = "Waiting")]
    pub full: bool,

    /// Read the system's systemd units rather than the user's own
    #[arg(long, help_heading = "Waiting")]
    pub system: bool,

    /// Check another machine, through ssh or the command in WAIT_ARRIBA_REMOTE, or a Fly.io sprite
    /// as sprite:NAME
    #[arg(long, value_name = "HOST", help_heading = "Another machine")]
    pub on: Option<String>,

    /// Exit 4 once the --on machine has not answered for this long, not counting time this machine
    /// was asleep
    #[arg(
        long,
        value_name = "DURATION",
        value_parser = units::duration,
        default_value = "10m",
        help_heading = "Another machine"
    )]
    pub unanswered_for: Duration,

    /// Exit 4 once this many checks in a row get no answer, rather than after --unanswered-for
    #[arg(
        long,
        value_name = "N",
        conflicts_with = "unanswered_for",
        help_heading = "Another machine"
    )]
    pub misses: Option<u32>,

    /// Run this once the wait ends as asked. cores fills in {cpus} and {mask}
    #[arg(last = true, value_name = "COMMAND")]
    pub then: Vec<String>,
}

/// A process ID, which on Unix must be positive to name a process rather than a group.
fn pid(text: &str) -> Result<u32, String> {
    match text.parse::<u32>() {
        Ok(pid) if (1..=i32::MAX as u32).contains(&pid) => Ok(pid),
        _ => Err(format!("{text} is not a process ID")),
    }
}

#[derive(Args)]
pub struct LogArgs {
    /// The log, which need not exist yet
    pub file: String,

    /// Regular expression a new line must match
    #[arg(short, long, visible_alias = "match")]
    pub pattern: String,

    /// Wait for this many matching lines
    #[arg(short = 'n', long, default_value_t = 1)]
    pub count: u64,

    /// Count the lines already in the log too, not only new ones
    #[arg(long)]
    pub existing: bool,

    #[command(flatten)]
    pub common: Common,
}

#[derive(Args)]
pub struct FileArgs {
    pub path: String,

    /// Wait for the file to be removed instead
    #[arg(long)]
    pub gone: bool,

    /// How long it must stay that way
    #[arg(long = "for", value_name = "DURATION", default_value = "0s", value_parser = units::duration)]
    pub hold: Duration,

    #[command(flatten)]
    pub common: Common,
}

#[derive(Args)]
pub struct PidArgs {
    #[arg(required = true, value_parser = pid)]
    pub pids: Vec<u32>,

    /// End once any of them exits, rather than all
    #[arg(long)]
    pub any: bool,

    #[command(flatten)]
    pub common: Common,
}

#[derive(Args)]
pub struct ProcArgs {
    /// Regular expression a process name must match, or its command line with --full
    pub pattern: String,

    /// Wait for a matching process to start instead
    #[arg(long)]
    pub started: bool,

    /// How long it must stay that way
    #[arg(long = "for", value_name = "DURATION", default_value = "0s", value_parser = units::duration)]
    pub hold: Duration,

    #[command(flatten)]
    pub common: Common,
}

#[derive(Args)]
pub struct UnitArgs {
    pub unit: String,

    #[command(flatten)]
    pub common: Common,
}

#[derive(Args)]
pub struct DockerArgs {
    /// The containers' names or IDs
    #[arg(required = true, value_name = "CONTAINER")]
    pub containers: Vec<String>,

    /// Wait for all of them to be running instead, and for Docker itself to start
    #[arg(long, conflicts_with = "healthy")]
    pub started: bool,

    /// Wait for the health checks of all of them to pass instead, and for Docker itself to start
    #[arg(long)]
    pub healthy: bool,

    #[command(flatten)]
    pub common: Common,
}

#[derive(Args)]
pub struct HttpArgs {
    /// The address, where http:// may be left out
    #[arg(value_parser = http::parse_url)]
    pub url: String,

    /// The statuses to wait for, as in 200, 5xx, or 200,404. Redirects are followed unless one of
    /// them is a redirect
    #[arg(long, value_name = "STATUS", default_value = "2xx", value_parser = units::statuses)]
    pub status: Statuses,

    /// Regular expression the body must match, line by line
    #[arg(short, long, visible_alias = "match")]
    pub pattern: Option<String>,

    /// Wait for the body to differ from the first answer, or only what --pattern matches first in it
    #[arg(long, conflicts_with = "gone")]
    pub changed: bool,

    /// Wait for it to stop answering this way instead, where no answer counts too
    #[arg(long)]
    pub gone: bool,

    /// Send this header, as in 'Accept: text/plain', or each line of a file with @FILE
    #[arg(short = 'H', long, value_name = "HEADER", value_parser = http::parse_header)]
    pub header: Vec<String>,

    /// Send this in a POST, or what a file holds with @FILE
    #[arg(long, value_name = "BODY")]
    pub data: Option<String>,

    /// How long it must stay that way
    #[arg(long = "for", value_name = "DURATION", default_value = "0s", value_parser = units::duration)]
    pub hold: Duration,

    #[command(flatten)]
    pub common: Common,
}

#[derive(Args)]
pub struct CoresArgs {
    /// How many idle cores to wait for
    #[arg(short = 'n', long, default_value_t = 1)]
    pub count: usize,

    /// The busy share every CPU of an idle core stays below
    #[arg(long, value_name = "PERCENT", default_value = "10%", value_parser = units::percent)]
    pub below: f64,

    /// Only cores holding one of these CPUs, as in 2 or 0-3,8
    #[arg(long, value_name = "LIST", value_parser = units::cpu_set)]
    pub cpus: Option<units::CpuSet>,

    /// Only performance cores, on machines that also have efficiency cores
    #[arg(long)]
    pub pcore: bool,

    /// How long the cores must stay idle
    #[arg(long = "for", value_name = "DURATION", default_value = "10s", value_parser = units::duration)]
    pub hold: Duration,

    #[command(flatten)]
    pub common: Common,
}

#[derive(Args)]
pub struct IdleArgs {
    /// The busy share every CPU stays below
    #[arg(long, value_name = "PERCENT", default_value = "10%", value_parser = units::percent)]
    pub below: f64,

    /// How long every CPU must stay idle
    #[arg(long = "for", value_name = "DURATION", default_value = "10s", value_parser = units::duration)]
    pub hold: Duration,

    #[command(flatten)]
    pub common: Common,
}

#[derive(Args)]
#[command(group(ArgGroup::new("limit").required(true).args(["below", "above"])))]
pub struct CpuArgs {
    /// Wait for CPU use below this share, where 100% is every CPU busy
    #[arg(long, value_name = "PERCENT", value_parser = units::percent)]
    pub below: Option<f64>,

    /// Wait for CPU use above this share
    #[arg(long, value_name = "PERCENT", value_parser = units::percent)]
    pub above: Option<f64>,

    /// Measure only these CPUs, as in 2 or 0-3,8
    #[arg(long, value_name = "LIST", value_parser = units::cpu_set)]
    pub cpus: Option<units::CpuSet>,

    /// How long CPU use must stay there
    #[arg(long = "for", value_name = "DURATION", default_value = "10s", value_parser = units::duration)]
    pub hold: Duration,

    /// Compare the average over this long, rather than every check during --for
    #[arg(long, value_name = "DURATION", conflicts_with = "hold", value_parser = units::duration)]
    pub average: Option<Duration>,

    #[command(flatten)]
    pub common: Common,
}

#[derive(Args)]
#[command(group(ArgGroup::new("limit").required(true).args([
    "used_below", "used_above", "available_below", "available_above"
])))]
pub struct MemArgs {
    /// Wait for used memory below this share of the total or this size, as in 50% or 8GiB
    #[arg(long, value_name = "AMOUNT", value_parser = units::amount)]
    pub used_below: Option<Amount>,

    /// Wait for used memory above this
    #[arg(long, value_name = "AMOUNT", value_parser = units::amount)]
    pub used_above: Option<Amount>,

    /// Wait for available memory below this
    #[arg(long, value_name = "AMOUNT", value_parser = units::amount)]
    pub available_below: Option<Amount>,

    /// Wait for available memory above this
    #[arg(long, value_name = "AMOUNT", value_parser = units::amount)]
    pub available_above: Option<Amount>,

    /// How long memory must stay there
    #[arg(long = "for", value_name = "DURATION", default_value = "10s", value_parser = units::duration)]
    pub hold: Duration,

    #[command(flatten)]
    pub common: Common,
}

#[derive(Args)]
#[command(group(ArgGroup::new("limit").required(true).args(["below", "above"])))]
pub struct GpuArgs {
    /// Wait for the use of every GPU below this share
    #[arg(long, value_name = "PERCENT", value_parser = units::percent)]
    pub below: Option<f64>,

    /// Wait for the use of any GPU above this share
    #[arg(long, value_name = "PERCENT", value_parser = units::percent)]
    pub above: Option<f64>,

    /// Measure only GPUs whose name matches this regular expression, as in RTX
    #[arg(long, value_name = "PATTERN")]
    pub name: Option<String>,

    /// How long GPU use must stay there
    #[arg(long = "for", value_name = "DURATION", default_value = "10s", value_parser = units::duration)]
    pub hold: Duration,

    /// Compare the average over this long, rather than every check during --for
    #[arg(long, value_name = "DURATION", conflicts_with = "hold", value_parser = units::duration)]
    pub average: Option<Duration>,

    #[command(flatten)]
    pub common: Common,
}

#[derive(Args)]
#[command(group(ArgGroup::new("limit").required(true).args(["available_below", "available_above"])))]
pub struct DiskArgs {
    /// A path on the disk, such as its mount point or a folder on it
    #[arg(default_value = ".")]
    pub path: String,

    /// Wait for available space below this share of the disk or this size, as in 10% or 20GiB
    #[arg(long, value_name = "AMOUNT", value_parser = units::amount)]
    pub available_below: Option<Amount>,

    /// Wait for available space above this
    #[arg(long, value_name = "AMOUNT", value_parser = units::amount)]
    pub available_above: Option<Amount>,

    /// How long the space must stay there
    #[arg(long = "for", value_name = "DURATION", default_value = "10s", value_parser = units::duration)]
    pub hold: Duration,

    #[command(flatten)]
    pub common: Common,
}

#[derive(Args)]
#[command(group(ArgGroup::new("limit").required(true).args(["below", "above"])))]
pub struct BatteryArgs {
    /// Wait for less charge than this share of a full battery
    #[arg(long, value_name = "PERCENT", value_parser = units::percent)]
    pub below: Option<f64>,

    /// Wait for more charge than this share
    #[arg(long, value_name = "PERCENT", value_parser = units::percent)]
    pub above: Option<f64>,

    /// How long the charge must stay there
    #[arg(long = "for", value_name = "DURATION", default_value = "10s", value_parser = units::duration)]
    pub hold: Duration,

    #[command(flatten)]
    pub common: Common,
}

#[derive(Args)]
#[command(group(ArgGroup::new("limit").required(true).args(["below", "above"])))]
pub struct PowerArgs {
    /// Wait for the whole machine to draw less than this, as in 100W
    #[arg(long, value_name = "WATTS", value_parser = units::watts)]
    pub below: Option<f64>,

    /// Wait for it to draw more than this
    #[arg(long, value_name = "WATTS", value_parser = units::watts)]
    pub above: Option<f64>,

    /// How long the draw must stay there
    #[arg(long = "for", value_name = "DURATION", default_value = "10s", value_parser = units::duration)]
    pub hold: Duration,

    #[command(flatten)]
    pub common: Common,
}

#[derive(Args)]
pub struct PrintArgs {
    /// Print the disk holding this path, rather than every disk
    pub path: Option<String>,

    /// How long to measure CPU and GPU use over
    #[arg(long, value_name = "DURATION", default_value = "1s", value_parser = units::duration)]
    pub interval: Duration,

    /// Print another machine's numbers, through ssh or the command in WAIT_ARRIBA_REMOTE, or a
    /// Fly.io sprite's as sprite:NAME
    #[arg(long, value_name = "HOST")]
    pub on: Option<String>,

    /// Print one raw reading as JSON, as a check from another machine reads it
    #[arg(long, hide = true)]
    pub raw: bool,

    /// What the raw reading answers, as hexadecimal JSON
    #[arg(long, hide = true, requires = "raw")]
    pub probe: Option<String>,
}

#[derive(Args)]
pub struct UpgradeArgs {
    /// Only report whether a newer release is out
    #[arg(long)]
    pub check: bool,
}
