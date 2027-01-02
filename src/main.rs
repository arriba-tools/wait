mod cli;
mod conditions;
mod docker;
mod exec;
mod http;
mod os;
mod output;
mod print;
mod probe;
mod remote;
mod skill;
mod stats;
mod units;
mod upgrade;
mod wait;

use anyhow::{Result, bail};
use clap::error::ErrorKind;
use clap::{CommandFactory, Parser};
use serde_json::json;
use std::ffi::OsString;
use std::io::{IsTerminal, Write};
use std::process::ExitCode;
use std::time::Duration;

use cli::{Cli, Command, Common};
use conditions as cond;
use http::HttpQuery;
use probe::{ProcQuery, UnitQuery};
use units::{cpus_mask, cpus_text, duration_text};
use wait::{Condition, Ended, Guards, Limits, Local, Misses, Source, SystemClock};

/// What a command line asks for.
enum Asked {
    Command(Box<Cli>),
    /// The words after `--skill`, and whether `--json` came with them.
    Skill(Vec<String>, bool),
}

/// Parse a command line, on which `--skill` stands in for the command.
fn parse(argv: impl IntoIterator<Item = OsString>) -> Result<Asked, clap::Error> {
    let argv: Vec<OsString> = argv.into_iter().collect();
    match Cli::try_parse_from(&argv) {
        Ok(cli) if cli.skill.is_none() => Ok(Asked::Command(Box::new(cli))),
        Ok(_) => Err(Cli::command().error(
            ErrorKind::ArgumentConflict,
            "--skill cannot be used with a command",
        )),
        // Clap requires a command, so --skill is read from a parse that requires none.
        Err(e) if e.kind() == ErrorKind::MissingSubcommand => {
            let lenient = Cli::command().subcommand_required(false);
            match lenient.try_get_matches_from(&argv) {
                Ok(found) if found.contains_id("skill") => {
                    let request = found.get_many::<String>("skill");
                    Ok(Asked::Skill(
                        request.unwrap_or_default().cloned().collect(),
                        found.get_flag("json"),
                    ))
                }
                _ => Err(e),
            }
        }
        Err(e) => Err(e),
    }
}

fn main() -> ExitCode {
    // Exit quietly when stdout closes early, as when piped into head, instead of panicking.
    #[cfg(unix)]
    unsafe {
        libc::signal(libc::SIGPIPE, libc::SIG_DFL);
    }

    let result = match parse(std::env::args_os()) {
        Ok(Asked::Command(cli)) => run(*cli),
        Ok(Asked::Skill(request, json)) => skill::run(&request, json).map(|()| ExitCode::SUCCESS),
        Err(e) => e.exit(),
    };
    result.unwrap_or_else(|e| {
        eprintln!("error: {e:#}");
        ExitCode::FAILURE
    })
}

