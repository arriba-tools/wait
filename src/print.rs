//! The print command: the CPU, memory, disk, GPU, battery, and power numbers the waits compare against.

use anyhow::{Context, Result};
use serde_json::json;

use crate::cli::PrintArgs;
use crate::output::{print_json, table};
use crate::probe::{self, Probes, Snapshot};
use crate::remote::Remote;
use crate::stats::{Counters, Gpu, Kind, Memory, Power, Space, Usage, gpu_use};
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
    let path = args.path.as_deref().unwrap_or(".");
    let probes = Probes {
        counters: true,
        gpus: true,
        disks: vec![path.to_string()],
        every_disk: true,
        power: true,
        draw: true,
        energy: true,
        ..Probes::default()
    };
    let first = source.take(&probes)?;
    std::thread::sleep(args.interval);
    let second = source.take(&probes)?;
    let counters = second
        .counters
        .as_ref()
        .context("The reading has no counters")?;
    let before = first.counters.context("The reading has no counters")?;
    let usage = Usage::between(&before, counters);
    let before = first.gpus.unwrap_or_default();
    let gpus = second.gpus.as_ref().map(|now| gpu_use(&before, now));
    // A filesystem such as /proc reports no size.
    let sized = |disks: &[Disk]| {
        let sized = disks.iter().filter(|(_, space)| space.total > 0);
        sized.cloned().collect::<Vec<_>>()
    };
    let disks = Disks {
        one: sized(&second.disks),
        every: second.every_disk.as_deref().map(sized),
    };
    let gpus = gpus.as_deref();
    let energy = first.energy.zip(second.energy);
    let cpu = energy.and_then(|(before, now)| now.watts(&before));
    match json {
        true => print_json(&report(args, counters, &usage, cpu, &disks, gpus, &second)),
        false => {
            println!(
                "{}",
                text(args, counters, &usage, cpu, &disks, gpus, &second)
            );
            Ok(())
        }
    }
}

/// Where a disk is mounted, or a path on it, and its space.
type Disk = (String, Space);

struct Disks {
    /// The disk holding the path asked about, empty when its space is not known.
    one: Vec<Disk>,
    every: Option<Vec<Disk>>,
}

fn round(value: f64) -> f64 {
    (value * 10.0).round() / 10.0
}

fn memory_report(memory: &Memory) -> serde_json::Value {
    json!({
        "total": memory.total,
        "available": memory.available,
        "used": memory.used(),
        "used_percent": round(share(memory.used(), memory.total)),
    })
}

fn disk_report((path, space): &Disk) -> serde_json::Value {
    json!({
        "path": path,
        "total": space.total,
        "available": space.available,
        "available_percent": round(share(space.available, space.total)),
    })
}

fn watts(now: &Snapshot) -> Option<f64> {
    now.draw.as_ref()?.watts
}

fn battery_report(power: &Power) -> Option<serde_json::Value> {
    let battery = power.battery?;
    Some(json!({
        "percent": round(battery.percent),
        "charging": battery.charging,
        "plugged_in": power.plugged_in,
    }))
}

fn report(
    args: &PrintArgs,
    counters: &Counters,
    usage: &Usage,
    cpu_watts: Option<f64>,
    disks: &Disks,
    gpus: Option<&[(&Gpu, f64)]>,
    now: &Snapshot,
) -> serde_json::Value {
    let gpus = gpus.map(|gpus| {
        let gpu = |(gpu, busy): &(&Gpu, f64)| {
            json!({
                "name": gpu.name,
                "busy_percent": round(*busy),
                "memory": gpu.memory.as_ref().map(memory_report),
                "watts": gpu.watts.map(round),
            })
        };
        gpus.iter().map(gpu).collect::<Vec<_>>()
    });
    json!({
        "on": args.on,
        "interval_seconds": args.interval.as_secs_f64(),
        "cpu": {
            "busy_percent": round(usage.all()),
            "cpus": counters.cpus.len(),
            "cores": counters.cores.len(),
            "watts": cpu_watts.map(round),
        },
        "cores": counters.cores.iter().map(|core| json!({
            "cpus": core.cpus,
            "kind": core.kind,
            "busy_percent": core.cpus.iter().map(|&cpu| round(usage.cpu(cpu))).collect::<Vec<_>>(),
        })).collect::<Vec<_>>(),
        "memory": memory_report(&counters.memory),
        "disk": disks.one.first().map(disk_report),
        "disks": disks.every.as_ref().map(|every| every.iter().map(disk_report).collect::<Vec<_>>()),
        "gpus": gpus,
        "battery": now.power.as_ref().and_then(battery_report),
        "power": watts(now).map(|watts| json!({ "watts": round(watts) })),
    })
}

fn text(
    args: &PrintArgs,
    counters: &Counters,
    usage: &Usage,
    cpu_watts: Option<f64>,
    disks: &Disks,
    gpus: Option<&[(&Gpu, f64)]>,
    now: &Snapshot,
) -> String {
    let memory = counters.memory;
    let mut out = String::new();
    if let Some(host) = &args.on {
        out += &format!("On {host}\n");
    }
    out += &format!(
        "CPU     {:.1}% busy over {}, {} CPUs in {} cores",
        usage.all(),
        duration_text(args.interval),
        counters.cpus.len(),
        counters.cores.len()
    );
    if let Some(watts) = cpu_watts {
        out += &format!(", {watts:.1} W");
    }
    out.push('\n');
    out += &format!(
        "Memory  {} used of {} ({:.1}%), {} available\n",
        bytes_text(memory.used()),
        bytes_text(memory.total),
        share(memory.used(), memory.total),
        bytes_text(memory.available)
    );
    let shown = match (&args.path, &disks.every) {
        (None, Some(every)) => every,
        _ => &disks.one,
    };
    for (path, space) in shown {
        out += &format!(
            "Disk    {} available of {} ({:.1}%), on {}\n",
            bytes_text(space.available),
            bytes_text(space.total),
            share(space.available, space.total),
            path
        );
    }
    for (gpu, busy) in gpus.unwrap_or_default() {
        out += &format!("GPU     {busy:.1}% busy, {}", gpu.name);
        if let Some(memory) = gpu.memory {
            let (used, total) = (bytes_text(memory.used()), bytes_text(memory.total));
            out += &format!(", {used} used of {total}");
        }
        if let Some(watts) = gpu.watts {
            out += &format!(", {watts:.1} W");
        }
        out.push('\n');
    }
    let power = now.power.as_ref();
    if let Some((power, battery)) = power.and_then(|power| Some((power, power.battery?))) {
        let state = match (battery.charging, power.plugged_in) {
            (true, _) => "charging",
            (false, true) => "plugged in, not charging",
            (false, false) => "on battery power",
        };
        out += &format!("Battery {:.1}% left, {state}\n", battery.percent);
    }
    if let Some(watts) = watts(now) {
        out += &format!("Power   {watts:.1} W\n");
    }
    out.push('\n');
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
