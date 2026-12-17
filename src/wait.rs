//! The loop every wait shares: check, judge the condition and the guards, pause, and check again,
//! until the condition holds, a guard ends, or the time runs out.

use anyhow::Result;
use serde_json::Value;
use std::time::{Duration, Instant};

use crate::os;
use crate::probe::{self, Probes, ProcQuery, Snapshot, UnitQuery};

/// Elapsed time since the wait began, and pauses.
pub trait Clock {
    fn now(&self) -> Duration;
    fn sleep(&self, d: Duration);
}

pub struct SystemClock(Instant);

impl SystemClock {
    pub fn start() -> SystemClock {
        SystemClock(Instant::now())
    }
}

impl Clock for SystemClock {
    fn now(&self) -> Duration {
        self.0.elapsed()
    }

    fn sleep(&self, d: Duration) {
        std::thread::sleep(d);
    }
}

/// Where checks are answered: this machine or another one.
pub trait Source {
    fn take(&mut self, probes: &Probes) -> Result<Snapshot>;

    /// Pause before the next check.
    fn pause(&mut self, d: Duration, clock: &dyn Clock) {
        clock.sleep(d);
    }
}

/// This machine, where a pause ends early when a watched process exits.
#[derive(Default)]
pub struct Local {
    watch: Option<(Vec<u32>, os::PidWatch)>,
    /// Processes the kernel reported exiting, which may look alive for a moment longer.
    exited: Vec<u32>,
}

impl Source for Local {
    fn take(&mut self, probes: &Probes) -> Result<Snapshot> {
        let watched = self.watch.as_ref().map(|(pids, _)| pids);
        if !probes.pids.is_empty() && watched != Some(&probes.pids) {
            self.watch = Some((probes.pids.clone(), os::PidWatch::new(&probes.pids)?));
        }
        let mut snapshot = probe::take(probes)?;
        snapshot.alive.retain(|pid| !self.exited.contains(pid));
        Ok(snapshot)
    }

    fn pause(&mut self, d: Duration, clock: &dyn Clock) {
        let woke = match &mut self.watch {
            Some((_, watch)) => watch.wait(d).ok(),
            None => None,
        };
        match woke {
            Some(exited) => self.exited.extend(exited),
            None => clock.sleep(d),
        }
    }
}

/// The span a check covers: from the check before it, or from itself when it is the first.
#[derive(Clone, Copy, Debug)]
pub struct Span {
    pub from: Duration,
    pub to: Duration,
}

/// How a wait ended as asked.
#[derive(Debug, Default)]
pub struct Outcome {
    pub summary: String,
    /// The CPUs a cores wait picked, for {cpus} and {mask}.
    pub cpus: Vec<usize>,
    /// The log lines that ended a log wait.
    pub lines: Vec<String>,
    pub detail: Value,
}

pub enum Step {
    Waiting(String),
    Met(Outcome),
}

/// What a wait is for.
pub trait Condition {
    /// What is being waited for, after "Waiting for".
    fn describe(&self) -> String;
    fn probes(&self) -> Probes;
    /// Judge a check, given the one before it.
    fn step(&mut self, before: Option<&Snapshot>, now: &Snapshot, span: Span) -> Result<Step>;
    /// Whether the outcome names CPUs for {cpus} and {mask}.
    fn picks_cpus(&self) -> bool {
        false
    }
}

/// What must keep running while a wait goes on. A wait ends early once any of it stops.
#[derive(Default)]
pub struct Guards {
    pub pids: Vec<u32>,
    pub procs: Vec<ProcQuery>,
    pub units: Vec<UnitQuery>,
}

impl Guards {
    fn add_to(&self, probes: &mut Probes) {
        for &pid in &self.pids {
            if !probes.pids.contains(&pid) {
                probes.pids.push(pid);
            }
        }
        for query in &self.procs {
            if !probes.procs.contains(query) {
                probes.procs.push(query.clone());
            }
        }
        for query in &self.units {
            if !probes.units.contains(query) {
                probes.units.push(query.clone());
            }
        }
    }

    /// What stopped, if anything did.
    fn ended(&self, snapshot: &Snapshot) -> Option<String> {
        if let Some(pid) = self.pids.iter().find(|pid| !snapshot.alive.contains(pid)) {
            return Some(format!("process {pid} exited"));
        }
        if let Some(query) = self.procs.iter().find(|q| snapshot.procs_of(q).is_empty()) {
            return Some(format!("no process matches '{}'", query.pattern));
        }
        self.units.iter().find_map(|query| {
            let state = snapshot.unit_of(query)?;
            (!state.running()).then(|| format!("unit {} is {}", query.name, state.describe()))
        })
    }