fn run(cli: Cli) -> Result<ExitCode> {
    let (condition, common): (Box<dyn Condition>, Common) = match cli.command {
        Command::Print(args) => return print::run(&args, cli.json).map(|()| ExitCode::SUCCESS),
        Command::Upgrade(args) => return upgrade::run(&args, cli.json).map(|()| ExitCode::SUCCESS),
        Command::Log(a) => (
            Box::new(cond::Log::new(a.file, a.pattern, a.count, a.existing)),
            a.common,
        ),
        Command::File(a) => (Box::new(cond::File::new(a.path, a.gone, a.hold)), a.common),
        Command::Pid(a) => {
            let me = std::process::id();
            // A shell may exec its last command, so its $$ can be wait-arriba's own ID.
            if a.common.on.is_none() && a.pids.contains(&me) {
                Cli::command()
                    .error(
                        ErrorKind::ValueValidation,
                        format!("{me} is wait-arriba itself, which cannot wait for its own exit"),
                    )
                    .exit();
            }
            (
                Box::new(cond::Pids {
                    pids: a.pids,
                    any: a.any,
                }),
                a.common,
            )
        }
        Command::Proc(a) => {
            let query = ProcQuery {
                pattern: a.pattern,
                full: a.common.full,
            };
            (
                Box::new(cond::Procs::new(query, a.started, a.hold)),
                a.common,
            )
        }
        Command::Unit(a) => {
            let query = UnitQuery {
                name: a.unit,
                system: a.common.system,
            };
            (Box::new(cond::Unit::new(query)), a.common)
        }
        Command::Docker(a) => {
            let want = match (a.started, a.healthy) {
                (true, _) => cond::Want::Started,
                (_, true) => cond::Want::Healthy,
                _ => cond::Want::Stopped,
            };
            (
                Box::new(cond::Containers::new(a.containers, want)),
                a.common,
            )
        }
        Command::Http(a) => {
            let query = HttpQuery {
                url: a.url,
                headers: a.header,
                data: a.data,
                statuses: a.status,
                body: a.changed || a.pattern.is_some(),
                pattern: a.pattern,
            };
            let mut http = cond::Http::new(query);
            (http.changed, http.gone, http.need) = (a.changed, a.gone, a.hold);
            (Box::new(http), a.common)
        }
        Command::Cores(a) => {
            let among = a.cpus.map(|set| set.0);
            let cores = cond::Cores::new(a.count, a.below, among, a.pcore, a.hold);
            (Box::new(cores), a.common)
        }
        Command::Idle(a) => (Box::new(cond::Idle::new(a.below, a.hold)), a.common),
        Command::Cpu(a) => {
            let (above, limit) = match (a.below, a.above) {
                (Some(below), _) => (false, below),
                (_, Some(above)) => (true, above),
                _ => unreachable!("clap requires --below or --above"),
            };
            let cpus = a.cpus.map(|set| set.0);
            (
                Box::new(cond::Cpu::new(above, limit, cpus, a.hold).averaged(a.average)),
                a.common,
            )
        }
        Command::Mem(a) => {
            let (used, above, limit) = match (
                a.used_below,
                a.used_above,
                a.available_below,
                a.available_above,
            ) {
                (Some(limit), ..) => (true, false, limit),
                (_, Some(limit), ..) => (true, true, limit),
                (_, _, Some(limit), _) => (false, false, limit),
                (.., Some(limit)) => (false, true, limit),
                _ => unreachable!("clap requires one memory threshold"),
            };
            (
                Box::new(cond::Mem::new(used, above, limit, a.hold)),
                a.common,
            )
        }
        Command::Gpu(a) => {
            let (above, limit) = match (a.below, a.above) {
                (Some(below), _) => (false, below),
                (_, Some(above)) => (true, above),
                _ => unreachable!("clap requires --below or --above"),
            };
            (
                Box::new(cond::Gpu::new(above, limit, a.name, a.hold)?.averaged(a.average)),
                a.common,
            )
        }
        Command::Disk(a) => {
            let (above, limit) = match (a.available_below, a.available_above) {
                (Some(below), _) => (false, below),
                (_, Some(above)) => (true, above),
                _ => unreachable!("clap requires --available-below or --available-above"),
            };
            (
                Box::new(cond::Disk::new(a.path, above, limit, a.hold)),
                a.common,
            )
        }
        Command::Battery(a) => {
            let (above, limit) = match (a.below, a.above) {
                (Some(below), _) => (false, below),
                (_, Some(above)) => (true, above),
                _ => unreachable!("clap requires --below or --above"),
            };
            (Box::new(cond::Battery::new(above, limit, a.hold)), a.common)
        }
        Command::Power(a) => {
            let (above, limit) = match (a.below, a.above) {
                (Some(below), _) => (false, below),
                (_, Some(above)) => (true, above),
                _ => unreachable!("clap requires --below or --above"),
            };
            (Box::new(cond::Power::new(above, limit, a.hold)), a.common)
        }
    };
    waiting(condition, common, cli.json)
}

