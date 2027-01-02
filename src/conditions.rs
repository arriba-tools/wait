//! What each wait command waits for.

use anyhow::{Context, Result, bail};
use regex::Regex;
use serde_json::json;
use std::collections::{HashMap, HashSet, VecDeque};
use std::time::Duration;

use crate::docker::{Container, ContainerState};
use crate::http::{Answer, HttpQuery, Reply, is_local};
use crate::probe::{LogQuery, Probes, ProcQuery, Snapshot, UnitQuery};
use crate::stats::{Core, Counters, Kind, Load, Usage, gpu_use};
use crate::units::{Amount, bytes_text, cpus_text, duration_text, share};
use crate::wait::{Condition, Outcome, Span, Step, pids_text};

/// How long a condition has held without a break.
#[derive(Default)]
struct Held {
    since: Option<Duration>,
}

impl Held {
    /// Note whether the condition held over `span`, and whether it has now held for `need`.
    fn note(&mut self, held: bool, span: Span, need: Duration) -> bool {
        if !held {
            self.since = None;
            return false;
        }
        let since = *self.since.get_or_insert(span.from);
        span.to.saturating_sub(since) >= need
    }

    /// Note a condition read at one moment, such as memory or a file.
    fn note_at(&mut self, held: bool, span: Span, need: Duration) -> bool {
        let moment = Span {
            from: span.to,
            to: span.to,
        };
        self.note(held, moment, need)
    }

    fn length(&self, now: Duration) -> Duration {
        self.since
            .map_or(Duration::ZERO, |since| now.saturating_sub(since))
    }
}

/// The average of a share over the time before now, in which bursts and lulls even out.
struct Average {
    over: Duration,
    /// When the first reading began.
    since: Option<Duration>,
    /// Shares, each with the span it was measured over, or with one moment as both ends.
    readings: VecDeque<(Span, f64)>,
}

impl Average {
    fn new(over: Duration) -> Average {
        Average {
            over,
            since: None,
            readings: VecDeque::new(),
        }
    }

    /// Add a share, and return the average with whether the readings reach back far enough yet.
    fn add(&mut self, share: f64, mut span: Span) -> (f64, bool) {
        if span.from < span.to
            && let Some((last, _)) = self.readings.back()
        {
            // Time in which nothing could be measured belongs to the next reading.
            span.from = last.to;
        }
        let since = *self.since.get_or_insert(span.from);
        self.readings.push_back((span, share));
        let start = span.to.saturating_sub(self.over);
        self.readings.retain(|(reading, _)| reading.to >= start);
        let weight = |reading: &Span| match reading.from < reading.to {
            true => (reading.to - reading.from.max(start)).as_secs_f64(),
            false => 1.0,
        };
        let total: f64 = self.readings.iter().map(|(span, _)| weight(span)).sum();
        let sum: f64 = self.readings.iter().map(|(s, x)| x * weight(s)).sum();
        let average = if total > 0.0 { sum / total } else { share };
        (average, span.to.saturating_sub(since) >= self.over)
    }
}

/// An amount to be above or below.
struct Threshold {
    above: bool,
    amount: Amount,
}

impl Threshold {
    fn holds(&self, value: f64) -> bool {
        match self.above {
            true => value > self.amount.limit(),
            false => value < self.amount.limit(),
        }
    }

    fn holds_for(&self, bytes: u64, total: u64) -> bool {
        self.holds(self.amount.measure(bytes, total))
    }
}

impl std::fmt::Display for Threshold {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        let side = match self.above {
            true => "above",
            false => "below",
        };
        write!(f, "{side} {}", self.amount)
    }
}

/// ` for 10s`, or nothing when the condition need only hold once.
fn for_text(need: Duration) -> String {
    match need.is_zero() {
        true => String::new(),
        false => format!(" for {}", duration_text(need)),
    }
}

fn time_text(need: Duration, average: Option<Duration>) -> String {
    match average {
        Some(over) => format!(" on average over {}", duration_text(over)),
        None => for_text(need),
    }
}

fn pct(value: f64) -> String {
    format!("{value:.1}%")
}

/// The counters of a check and the one before it, or None at the first check.
fn counters<'a>(
    before: Option<&'a Snapshot>,
    now: &'a Snapshot,
) -> Result<Option<(&'a Counters, &'a Counters)>> {
    let Some(after) = now.counters.as_ref() else {
        bail!("The check returned no CPU counters");
    };
    Ok(before.and_then(|b| b.counters.as_ref()).map(|b| (b, after)))
}

fn pid_list(pids: &[u32]) -> String {
    pids.iter()
        .map(u32::to_string)
        .collect::<Vec<_>>()
        .join(", ")
}

pub struct Pids {
    pub pids: Vec<u32>,
    pub any: bool,
}

impl Condition for Pids {
    fn describe(&self) -> String {
        match (self.pids.len(), self.any) {
            (1, _) => format!("process {} to exit", self.pids[0]),
            (_, true) => format!("any of processes {} to exit", pid_list(&self.pids)),
            (_, false) => format!("processes {} to exit", pid_list(&self.pids)),
        }
    }

    fn probes(&self) -> Probes {
        Probes {
            pids: self.pids.clone(),
            ..Probes::default()
        }
    }

    fn lost(&self, before: &Snapshot, _: &Snapshot) -> Option<String> {
        let ran = self.pids.iter().filter(|pid| before.alive.contains(pid));
        Some(pids_text(&ran.copied().collect::<Vec<_>>()))
    }

    fn step(&mut self, _: Option<&Snapshot>, now: &Snapshot, _: Span) -> Result<Step> {
        let (running, exited): (Vec<u32>, Vec<u32>) =
            self.pids.iter().partition(|pid| now.alive.contains(pid));
        let done = match self.any {
            true => !exited.is_empty(),
            false => running.is_empty(),
        };
        if !done {
            return Ok(Step::Waiting(format!(
                "{} of {} running",
                running.len(),
                self.pids.len()
            )));
        }
        let summary = match exited.len() {
            1 => format!("Process {} exited", exited[0]),
            _ => format!("Processes {} exited", pid_list(&exited)),
        };
        Ok(Step::Met(Outcome {
            summary,
            detail: json!({ "exited": exited, "running": running }),
            ..Outcome::default()
        }))
    }
}

pub struct Procs {
    pub query: ProcQuery,
    pub started: bool,
    pub need: Duration,
    held: Held,
    /// Whether any process matched so far.
    seen: bool,
}

impl Procs {
    pub fn new(query: ProcQuery, started: bool, need: Duration) -> Procs {
        Procs {
            query,
            started,
            need,
            held: Held::default(),
            seen: false,
        }
    }
}

impl Condition for Procs {
    fn describe(&self) -> String {
        let what = match self.started {
            true => "a process",
            false => "no process",
        };
        format!(
            "{what} to match '{}'{}",
            self.query.pattern,
            for_text(self.need)
        )
    }

    fn probes(&self) -> Probes {
        Probes {
            procs: vec![self.query.clone()],
            ..Probes::default()
        }
    }

    fn lost(&self, before: &Snapshot, now: &Snapshot) -> Option<String> {
        let ran = !before.procs_of(&self.query).is_empty() && now.procs_of(&self.query).is_empty();
        (ran && !self.started).then(|| format!("a process matching '{}'", self.query.pattern))
    }

    fn step(&mut self, _: Option<&Snapshot>, now: &Snapshot, span: Span) -> Result<Step> {
        let found = now.procs_of(&self.query);
        self.seen |= !found.is_empty();
        if let Some(error) = now.names_script(&self.query).filter(|_| !self.seen) {
            bail!(error);
        }
        let names: Vec<String> = found
            .iter()
            .map(|p| format!("{} ({})", p.name, p.pid))
            .collect();
        let held = found.is_empty() != self.started;
        if !self.held.note_at(held, span, self.need) {
            let shown = names.iter().take(3).cloned().collect::<Vec<_>>().join(", ");
            return Ok(Step::Waiting(match found.len() {
                0 => "none running".to_string(),
                n => format!("{n} running: {shown}"),
            }));
        }
        let summary = match self.started {
            true => format!("{} matches '{}'", names.join(", "), self.query.pattern),
            false => format!("No process matches '{}'", self.query.pattern),
        };
        Ok(Step::Met(Outcome {
            summary: summary + &for_text(self.need),
            detail: json!({ "processes": found }),
            ..Outcome::default()
        }))
    }
}

/// What a docker wait waits for its containers to be.
#[derive(Clone, Copy, PartialEq)]
pub enum Want {
    Stopped,
    Started,
    Healthy,
}

pub struct Containers {
    names: Vec<String>,
    want: Want,
    /// Those seen before they ended.
    seen: HashSet<String>,
    /// Those seen before they were created.
    absent: HashSet<String>,
}

impl Containers {
    pub fn new(names: Vec<String>, want: Want) -> Containers {
        Containers {
            names,
            want,
            seen: HashSet::new(),
            absent: HashSet::new(),
        }
    }
}

impl Condition for Containers {
    fn describe(&self) -> String {
        let what = match self.names.len() {
            1 => "container",
            _ => "containers",
        };
        let to = match self.want {
            Want::Stopped => "stop",
            Want::Started => "start",
            Want::Healthy => "be healthy",
        };
        format!("{what} {} to {to}", self.names.join(", "))
    }

    fn probes(&self) -> Probes {
        Probes {
            containers: self.names.clone(),
            ..Probes::default()
        }
    }

