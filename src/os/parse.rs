//! Readers for the text and buffers the kernel hands out, kept apart from the calls that fetch
//! them so their tests run on every OS.

use anyhow::{Context, Result};

use crate::stats::{Battery, CpuTime, Gpu, Load, Memory, Power};

/// Per-CPU time from /proc/stat. The fields are user, nice, system, idle, iowait, irq, softirq,
/// and steal, and guest time is already counted in user.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub fn proc_stat(text: &str) -> Vec<CpuTime> {
    text.lines()
        .filter_map(|line| {
            let mut fields = line.split_whitespace();
            // The line for all CPUs together is plain `cpu`, which this skips.
            let cpu = fields.next()?.strip_prefix("cpu")?.parse().ok()?;
            let ticks: Vec<u64> = fields.map(|f| f.parse().unwrap_or(0)).collect();
            let at = |i: usize| ticks.get(i).copied().unwrap_or(0);
            Some(CpuTime {
                cpu,
                busy: at(0) + at(1) + at(2) + at(5) + at(6) + at(7),
                idle: at(3) + at(4),
            })
        })
        .collect()
}

/// Memory from /proc/meminfo, whose sizes are in KiB.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub fn meminfo(text: &str) -> Result<Memory> {
    let field = |name: &str| {
        text.lines().find_map(|line| {
            let value = line.strip_prefix(name)?.strip_prefix(':')?;
            let kib: u64 = value.trim().strip_suffix("kB")?.trim().parse().ok()?;
            Some(kib * 1024)
        })
    };
    let total = field("MemTotal").context("/proc/meminfo has no MemTotal")?;
    // Kernels before 3.14 have no MemAvailable, and free memory plus caches comes close to it.
    let available = field("MemAvailable").unwrap_or_else(|| {
        ["MemFree", "Buffers", "Cached"]
            .iter()
            .filter_map(|name| field(name))
            .sum()
    });
    Ok(Memory { total, available })
}

/// Where each disk is mounted, from /proc/self/mountinfo, with the root first whatever holds it. A
/// disk mounted twice is listed once. Read-only and network mounts are left out, and so are single
/// files, such as the /etc/hosts Docker mounts in a container.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub fn mounts(text: &str, is_folder: impl Fn(&str) -> bool) -> Vec<String> {
    let mut seen = Vec::new();
    let mut found = vec!["/".to_string()];
    for line in text.lines() {
        // A varying number of optional fields ends at the lone dash.
        let Some((mount, source)) = line.split_once(" - ") else {
            continue;
        };
        let mount: Vec<&str> = mount.split(' ').collect();
        let source: Vec<&str> = source.split(' ').collect();
        let (Some(&at), Some(&options), Some(&device)) =
            (mount.get(4), mount.get(5), source.get(1))
        else {
            continue;
        };
        let read_only = |options: &str| options.split(',').any(|o| o == "ro");
        if at == "/" {
            seen.push(device);
        } else if device.starts_with("/dev/")
            && !read_only(options)
            && !source.get(2).is_some_and(|options| read_only(options))
            && !seen.contains(&device)
        {
            let at = unescape(at);
            if is_folder(&at) {
                seen.push(device);
                found.push(at);
            }
        }
    }
    found
}

/// A mount point as the kernel writes it, with spaces, tabs, newlines, and backslashes as `\040`.
fn unescape(text: &str) -> String {
    let mut out = text.to_string();
    for (code, plain) in [
        ("\\040", " "),
        ("\\011", "\t"),
        ("\\012", "\n"),
        ("\\134", "\\"),
    ] {
        out = out.replace(code, plain);
    }
    out
}

/// The name, state, and parent of a process from /proc/PID/stat. The name sits in parentheses and
/// may hold spaces and parentheses itself, so it ends at the last one.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub fn pid_stat(text: &str) -> Option<(String, char, u32)> {
    let open = text.find('(')?;
    let close = text.rfind(')')?;
    let name = text.get(open + 1..close)?.to_string();
    let mut rest = text.get(close + 1..)?.split_whitespace();
    let state = rest.next()?.chars().next()?;
    let ppid = rest.next()?.parse().ok()?;
    Some((name, state, ppid))
}

/// When a process started, in clock ticks since boot, from /proc/PID/stat.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub fn start_time(text: &str) -> Option<u64> {
    let close = text.rfind(')')?;
    text.get(close + 1..)?
        .split_whitespace()
        .nth(19)?
        .parse()
        .ok()
}