/// The words in a command that wait-arriba fills in.
const PLACEHOLDERS: [&str; 2] = ["{cpus}", "{mask}"];

fn waiting(mut condition: Box<dyn Condition>, common: Common, json: bool) -> Result<ExitCode> {
    let fills = |word: &String| PLACEHOLDERS.iter().any(|p| word.contains(p));
    if !condition.picks_cpus() && common.then.iter().any(fills) {
        bail!("Only cores fills in {{cpus}} and {{mask}}");
    }
    let guards = Guards {
        pids: common.while_pid.clone(),
        procs: common
            .while_proc
            .iter()
            .map(|pattern| ProcQuery {
                pattern: pattern.clone(),
                full: common.full,
            })
            .collect(),
        units: common
            .while_unit
            .iter()
            .map(|name| UnitQuery {
                name: name.clone(),
                system: common.system,
            })
            .collect(),
    };
    let mut source: Box<dyn Source> = match &common.on {
        Some(host) => Box::new(remote::Remote::new(host)?),
        None => Box::new(Local::default()),
    };
    let limits = Limits {
        interval: common.interval.unwrap_or(match common.on {
            Some(_) => Duration::from_secs(10),
            None => condition.interval(),
        }),
        timeout: common.timeout,
        misses: common.on.as_ref().map(|_| match common.misses {
            Some(count) => Misses::Count(count.max(1)),
            None => Misses::For(common.unanswered_for),
        }),
    };

    let mut what = condition.describe();
    if let Some(while_text) = guards.describe() {
        what += &format!(" {while_text}");
    }
    if let Some(host) = &common.on {
        what += &format!(" on {host}");
    }
    eprintln!("Waiting for {what}");

    // A terminal shows the latest status on one line, rewritten in place.
    let live = std::io::stderr().is_terminal();
    let mut show = |status: &str| {
        if live {
            eprint!("\r\x1b[2K  {status}");
        }
    };
    let clock = SystemClock::start();
    let ended = wait::run(
        condition.as_mut(),
        &guards,
        source.as_mut(),
        &clock,
        &limits,
        &mut show,
    )?;
    if live {
        eprint!("\r\x1b[2K");
    }
    let waited = wait::Clock::now(&clock);
    // The command after `--` replaces this process, which would skip the source's cleanup.
    drop(source);
    finish(ended, &common, waited, json)
}

fn finish(ended: Ended, common: &Common, waited: Duration, json: bool) -> Result<ExitCode> {
    let after = format!("after {} at {}", duration_text(waited), units::clock_text());
    let (kind, code, summary, outcome) = match ended {
        Ended::Met(outcome) => (
            "met",
            0,
            format!("{}, {after}", outcome.summary),
            Some(outcome),
        ),
        Ended::TimedOut(status) => (
            "timeout",
            3,
            format!("Timed out {after}, with {status}"),
            None,
        ),
        Ended::Unreachable(error) => (
            "unreachable",
            4,
            format!(
                "No answer from {} {}, {after}: {error}",
                common.on.as_deref().unwrap_or("the machine"),
                match common.misses {
                    Some(count) => format!("in {count} checks in a row"),
                    None => format!("for {}", duration_text(common.unanswered_for)),
                }
            ),
            None,
        ),
        Ended::Stopped(what) => (
            "stopped",
            5,
            format!("Stopped because {what}, {after}"),
            None,
        ),
    };
    let cpus = outcome.as_ref().map(|o| o.cpus.clone()).unwrap_or_default();
    if json {
        let mut doc = json!({
            "ended": kind,
            "summary": summary,
            "waited_seconds": waited.as_secs_f64(),
            "on": common.on,
        });
        if let Some(outcome) = &outcome {
            if !outcome.cpus.is_empty() {
                doc["cpus"] = json!(outcome.cpus);
                doc["mask"] = json!(cpus_mask(&outcome.cpus));
            }
            if !outcome.lines.is_empty() {
                doc["lines"] = json!(outcome.lines);
            }
            doc["detail"] = outcome.detail.clone();
        }
        output::print_json(&doc)?;
    } else {
        println!("{summary}");
        for line in outcome.iter().flat_map(|o| &o.lines) {
            println!("  {line}");
        }
    }
    if code != 0 || common.then.is_empty() {
        return Ok(ExitCode::from(code));
    }
    std::io::stdout().flush()?;
    let argv: Vec<String> = common
        .then
        .iter()
        .map(|word| {
            word.replace("{cpus}", &cpus_text(&cpus))
                .replace("{mask}", &cpus_mask(&cpus))
        })
        .collect();
    Ok(then(&argv))
}