    /// The guards as people read them, as in `while process 42 runs`.
    pub fn describe(&self) -> Option<String> {
        let mut parts: Vec<String> = Vec::new();
        parts.extend(self.pids.iter().map(|pid| format!("process {pid}")));
        parts.extend(self.procs.iter().map(|q| format!("'{}'", q.pattern)));
        parts.extend(self.units.iter().map(|q| format!("unit {}", q.name)));
        match parts.len() {
            0 => None,
            1 => Some(format!("while {} runs", parts[0])),
            _ => Some(format!("while {} run", parts.join(" and "))),
        }
    }
}

pub struct Limits {
    pub interval: Duration,
    pub timeout: Option<Duration>,
    /// How many failed checks in a row end the wait, for another machine. Without it, the first
    /// failure is an error.
    pub misses: Option<u32>,
}

#[derive(Debug)]
pub enum Ended {
    Met(Outcome),
    /// The timeout passed, with the last status.
    TimedOut(String),
    /// The other machine stopped answering, with the last error.
    Unreachable(String),
    /// A guard stopped first, with what stopped.
    Stopped(String),
}

/// Check until the wait ends, passing each status to `show`.
pub fn run(
    condition: &mut dyn Condition,
    guards: &Guards,
    source: &mut dyn Source,
    clock: &dyn Clock,
    limits: &Limits,
    show: &mut dyn FnMut(&str),
) -> Result<Ended> {
    let mut before: Option<(Snapshot, Duration)> = None;
    let mut misses = 0;
    let mut status = String::from("starting");
    loop {
        let mut probes = condition.probes();
        guards.add_to(&mut probes);
        match source.take(&probes) {
            Ok(snapshot) => {
                misses = 0;
                let now = clock.now();
                let span = Span {
                    from: before.as_ref().map_or(now, |(_, at)| *at),
                    to: now,
                };
                let previous = before.as_ref().map(|(snapshot, _)| snapshot);
                // The condition is judged first, so a log line a process wrote as it exited wins.
                match condition.step(previous, &snapshot, span)? {
                    Step::Met(outcome) => return Ok(Ended::Met(outcome)),
                    Step::Waiting(text) => status = text,
                }
                if let Some(stopped) = guards.ended(&snapshot) {
                    return Ok(Ended::Stopped(stopped));
                }
                show(&status);
                before = Some((snapshot, now));
            }
            Err(e) => match limits.misses {
                Some(max) => {
                    misses += 1;
                    if misses >= max {
                        return Ok(Ended::Unreachable(format!("{e:#}")));
                    }
                    show(&format!("no answer, {misses} of {max}: {e:#}"));
                }
                None => return Err(e),
            },
        }
        let waited = clock.now();
        let pause = match limits.timeout {
            Some(timeout) if waited >= timeout => return Ok(Ended::TimedOut(status)),
            Some(timeout) => limits.interval.min(timeout - waited),
            None => limits.interval,
        };
        source.pause(pause, clock);
    }
}

#[cfg(test)]
pub mod testing {
    //! A fake clock and a scripted source, for driving waits without waiting.

    use super::*;
    use std::cell::Cell;
    use std::collections::VecDeque;

    #[derive(Default)]
    pub struct FakeClock(Cell<Duration>);

    impl Clock for FakeClock {
        fn now(&self) -> Duration {
            self.0.get()
        }

        fn sleep(&self, d: Duration) {
            self.0.set(self.0.get() + d);
        }
    }

    /// Answers each check with the next snapshot, or an error where the script has none. The
    /// last snapshot repeats once the script runs out.
    pub struct Script {
        pub answers: VecDeque<Option<Snapshot>>,
        pub asked: Vec<Probes>,
    }

    impl Script {
        pub fn new(answers: impl IntoIterator<Item = Option<Snapshot>>) -> Script {
            Script {
                answers: answers.into_iter().collect(),
                asked: Vec::new(),
            }
        }
    }

    impl Source for Script {
        fn take(&mut self, probes: &Probes) -> Result<Snapshot> {
            self.asked.push(probes.clone());
            let answer = match self.answers.len() {
                1 => self.answers[0].clone(),
                _ => self.answers.pop_front().flatten(),
            };
            answer.ok_or_else(|| anyhow::anyhow!("no route to host"))
        }
    }

