//! What each wait command waits for.

use anyhow::{Result, bail};
use serde_json::json;
use std::collections::{HashMap, HashSet};
use std::time::Duration;

use crate::probe::{Container, ContainerState, LogQuery, Probes, ProcQuery, Snapshot, UnitQuery};
use crate::stats::{Core, Counters, Kind, Usage};
use crate::units::{Amount, bytes_text, cpus_text, duration_text, share};
use crate::wait::{Condition, Outcome, Span, Step};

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

/// ` for 10s`, or nothing when the condition need only hold once.
fn for_text(need: Duration) -> String {
    match need.is_zero() {
        true => String::new(),
        false => format!(" for {}", duration_text(need)),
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
}

impl Procs {
    pub fn new(query: ProcQuery, started: bool, need: Duration) -> Procs {
        Procs {
            query,
            started,
            need,
            held: Held::default(),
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

    fn step(&mut self, _: Option<&Snapshot>, now: &Snapshot, span: Span) -> Result<Step> {
        let found = now.procs_of(&self.query);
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
    pub query: UnitQuery,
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

    fn step(&mut self, _: Option<&Snapshot>, now: &Snapshot, _: Span) -> Result<Step> {
        let Some(state) = now.unit_of(&self.query) else {
            bail!("The check returned no state for unit {}", self.query.name);
        };
        if state.running() {
            return Ok(Step::Waiting(format!("{} ({})", state.active, state.sub)));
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
    pub above: bool,
    pub limit: f64,
    pub cpus: Option<Vec<usize>>,
    pub need: Duration,
    held: Held,
}

impl Cpu {
    pub fn new(above: bool, limit: f64, cpus: Option<Vec<usize>>, need: Duration) -> Cpu {
        Cpu {
            above,
            limit,
            cpus,
            need,
            held: Held::default(),
        }
    }

    fn side(&self) -> &'static str {
        match self.above {
            true => "above",
            false => "below",
        }
    }

    fn scope(&self) -> String {
        self.cpus.as_ref().map_or(String::new(), |cpus| {
            format!(" on CPUs {}", cpus_text(cpus))
        })
    }
}

impl Condition for Cpu {
    fn describe(&self) -> String {
        format!(
            "CPU use{} {} {}%{}",
            self.scope(),
            self.side(),
            self.limit,
            for_text(self.need)
        )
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
        let held = match self.above {
            true => busy > self.limit,
            false => busy < self.limit,
        };
        if !self.held.note(held, span, self.need) {
            return Ok(Step::Waiting(format!("CPU use at {}", pct(busy))));
        }
        Ok(Step::Met(Outcome {
            summary: format!(
                "CPU use{} is at {}, {} {}%{}",
                self.scope(),
                pct(busy),
                self.side(),
                self.limit,
                for_text(self.need)
            ),
            detail: json!({ "percent": busy }),
            ..Outcome::default()
        }))
    }
}

pub struct Mem {
    pub used: bool,
    pub above: bool,
    pub limit: Amount,
    pub need: Duration,
    held: Held,
}

impl Mem {
    pub fn new(used: bool, above: bool, limit: Amount, need: Duration) -> Mem {
        Mem {
            used,
            above,
            limit,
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

    fn side(&self) -> &'static str {
        match self.above {
            true => "above",
            false => "below",
        }
    }
}

impl Condition for Mem {
    fn describe(&self) -> String {
        format!(
            "{} {} {}{}",
            self.what(),
            self.side(),
            self.limit,
            for_text(self.need)
        )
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
        let value = self.limit.measure(bytes, memory.total);
        let held = match self.above {
            true => value > self.limit.limit(),
            false => value < self.limit.limit(),
        };
        let reading = format!(
            "{} at {} ({})",
            self.what(),
            bytes_text(bytes),
            pct(share(bytes, memory.total))
        );
        if !self.held.note_at(held, span, self.need) {
            return Ok(Step::Waiting(reading));
        }
        let mut summary = format!(
            "{}, {} {}{}",
            reading,
            self.side(),
            self.limit,
            for_text(self.need)
        );
        summary[..1].make_ascii_uppercase();
        Ok(Step::Met(Outcome {
            summary,
            detail: json!({ "memory": memory }),
            ..Outcome::default()
        }))
    }
}

/// Available space on the disk holding a path, below or above a share of the disk or a size.
pub struct Disk {
    pub path: String,
    pub above: bool,
    pub limit: Amount,
    pub need: Duration,
    held: Held,
}

impl Disk {
    pub fn new(path: String, above: bool, limit: Amount, need: Duration) -> Disk {
        Disk {
            path,
            above,
            limit,
            need,
            held: Held::default(),
        }
    }

    fn side(&self) -> &'static str {
        match self.above {
            true => "above",
            false => "below",
        }
    }
}

impl Condition for Disk {
    fn describe(&self) -> String {
        format!(
            "available space on {} {} {}{}",
            self.path,
            self.side(),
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
        let value = self.limit.measure(space.available, space.total);
        let held = match self.above {
            true => value > self.limit.limit(),
            false => value < self.limit.limit(),
        };
        let reading = format!(
            "available space on {} at {} ({})",
            self.path,
            bytes_text(space.available),
            pct(share(space.available, space.total))
        );
        if !self.held.note_at(held, span, self.need) {
            return Ok(Step::Waiting(reading));
        }
        let mut summary = format!(
            "{}, {} {}{}",
            reading,
            self.side(),
            self.limit,
            for_text(self.need)
        );
        summary[..1].make_ascii_uppercase();
        Ok(Step::Met(Outcome {
            summary,
            detail: json!({ "disk": { "path": self.path, "space": space } }),
            ..Outcome::default()
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::probe::{LogRead, Proc};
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
}