/// The arguments in a macOS KERN_PROCARGS2 buffer: the argument count, the executable's path,
/// NUL padding, then the arguments, each ending in a NUL.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub fn procargs2(buf: &[u8]) -> Option<String> {
    let argc = i32::from_ne_bytes(buf.get(..4)?.try_into().ok()?);
    let rest = &buf[4..];
    let mut at = rest.iter().position(|&b| b == 0)?;
    while rest.get(at) == Some(&0) {
        at += 1;
    }
    let args: Vec<String> = rest[at..]
        .split(|&b| b == 0)
        .take(usize::try_from(argc).ok()?)
        .map(|arg| String::from_utf8_lossy(arg).into_owned())
        .collect();
    (!args.is_empty()).then(|| args.join(" "))
}

/// A number from a Mac's power controller, given its type. Apple silicon has `flt `. Intel Macs have
/// fixed-point types such as `sp78` and `sp96`, whose last digit counts the bits of the fraction.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub fn smc_number(kind: [u8; 4], bytes: &[u8]) -> Option<f64> {
    match kind {
        [b'f', b'l', b't', b' '] => Some(f32::from_le_bytes(*bytes.first_chunk()?).into()),
        [b's', b'p', _, fraction] => {
            let bits = char::from(fraction).to_digit(16)?;
            let value = i16::from_be_bytes(*bytes.first_chunk()?);
            Some(f64::from(value) / f64::from(1u32 << bits))
        }
        _ => None,
    }
}

/// The time each queue of a Raspberry Pi's GPU has been busy, with the time now, from the v3d
/// driver's gpu_stats. Its columns are the queue, the time now, the jobs, and the time spent on them.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub fn v3d_stats(text: &str) -> Vec<(i64, i64)> {
    let queue = |line: &str| {
        let mut fields = line.split_whitespace().skip(1);
        let now = fields.next()?.parse().ok()?;
        Some((fields.nth(1)?.parse().ok()?, now))
    };
    text.lines().filter_map(queue).collect()
}

/// The milliseconds something has been awake, given the time now and the time it has slept. The time
/// slept starts over after 32 bits, which leaves no jump in what is kept to 32 bits here.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub fn awake_ms(now: i64, asleep: i64) -> i64 {
    (now - asleep).rem_euclid(1 << 32)
}

/// The GPUs nvidia-smi lists as `name, percent busy, MiB used, MiB in all, watts`, without those that do
/// not say how busy they are.
#[cfg_attr(target_os = "macos", allow(dead_code))]
pub fn nvidia_smi(text: &str) -> Vec<Gpu> {
    let gpu = |line: &str| {
        let mut fields = line.rsplitn(5, ',').map(str::trim);
        let watts = fields.next()?.parse().ok();
        let mib = |field: Option<&str>| Some(field?.parse::<u64>().ok()? << 20);
        let (total, used) = (mib(fields.next()), mib(fields.next()));
        let percent = fields.next()?.parse().ok()?;
        Some(Gpu {
            name: fields.next()?.to_string(),
            load: Load::Percent(percent),
            memory: total.zip(used).map(|(total, used)| Memory {
                total,
                available: total.saturating_sub(used),
            }),
            watts,
        })
    };
    text.lines().filter_map(gpu).collect()
}

/// A field of a power supply's uevent.
fn field<'a>(text: &'a str, name: &str) -> Option<&'a str> {
    let mut lines = text.lines();
    lines.find_map(|line| {
        let line = line.strip_prefix("POWER_SUPPLY_")?;
        Some(line.strip_prefix(name)?.strip_prefix('=')?.trim())
    })
}

fn number(text: &str, name: &str) -> Option<f64> {
    field(text, name)?.parse().ok()
}

/// The machine's own supplies, without the batteries of a mouse or keyboard, or one taken out.
fn own_supplies(supplies: &[(String, String)]) -> impl Iterator<Item = &(String, String)> {
    supplies.iter().filter(|(kind, text)| {
        let taken_out = kind == "Battery" && field(text, "PRESENT") == Some("0");
        field(text, "SCOPE") != Some("Device") && !taken_out
    })
}