    /// Run a wait checking every second.
    pub fn drive(
        condition: &mut dyn Condition,
        guards: &Guards,
        script: &mut Script,
        timeout: Option<u64>,
        misses: Option<u32>,
    ) -> (Ended, Duration) {
        let clock = FakeClock::default();
        let limits = Limits {
            interval: Duration::from_secs(1),
            timeout: timeout.map(Duration::from_secs),
            misses,
        };
        let ended = run(condition, guards, script, &clock, &limits, &mut |_| {}).unwrap();
        (ended, clock.now())
    }
}

#[cfg(test)]
mod tests {
    use super::testing::*;
    use super::*;

    /// Met at the check numbered `at`, counting from 0.
    struct MetAt {
        at: usize,
        seen: usize,
    }

    impl Condition for MetAt {
        fn describe(&self) -> String {
            "a test".into()
        }

        fn probes(&self) -> Probes {
            Probes::default()
        }

        fn step(&mut self, _: Option<&Snapshot>, _: &Snapshot, _: Span) -> Result<Step> {
            self.seen += 1;
            Ok(match self.seen > self.at {
                true => Step::Met(Outcome::default()),
                false => Step::Waiting(format!("check {}", self.seen)),
            })
        }
    }

    fn never() -> MetAt {
        MetAt {
            at: usize::MAX,
            seen: 0,
        }
    }

    #[test]
    fn a_met_condition_ends_the_wait_at_that_check() {
        let mut script = Script::new([Some(Snapshot::default())]);
        let (ended, waited) = drive(
            &mut MetAt { at: 3, seen: 0 },
            &Guards::default(),
            &mut script,
            None,
            None,
        );
        assert!(matches!(ended, Ended::Met(_)));
        assert_eq!(waited, Duration::from_secs(3));
    }

    #[test]
    fn the_timeout_ends_the_wait_after_one_last_check() {
        let mut script = Script::new([Some(Snapshot::default())]);
        let (ended, waited) = drive(&mut never(), &Guards::default(), &mut script, Some(5), None);
        assert!(matches!(ended, Ended::TimedOut(status) if status == "check 6"));
        assert_eq!(waited, Duration::from_secs(5));
    }

    #[test]
    fn misses_in_a_row_end_the_wait_and_an_answer_resets_them() {
        let ok = Some(Snapshot::default());
        let mut script = Script::new([ok.clone(), None, None, ok, None, None, None, None]);
        let (ended, waited) = drive(&mut never(), &Guards::default(), &mut script, None, Some(3));
        assert!(matches!(ended, Ended::Unreachable(e) if e == "no route to host"));
        assert_eq!(waited, Duration::from_secs(6));
    }

    #[test]
    fn without_misses_a_failed_check_is_an_error() {
        let mut script = Script::new([None, None]);
        let limits = Limits {
            interval: Duration::from_secs(1),
            timeout: None,
            misses: None,
        };
        let result = run(
            &mut never(),
            &Guards::default(),
            &mut script,
            &FakeClock::default(),
            &limits,
            &mut |_| {},
        );
        assert!(result.is_err());
    }

    #[test]
    fn a_guard_that_stops_ends_the_wait_unless_the_condition_held() {
        let guards = Guards {
            pids: vec![7],
            ..Guards::default()
        };
        let running = Snapshot {
            alive: vec![7],
            ..Snapshot::default()
        };
        let mut script = Script::new([
            Some(running.clone()),
            Some(running),
            Some(Snapshot::default()),
        ]);
        let (ended, _) = drive(&mut never(), &guards, &mut script, None, None);
        assert!(matches!(ended, Ended::Stopped(what) if what == "process 7 exited"));
        assert_eq!(script.asked[0].pids, [7]);

        // The condition holding at the same check wins.
        let mut script = Script::new([Some(Snapshot::default())]);
        let (ended, _) = drive(
            &mut MetAt { at: 0, seen: 0 },
            &guards,
            &mut script,
            None,
            None,
        );
        assert!(matches!(ended, Ended::Met(_)));
    }

    #[test]
    fn guards_describe_themselves() {
        let guards = Guards {
            pids: vec![42],
            procs: vec![ProcQuery {
                pattern: "solver".into(),
                full: false,
            }],
            ..Guards::default()
        };
        assert_eq!(
            guards.describe().unwrap(),
            "while process 42 and 'solver' run"
        );
        assert_eq!(Guards::default().describe(), None);
    }
}