    fn step(&mut self, _: Option<&Snapshot>, now: &Snapshot, _: Span) -> Result<Step> {
        let mut texts = Vec::new();
        let mut pending = Vec::new();
        let mut detail = Vec::new();
        for name in &self.names {
            // A wait-arriba from before the docker wait leaves the reading out.
            let Some(state) = now.container_of(name) else {
                bail!(
                    "The check returned no state for container {name}, so the wait-arriba answering it may be older than this one"
                );
            };
            let text = state.describe(name);
            let gone = Container {
                status: "gone".into(),
                ..Container::default()
            };
            let container = match (state, self.want) {
                (ContainerState::Found(container), _) => container,
                (ContainerState::Gone, _) => &gone,
                (ContainerState::NoAnswer(_), Want::Started | Want::Healthy) => {
                    return Ok(Step::Waiting(text));
                }
                // Without Docker there is no telling whether or how a container stopped.
                (ContainerState::NoAnswer(_) | ContainerState::Failed(_), _) => bail!(text),
            };
            let is_gone = *state == ContainerState::Gone;
            let stopped = is_gone || container.ended();
            let running = container.status == "running";
            if self.want == Want::Healthy && running && container.health.is_none() {
                bail!("Container {name} has no health check, so wait for it with --started");
            }
            // One that is gone, or that stopped before a wait for it to start, may still start.
            let too_late = match is_gone {
                true => self.seen.contains(name),
                false => {
                    self.want == Want::Healthy
                        || self.seen.contains(name)
                        || self.absent.contains(name)
                }
            };
            if self.want != Want::Stopped && stopped && too_late {
                return Ok(Step::Stopped(format!("container {text}")));
            }
            if is_gone {
                self.absent.insert(name.clone());
            } else if !stopped {
                self.seen.insert(name.clone());
            }
            let done = match self.want {
                Want::Stopped => stopped,
                Want::Started => running,
                Want::Healthy => running && container.health.as_deref() == Some("healthy"),
            };
            if !done {
                pending.push(text.clone());
            }
            texts.push(text);
            let mut entry = json!(container);
            entry["name"] = json!(name);
            detail.push(entry);
        }
        if !pending.is_empty() {
            return Ok(Step::Waiting(pending.join(", ")));
        }
        let what = match texts.len() {
            1 => "Container",
            _ => "Containers",
        };
        Ok(Step::Met(Outcome {
            summary: format!("{what} {}", texts.join(", ")),
            detail: json!({ "containers": detail }),
            ..Outcome::default()
        }))
    }
}

pub struct Unit {
    query: UnitQuery,
    /// Whether it was seen running.
    seen: bool,
}

impl Unit {
    pub fn new(query: UnitQuery) -> Unit {
        Unit { query, seen: false }
    }
}

impl Condition for Unit {
    fn describe(&self) -> String {
        format!("unit {} to stop", self.query.name)
    }

    fn probes(&self) -> Probes {
        Probes {
            units: vec![self.query.clone()],
            ..Probes::default()
        }
    }

    fn lost(&self, before: &Snapshot, now: &Snapshot) -> Option<String> {
        let runs = |check: &Snapshot| {
            check
                .unit_of(&self.query)
                .is_some_and(|unit| unit.running())
        };
        (runs(before) && !runs(now)).then(|| format!("unit {}", self.query.name))
    }

    fn step(&mut self, _: Option<&Snapshot>, now: &Snapshot, _: Span) -> Result<Step> {
        let Some(state) = now.unit_of(&self.query) else {
            bail!("The check returned no state for unit {}", self.query.name);
        };
        if state.running() {
            self.seen = true;
            return Ok(Step::Waiting(format!("{} ({})", state.active, state.sub)));
        }
        if let Some(error) = now.never_ran(&self.query).filter(|_| !self.seen) {
            bail!(error);
        }
        Ok(Step::Met(Outcome {
            summary: format!("Unit {} is {}", self.query.name, state.describe()),
            detail: json!({ "unit": state }),
            ..Outcome::default()
        }))
    }
}

pub struct File {
    pub path: String,
    pub gone: bool,
    pub need: Duration,
    held: Held,
}

impl File {
    pub fn new(path: String, gone: bool, need: Duration) -> File {
        File {
            path,
            gone,
            need,
            held: Held::default(),
        }
    }
}

impl Condition for File {
    fn describe(&self) -> String {
        let what = match self.gone {
            true => "to be removed",
            false => "to exist",
        };
        format!("{} {what}{}", self.path, for_text(self.need))
    }

    fn probes(&self) -> Probes {
        Probes {
            files: vec![self.path.clone()],
            ..Probes::default()
        }
    }

    fn step(&mut self, _: Option<&Snapshot>, now: &Snapshot, span: Span) -> Result<Step> {
        let exists = now.exists(&self.path);
        if !self.held.note_at(exists != self.gone, span, self.need) {
            return Ok(Step::Waiting(match exists {
                true => "it exists".to_string(),
                false => "it does not exist".to_string(),
            }));
        }
        let what = match self.gone {
            true => "is gone",
            false => "exists",
        };
        Ok(Step::Met(Outcome {
            summary: format!("{} {what}{}", self.path, for_text(self.need)),
            detail: json!({ "exists": exists }),
            ..Outcome::default()
        }))
    }
}

pub struct Log {
    pub path: String,
    pub pattern: String,
    pub count: u64,
    /// Where the next read starts, unset until the first check sets a baseline.
    from: Option<u64>,
    seen: u64,
    lines: Vec<String>,
}

impl Log {
    pub fn new(path: String, pattern: String, count: u64, existing: bool) -> Log {
        Log {
            path,
            pattern,
            count,
            from: existing.then_some(0),
            seen: 0,
            lines: Vec::new(),
        }
    }
}

impl Condition for Log {
    fn describe(&self) -> String {
        let lines = match self.count {
            1 => "a line".to_string(),
            n => format!("{n} lines"),
        };
        format!("{lines} matching '{}' in {}", self.pattern, self.path)
    }

    fn probes(&self) -> Probes {
        Probes {
            log: Some(LogQuery {
                path: self.path.clone(),
                pattern: self.pattern.clone(),
                from: self.from,
            }),
            ..Probes::default()
        }
    }

    fn step(&mut self, _: Option<&Snapshot>, now: &Snapshot, _: Span) -> Result<Step> {
        let Some(read) = &now.log else {
            bail!("The check returned no log lines");
        };
        // A log that does not exist yet is read from its start once it does.
        self.from = Some(read.end);
        self.seen += read.matches;
        self.lines.extend(read.lines.iter().cloned());
        let keep = self.lines.len().saturating_sub(self.count.min(10) as usize);
        self.lines.drain(..keep);
        if self.seen < self.count {
            return Ok(Step::Waiting(match read.exists {
                true => format!("{} of {} matching lines", self.seen, self.count),
                false => "the log does not exist yet".to_string(),
            }));
        }
        let summary = match self.count {
            1 => format!("{} has a line matching '{}'", self.path, self.pattern),
            n => format!("{} has {n} lines matching '{}'", self.path, self.pattern),
        };
        Ok(Step::Met(Outcome {
            summary,
            lines: self.lines.clone(),
            detail: json!({ "matches": self.seen }),
            ..Outcome::default()
        }))
    }
}

pub struct Http {
    query: HttpQuery,
    pub gone: bool,
    pub changed: bool,
    pub need: Duration,
    held: Held,
    /// The first fitting answer, which `changed` compares the later ones with.
    first: Option<Reply>,
}

impl Http {
    pub fn new(query: HttpQuery) -> Http {
        Http {
            query,
            gone: false,
            changed: false,
            need: Duration::ZERO,
            held: Held::default(),
            first: None,
        }
    }

    /// The answer waited for, as in `answer with 2xx and match 'ready'`.
    fn wanted(&self) -> String {
        let statuses = &self.query.statuses;
        match &self.query.pattern {
            Some(pattern) => format!("answer with {statuses} and match '{pattern}'"),
            None => format!("answer with {statuses}"),
        }
    }
}

impl Condition for Http {
    fn describe(&self) -> String {
        let url = &self.query.url;
        let text = match (self.changed, self.gone, &self.query.pattern) {
            (true, _, Some(pattern)) => format!("what '{pattern}' matches at {url} to change"),
            (true, ..) => format!("{url} to change"),
            (_, true, _) => format!("{url} to no longer {}", self.wanted()),
            _ => format!("{url} to {}", self.wanted()),
        };
        text + &for_text(self.need)
    }

    fn probes(&self) -> Probes {
        Probes {
            http: Some(self.query.clone()),
            ..Probes::default()
        }
    }

    fn interval(&self) -> Duration {
        match is_local(&self.query.url) {
            true => Duration::from_secs(1),
            false => Duration::from_secs(10),
        }
    }

    fn step(&mut self, _: Option<&Snapshot>, now: &Snapshot, span: Span) -> Result<Step> {
        let url = &self.query.url;
        let (reply, mut text) = match &now.http {
            Some(Answer::Got(reply)) => (Some(reply), reply.status_text()),
            Some(Answer::Nothing(why)) => (None, why.clone()),
            Some(Answer::Failed(why)) => bail!("{why}"),
            // A wait-arriba from before the http wait leaves the answer out.
            None => bail!(
                "The check returned no answer from {url}, so the wait-arriba making it may be older than this one"
            ),
        };
        let fits = reply.filter(|reply| self.query.statuses.holds(reply.status));
        let fitting = fits.filter(|reply| !self.query.body || reply.digest.is_some());
        if fits.is_some() && fitting.is_none() {
            text += ", no match";
        }
        let held = match (fitting, self.changed) {
            (Some(reply), true) => {
                let first = self.first.get_or_insert_with(|| reply.clone());
                let changed = reply.digest != first.digest;
                text += match changed {
                    true => ", changed",
                    false => ", unchanged",
                };
                changed
            }
            (None, true) => false,
            (_, false) => fitting.is_some() != self.gone,
        };
        if !self.held.note_at(held, span, self.need) {
            return Ok(Step::Waiting(text));
        }
        let found = fitting.and_then(|reply| reply.found.clone());
        let mut detail = json!({
            "status": reply.map(|reply| reply.status),
            "match": found,
        });
        if let Some(first) = &self.first {
            detail["before"] = json!(first.found);
        }
        let summary = match (self.changed, self.gone, &self.query.pattern) {
            (true, _, Some(pattern)) => format!("What '{pattern}' matches at {url} changed"),
            (true, ..) => format!("{url} changed"),
            (_, true, _) => format!("{url} does not {}: {text}", self.wanted()),
            (.., Some(pattern)) => format!("{url} answers {text} and matches '{pattern}'"),
            _ => format!("{url} answers {text}"),
        };
        Ok(Step::Met(Outcome {
            summary: summary + &for_text(self.need),
            lines: found.into_iter().collect(),
            detail,
            ..Outcome::default()
        }))
    }
}