/// The watts the machine draws from its batteries, given what `power` is given. Plugged in, it also draws
/// from the outlet, which nothing measures.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub fn draw(supplies: &[(String, String)]) -> Option<f64> {
    if power(supplies).plugged_in {
        return None;
    }
    let batteries = own_supplies(supplies).filter(|(kind, _)| kind == "Battery");
    // These are in millionths of a watt, an amp, and a volt.
    let watts = batteries.map(|(_, text)| match number(text, "POWER_NOW") {
        Some(power) => Some(power.abs() / 1e6),
        None => Some(number(text, "CURRENT_NOW")?.abs() * number(text, "VOLTAGE_NOW")? / 1e12),
    });
    watts.sum::<Option<f64>>().filter(|&watts| watts > 0.0)
}

/// What the machine runs on, given the type and uevent of each entry in /sys/class/power_supply.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub fn power(supplies: &[(String, String)]) -> Power {
    let mut outside = Vec::new();
    let mut batteries = Vec::new();
    for (kind, text) in own_supplies(supplies) {
        match kind.as_str() {
            "Battery" => batteries.extend(number(text, "CAPACITY").map(|percent| (percent, text))),
            "UPS" => {}
            _ => outside.extend(number(text, "ONLINE").map(|online| online > 0.0)),
        }
    }
    let any = |status: &str| {
        let mut texts = batteries.iter().map(|(_, text)| text);
        texts.any(|text| field(text, "STATUS") == Some(status))
    };
    // A battery twice the size counts twice, if they all give it in energy or all in charge.
    let sizes = ["ENERGY_FULL", "CHARGE_FULL"].iter().find_map(|name| {
        let size = |(_, text): &(f64, &String)| number(text, name).filter(|&size| size > 0.0);
        batteries.iter().map(size).collect::<Option<Vec<f64>>>()
    });
    let sizes = sizes.unwrap_or_else(|| vec![1.0; batteries.len()]);
    let charges = batteries.iter().map(|&(percent, _)| percent);
    let left: f64 = charges.zip(&sizes).map(|(p, size)| p * size).sum();
    Power {
        plugged_in: match outside.is_empty() {
            true => !any("Discharging"),
            false => outside.contains(&true),
        },
        battery: (!batteries.is_empty()).then(|| Battery {
            percent: left / sizes.iter().sum::<f64>(),
            charging: any("Charging"),
        }),
    }
}

