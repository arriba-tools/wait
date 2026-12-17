//! The print command: the CPU and memory numbers the waits compare against.

use anyhow::{Context, Result};
use serde_json::json;

use crate::cli::PrintArgs;
use crate::output::{print_json, table};
use crate::probe::{self, Probes};
use crate::remote::Remote;
use crate::stats::{Counters, Kind, Usage};
use crate::units::{bytes_text, cpus_text, duration_text, share};
use crate::wait::{Local, Source};

pub fn run(args: &PrintArgs, json: bool) -> Result<()> {
    if args.raw {
        let probes = match &args.probe {
            Some(hex) => probe::decode(hex)?,
            None => Probes {
                counters: true,
                ..Probes::default()
            },
        };
        println!("{}", serde_json::to_string(&probe::take(&probes)?)?);
        return Ok(());
    }
    let mut source: Box<dyn Source> = match &args.on {
        Some(host) => Box::new(Remote::new(host)?),
        None => Box::new(Local::default()),
    };
    let probes = Probes {
        counters: true,
        ..Probes::default()
    };
    let first = source
        .take(&probes)?
        .counters
        .context("The reading has no counters")?;
    std::thread::sleep(args.interval);
    let second = source
        .take(&probes)?
        .counters
        .context("The reading has no counters")?;
    let usage = Usage::between(&first, &second);
    match json {
        true => print_json(&report(args, &second, &usage)),
        false => {
            println!("{}", text(args, &second, &usage));
            Ok(())
        }
    }
}

fn round(value: f64) -> f64 {
    (value * 10.0).round() / 10.0
}

fn report(args: &PrintArgs, counters: &Counters, usage: &Usage) -> serde_json::Value {
    let memory = counters.memory;
    json!({
        "on": args.on,
        "interval_seconds": args.interval.as_secs_f64(),
        "cpu": {
            "busy_percent": round(usage.all()),
            "cpus": counters.cpus.len(),
            "cores": counters.cores.len(),
        },
        "cores": counters.cores.iter().map(|core| json!({
            "cpus": core.cpus,
            "kind": core.kind,
            "busy_percent": core.cpus.iter().map(|&cpu| round(usage.cpu(cpu))).collect::<Vec<_>>(),
        })).collect::<Vec<_>>(),
        "memory": {
            "total": memory.total,
            "available": memory.available,
            "used": memory.used(),
            "used_percent": round(share(memory.used(), memory.total)),
        },
    })
}

fn text(args: &PrintArgs, counters: &Counters, usage: &Usage) -> String {
    let memory = counters.memory;
    let mut out = String::new();
    if let Some(host) = &args.on {
        out += &format!("On {host}\n");
    }
    out += &format!(
        "CPU     {:.1}% busy over {}, {} CPUs in {} cores\n",
        usage.all(),
        duration_text(args.interval),
        counters.cpus.len(),
        counters.cores.len()
    );
    out += &format!(
        "Memory  {} used of {} ({:.1}%), {} available\n\n",
        bytes_text(memory.used()),
        bytes_text(memory.total),
        share(memory.used(), memory.total),
        bytes_text(memory.available)
    );
    let hybrid = counters
        .cores
        .iter()
        .any(|core| core.kind == Kind::Efficiency);
    let mut rows = vec![vec!["Core".to_string(), "CPUs".into()]];
    if hybrid {
        rows[0].push("Kind".into());
    }
    rows[0].push("Busy".into());
    for (index, core) in counters.cores.iter().enumerate() {
        let mut row = vec![index.to_string(), cpus_text(&core.cpus)];
        if hybrid {
            row.push(match core.kind {
                Kind::Performance => "performance".into(),
                Kind::Efficiency => "efficiency".into(),
            });
        }
        let busy: Vec<String> = core
            .cpus
            .iter()
            .map(|&cpu| format!("{:.0}%", usage.cpu(cpu)))
            .collect();
        row.push(busy.join(" "));
        rows.push(row);
    }
    out + &table(&rows)
}