/// Run the command given after --, whose status becomes wait-arriba's. On Unix it replaces
/// wait-arriba, so signals reach it directly.
fn then(argv: &[String]) -> ExitCode {
    let mut command = std::process::Command::new(&argv[0]);
    command.args(&argv[1..]);
    #[cfg(unix)]
    let error = std::os::unix::process::CommandExt::exec(&mut command);
    #[cfg(not(unix))]
    let error = match command.status() {
        // Windows statuses are 32 bits wide, more than ExitCode carries.
        Ok(status) => std::process::exit(status.code().unwrap_or(1)),
        Err(e) => e,
    };
    eprintln!("error: Failed to run {}: {error}", argv[0]);
    // The statuses a shell gives a command it cannot find or cannot run.
    match error.kind() {
        std::io::ErrorKind::NotFound => ExitCode::from(127),
        _ => ExitCode::from(126),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn argv(line: &str) -> Vec<OsString> {
        remote::split_words(line)
            .unwrap()
            .into_iter()
            .map(OsString::from)
            .collect()
    }

    /// Each `wait-arriba` invocation a skill shows, from its code blocks and its tables.
    fn invocations(text: &str) -> Vec<String> {
        let mut found = Vec::new();
        // A backslash continues a command on the next line.
        for line in text.replace("\\\n", "").lines() {
            let spans: Vec<&str> = if line.starts_with("wait-arriba ") {
                // A trailing comment, a pipe, or a chained command is not part of it.
                let end = ["  #", " |", " &&", " ||", "; "]
                    .iter()
                    .filter_map(|cut| line.find(cut))
                    .min()
                    .unwrap_or(line.len());
                vec![line[..end].trim_end()]
            } else if line.starts_with('|') {
                line.split('`').skip(1).step_by(2).collect()
            } else {
                Vec::new()
            };
            for span in spans {
                if let Some(at) = span.find("wait-arriba ") {
                    found.push(span[at..].to_string());
                }
            }
        }
        found
    }

    #[test]
    fn the_skills_show_only_commands_that_parse() {
        let mut total = 0;
        for skill in skill::SKILLS {
            let shown = invocations(skill.text);
            assert!(!shown.is_empty(), "{} shows no command", skill.id);
            total += shown.len();
            for line in shown {
                match parse(argv(&line)) {
                    Ok(Asked::Command(_)) => {}
                    // A request must also name a skill that exists.
                    Ok(Asked::Skill(request, json)) => {
                        if let Err(e) = skill::render(&request, json) {
                            panic!("{line}\n{e}");
                        }
                    }
                    Err(e) => panic!("{line}\n{e}"),
                }
            }
        }
        // Every code block contributes.
        assert!(total > 20, "found only {total}");
    }

    #[test]
    fn a_continued_or_chained_command_is_one_invocation() {
        let text = "wait-arriba log run.log -p done \\\n  --timeout 1h\n\
                    wait-arriba idle --for 1m && ./bench\n\
                    wait-arriba print --json | jq .cpu  # busy share\n";
        assert_eq!(
            invocations(text),
            [
                "wait-arriba log run.log -p done   --timeout 1h",
                "wait-arriba idle --for 1m",
                "wait-arriba print --json"
            ]
        );
    }

    #[test]
    fn skill_stands_in_for_the_command() {
        let asked = |line: &str| parse(argv(line));
        let request = |line: &str| match asked(line) {
            Ok(Asked::Skill(request, json)) => (request.join(" "), json),
            Ok(Asked::Command(_)) => panic!("{line} parsed as a command"),
            Err(e) => panic!("{line}\n{e}"),
        };
        assert_eq!(request("wait-arriba --skill"), (String::new(), false));
        assert_eq!(
            request("wait-arriba --skill list --json"),
            ("list".into(), true)
        );
        assert_eq!(
            request("wait-arriba --skill export wait-arriba"),
            ("export wait-arriba".into(), false)
        );
        let kind = |line: &str| asked(line).err().map(|e| e.kind());
        assert_eq!(
            kind("wait-arriba --json"),
            Some(ErrorKind::MissingSubcommand)
        );
        assert_eq!(
            kind("wait-arriba --skill show wait-arriba idle"),
            Some(ErrorKind::ArgumentConflict)
        );
    }

    #[test]
    fn the_command_after_two_dashes_is_kept_whole() {
        let Ok(Asked::Command(cli)) = parse(argv(
            "wait-arriba cores -n 2 -- taskset -c {cpus} ./bench --fast",
        )) else {
            panic!("did not parse");
        };
        let Command::Cores(args) = cli.command else {
            panic!("not cores")
        };
        assert_eq!(args.count, 2);
        assert_eq!(
            args.common.then,
            ["taskset", "-c", "{cpus}", "./bench", "--fast"]
        );
    }

    #[test]
    fn thresholds_and_pids_are_checked_as_they_are_parsed() {
        let kind = |line: &str| parse(argv(line)).err().map(|e| e.kind());
        assert_eq!(
            kind("wait-arriba cpu --for 5s"),
            Some(ErrorKind::MissingRequiredArgument)
        );
        assert_eq!(
            kind("wait-arriba cpu --below 5% --above 9%"),
            Some(ErrorKind::ArgumentConflict)
        );
        assert_eq!(
            kind("wait-arriba mem --used-below 50% --available-above 8G"),
            Some(ErrorKind::ArgumentConflict)
        );
        assert_eq!(
            kind("wait-arriba gpu --name RTX"),
            Some(ErrorKind::MissingRequiredArgument)
        );
        assert_eq!(
            kind("wait-arriba disk /data"),
            Some(ErrorKind::MissingRequiredArgument)
        );
        assert!(kind("wait-arriba disk --available-below 10%").is_none());
        assert_eq!(
            kind("wait-arriba battery"),
            Some(ErrorKind::MissingRequiredArgument)
        );
        assert!(kind("wait-arriba battery --below 20%").is_none());
        assert_eq!(
            kind("wait-arriba power"),
            Some(ErrorKind::MissingRequiredArgument)
        );
        assert!(kind("wait-arriba power --below 100W --for 30s").is_none());
        for wrong in ["10%", "W", "-5", "inf", "1kWh"] {
            assert_eq!(
                kind(&format!("wait-arriba power --above={wrong}")),
                Some(ErrorKind::ValueValidation)
            );
        }
        assert_eq!(kind("wait-arriba pid 0"), Some(ErrorKind::ValueValidation));
        assert_eq!(
            kind("wait-arriba pid 4294967294"),
            Some(ErrorKind::ValueValidation)
        );
        assert_eq!(
            kind("wait-arriba idle --below 120%"),
            Some(ErrorKind::ValueValidation)
        );
        assert!(kind("wait-arriba pid 42 --while-pid 7 --timeout 1h30m").is_none());
        assert!(kind("wait-arriba log run.log --match done").is_none());
    }
}