pub struct Cores {
    pub count: usize,
    pub below: f64,
    /// Only cores holding one of these CPUs.
    pub among: Option<Vec<usize>>,
    pub pcore: bool,
    pub need: Duration,
    held: HashMap<Vec<usize>, Held>,
}

impl Cores {
    pub fn new(
        count: usize,
        below: f64,
        among: Option<Vec<usize>>,
        pcore: bool,
        need: Duration,
    ) -> Cores {
        Cores {
            count,
            below,
            among,
            pcore,
            need,
            held: HashMap::new(),
        }
    }

    fn candidate(&self, core: &Core) -> bool {
        (!self.pcore || core.kind == Kind::Performance)
            && self
                .among
                .as_ref()
                .is_none_or(|among| core.cpus.iter().any(|cpu| among.contains(cpu)))
    }
}

impl Condition for Cores {
    fn describe(&self) -> String {
        let mut text = match self.count {
            1 => "an idle core".to_string(),
            n => format!("{n} idle cores"),
        };
        if self.pcore {
            text = text.replace("core", "performance core");
        }
        if let Some(among) = &self.among {
            text += &format!(" among CPUs {}", cpus_text(among));
        }
        format!(
            "{text}, every CPU of it below {}%{}",
            self.below,
            for_text(self.need)
        )
    }

    fn probes(&self) -> Probes {
        Probes {
            counters: true,
            ..Probes::default()
        }
    }

    fn picks_cpus(&self) -> bool {
        true
    }

    fn step(&mut self, before: Option<&Snapshot>, now: &Snapshot, span: Span) -> Result<Step> {
        let Some((before, after)) = counters(before, now)? else {
            return Ok(Step::Waiting("measuring".into()));
        };
        let usage = Usage::between(before, after);
        let candidates: Vec<&Core> = after.cores.iter().filter(|c| self.candidate(c)).collect();
        if candidates.len() < self.count {
            bail!(
                "Only {} cores fit, fewer than the {} asked for",
                candidates.len(),
                self.count
            );
        }
        let mut idle_now = 0;
        let mut ready: Vec<(Duration, &Core)> = Vec::new();
        for core in &candidates {
            let idle = core.cpus.iter().all(|&cpu| usage.cpu(cpu) < self.below);
            idle_now += usize::from(idle);
            let held = self.held.entry(core.cpus.clone()).or_default();
            if held.note(idle, span, self.need) {
                ready.push((held.length(span.to), core));
            }
        }
        if ready.len() < self.count {
            return Ok(Step::Waiting(format!(
                "{idle_now} of {} cores idle now, {} long enough",
                candidates.len(),
                ready.len()
            )));
        }
        // The cores idle longest, and among those the lowest numbered.
        ready.sort_by_key(|(held, _)| std::cmp::Reverse(*held));
        let chosen: Vec<&Core> = ready
            .iter()
            .take(self.count)
            .map(|(_, core)| *core)
            .collect();
        let mut cpus: Vec<usize> = chosen.iter().flat_map(|core| core.cpus.clone()).collect();
        cpus.sort_unstable();
        let names: Vec<String> = chosen.iter().map(|core| cpus_text(&core.cpus)).collect();
        let summary = match chosen.len() {
            1 => format!("Core {} is idle", names[0]),
            _ => format!("Cores {} are idle", names.join(" and ")),
        };
        Ok(Step::Met(Outcome {
            summary: format!("{summary}, below {}%{}", self.below, for_text(self.need)),
            detail: json!({ "cores": chosen.iter().map(|core| &core.cpus).collect::<Vec<_>>() }),
            cpus,
            ..Outcome::default()
        }))
    }
}

pub struct Idle {
    pub below: f64,
    pub need: Duration,
    held: Held,
}

impl Idle {
    pub fn new(below: f64, need: Duration) -> Idle {
        Idle {
            below,
            need,
            held: Held::default(),
        }
    }
}

impl Condition for Idle {
    fn describe(&self) -> String {
        format!("every CPU below {}%{}", self.below, for_text(self.need))
    }

    fn probes(&self) -> Probes {
        Probes {
            counters: true,
            ..Probes::default()
        }
    }

    fn step(&mut self, before: Option<&Snapshot>, now: &Snapshot, span: Span) -> Result<Step> {
        let Some((before, after)) = counters(before, now)? else {
            return Ok(Step::Waiting("measuring".into()));
        };
        let usage = Usage::between(before, after);
        let (busiest, top) = usage.busiest().unwrap_or((0, 0.0));
        if !self.held.note(top < self.below, span, self.need) {
            return Ok(Step::Waiting(format!(
                "busiest CPU {busiest} at {}, idle for {}",
                pct(top),
                duration_text(self.held.length(span.to))
            )));
        }
        Ok(Step::Met(Outcome {
            summary: format!("Every CPU is below {}%{}", self.below, for_text(self.need)),
            detail: json!({ "busiest_cpu": busiest, "busiest_percent": top }),
            ..Outcome::default()
        }))
    }
}

pub struct Cpu {
    limit: Threshold,
    pub cpus: Option<Vec<usize>>,
    pub need: Duration,
    held: Held,
    average: Option<Average>,
}

impl Cpu {
    pub fn new(above: bool, limit: f64, cpus: Option<Vec<usize>>, need: Duration) -> Cpu {
        let amount = Amount::Percent(limit);
        Cpu {
            limit: Threshold { above, amount },
            cpus,
            need,
            held: Held::default(),
            average: None,
        }
    }

    pub fn averaged(mut self, over: Option<Duration>) -> Cpu {
        self.average = over.map(Average::new);
        self
    }

    fn time(&self) -> String {
        time_text(self.need, self.average.as_ref().map(|average| average.over))
    }

    fn scope(&self) -> String {
        self.cpus.as_ref().map_or(String::new(), |cpus| {
            format!(" on CPUs {}", cpus_text(cpus))
        })
    }
}

impl Condition for Cpu {
    fn describe(&self) -> String {
        format!("CPU use{} {}{}", self.scope(), self.limit, self.time())
    }

    fn probes(&self) -> Probes {
        Probes {
            counters: true,
            ..Probes::default()
        }
    }

    fn step(&mut self, before: Option<&Snapshot>, now: &Snapshot, span: Span) -> Result<Step> {
        let Some((before, after)) = counters(before, now)? else {
            return Ok(Step::Waiting("measuring".into()));
        };
        let known = |cpu: &&usize| after.cpus.iter().any(|time| time.cpu == **cpu);
        if let Some(cpu) = self.cpus.iter().flatten().find(|cpu| !known(cpu)) {
            bail!("The machine has no CPU {cpu}");
        }
        let usage = Usage::between(before, after);
        let busy = match &self.cpus {
            Some(cpus) => usage.over(cpus),
            None => usage.all(),
        };
        let (busy, held) = match &mut self.average {
            Some(average) => {
                if !usage.counted(self.cpus.as_deref()) {
                    return Ok(Step::Waiting("measuring".into()));
                }
                let (busy, covered) = average.add(busy, span);
                (busy, covered && self.limit.holds(busy))
            }
            None => {
                let holds = self.limit.holds(busy);
                (busy, self.held.note(holds, span, self.need))
            }
        };
        if !held {
            return Ok(Step::Waiting(format!("CPU use at {}", pct(busy))));
        }
        Ok(Step::Met(Outcome {
            summary: format!(
                "CPU use{} is at {}, {}{}",
                self.scope(),
                pct(busy),
                self.limit,
                self.time()
            ),
            detail: json!({ "percent": busy }),
            ..Outcome::default()
        }))
    }
}

pub struct Mem {
    pub used: bool,
    limit: Threshold,
    pub need: Duration,
    held: Held,
}

impl Mem {
    pub fn new(used: bool, above: bool, amount: Amount, need: Duration) -> Mem {
        Mem {
            used,
            limit: Threshold { above, amount },
            need,
            held: Held::default(),
        }
    }

    fn what(&self) -> &'static str {
        match self.used {
            true => "used memory",
            false => "available memory",
        }
    }
}

impl Condition for Mem {
    fn describe(&self) -> String {
        format!("{} {}{}", self.what(), self.limit, for_text(self.need))
    }

    fn probes(&self) -> Probes {
        Probes {
            counters: true,
            ..Probes::default()
        }
    }

    fn step(&mut self, _: Option<&Snapshot>, now: &Snapshot, span: Span) -> Result<Step> {
        let Some(counters) = &now.counters else {
            bail!("The check returned no memory counters");
        };
        let memory = counters.memory;
        let bytes = match self.used {
            true => memory.used(),
            false => memory.available,
        };
        let held = self.limit.holds_for(bytes, memory.total);
        let reading = format!(
            "{} at {} ({})",
            self.what(),
            bytes_text(bytes),
            pct(share(bytes, memory.total))
        );
        if !self.held.note_at(held, span, self.need) {
            return Ok(Step::Waiting(reading));
        }
        let mut summary = format!("{}, {}{}", reading, self.limit, for_text(self.need));
        summary[..1].make_ascii_uppercase();
        Ok(Step::Met(Outcome {
            summary,
            detail: json!({ "memory": memory }),
            ..Outcome::default()
        }))
    }
}

/// The use of the busiest GPU, or of the busiest one whose name matches.
pub struct Gpu {
    limit: Threshold,
    pub name: Option<Regex>,
    pub need: Duration,
    held: Held,
    over: Option<Duration>,
    /// One for each GPU, by its name and its place among those of that name.
    averages: HashMap<(String, usize), Average>,
}