/// A device's name from pci.ids, given its IDs as four hexadecimal digits. A name in brackets is the
/// one it is sold under, as in `Alder Lake-S GT1 [UHD Graphics 770]`.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub fn pci_name(ids: &str, vendor: &str, device: &str) -> Option<String> {
    let mut lines = ids.lines().skip_while(|line| !line.starts_with(vendor));
    lines.next()?;
    let mut devices = lines.take_while(|line| line.starts_with(['\t', '#']));
    let line = devices.find_map(|line| line.strip_prefix('\t')?.strip_prefix(device))?;
    let sold_as = line
        .split_once('[')
        .and_then(|(_, rest)| rest.split_once(']'));
    Some(sold_as.map_or(line, |(name, _)| name).trim().to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mounts_lists_each_writable_disk_once() {
        let text = "35 44 0:30 / /run rw,nosuid shared:12 - tmpfs tmpfs rw,mode=755\n\
                    45 1 0:37 /root / rw,relatime shared:1 - btrfs /dev/nvme0n1p3 rw,subvol=/root\n\
                    63 45 0:37 /home /home rw,relatime shared:163 - btrfs /dev/nvme0n1p3 rw\n\
                    55 44 7:0 / /snap/bare/5 ro,nodev shared:116 - squashfs /dev/loop0 ro\n\
                    70 45 8:17 / /media/me/My\\040Disk rw - exfat /dev/sdb1 rw\n\
                    71 45 8:33 / /mnt/old rw - ntfs3 /dev/sdc1 ro\n\
                    72 45 0:60 / /mnt/share rw shared:9 master:2 - nfs4 nas:/share rw\n";
        assert_eq!(mounts(text, |_| true), ["/", "/media/me/My Disk"]);
    }

    #[test]
    fn mounts_lists_the_root_of_a_container_and_its_volumes() {
        let text = "900 800 0:55 / / rw,relatime master:1 - overlay overlay rw,lowerdir=/a\n\
                    901 900 8:2 /hosts /etc/hosts rw,relatime - ext4 /dev/sda2 rw\n\
                    902 900 8:2 /vol /data rw,relatime - ext4 /dev/sda2 rw\n";
        let is_folder = |at: &str| at != "/etc/hosts";
        assert_eq!(mounts(text, is_folder), ["/", "/data"]);
        assert_eq!(mounts("", is_folder), ["/"]);
    }

    #[test]
    fn proc_stat_reads_each_cpu_and_skips_the_total() {
        let text = "cpu  10 0 10 100 0 0 0 0 0 0\n\
                    cpu0 4 1 2 50 5 1 1 1 9 0\n\
                    cpu2 3 0 1 40\n\
                    intr 12345 0 0\n";
        let cpus = proc_stat(text);
        assert_eq!(
            cpus,
            [
                CpuTime {
                    cpu: 0,
                    busy: 10,
                    idle: 55
                },
                CpuTime {
                    cpu: 2,
                    busy: 4,
                    idle: 40
                }
            ]
        );
    }

    #[test]
    fn meminfo_prefers_mem_available() {
        let text = "MemTotal:       32768 kB\nMemFree:  1024 kB\nMemAvailable:   16384 kB\n\
                    Buffers: 512 kB\nCached: 2048 kB\n";
        let memory = meminfo(text).unwrap();
        assert_eq!(memory.total, 32 << 20);
        assert_eq!(memory.available, 16 << 20);
        let old = "MemTotal: 32768 kB\nMemFree: 1024 kB\nBuffers: 512 kB\nCached: 2048 kB\n";
        assert_eq!(meminfo(old).unwrap().available, 3584 << 10);
        assert!(meminfo("MemFree: 1 kB\n").is_err());
    }

    #[test]
    fn start_time_counts_from_the_end_of_the_name() {
        let text = "1 (a (b) c) S 0 1 1 0 -1 4194560 1 2 3 4 5 6 7 8 20 0 1 0 520 1000 10";
        assert_eq!(start_time(text), Some(520));
        assert_eq!(start_time("1 (tini) S 0"), None);
    }

    #[test]
    fn pid_stat_handles_parentheses_in_names() {
        let text = "4242 (my (odd) prog) S 17 4242 4242 0 -1 4194560";
        assert_eq!(pid_stat(text), Some(("my (odd) prog".to_string(), 'S', 17)));
        assert_eq!(pid_stat("garbage"), None);
    }

    #[test]
    fn v3d_stats_give_the_time_each_queue_was_busy() {
        let text = "queue\ttimestamp\tjobs\truntime\nbin\t1000\t3\t250\nrender\t1000\t9\t900\n";
        assert_eq!(v3d_stats(text), [(250, 1000), (900, 1000)]);
    }

    #[test]
    fn time_awake_does_not_jump_when_the_time_asleep_starts_over() {
        let now = (1 << 32) + 5_000;
        let before = awake_ms(now, (1 << 32) - 6);
        assert_eq!(before, 5_006);
        // Awake for 200 of the next 1000 ms.
        assert_eq!(awake_ms(now + 1000, 794), before + 200);
    }

    #[test]
    fn nvidia_smi_lists_gpus_that_say_how_busy_they_are() {
        let text = "NVIDIA GeForce RTX 4070, 7, 629, 12282, 6.20\nQuadro, [N/A], 1, 2, 3\nTesla, 50, [N/A], 8, [N/A]\n";
        let gpus = nvidia_smi(text);
        assert_eq!(gpus.len(), 2);
        assert_eq!(gpus[0].name, "NVIDIA GeForce RTX 4070");
        assert_eq!(gpus[0].load, Load::Percent(7.0));
        assert_eq!(gpus[0].memory.unwrap().total, 12282 << 20);
        assert_eq!(gpus[0].memory.unwrap().used(), 629 << 20);
        assert_eq!((gpus[1].name.as_str(), gpus[1].memory), ("Tesla", None));
        assert_eq!((gpus[0].watts, gpus[1].watts), (Some(6.2), None));
    }

    #[test]
    fn power_reads_the_machines_own_batteries() {
        let read = |supplies: &[(&str, &str)]| {
            let supply = |(kind, fields): &(&str, &str)| {
                let lines = fields.split(' ').map(|f| format!("POWER_SUPPLY_{f}\n"));
                (kind.to_string(), lines.collect())
            };
            let power = power(&supplies.iter().map(supply).collect::<Vec<_>>());
            let battery = power.battery.map(|b| (b.percent, b.charging));
            (power.plugged_in, battery)
        };
        let mouse = ("Battery", "STATUS=Discharging SCOPE=Device CAPACITY=9");
        let low = "STATUS=Discharging CAPACITY=20 CAPACITY_LEVEL=Normal ENERGY_FULL=50000000";
        let unplugged = [("Mains", "ONLINE=0"), ("Battery", low), mouse];
        assert_eq!(read(&unplugged), (false, Some((20.0, false))));
        // One battery fills while the other, twice its size, waits.
        let second = "STATUS=Charging CAPACITY=80 ENERGY_FULL=25000000";
        let two = [("USB", "ONLINE=1"), ("Battery", low), ("Battery", second)];
        assert_eq!(read(&two), (true, Some((40.0, true))));
        let no_size = [("Battery", low), ("Battery", "STATUS=Full CAPACITY=80")];
        assert_eq!(read(&no_size), (false, Some((50.0, false))));
        // Energy and charge do not compare.
        let in_charge = "STATUS=Full CAPACITY=80 CHARGE_FULL=5000000";
        let mixed = [("Battery", low), ("Battery", in_charge)];
        assert_eq!(read(&mixed), (false, Some((50.0, false))));
        // Charging stopped at a limit, with no adapter listed.
        let held = [("Battery", "STATUS=Not charging CAPACITY=80")];
        assert_eq!(read(&held), (true, Some((80.0, false))));
        assert_eq!(read(&[mouse]), (true, None));
        assert_eq!(read(&[]), (true, None));
    }

    #[test]
    fn smc_numbers_are_floating_or_fixed_point() {
        assert_eq!(smc_number(*b"flt ", &16.25f32.to_le_bytes()), Some(16.25));
        assert_eq!(smc_number(*b"sp78", &[0x10, 0x40, 0]), Some(16.25));
        assert_eq!(smc_number(*b"sp96", &[0x04, 0x10]), Some(16.25));
        assert_eq!(smc_number(*b"sp78", &[0xff, 0x00]), Some(-1.0));
        assert_eq!(smc_number(*b"sp78", &[0x10]), None);
        assert_eq!(smc_number(*b"ui8 ", &[7, 0, 0, 0]), None);
    }

    #[test]
    fn draw_is_what_the_batteries_give_off_while_unplugged() {
        let read = |supplies: &[(&str, &str)]| {
            let supply = |(kind, fields): &(&str, &str)| {
                let lines = fields.split(' ').map(|f| format!("POWER_SUPPLY_{f}\n"));
                (kind.to_string(), lines.collect())
            };
            draw(&supplies.iter().map(supply).collect::<Vec<_>>())
        };
        let in_power = (
            "Battery",
            "STATUS=Discharging CAPACITY=50 POWER_NOW=9500000",
        );
        let in_current = (
            "Battery",
            "STATUS=Discharging CAPACITY=50 CURRENT_NOW=-500000 VOLTAGE_NOW=12000000",
        );
        let mouse = ("Battery", "SCOPE=Device CAPACITY=9 POWER_NOW=1000000");
        assert_eq!(read(&[in_power, mouse]), Some(9.5));
        assert_eq!(read(&[in_power, in_current]), Some(15.5));
        assert_eq!(read(&[("Mains", "ONLINE=1"), in_power]), None);
        // One that does not say leaves the sum short.
        let silent = ("Battery", "STATUS=Discharging CAPACITY=50");
        assert_eq!(read(&[in_power, silent]), None);
        let taken_out = ("Battery", "STATUS=Unknown PRESENT=0");
        assert_eq!(read(&[in_power, taken_out]), Some(9.5));
        assert_eq!(read(&[mouse]), None);
        assert_eq!(read(&[]), None);
    }

    #[test]
    fn pci_names_are_the_ones_devices_are_sold_under() {
        let ids = "# comment\n1002  AMD\n\t4680  Other\n8086  Intel Corporation\n\t0007  82379AB\n\
                   \t4680  Alder Lake-S GT1 [UHD Graphics 770]\n\t\t1043 8694  Board\n\
                   \t9a49  Iris Xe Graphics\n8087  Intel Corp.\n\t9999  Hub\n";
        let name = |device| pci_name(ids, "8086", device);
        assert_eq!(name("4680").as_deref(), Some("UHD Graphics 770"));
        assert_eq!(name("9a49").as_deref(), Some("Iris Xe Graphics"));
        assert_eq!(name("9999"), None);
        assert_eq!(pci_name(ids, "ffff", "4680"), None);
    }

    #[test]
    fn procargs2_joins_the_arguments_after_the_path() {
        let mut buf = 3i32.to_ne_bytes().to_vec();
        buf.extend(b"/usr/bin/python3\0\0\0\0python3\0run.py\0--fast\0PATH=/bin\0");
        assert_eq!(procargs2(&buf).as_deref(), Some("python3 run.py --fast"));
        assert_eq!(procargs2(&[1, 0]), None);
    }
}