impl Gpu {
    pub fn new(above: bool, limit: f64, name: Option<String>, need: Duration) -> Result<Gpu> {
        let regex = |text: String| {
            Regex::new(&text).with_context(|| format!("{text} is not a regular expression"))
        };
        let amount = Amount::Percent(limit);
        Ok(Gpu {
            limit: Threshold { above, amount },
            name: name.map(regex).transpose()?,
            need,
            held: Held::default(),
            over: None,
            averages: HashMap::new(),
        })
    }

    pub fn averaged(mut self, over: Option<Duration>) -> Gpu {
        self.over = over;
        self
    }

    fn time(&self) -> String {
        time_text(self.need, self.over)
    }

    fn matches(&self, name: &str) -> bool {
        self.name.as_ref().is_none_or(|regex| regex.is_match(name))
    }
}

impl Condition for Gpu {
    fn describe(&self) -> String {
        let scope = self.name.as_ref();
        let scope = scope.map_or(String::new(), |name| format!(" on {name}"));
        format!("GPU use{scope} {}{}", self.limit, self.time())
    }

    fn probes(&self) -> Probes {
        Probes {
            gpus: true,
            ..Probes::default()
        }
    }

    fn step(&mut self, before: Option<&Snapshot>, now: &Snapshot, span: Span) -> Result<Step> {
        let Some(gpus) = &now.gpus else {
            bail!(
                "The check returned no GPUs, so the wait-arriba answering it may be older than this one"
            );
        };
        let Some(before) = before.and_then(|before| before.gpus.as_ref()) else {
            if gpus.is_empty() {
                bail!("The machine has no GPU whose use can be read");
            }
            if !gpus.iter().any(|gpu| self.matches(&gpu.name)) {
                let names: Vec<&str> = gpus.iter().map(|gpu| gpu.name.as_str()).collect();
                bail!("No GPU matches, only {} here", names.join(" and "));
            }
            return Ok(Step::Waiting("measuring".into()));
        };
        let mut used = gpu_use(before, gpus);
        used.retain(|(gpu, _)| self.matches(&gpu.name));
        let wanted = gpus.iter().filter(|gpu| self.matches(&gpu.name)).count();
        let all_read = before.len() == gpus.len() && used.len() == wanted;
        let sampled = |gpu: &crate::stats::Gpu| matches!(gpu.load, Load::Percent(_));
        let at_end = used.iter().any(|(gpu, _)| sampled(gpu));
        let mut covered = true;
        if let Some(over) = self.over {
            let mut seen = HashMap::new();
            let mut earlier = std::mem::take(&mut self.averages);
            let mut reaching = Vec::new();
            for (gpu, busy) in &mut used {
                let place = seen.entry(&gpu.name).or_insert(0);
                let key = (gpu.name.clone(), *place);
                *place += 1;
                let mut average = earlier.remove(&key).unwrap_or(Average::new(over));
                let from = if sampled(gpu) { span.to } else { span.from };
                let (share, reaches) = average.add(*busy, Span { from, ..span });
                *busy = share;
                self.averages.insert(key, average);
                if reaches {
                    reaching.push((*gpu, share));
                }
            }
            covered = match self.limit.above {
                true => !reaching.is_empty(),
                false => reaching.len() == used.len(),
            };
            if covered {
                used = reaching;
            }
        }
        let busiest = used.iter().max_by(|a, b| a.1.total_cmp(&b.1));
        // A GPU that was not read may be a busy one.
        let Some(&(gpu, busy)) = busiest.filter(|_| all_read || self.limit.above) else {
            self.held = Held::default();
            self.averages.clear();
            return Ok(Step::Waiting("no GPU reading".into()));
        };
        let holds = self.limit.holds(busy);
        let held = match (self.over, at_end) {
            (Some(_), _) => covered && holds,
            (None, true) => self.held.note_at(holds, span, self.need),
            (None, false) => self.held.note(holds, span, self.need),
        };
        if !held {
            return Ok(Step::Waiting(format!("{} at {}", gpu.name, pct(busy))));
        }
        Ok(Step::Met(Outcome {
            summary: format!(
                "{} is at {}, {}{}",
                gpu.name,
                pct(busy),
                self.limit,
                self.time()
            ),
            detail: json!({ "gpu": gpu.name, "percent": busy }),
            ..Outcome::default()
        }))
    }
}

/// Available space on the disk holding a path, below or above a share of the disk or a size.
pub struct Disk {
    pub path: String,
    limit: Threshold,
    pub need: Duration,
    held: Held,
}

impl Disk {
    pub fn new(path: String, above: bool, amount: Amount, need: Duration) -> Disk {
        Disk {
            path,
            limit: Threshold { above, amount },
            need,
            held: Held::default(),
        }
    }
}

impl Condition for Disk {
    fn describe(&self) -> String {
        format!(
            "available space on {} {}{}",
            self.path,
            self.limit,
            for_text(self.need)
        )
    }

    fn probes(&self) -> Probes {
        Probes {
            disks: vec![self.path.clone()],
            ..Probes::default()
        }
    }

    fn step(&mut self, _: Option<&Snapshot>, now: &Snapshot, span: Span) -> Result<Step> {
        // A wait-arriba from before the disk wait leaves the reading out.
        let Some(space) = now.disk_of(&self.path) else {
            bail!(
                "The check returned no space for {}, so the wait-arriba answering it may be older than this one",
                self.path
            );
        };
        if space.total == 0 {
            bail!(
                "{} is on a filesystem that reports no size, such as /proc",
                self.path
            );
        }
        let held = self.limit.holds_for(space.available, space.total);
        let reading = format!(
            "available space on {} at {} ({})",
            self.path,
            bytes_text(space.available),
            pct(share(space.available, space.total))
        );
        if !self.held.note_at(held, span, self.need) {
            return Ok(Step::Waiting(reading));
        }
        let mut summary = format!("{}, {}{}", reading, self.limit, for_text(self.need));
        summary[..1].make_ascii_uppercase();
        Ok(Step::Met(Outcome {
            summary,
            detail: json!({ "disk": { "path": self.path, "space": space } }),
            ..Outcome::default()
        }))
    }
}

/// The charge left in the machine's battery.
pub struct Battery {
    limit: Threshold,
    pub need: Duration,
    held: Held,
}

impl Battery {
    pub fn new(above: bool, limit: f64, need: Duration) -> Battery {
        let amount = Amount::Percent(limit);
        Battery {
            limit: Threshold { above, amount },
            need,
            held: Held::default(),
        }
    }
}

impl Condition for Battery {
    fn describe(&self) -> String {
        format!("battery {}{}", self.limit, for_text(self.need))
    }

    fn probes(&self) -> Probes {
        Probes {
            power: true,
            ..Probes::default()
        }
    }

    fn step(&mut self, before: Option<&Snapshot>, now: &Snapshot, span: Span) -> Result<Step> {
        let Some(power) = &now.power else {
            bail!(
                "The check returned no battery, so the wait-arriba answering it may be older than this one"
            );
        };
        let Some(battery) = power.battery else {
            if before.is_none() {
                bail!("The machine has no battery whose charge can be read");
            }
            self.held = Held::default();
            return Ok(Step::Waiting("no battery reading".into()));
        };
        let held = self.limit.holds(battery.percent);
        let level = pct(battery.percent);
        if !self.held.note_at(held, span, self.need) {
            return Ok(Step::Waiting(format!("battery at {level}")));
        }
        Ok(Step::Met(Outcome {
            summary: format!("Battery at {level}, {}{}", self.limit, for_text(self.need)),
            detail: json!({ "battery": battery }),
            ..Outcome::default()
        }))
    }
}

/// The power the whole machine draws.
pub struct Power {
    limit: Threshold,
    pub need: Duration,
    held: Held,
}

impl Power {
    pub fn new(above: bool, limit: f64, need: Duration) -> Power {
        let amount = Amount::Watts(limit);
        Power {
            limit: Threshold { above, amount },
            need,
            held: Held::default(),
        }
    }
}

impl Condition for Power {
    fn describe(&self) -> String {
        format!("power draw {}{}", self.limit, for_text(self.need))
    }

    fn probes(&self) -> Probes {
        Probes {
            draw: true,
            ..Probes::default()
        }
    }

    fn step(&mut self, before: Option<&Snapshot>, now: &Snapshot, span: Span) -> Result<Step> {
        let Some(draw) = &now.draw else {
            bail!(
                "The check returned no power draw, so the wait-arriba answering it may be older than this one"
            );
        };
        let Some(watts) = draw.watts else {
            if before.is_none() {
                bail!(
                    "The machine's power draw cannot be read. On Linux and Windows only a laptop on battery power reports it"
                );
            }
            self.held = Held::default();
            return Ok(Step::Waiting("no power reading".into()));
        };
        if !self.held.note_at(self.limit.holds(watts), span, self.need) {
            return Ok(Step::Waiting(format!("power draw at {watts:.1} W")));
        }
        Ok(Step::Met(Outcome {
            summary: format!(
                "Power draw at {watts:.1} W, {}{}",
                self.limit,
                for_text(self.need)
            ),
            detail: json!({ "power": draw }),
            ..Outcome::default()
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::probe::{LogRead, Proc, UnitState};
    use crate::stats::{CpuTime, Memory, Space};
    use crate::wait::testing::{Script, drive};
    use crate::wait::{Ended, Guards};

    /// Counters for two cores of two CPUs each, from cumulative busy ticks per CPU. Each check
    /// adds 100 ticks per CPU.
    fn counters_at(check: u64, busy: [u64; 4]) -> Snapshot {
        let cpus = busy
            .iter()
            .enumerate()
            .map(|(cpu, &b)| CpuTime {
                cpu,
                busy: b,
                idle: check * 100 - b,
            })
            .collect();
        Snapshot {
            counters: Some(Counters {
                cpus,
                cores: vec![
                    Core {
                        cpus: vec![0, 2],
                        kind: Kind::Performance,
                    },
                    Core {
                        cpus: vec![1, 3],
                        kind: Kind::Efficiency,
                    },
                ],
                memory: Memory {
                    total: 16 << 30,
                    available: 4 << 30,
                },
            }),
            ..Snapshot::default()
        }
    }

    /// A script where CPU 0 stays busy and the others go idle after `busy_until` checks.
    fn busy_script(busy_until: u64, checks: u64) -> Script {
        let mut ticks = [0u64; 4];
        Script::new((1..=checks).map(|check| {
            ticks[0] += 50;
            for tick in &mut ticks[1..] {
                *tick += if check <= busy_until { 50 } else { 2 };
            }
            Some(counters_at(check, ticks))
        }))
    }

    fn met(ended: Ended) -> Outcome {
        match ended {
            Ended::Met(outcome) => outcome,
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn a_core_is_picked_once_every_cpu_of_it_stays_idle() {
        let mut cores = Cores::new(1, 10.0, None, false, Duration::from_secs(3));
        let mut script = busy_script(4, 20);
        let (ended, waited) = drive(&mut cores, &Guards::default(), &mut script, None, None);
        let outcome = met(ended);
        // Core 1,3 is idle from the fourth check, at 3 s, and has held for 3 s at 6 s.
        assert_eq!(outcome.cpus, [1, 3]);
        assert_eq!(waited, Duration::from_secs(6));
        assert_eq!(outcome.summary, "Core 1,3 is idle, below 10% for 3s");
    }

    #[test]
    fn cores_count_only_the_fitting_kind_and_fail_when_too_few_fit() {
        let mut cores = Cores::new(1, 10.0, None, true, Duration::ZERO);
        let mut script = busy_script(0, 5);
        let (ended, _) = drive(&mut cores, &Guards::default(), &mut script, Some(4), None);
        // The only performance core holds busy CPU 0.
        assert!(matches!(ended, Ended::TimedOut(_)));

        let mut two = Cores::new(2, 10.0, Some(vec![1]), false, Duration::ZERO);
        let mut script = busy_script(0, 5);
        let limits = crate::wait::Limits {
            interval: Duration::from_secs(1),
            timeout: None,
            misses: None,
        };
        let clock = crate::wait::testing::FakeClock::default();
        let err = crate::wait::run(
            &mut two,
            &Guards::default(),
            &mut script,
            &clock,
            &limits,
            &mut |_| {},
        )
        .unwrap_err();
        assert!(err.to_string().contains("Only 1 cores fit"), "{err}");
    }

    #[test]
    fn idle_waits_for_every_cpu_and_cpu_for_the_average() {
        let mut script = busy_script(0, 6);
        let (ended, _) = drive(
            &mut Idle::new(10.0, Duration::ZERO),
            &Guards::default(),
            &mut script,
            Some(5),
            None,
        );
        assert!(
            matches!(ended, Ended::TimedOut(status) if status.starts_with("busiest CPU 0 at 50.0%"))
        );

        // Together the CPUs run at (50 + 3 * 2) / 400 = 14%.
        let mut script = busy_script(0, 6);
        let mut below = Cpu::new(false, 15.0, None, Duration::from_secs(2));
        let (ended, waited) = drive(&mut below, &Guards::default(), &mut script, None, None);
        assert_eq!(met(ended).summary, "CPU use is at 14.0%, below 15% for 2s");
        assert_eq!(waited, Duration::from_secs(2));

        // CPUs 0 and 2 run at (50 + 2) / 200 = 26%.
        let mut script = busy_script(0, 6);
        let mut above = Cpu::new(true, 20.0, Some(vec![0, 2]), Duration::ZERO);
        let (ended, _) = drive(&mut above, &Guards::default(), &mut script, None, None);
        assert_eq!(
            met(ended).summary,
            "CPU use on CPUs 0,2 is at 26.0%, above 20%"
        );
    }

    #[test]
    fn a_cpu_average_is_over_the_whole_time() {
        // CPU 1 runs at 50% for 2 s and at 2% from then on: (50 + 3 * 2) / 4 = 14% after 5 s.
        let mut script = busy_script(3, 9);
        let mut cpu = Cpu::new(false, 20.0, Some(vec![1]), Duration::from_secs(10));
        cpu = cpu.averaged(Some(Duration::from_secs(4)));
        let (ended, waited) = drive(&mut cpu, &Guards::default(), &mut script, None, None);
        assert_eq!(
            met(ended).summary,
            "CPU use on CPUs 1 is at 14.0%, below 20% on average over 4s"
        );
        assert_eq!(waited, Duration::from_secs(5));
    }

    #[test]
    fn a_cpu_wait_on_a_missing_cpu_fails() {
        let mut idle = Cpu::new(false, 5.0, Some(vec![1, 9]), Duration::ZERO);
        let limits = crate::wait::Limits {
            interval: Duration::from_secs(1),
            timeout: None,
            misses: None,
        };
        let err = crate::wait::run(
            &mut idle,
            &Guards::default(),
            &mut busy_script(0, 6),
            &crate::wait::testing::FakeClock::default(),
            &limits,
            &mut |_| {},
        )
        .unwrap_err();
        assert_eq!(err.to_string(), "The machine has no CPU 9");
    }

    #[test]
    fn memory_compares_a_share_or_an_amount() {
        let snapshot = counters_at(1, [0; 4]);
        let mut script = Script::new([Some(snapshot)]);
        let mut used = Mem::new(true, true, Amount::Percent(70.0), Duration::ZERO);
        let (ended, _) = drive(&mut used, &Guards::default(), &mut script, None, None);
        assert_eq!(
            met(ended).summary,
            "Used memory at 12.0 GiB (75.0%), above 70%"
        );

        let mut script = Script::new([Some(counters_at(1, [0; 4]))]);
        let mut available = Mem::new(false, true, Amount::Bytes(8 << 30), Duration::ZERO);
        let (ended, _) = drive(
            &mut available,
            &Guards::default(),
            &mut script,
            Some(3),
            None,
        );
        assert!(matches!(ended, Ended::TimedOut(s) if s == "available memory at 4.0 GiB (25.0%)"));
    }

    /// A check that finds an integrated GPU 3% busy and another one `busy`% busy.
    fn gpus_at(busy: f64) -> Option<Snapshot> {
        let gpu = |name: &str, percent| crate::stats::Gpu {
            name: name.to_string(),
            load: crate::stats::Load::Percent(percent),
            memory: None,
            watts: None,
        };
        Some(Snapshot {
            gpus: Some(vec![gpu("Intel UHD", 3.0), gpu("GeForce RTX", busy)]),
            ..Snapshot::default()
        })
    }

    #[test]
    fn a_gpu_wait_is_about_the_busiest_gpu_or_the_one_named() {
        let wait = |above, limit, name: Option<&str>| {
            let need = Duration::from_secs(2);
            let mut gpu = Gpu::new(above, limit, name.map(str::to_string), need).unwrap();
            let busy = [90.0, 80.0, 5.0, 60.0, 5.0, 4.0, 4.0];
            let mut script = Script::new(busy.map(gpus_at));
            let (ended, waited) = drive(&mut gpu, &Guards::default(), &mut script, None, None);
            (met(ended).summary, waited.as_secs())
        };
        assert_eq!(
            wait(false, 10.0, None),
            ("GeForce RTX is at 4.0%, below 10% for 2s".into(), 6)
        );
        assert_eq!(
            wait(false, 10.0, Some("(?i)intel")),
            ("Intel UHD is at 3.0%, below 10% for 2s".into(), 3)
        );
        assert_eq!(
            wait(true, 1.0, None),
            ("GeForce RTX is at 60.0%, above 1% for 2s".into(), 3)
        );
        assert!(Gpu::new(true, 1.0, Some("(".into()), Duration::ZERO).is_err());
    }

    #[test]
    fn an_average_counts_only_what_falls_in_its_time() {
        let at = |from, to| Span {
            from: Duration::from_secs(from),
            to: Duration::from_secs(to),
        };
        // 1 s of 100% and 2 s of 0% are in the last 3 s.
        let mut spans = Average::new(Duration::from_secs(3));
        assert_eq!(spans.add(100.0, at(0, 2)), (100.0, false));
        let (share, covered) = spans.add(0.0, at(2, 4));
        assert!(covered && (share - 100.0 / 3.0).abs() < 1e-9, "{share}");
        let mut moments = Average::new(Duration::from_secs(3));
        assert_eq!(moments.add(0.0, at(10, 10)), (0.0, false));
        assert_eq!(moments.add(100.0, at(20, 20)), (100.0, true));
    }

    #[test]
    fn checks_between_two_ticks_do_not_lower_a_cpu_average() {
        // The counters move at every third check, and the CPU is busy all along.
        let script =
            || Script::new((0..20).map(|n| Some(counters_at(n / 3, [n / 3 * 100, 0, 0, 0]))));
        let wait = |above, limit| {
            let cpu = Cpu::new(above, limit, Some(vec![0]), Duration::ZERO);
            let mut cpu = cpu.averaged(Some(Duration::from_secs(5)));
            drive(&mut cpu, &Guards::default(), &mut script(), Some(18), None).0
        };
        assert!(matches!(wait(false, 90.0), Ended::TimedOut(_)));
        assert!(met(wait(true, 90.0)).summary.contains("at 100.0%"));
    }

    fn gpus_of(loads: &[(&str, crate::stats::Load)]) -> Option<Snapshot> {
        let gpu = |(name, load): &(&str, crate::stats::Load)| crate::stats::Gpu {
            name: name.to_string(),
            load: load.clone(),
            memory: None,
            watts: None,
        };
        Some(Snapshot {
            gpus: Some(loads.iter().map(gpu).collect()),
            ..Snapshot::default()
        })
    }

    #[test]
    fn a_gpu_that_comes_and_goes_leaves_the_average_of_another() {
        let (busy, idle) = (Load::Percent(100.0), Load::Percent(0.0));
        let both = [("A", busy), ("B", idle)];
        let mut script = Script::new((0..9).map(|n| gpus_of(&both[..1 + n % 2])));
        let mut gpu = Gpu::new(true, 90.0, None, Duration::ZERO).unwrap();
        gpu = gpu.averaged(Some(Duration::from_secs(3)));
        let (ended, waited) = drive(&mut gpu, &Guards::default(), &mut script, None, None);
        assert!(met(ended).summary.starts_with("A is at 100.0%"));
        assert_eq!(waited, Duration::from_secs(4));
    }

    #[test]
    fn a_sampled_gpu_does_not_change_how_another_is_weighed() {
        // Seven checks go unanswered while the first GPU is idle, so they count as 8 s of it.
        let answers = (0..12).map(|second| {
            let busy = i64::from(second).saturating_sub(8).max(0);
            let engines = Load::Engines(vec![(busy, second.into())]);
            let gpus = [("A", engines), ("B", Load::Percent(0.0))];
            gpus_of(&gpus).filter(|_| !(1..8).contains(&second))
        });
        let mut gpu = Gpu::new(true, 50.0, None, Duration::ZERO).unwrap();
        gpu = gpu.averaged(Some(Duration::from_secs(10)));
        let mut script = Script::new(answers.collect::<Vec<_>>());
        let (ended, _) = drive(
            &mut gpu,
            &Guards::default(),
            &mut script,
            Some(11),
            Some(20),
        );
        assert!(
            matches!(&ended, Ended::TimedOut(status) if status == "A at 30.0%"),
            "{ended:?}"
        );
    }

    #[test]
    fn a_gpu_average_evens_out_bursts() {
        let wait = |above, limit, over, busy: &[f64]| {
            let mut gpu = Gpu::new(above, limit, None, Duration::from_secs(10)).unwrap();
            gpu = gpu.averaged(Some(Duration::from_secs(over)));
            let mut script = Script::new(busy.iter().map(|&busy| gpus_at(busy)));
            let (ended, waited) = drive(&mut gpu, &Guards::default(), &mut script, None, None);
            (met(ended).summary, waited.as_secs())
        };
        // The first check only starts the count.
        let flips = [50.0, 100.0, 0.0, 100.0, 0.0, 100.0];
        assert_eq!(
            wait(true, 40.0, 4, &flips),
            (
                "GeForce RTX is at 60.0%, above 40% on average over 4s".into(),
                5
            )
        );
        // A burst counts until it is older than the average reaches.
        let burst = [4.0, 100.0, 4.0, 4.0, 4.0, 4.0];
        let (summary, waited) = wait(false, 10.0, 3, &burst);
        assert_eq!(
            summary,
            "GeForce RTX is at 4.0%, below 10% on average over 3s"
        );
        assert_eq!(waited, 5);
    }

    #[test]
    fn gpus_that_take_turns_are_averaged_apart() {
        let gpu = |name: &str, percent| crate::stats::Gpu {
            name: name.to_string(),
            load: crate::stats::Load::Percent(percent),
            memory: None,
            watts: None,
        };
        let turns = (0..9).map(|check| {
            let first = if check % 2 == 0 { 100.0 } else { 0.0 };
            Some(Snapshot {
                gpus: Some(vec![gpu("A", first), gpu("B", 100.0 - first)]),
                ..Snapshot::default()
            })
        });
        let mut both = Gpu::new(true, 90.0, None, Duration::ZERO).unwrap();
        both = both.averaged(Some(Duration::from_secs(3)));
        let (ended, _) = drive(
            &mut both,
            &Guards::default(),
            &mut Script::new(turns),
            Some(8),
            None,
        );
        assert!(matches!(ended, Ended::TimedOut(status) if status.ends_with("at 50.0%")));
    }

    #[test]
    fn a_gpu_that_was_not_read_may_be_busy() {
        // Two idle GPUs, the second of which cannot be read at the third check.
        let idle = |second: i64, count: usize| {
            let gpu = |second| crate::stats::Gpu {
                name: "Arc".to_string(),
                load: Load::Engines(vec![(0, second)]),
                memory: None,
                watts: None,
            };
            Some(Snapshot {
                gpus: Some(vec![gpu(second); count]),
                ..Snapshot::default()
            })
        };
        let checks = [2, 2, 1, 2, 2, 2, 2].into_iter().zip(1..);
        let mut script = Script::new(checks.map(|(count, second)| idle(second, count)));
        let mut gpu = Gpu::new(false, 10.0, None, Duration::from_secs(2)).unwrap();
        let (ended, waited) = drive(&mut gpu, &Guards::default(), &mut script, None, None);
        assert_eq!(met(ended).summary, "Arc is at 0.0%, below 10% for 2s");
        assert_eq!(waited.as_secs(), 5);
    }

    #[test]
    fn a_gpu_wait_fails_where_no_gpu_can_be_read() {
        let failure = |name: Option<&str>, gpus: Option<Snapshot>| {
            let name = name.map(str::to_string);
            let mut gpu = Gpu::new(false, 10.0, name, Duration::ZERO).unwrap();
            let start = Span {
                from: Duration::ZERO,
                to: Duration::ZERO,
            };
            let step = gpu.step(None, &gpus.unwrap(), start);
            step.err().unwrap().to_string()
        };
        let none = Snapshot {
            gpus: Some(Vec::new()),
            ..Snapshot::default()
        };
        assert!(failure(None, Some(none)).contains("no GPU whose use can be read"));
        assert!(failure(None, Some(Snapshot::default())).contains("may be older"));
        assert_eq!(
            failure(Some("Radeon"), gpus_at(1.0)),
            "No GPU matches, only Intel UHD and GeForce RTX here"
        );
    }

    #[test]
    fn disk_space_compares_a_share_or_an_amount_and_holds() {
        let free = |gib: u64| {
            Some(Snapshot {
                disks: vec![(
                    "/data".into(),
                    Space {
                        total: 100 << 30,
                        available: gib << 30,
                    },
                )],
                ..Snapshot::default()
            })
        };
        let mut low = Disk::new(
            "/data".into(),
            false,
            Amount::Bytes(10 << 30),
            Duration::from_secs(2),
        );
        let mut script = Script::new([free(40), free(9), free(12), free(8), free(5), free(4)]);
        let (ended, waited) = drive(&mut low, &Guards::default(), &mut script, None, None);
        // The dip to 9 GiB at 1 s ends at 2 s, so the count starts again at 3 s.
        assert_eq!(
            met(ended).summary,
            "Available space on /data at 4.0 GiB (4.0%), below 10.0 GiB for 2s"
        );
        assert_eq!(waited, Duration::from_secs(5));
        assert_eq!(script.asked[0].disks, ["/data"]);

        let mut script = Script::new([free(40)]);
        let mut share = Disk::new("/data".into(), true, Amount::Percent(30.0), Duration::ZERO);
        let (ended, _) = drive(&mut share, &Guards::default(), &mut script, None, None);
        assert_eq!(
            met(ended).summary,
            "Available space on /data at 40.0 GiB (40.0%), above 30%"
        );

        // An answer without the reading, as from an older wait-arriba, is an error.
        let mut script = Script::new([Some(Snapshot::default())]);
        let clock = crate::wait::testing::FakeClock::default();
        let limits = crate::wait::Limits {
            interval: Duration::from_secs(1),
            timeout: None,
            misses: Some(crate::wait::Misses::Count(3)),
        };
        let err = crate::wait::run(
            &mut share,
            &Guards::default(),
            &mut script,
            &clock,
            &limits,
            &mut |_| {},
        )
        .unwrap_err();
        assert!(err.to_string().contains("may be older"), "{err}");

        // A filesystem with no size, such as /proc, has no share free to compare.
        let empty = Some(Snapshot {
            disks: vec![(
                "/proc".into(),
                Space {
                    total: 0,
                    available: 0,
                },
            )],
            ..Snapshot::default()
        });
        let mut proc = Disk::new("/proc".into(), false, Amount::Percent(10.0), Duration::ZERO);
        let err = crate::wait::run(
            &mut proc,
            &Guards::default(),
            &mut Script::new([empty]),
            &clock,
            &limits,
            &mut |_| {},
        )
        .unwrap_err();
        assert!(err.to_string().contains("reports no size"), "{err}");
    }

    /// A check that finds the battery at `percent`, or none.
    fn battery_at(percent: Option<f64>) -> Option<Snapshot> {
        let battery = percent.map(|percent| crate::stats::Battery {
            percent,
            charging: false,
        });
        let plugged_in = false;
        Some(Snapshot {
            power: Some(crate::stats::Power {
                plugged_in,
                battery,
            }),
            ..Snapshot::default()
        })
    }

    #[test]
    fn a_battery_wait_compares_the_charge_and_holds() {
        let levels = [Some(21.0), Some(20.0), Some(19.0), None, Some(19.0)];
        let levels = levels.into_iter().chain([Some(18.0), Some(18.0)]);
        let mut script = Script::new(levels.map(battery_at));
        let mut low = Battery::new(false, 20.0, Duration::from_secs(2));
        let (ended, waited) = drive(&mut low, &Guards::default(), &mut script, None, None);
        let met = met(ended);
        assert_eq!(met.summary, "Battery at 18.0%, below 20% for 2s");
        // The check with no reading, at 3 s, starts the count again.
        assert_eq!(waited, Duration::from_secs(6));
        assert_eq!(
            met.detail,
            json!({ "battery": { "percent": 18.0, "charging": false } })
        );
        assert!(script.asked[0].power);
    }

    #[test]
    fn a_battery_wait_fails_where_no_battery_can_be_read() {
        let failure = |now: Option<Snapshot>| {
            let start = Span {
                from: Duration::ZERO,
                to: Duration::ZERO,
            };
            let step = Battery::new(true, 80.0, Duration::ZERO).step(None, &now.unwrap(), start);
            step.err().unwrap().to_string()
        };
        assert!(failure(battery_at(None)).contains("no battery whose charge"));
        assert!(failure(Some(Snapshot::default())).contains("may be older"));
    }

    /// A check that finds the machine drawing `watts`, or cannot tell.
    fn drawing(watts: Option<f64>) -> Option<Snapshot> {
        Some(Snapshot {
            draw: Some(crate::stats::Draw { watts }),
            ..Snapshot::default()
        })
    }

    #[test]
    fn a_power_wait_compares_the_watts_and_holds() {
        let draws = [Some(120.0), Some(90.0), None, Some(99.5), Some(84.75)];
        let mut script = Script::new(draws.map(drawing));
        let mut low = Power::new(false, 100.0, Duration::from_secs(1));
        let (ended, waited) = drive(&mut low, &Guards::default(), &mut script, None, None);
        let met = met(ended);
        assert_eq!(met.summary, "Power draw at 84.8 W, below 100 W for 1s");
        // The check with no reading, at 2 s, starts the count again.
        assert_eq!(waited, Duration::from_secs(4));
        assert_eq!(met.detail, json!({ "power": { "watts": 84.75 } }));
        assert!(script.asked[0].draw);
    }

    #[test]
    fn a_power_wait_fails_where_the_draw_cannot_be_read() {
        let failure = |now: Option<Snapshot>| {
            let start = Span {
                from: Duration::ZERO,
                to: Duration::ZERO,
            };
            let step = Power::new(true, 80.0, Duration::ZERO).step(None, &now.unwrap(), start);
            step.err().unwrap().to_string()
        };
        assert!(failure(drawing(None)).contains("cannot be read"));
        assert!(failure(Some(Snapshot::default())).contains("may be older"));
    }

    #[test]
    fn a_log_wait_counts_matches_across_checks() {
        let read = |end, matches: u64, lines: &[&str]| {
            Some(Snapshot {
                log: Some(LogRead {
                    end,
                    exists: true,
                    matches,
                    lines: lines.iter().map(|l| l.to_string()).collect(),
                }),
                ..Snapshot::default()
            })
        };
        let missing = Some(Snapshot {
            log: Some(LogRead::default()),
            ..Snapshot::default()
        });
        let mut log = Log::new("run.log".into(), "^done".into(), 2, false);
        let mut script = Script::new([
            missing,
            read(10, 1, &["done a"]),
            read(20, 0, &[]),
            read(30, 1, &["done b"]),
        ]);
        let (ended, _) = drive(&mut log, &Guards::default(), &mut script, None, None);
        let outcome = met(ended);
        assert_eq!(outcome.lines, ["done a", "done b"]);
        assert_eq!(outcome.summary, "run.log has 2 lines matching '^done'");
        // The baseline is unset at first, and a missing log is read from its start.
        let froms: Vec<Option<u64>> = script
            .asked
            .iter()
            .map(|p| p.log.as_ref().unwrap().from)
            .collect();
        assert_eq!(froms, [None, Some(0), Some(10), Some(20)]);
        assert_eq!(
            Log::new("a".into(), "b".into(), 1, true)
                .probes()
                .log
                .unwrap()
                .from,
            Some(0)
        );
    }

    /// Checks of containers named a, b, and so on. A state is Docker's status with an exit code or a
    /// health, as in `exited 1` or `running healthy`, or `gone`, or `down` for Docker itself.
    fn container_script(checks: &[&[&str]]) -> Script {
        Script::new(checks.iter().map(|states| {
            let containers = states.iter().zip('a'..).map(|(text, name)| {
                let (status, more) = text.split_once(' ').unwrap_or((text, ""));
                let state = match status {
                    "gone" => ContainerState::Gone,
                    "down" => ContainerState::NoAnswer("refused".into()),
                    _ => ContainerState::Found(Container {
                        status: status.into(),
                        exit_code: more.parse().unwrap_or_default(),
                        health: more
                            .starts_with(char::is_alphabetic)
                            .then(|| more.to_string()),
                        ..Container::default()
                    }),
                };
                (name.to_string(), state)
            });
            Some(Snapshot {
                containers: containers.collect(),
                ..Snapshot::default()
            })
        }))
    }

    fn drive_containers(names: &[&str], want: Want, checks: &[&[&str]]) -> (Ended, Duration) {
        let names = names.iter().map(|n| n.to_string()).collect();
        let mut wait = Containers::new(names, want);
        let mut script = container_script(checks);
        drive(&mut wait, &Guards::default(), &mut script, Some(9), None)
    }

    #[test]
    fn a_docker_wait_ends_once_every_container_stopped() {
        let (ended, waited) = drive_containers(
            &["a", "b", "c"],
            Want::Stopped,
            &[
                &["running", "created", "restarting 1"],
                &["exited 3", "running", "gone"],
                &["exited 3", "created 127", "gone"],
            ],
        );
        let outcome = met(ended);
        assert_eq!(
            outcome.summary,
            "Containers a exited (status 3), b did not start (status 127), c is gone"
        );
        assert_eq!(outcome.detail["containers"][0]["name"], "a");
        assert_eq!(outcome.detail["containers"][0]["exit_code"], 3);
        assert_eq!(outcome.detail["containers"][2]["status"], "gone");
        assert_eq!(waited, Duration::from_secs(2));
    }

    #[test]
    fn a_docker_wait_for_ready_containers_waits_for_docker_too() {
        let (ended, waited) = drive_containers(
            &["a", "b"],
            Want::Healthy,
            &[
                &["down", "down"],
                &["gone", "gone"],
                &["running starting", "running healthy"],
                &["running unhealthy", "running healthy"],
                &["running healthy", "running healthy"],
            ],
        );
        assert_eq!(
            met(ended).summary,
            "Containers a is running (healthy), b is running (healthy)"
        );
        assert_eq!(waited, Duration::from_secs(4));

        // One that stopped before the wait may be started again.
        let (ended, _) = drive_containers(
            &["a"],
            Want::Started,
            &[&["exited 0"], &["exited 0"], &["running"]],
        );
        assert_eq!(met(ended).summary, "Container a is running");
    }

    #[test]
    fn a_container_that_stops_before_it_is_ready_ends_the_wait() {
        let cases: [(Want, &[&[&str]], &str); 5] = [
            (
                Want::Healthy,
                &[&["running starting"], &["exited 1"]],
                "container a exited (status 1)",
            ),
            (
                Want::Healthy,
                &[&["exited 1"]],
                "container a exited (status 1)",
            ),
            (
                Want::Healthy,
                &[&["running starting"], &["gone"]],
                "container a is gone",
            ),
            // It started and stopped between two checks.
            (
                Want::Started,
                &[&["gone"], &["gone"], &["exited 1"]],
                "container a exited (status 1)",
            ),
            (
                Want::Started,
                &[&["created"], &["created 127"]],
                "container a did not start (status 127)",
            ),
        ];
        for (want, checks, text) in cases {
            let (ended, _) = drive_containers(&["a"], want, checks);
            assert!(
                matches!(&ended, Ended::Stopped(t) if t == text),
                "{ended:?}"
            );
        }
    }

    #[test]
    fn a_docker_wait_that_cannot_end_is_an_error() {
        for (want, state, text) in [
            (Want::Stopped, "down", "Docker is not answering"),
            (Want::Healthy, "running", "no health check"),
        ] {
            let mut wait = Containers::new(vec!["a".into()], want);
            let now = container_script(&[&[state]]).answers[0].clone().unwrap();
            let span = Span {
                from: Duration::ZERO,
                to: Duration::ZERO,
            };
            let Err(e) = wait.step(None, &now, span) else {
                panic!("{state} did not fail");
            };
            assert!(e.to_string().contains(text), "{e}");
        }
    }

    #[test]
    fn process_and_file_waits_hold_for_their_duration() {
        let query = ProcQuery {
            pattern: "bench".into(),
            full: false,
        };
        let with = |found: Vec<Proc>| {
            Some(Snapshot {
                procs: vec![(query.clone(), found)],
                ..Snapshot::default()
            })
        };
        let bench = vec![Proc {
            pid: 9,
            name: "bench".into(),
        }];
        let mut gone = Procs::new(query.clone(), false, Duration::from_secs(2));
        let mut script = Script::new([
            with(bench.clone()),
            with(vec![]),
            with(bench.clone()),
            with(vec![]),
            with(vec![]),
        ]);
        let (ended, waited) = drive(&mut gone, &Guards::default(), &mut script, None, None);
        // A gap at 1 s does not count, since bench started again at 2 s.
        assert_eq!(met(ended).summary, "No process matches 'bench' for 2s");
        assert_eq!(waited, Duration::from_secs(5));

        let mut started = Procs::new(query.clone(), true, Duration::ZERO);
        let mut script = Script::new([with(vec![]), with(bench)]);
        let (ended, _) = drive(&mut started, &Guards::default(), &mut script, None, None);
        assert_eq!(met(ended).summary, "bench (9) matches 'bench'");

        let at = |exists| {
            Some(Snapshot {
                files: vec![("job.done".into(), exists)],
                ..Snapshot::default()
            })
        };
        let mut file = File::new("job.done".into(), false, Duration::ZERO);
        let mut script = Script::new([at(false), at(false), at(true)]);
        let (ended, waited) = drive(&mut file, &Guards::default(), &mut script, None, None);
        assert_eq!(met(ended).summary, "job.done exists");
        assert_eq!(waited, Duration::from_secs(2));
    }

    #[test]
    fn a_process_wait_that_names_a_script_is_an_error() {
        let query = ProcQuery {
            pattern: "runq".into(),
            full: false,
        };
        let proc = |name: &str| {
            vec![Proc {
                pid: 9,
                name: name.into(),
            }]
        };
        let script = Snapshot {
            scripts: vec![(query.clone(), proc("python3"))],
            ..Snapshot::default()
        };
        let span = Span {
            from: Duration::ZERO,
            to: Duration::ZERO,
        };
        for started in [false, true] {
            let mut wait = Procs::new(query.clone(), started, Duration::ZERO);
            let Err(e) = wait.step(None, &script, span) else {
                panic!("a script was taken for no process");
            };
            assert!(e.to_string().contains("Add --full"), "{e}");
        }
        // A process of that name ran, so the wait was for it.
        let named = Snapshot {
            procs: vec![(query.clone(), proc("runq"))],
            ..Snapshot::default()
        };
        let mut wait = Procs::new(query, false, Duration::ZERO);
        let mut answers = Script::new([Some(named), Some(script)]);
        let (ended, _) = drive(&mut wait, &Guards::default(), &mut answers, None, None);
        assert_eq!(met(ended).summary, "No process matches 'runq'");
    }

    #[test]
    fn a_restart_is_not_taken_for_the_end_of_what_ran() {
        let query = ProcQuery {
            pattern: "train".into(),
            full: false,
        };
        let service = UnitQuery {
            name: "bench".into(),
            system: false,
        };
        let check = |boot: &str, runs: bool| {
            let train = Proc {
                pid: 7,
                name: "train".into(),
            };
            let state = UnitState {
                load: "loaded".into(),
                active: if runs { "active" } else { "inactive" }.into(),
                ..UnitState::default()
            };
            Some(Snapshot {
                boot: Some(boot.into()),
                alive: if runs { vec![7] } else { vec![] },
                procs: vec![(query.clone(), if runs { vec![train] } else { vec![] })],
                units: vec![(service.clone(), state)],
                ..Snapshot::default()
            })
        };
        let pids = || Pids {
            pids: vec![7],
            any: false,
        };
        let procs = |started| Procs::new(query.clone(), started, Duration::ZERO);
        let go = |condition: &mut dyn Condition, script: [Option<Snapshot>; 3]| {
            let mut script = Script::new(script);
            drive(condition, &Guards::default(), &mut script, Some(5), None).0
        };
        let restart = || [check("a", true), check("a", true), check("b", false)];
        for (condition, what) in [
            (&mut pids() as &mut dyn Condition, "process 7"),
            (&mut procs(false), "a process matching 'train'"),
            (&mut Unit::new(service.clone()), "unit bench"),
        ] {
            let ended = go(condition, restart());
            let text = format!("the machine restarted while {what} ran");
            assert!(
                matches!(&ended, Ended::Stopped(why) if *why == text),
                "{ended:?}"
            );
        }

        // What ended before the restart did end, and what runs again after it is waited for.
        let ended = go(
            &mut pids(),
            [check("a", true), check("a", false), check("b", false)],
        );
        met(ended);
        let ended = go(
            &mut procs(false),
            [check("a", true), check("b", true), check("b", false)],
        );
        met(ended);
        let ended = go(
            &mut procs(true),
            [check("a", false), check("b", false), check("b", true)],
        );
        met(ended);
    }

    #[test]
    fn a_unit_that_never_ran_is_an_error() {
        let query = UnitQuery {
            name: "job".into(),
            system: false,
        };
        let unit = |load: &str, active: &str, ran| Snapshot {
            units: vec![(
                query.clone(),
                UnitState {
                    load: load.into(),
                    active: active.into(),
                    ran,
                    ..UnitState::default()
                },
            )],
            ..Snapshot::default()
        };
        let span = Span {
            from: Duration::ZERO,
            to: Duration::ZERO,
        };
        let never = unit("not-found", "inactive", Some(false));
        let Err(e) = Unit::new(query.clone()).step(None, &never, span) else {
            panic!("a wrong name was taken for a unit that stopped");
        };
        assert!(e.to_string().contains("pass --system"), "{e}");
        // One that ran, may have, or was seen running has stopped.
        for answers in [
            vec![unit("not-found", "inactive", Some(true))],
            vec![unit("not-found", "inactive", None)],
            vec![unit("loaded", "active", None), never],
        ] {
            let mut answers = Script::new(answers.into_iter().map(Some));
            let mut wait = Unit::new(query.clone());
            let (ended, _) = drive(&mut wait, &Guards::default(), &mut answers, None, None);
            assert_eq!(met(ended).summary, "Unit job is gone");
        }
    }

    #[test]
    fn pid_waits_end_on_all_or_any() {
        let alive = |pids: &[u32]| {
            Some(Snapshot {
                alive: pids.to_vec(),
                ..Snapshot::default()
            })
        };
        let mut all = Pids {
            pids: vec![1, 2],
            any: false,
        };
        let mut script = Script::new([alive(&[1, 2]), alive(&[2]), alive(&[])]);
        let (ended, waited) = drive(&mut all, &Guards::default(), &mut script, None, None);
        assert_eq!(met(ended).summary, "Processes 1, 2 exited");
        assert_eq!(waited, Duration::from_secs(2));

        let mut any = Pids {
            pids: vec![1, 2],
            any: true,
        };
        let mut script = Script::new([alive(&[1, 2]), alive(&[2])]);
        let (ended, _) = drive(&mut any, &Guards::default(), &mut script, None, None);
        assert_eq!(met(ended).summary, "Process 1 exited");
    }

    /// Answers in turn: a status, a status and what matched after a space, or none.
    fn answers(texts: &[&str]) -> Script {
        Script::new(texts.iter().map(|text| {
            let (status, found) = match text.split_once(' ') {
                Some((status, found)) => (status, Some(found.to_string())),
                None => (*text, None),
            };
            let answer = match status.parse() {
                Ok(status) => Answer::Got(Reply {
                    status,
                    digest: found.clone(),
                    found,
                }),
                Err(_) => Answer::Nothing("no answer (refused)".into()),
            };
            Some(Snapshot {
                http: Some(answer),
                ..Snapshot::default()
            })
        }))
    }

    fn http(pattern: Option<&str>, statuses: &str) -> Http {
        let query = HttpQuery {
            url: "http://box/health".into(),
            body: pattern.is_some(),
            pattern: pattern.map(str::to_string),
            statuses: crate::units::statuses(statuses).unwrap(),
            ..HttpQuery::default()
        };
        Http::new(query)
    }

    /// How a wait ended and after how many seconds, giving up after 20.
    fn run_http(mut http: Http, texts: &[&str]) -> (Ended, u64) {
        let mut script = answers(texts);
        let (ended, waited) = drive(&mut http, &Guards::default(), &mut script, Some(20), None);
        (ended, waited.as_secs())
    }

    #[test]
    fn an_http_wait_ends_with_a_fitting_answer() {
        let (ended, waited) = run_http(http(None, "2xx"), &["none", "503", "204"]);
        assert_eq!(waited, 2);
        assert_eq!(
            met(ended).summary,
            "http://box/health answers 204 No Content"
        );

        let ready = || http(Some("v2"), "2xx");
        assert_eq!(
            ready().describe(),
            "http://box/health to answer with 2xx and match 'v2'"
        );
        // A match in an error page does not count.
        let (ended, waited) = run_http(ready(), &["200", "500 v2", "200 v2"]);
        assert_eq!(waited, 2);
        let outcome = met(ended);
        assert_eq!(
            outcome.summary,
            "http://box/health answers 200 OK and matches 'v2'"
        );
        assert_eq!(outcome.lines, ["v2"]);
        assert_eq!(outcome.detail, json!({ "status": 200, "match": "v2" }));

        for (texts, status) in [
            (["200"], "200 OK, no match"),
            (["503"], "503 Service Unavailable"),
            (["none"], "no answer (refused)"),
        ] {
            let (ended, _) = run_http(ready(), &texts);
            assert!(
                matches!(&ended, Ended::TimedOut(last) if last == status),
                "{ended:?}"
            );
        }

        let mut held = http(None, "404,5xx");
        held.need = Duration::from_secs(2);
        let (ended, waited) = run_http(held, &["404", "200", "500", "404", "404"]);
        assert_eq!(waited, 4);
        assert_eq!(
            met(ended).summary,
            "http://box/health answers 404 Not Found for 2s"
        );
    }

    #[test]
    fn an_http_wait_for_a_change_compares_fitting_answers_only() {
        let mut http = http(Some("v[0-9]"), "2xx");
        http.changed = true;
        assert_eq!(
            http.describe(),
            "what 'v[0-9]' matches at http://box/health to change"
        );
        let texts = [
            "none", "500 v0", "200 v1", "none", "200", "200 v1", "200 v2",
        ];
        let (ended, waited) = run_http(http, &texts);
        assert_eq!(waited, 6);
        let outcome = met(ended);
        assert_eq!(
            outcome.summary,
            "What 'v[0-9]' matches at http://box/health changed"
        );
        assert_eq!(outcome.lines, ["v2"]);
        assert_eq!(outcome.detail["before"], "v1");

        for (texts, status) in [
            (["200 v1", "200 v1"], "200 OK, unchanged"),
            (["200 v1", "200 v2"], "200 OK, changed"),
        ] {
            let mut held = self::http(Some("v[0-9]"), "2xx");
            (held.changed, held.need) = (true, Duration::from_secs(60));
            let (ended, _) = run_http(held, &texts);
            assert!(
                matches!(&ended, Ended::TimedOut(last) if last == status),
                "{ended:?}"
            );
        }
    }

    #[test]
    fn an_http_wait_for_the_end_takes_any_other_answer() {
        for (texts, summary) in [
            (["200 v1", "404"], "404 Not Found"),
            (["200 v1", "none"], "no answer (refused)"),
            (["200 v1", "200"], "200 OK, no match"),
        ] {
            let mut http = http(Some("v1"), "2xx");
            http.gone = true;
            let (ended, waited) = run_http(http, &texts);
            assert_eq!(waited, 1);
            assert_eq!(
                met(ended).summary,
                format!("http://box/health does not answer with 2xx and match 'v1': {summary}")
            );
        }
    }

    #[test]
    fn an_http_wait_without_an_answer_to_read_is_an_error() {
        let mut http = http(None, "2xx");
        let now = Span {
            from: Duration::ZERO,
            to: Duration::ZERO,
        };
        let err = |http: &mut Http, answer| {
            let snapshot = Snapshot {
                http: answer,
                ..Snapshot::default()
            };
            http.step(None, &snapshot, now).err().unwrap().to_string()
        };
        assert!(err(&mut http, None).contains("may be older"));
        let failed = Some(Answer::Failed("Failed to read auth.txt".into()));
        assert_eq!(err(&mut http, failed), "Failed to read auth.txt");
    }
}
