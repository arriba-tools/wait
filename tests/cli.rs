//! Whole waits, run through the built binary.

use std::path::Path;
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

const BIN: &str = env!("CARGO_BIN_EXE_wait-arriba");

fn wait_arriba(args: &[&str]) -> Output {
    Command::new(BIN).args(args).output().unwrap()
}

fn code(output: &Output) -> i32 {
    output.status.code().unwrap()
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn json(output: &Output) -> serde_json::Value {
    serde_json::from_slice(&output.stdout).unwrap_or_else(|e| panic!("{e}: {}", stdout(output)))
}

/// A child that runs about `seconds`, on any OS: a wait for a file that never appears.
fn sleeper(dir: &Path, seconds: u32) -> Child {
    let never = dir.join("never");
    Command::new(BIN)
        .args([
            "file",
            &never.to_string_lossy(),
            "--timeout",
            &format!("{seconds}s"),
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap()
}

/// A process other than wait-arriba that runs `seconds` with `token` on its command line.
fn worker(token: &str, seconds: u32) -> Child {
    let mut command = match cfg!(windows) {
        true => Command::new("powershell"),
        false => Command::new("sh"),
    };
    match cfg!(windows) {
        true => command.args([
            "-NoProfile",
            "-Command",
            &format!("Start-Sleep {seconds} # {token}"),
        ]),
        false => command.args(["-c", &format!("sleep {seconds}; : {token}")]),
    };
    command.spawn().unwrap()
}

fn path(p: &Path) -> String {
    p.to_string_lossy().into_owned()
}

#[test]
fn a_file_wait_ends_when_the_file_appears() {
    let dir = tempfile::tempdir().unwrap();
    let done = dir.path().join("job.done");
    let writer = {
        let done = done.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(700));
            std::fs::write(done, "").unwrap();
        })
    };
    let output = wait_arriba(&["file", &path(&done), "--timeout", "20s", "--json"]);
    writer.join().unwrap();
    assert_eq!(code(&output), 0, "{output:?}");
    let doc = json(&output);
    assert_eq!(doc["ended"], "met");
    assert!(doc["summary"].as_str().unwrap().contains("exists"));
}

#[test]
fn a_quoted_tilde_is_the_home_folder() {
    let home = tempfile::tempdir().unwrap();
    std::fs::write(home.path().join("run.log"), "done\n").unwrap();
    let wait = |args: &[&str]| {
        let mut command = Command::new(BIN);
        command.args(args).args(["--timeout", "200ms"]);
        // Windows keeps the home folder in its own variable.
        command.env("HOME", home.path());
        command.env("USERPROFILE", home.path());
        code(&command.output().unwrap())
    };
    assert_eq!(wait(&["log", "~/run.log", "-p", "done", "--existing"]), 0);
    assert_eq!(wait(&["file", "~/run.log"]), 0);
    assert_eq!(wait(&["file", "~/run.log", "--gone"]), 3);
    assert_eq!(wait(&["disk", "~", "--available-above=1B", "--for=0s"]), 0);
}

#[test]
fn a_timeout_exits_3() {
    let dir = tempfile::tempdir().unwrap();
    let start = Instant::now();
    let output = wait_arriba(&["file", &path(&dir.path().join("never")), "--timeout", "1s"]);
    assert_eq!(code(&output), 3, "{output:?}");
    assert!(stdout(&output).starts_with("Timed out after 1s"));
    assert!(start.elapsed() < Duration::from_secs(10));
}

#[test]
fn a_pid_wait_ends_when_the_process_exits() {
    let dir = tempfile::tempdir().unwrap();
    let mut child = sleeper(dir.path(), 2);
    let pid = child.id().to_string();
    // The child is reaped as soon as it exits, as its parent would.
    let reaper = std::thread::spawn(move || child.wait().unwrap());
    let start = Instant::now();
    let output = wait_arriba(&["pid", &pid, "--timeout", "30s", "--interval", "5s"]);
    reaper.join().unwrap();
    assert_eq!(code(&output), 0, "{output:?}");
    // The exit ends the wait before the next 5 s check would have.
    assert!(
        start.elapsed() < Duration::from_secs(4),
        "{:?}",
        start.elapsed()
    );
}

#[test]
fn a_guard_that_stops_first_exits_5() {
    let dir = tempfile::tempdir().unwrap();
    let mut child = sleeper(dir.path(), 1);
    let pid = child.id().to_string();
    let reaper = std::thread::spawn(move || child.wait().unwrap());
    let log = dir.path().join("run.log");
    let output = wait_arriba(&[
        "log",
        &path(&log),
        "-p",
        "never",
        "--while-pid",
        &pid,
        "--timeout",
        "30s",
    ]);
    reaper.join().unwrap();
    assert_eq!(code(&output), 5, "{output:?}");
    assert!(stdout(&output).starts_with(&format!("Stopped because process {pid} exited")));
}

#[test]
fn a_log_wait_prints_the_lines_that_matched() {
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("run.log");
    std::fs::write(&log, "step 1\nresult 0.5\n").unwrap();
    let output = wait_arriba(&[
        "log",
        &path(&log),
        "-p",
        "^result",
        "--existing",
        "--timeout",
        "5s",
    ]);
    assert_eq!(code(&output), 0, "{output:?}");
    assert!(
        stdout(&output).ends_with("\n  result 0.5\n"),
        "{}",
        stdout(&output)
    );

    let appender = {
        let log = log.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(700));
            let mut text = std::fs::read_to_string(&log).unwrap();
            text.push_str("result 0.25\nresult 0.125\n");
            std::fs::write(&log, text).unwrap();
        })
    };
    let output = wait_arriba(&[
        "log",
        &path(&log),
        "-p",
        "^result",
        "-n",
        "2",
        "--timeout",
        "20s",
        "--json",
    ]);
    appender.join().unwrap();
    assert_eq!(code(&output), 0, "{output:?}");
    assert_eq!(
        json(&output)["lines"],
        serde_json::json!(["result 0.25", "result 0.125"])
    );
}

#[test]
fn a_process_wait_matches_whole_command_lines_with_full() {
    let dir = tempfile::tempdir().unwrap();
    let token = path(&dir.path().join("never"));
    let mut child = worker(&token, 3);
    let output = wait_arriba(&[
        "proc",
        "--full",
        "--started",
        &regex_escape(&token),
        "--timeout",
        "10s",
        "--json",
    ]);
    assert_eq!(code(&output), 0, "{output:?}");
    // The shell's fork for sleep has the same command line until it runs sleep.
    let doc = json(&output);
    let found = doc["detail"]["processes"].as_array().unwrap();
    assert!(found.iter().any(|p| p["pid"] == child.id()), "{doc}");
    child.wait().unwrap();
    let output = wait_arriba(&["proc", "--full", &regex_escape(&token), "--timeout", "10s"]);
    assert_eq!(code(&output), 0, "{output:?}");
}

#[cfg(unix)]
#[test]
fn a_script_named_without_full_is_an_error() {
    let dir = tempfile::tempdir().unwrap();
    let name = format!("named-script-{}.sh", std::process::id());
    let script = dir.path().join(&name);
    // More after sleep keeps the shell from becoming it.
    std::fs::write(&script, "sleep 8\n:\n").unwrap();
    let mut child = Command::new("sh").arg(&script).spawn().unwrap();
    let log = path(&dir.path().join("run.log"));
    let up = ["proc", "--full", "--started", &name, "--timeout", "10s"];
    assert_eq!(code(&wait_arriba(&up)), 0);
    for args in [
        vec!["proc", &name],
        vec!["log", &log, "-p", "done", "--while-proc", &name],
    ] {
        let output = Command::new(BIN)
            .args(&args)
            .args(["--timeout", "5s"])
            .output()
            .unwrap();
        assert_eq!(code(&output), 1, "{output:?}");
        let err = String::from_utf8_lossy(&output.stderr);
        assert!(err.contains("Add --full"), "{err}");
    }
    // An anchored pattern means the name alone, even one the command line also matches.
    let anchored = format!("^.*{name}$");
    let output = wait_arriba(&["proc", &anchored, "--timeout", "5s"]);
    assert_eq!(code(&output), 0, "{output:?}");
    child.kill().unwrap();
    child.wait().unwrap();
}

/// A unit wait where systemctl knows no such unit and journalctl runs `journal`.
#[cfg(unix)]
fn wait_for_a_missing_unit(journal: &str) -> Output {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    for (name, body) in [
        (
            "systemctl",
            "echo LoadState=not-found; echo ActiveState=inactive",
        ),
        ("journalctl", journal),
    ] {
        let script = dir.path().join(name);
        std::fs::write(&script, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let folders = format!("{}:{}", path(dir.path()), std::env::var("PATH").unwrap());
    let args = ["unit", "job", "--timeout", "10s"];
    Command::new(BIN)
        .args(args)
        .env("PATH", folders)
        .output()
        .unwrap()
}

#[cfg(unix)]
#[test]
fn a_missing_unit_counts_as_stopped_unless_it_never_ran() {
    let ran = wait_for_a_missing_unit("echo Started job.service");
    assert_eq!(code(&ran), 0, "{ran:?}");
    let hidden = "echo '-- No entries --'; echo 'Hint: You are currently not seeing messages' >&2";
    let unreadable = wait_for_a_missing_unit(hidden);
    assert_eq!(code(&unreadable), 0, "{unreadable:?}");
    let never = wait_for_a_missing_unit("echo '-- No entries --'");
    assert_eq!(code(&never), 1, "{never:?}");
    let err = String::from_utf8_lossy(&never.stderr);
    assert!(err.contains("no record of it"), "{err}");
}

#[test]
fn two_waits_for_the_same_process_both_end_with_it() {
    // Nothing to escape, so each wait's own command line matches the pattern too.
    let token = format!("two-waits-token-{}", std::process::id());
    let mut child = worker(&token, 4);
    // A shell that is still starting can go unseen for a moment.
    let up = [
        "proc",
        "--full",
        "--started",
        &token,
        "--for",
        "300ms",
        "--timeout",
        "10s",
    ];
    assert_eq!(code(&wait_arriba(&up)), 0);
    let args = ["proc", "--full", &token, "--timeout", "10s", "--json"];
    let other = Command::new(BIN)
        .args(args)
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let output = wait_arriba(&args);
    let other = other.wait_with_output().unwrap();
    for output in [output, other] {
        assert_eq!(code(&output), 0, "{output:?}");
        // Shorter would mean the wait never saw the worker.
        assert!(
            json(&output)["waited_seconds"].as_f64().unwrap() > 1.0,
            "{output:?}"
        );
    }
    child.wait().unwrap();
}

#[cfg(unix)]
#[test]
fn a_wait_does_not_match_the_loop_reading_its_output() {
    let script = format!(
        "'{BIN}' proc --full forked-reader-token --timeout 5s | while read -r l; do echo \"$l\"; done"
    );
    let output = Command::new("sh").args(["-c", &script]).output().unwrap();
    assert!(
        stdout(&output).starts_with("No process matches"),
        "{output:?}"
    );
}

#[cfg(unix)]
#[test]
fn a_wait_for_its_own_id_is_refused() {
    let script = format!("exec '{BIN}' pid $$ --timeout 5s");
    let output = Command::new("sh").args(["-c", &script]).output().unwrap();
    assert_eq!(code(&output), 2, "{output:?}");
}

fn regex_escape(text: &str) -> String {
    text.chars()
        .flat_map(
            |c| match c.is_ascii_alphanumeric() || c == ' ' || c == '-' {
                true => vec![c],
                false => vec!['\\', c],
            },
        )
        .collect()
}

#[test]
fn the_command_after_two_dashes_runs_and_passes_on_its_status() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("there"), "").unwrap();
    let there = path(&dir.path().join("there"));
    let shell: &[&str] = match cfg!(windows) {
        true => &["cmd", "/c", "exit 7"],
        false => &["sh", "-c", "exit 7"],
    };
    let mut args = vec!["file", there.as_str(), "--"];
    args.extend(shell);
    assert_eq!(code(&wait_arriba(&args)), 7);
    assert_eq!(
        code(&wait_arriba(&[
            "file",
            &there,
            "--",
            "no-such-command-anywhere"
        ])),
        127
    );
    // Only cores names CPUs.
    let refused = wait_arriba(&["file", &there, "--", "echo", "{cpus}"]);
    assert_eq!(code(&refused), 1);
}

/// A fake machine for `--on`: each check runs this script, which counts its calls so CPU 0 runs
/// at 1% and CPU 1 at 100% between any two.
#[cfg(unix)]
fn fake_machine(dir: &Path) -> String {
    const SCRIPT: &str = r##"n=$(cat "$0.n" 2>/dev/null || echo 0); n=$((n + 1)); echo $n > "$0.n"
printf '{"counters":{"cpus":[{"cpu":0,"busy":%d,"idle":%d},{"cpu":1,"busy":%d,"idle":0}],"cores":[{"cpus":[0],"kind":"performance"},{"cpus":[1],"kind":"performance"}],"memory":{"total":100,"available":50}}}\n' $n $((n * 99)) $((n * 100))
"##;
    let script = dir.join("machine.sh");
    std::fs::write(&script, SCRIPT).unwrap();
    path(&script)
}

#[cfg(unix)]
#[test]
fn cores_fill_in_the_cpus_they_picked() {
    let dir = tempfile::tempdir().unwrap();
    let machine = fake_machine(dir.path());
    let output = Command::new(BIN)
        .args([
            "cores",
            "--for",
            "0s",
            "--on",
            &machine,
            "--interval",
            "100ms",
            "--timeout",
            "20s",
        ])
        .args(["--", "echo", "picked {cpus} as {mask}"])
        .env("WAIT_ARRIBA_REMOTE", "sh {host}")
        .output()
        .unwrap();
    assert_eq!(code(&output), 0, "{output:?}");
    assert!(
        stdout(&output).ends_with("picked 0 as 0x1\n"),
        "{}",
        stdout(&output)
    );
}

#[test]
fn print_reports_cpu_and_memory() {
    let output = wait_arriba(&["print", "--interval", "200ms", "--json"]);
    assert_eq!(code(&output), 0, "{output:?}");
    let doc = json(&output);
    let busy = doc["cpu"]["busy_percent"].as_f64().unwrap();
    assert!((0.0..=100.0).contains(&busy));
    assert!(doc["memory"]["total"].as_u64().unwrap() > 0);
    for gpu in doc["gpus"].as_array().unwrap() {
        let busy = gpu["busy_percent"].as_f64().unwrap();
        assert!((0.0..=100.0).contains(&busy), "{gpu}");
    }
    assert_eq!(
        doc["cpu"]["cores"].as_u64().unwrap() as usize,
        doc["cores"].as_array().unwrap().len()
    );

    let text = stdout(&wait_arriba(&["print", "--interval", "200ms"]));
    assert!(text.starts_with("CPU "), "{text}");
    assert!(text.contains("\nCore  CPUs"), "{text}");
}

#[test]
fn print_and_the_battery_wait_agree_on_whether_there_is_a_battery() {
    let doc = json(&wait_arriba(&["print", "--interval", "100ms", "--json"]));
    let text = stdout(&wait_arriba(&["print", "--interval", "100ms"]));
    let output = wait_arriba(&["battery", "--below=100%", "--for=0s", "--timeout=100ms"]);
    let battery = &doc["battery"];
    assert_eq!(text.contains("\nBattery "), !battery.is_null(), "{text}");
    if battery.is_null() {
        assert_eq!(code(&output), 1, "{output:?}");
        return;
    }
    let percent = battery["percent"].as_f64().unwrap();
    assert!((0.0..=100.0).contains(&percent), "{battery}");
    assert!([0, 3].contains(&code(&output)), "{output:?}");
}

#[test]
fn print_reports_this_machines_draw_above_zero_or_none() {
    let power = &json(&wait_arriba(&["print", "--interval", "100ms", "--json"]))["power"];
    assert!(
        power.is_null() || power["watts"].as_f64().unwrap() > 0.0,
        "{power}"
    );
}

#[cfg(unix)]
#[test]
fn print_and_the_power_wait_read_the_draw_a_machine_gives() {
    let dir = tempfile::tempdir().unwrap();
    let machine = fake_machine(dir.path());
    let script = dir.path().join("drawing.sh");
    let run = |args: &[&str]| {
        Command::new(BIN)
            .args(args)
            .args(["--on", &path(&script)])
            .env("WAIT_ARRIBA_REMOTE", "sh {host}")
            .output()
            .unwrap()
    };
    let gives = |watts: &str| {
        let gpu = format!(r#"{{"name":"RTX","load":{{"percent":7.0}},"watts":{watts}}}"#);
        let more = format!(r#""gpus":[{gpu}],"draw":{{"watts":{watts}}}"#);
        std::fs::write(&script, format!("sh '{machine}' | sed 's/}}$/,{more}}}/'")).unwrap();
        let doc = json(&run(&["print", "--interval", "100ms", "--json"]));
        let text = stdout(&run(&["print", "--interval", "100ms"]));
        let wait = run(&["power", "--above=80W", "--for=0s", "--timeout=20s"]);
        (doc, text, code(&wait))
    };

    let (doc, text, status) = gives("84.72");
    assert_eq!(doc["power"]["watts"], 84.7);
    assert_eq!(doc["gpus"][0]["watts"], 84.7);
    assert!(
        text.contains("\nGPU     7.0% busy, RTX, 84.7 W\nPower   84.7 W\n"),
        "{text}"
    );
    assert_eq!(status, 0);

    let (doc, text, status) = gives("null");
    assert!(doc["power"].is_null() && doc["gpus"][0]["watts"].is_null());
    assert!(text.contains("\nGPU     7.0% busy, RTX\n\n"), "{text}");
    assert_eq!(status, 1);
}

#[cfg(unix)]
#[test]
fn print_works_out_the_processors_watts_from_two_readings() {
    let dir = tempfile::tempdir().unwrap();
    let machine = fake_machine(dir.path());
    let script = dir.path().join("metered.sh");
    let metered = format!(
        r#"out=$(sh '{machine}'); n=$(cat '{machine}.n')
echo "${{out%\}}}},\"energy\":{{\"joules\":$((n * 50)),\"seconds\":$n}}}}""#
    );
    std::fs::write(&script, metered).unwrap();
    let print = |machine: &str, options: &[&str]| {
        let output = Command::new(BIN)
            .args(["print", "--on", machine, "--interval", "100ms"])
            .args(options)
            .env("WAIT_ARRIBA_REMOTE", "sh {host}")
            .output()
            .unwrap();
        assert_eq!(code(&output), 0, "{output:?}");
        output
    };
    let metered = path(&script);
    assert_eq!(json(&print(&metered, &["--json"]))["cpu"]["watts"], 50.0);
    let text = stdout(&print(&metered, &[]));
    assert!(text.contains(" 2 cores, 50.0 W\n"), "{text}");

    let doc = json(&print(&machine, &["--json"]));
    assert_eq!(doc["cpu"].get("watts"), Some(&serde_json::Value::Null));
    let text = stdout(&print(&machine, &[]));
    assert!(text.contains(" 2 cores\n"), "{text}");
}

#[test]
fn print_reports_the_disk_holding_a_path() {
    let dir = tempfile::tempdir().unwrap();
    let there = path(dir.path());
    let output = wait_arriba(&["print", &there, "--interval", "100ms", "--json"]);
    assert_eq!(code(&output), 0, "{output:?}");
    let disk = &json(&output)["disk"];
    assert_eq!(disk["path"], there.as_str());
    let (total, available) = (&disk["total"], &disk["available"]);
    assert!(total.as_u64().unwrap() >= available.as_u64().unwrap());
    let percent = disk["available_percent"].as_f64().unwrap();
    assert!((0.0..=100.0).contains(&percent), "{disk}");

    let output = wait_arriba(&["print", "--interval", "100ms", "--json"]);
    let doc = json(&output);
    assert_eq!(doc["disk"]["path"], ".");
    let disks = doc["disks"].as_array().unwrap();
    let root = if cfg!(windows) { "C:\\" } else { "/" };
    assert!(disks.iter().any(|disk| disk["path"] == root), "{disks:?}");
    let text = stdout(&wait_arriba(&["print", "--interval", "100ms"]));
    assert!(text.contains(&format!("%), on {root}\n")), "{text}");
    assert_eq!(text.matches("\nDisk    ").count(), disks.len(), "{text}");
    let text = stdout(&wait_arriba(&["print", &there, "--interval", "100ms"]));
    assert_eq!(text.matches("\nDisk    ").count(), 1, "{text}");
    assert!(text.contains(&format!("%), on {there}\n")), "{text}");

    let missing = path(&dir.path().join("missing"));
    let output = wait_arriba(&["print", &missing, "--interval", "100ms"]);
    assert_eq!(code(&output), 1, "{output:?}");
}

#[cfg(unix)]
#[test]
fn print_leaves_out_a_disk_the_other_machine_did_not_report() {
    let dir = tempfile::tempdir().unwrap();
    let machine = fake_machine(dir.path());
    let print = |options: &[&str]| {
        Command::new(BIN)
            .args(["print", "--on", &machine, "--interval", "100ms"])
            .args(options)
            .env("WAIT_ARRIBA_REMOTE", "sh {host}")
            .output()
            .unwrap()
    };
    let output = print(&["--json"]);
    assert_eq!(code(&output), 0, "{output:?}");
    assert!(json(&output)["disk"].is_null());
    assert!(json(&output)["disks"].is_null());
    assert!(!stdout(&print(&[])).contains("Disk"));
}

#[cfg(unix)]
#[test]
fn a_command_that_hangs_does_not_outlast_the_timeout() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    for name in ["systemctl", "docker"] {
        let script = dir.path().join(name);
        std::fs::write(&script, "#!/bin/sh\nexec sleep 25\n").unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let folders = format!("{}:{}", path(dir.path()), std::env::var("PATH").unwrap());
    let hung = ["unit", "docker"].map(|kind| {
        Command::new(BIN)
            .args([kind, "db", "--timeout", "1s"])
            .env("PATH", &folders)
            .stderr(Stdio::piped())
            .spawn()
            .unwrap()
    });
    let start = Instant::now();
    for child in hung {
        let output = child.wait_with_output().unwrap();
        assert_eq!(code(&output), 1, "{output:?}");
        let err = String::from_utf8_lossy(&output.stderr);
        assert!(err.contains("no answer within 5s"), "{err}");
    }
    assert!(start.elapsed() < Duration::from_secs(15));
}

/// A docker command first on the PATH that prints each line of `states` in turn, then the last one
/// again. A line that is not JSON goes to stderr, as an error does.
#[cfg(unix)]
fn fake_docker(dir: &Path, states: &str) -> String {
    use std::os::unix::fs::PermissionsExt;
    const SCRIPT: &str = r##"#!/bin/sh
d=$(dirname "$0"); n=$(cat "$d/n" 2>/dev/null || echo 0); n=$((n + 1)); echo $n > "$d/n"
line=$(sed -n "${n}p" "$d/states"); [ -n "$line" ] || line=$(tail -n 1 "$d/states")
case $line in "{"*) echo "$line" ;; *) echo; echo "$line" >&2; exit 1 ;; esac
"##;
    let script = dir.join("docker");
    std::fs::write(dir.join("states"), states).unwrap();
    std::fs::write(&script, SCRIPT).unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    format!("{}:{}", path(dir), std::env::var("PATH").unwrap())
}

#[cfg(unix)]
#[test]
fn a_docker_wait_reads_what_docker_says() {
    let run = |states: &str, args: &[&str]| {
        let dir = tempfile::tempdir().unwrap();
        Command::new(BIN)
            .args(["docker", "db", "--interval", "50ms", "--timeout", "10s"])
            .args(args)
            .env("PATH", fake_docker(dir.path(), states))
            .output()
            .unwrap()
    };
    let running = r#"{"Status":"running","ExitCode":0,"Health":{"Status":"starting"}}"#;
    let healthy = r#"{"Status":"running","ExitCode":0,"Health":{"Status":"healthy"}}"#;
    let exited = r#"{"Status":"exited","ExitCode":3}"#;
    let down = "Cannot connect to the Docker daemon at unix:///x. Is the docker daemon running?";

    let output = run(&format!("{running}\n{exited}\n"), &["--json"]);
    assert_eq!(code(&output), 0, "{output:?}");
    assert_eq!(json(&output)["detail"]["containers"][0]["exit_code"], 3);

    let output = run(&format!("{down}\n{running}\n{healthy}\n"), &["--healthy"]);
    assert_eq!(code(&output), 0, "{output:?}");
    assert!(stdout(&output).starts_with("Container db is running (healthy)"));

    let output = run(&format!("{running}\n{exited}\n"), &["--healthy"]);
    assert_eq!(code(&output), 5, "{output:?}");
    assert!(stdout(&output).starts_with("Stopped because container db exited (status 3)"));

    assert_eq!(code(&run(down, &[])), 1);

    // A docker that is missing or may not be run.
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("docker"), "").unwrap();
    for folder in ["/nonexistent", &path(dir.path())] {
        let output = Command::new(BIN)
            .args(["docker", "db", "--healthy", "--timeout", "10s"])
            .env("PATH", folder)
            .output()
            .unwrap();
        assert_eq!(code(&output), 1, "{output:?}");
    }
}

#[cfg(unix)]
#[test]
fn another_machine_is_checked_through_the_remote_command() {
    // The "remote" is this binary run through env, which ignores the host it is handed.
    let template = format!("env WAIT_ARRIBA_HOST={{host}} {BIN}");
    let output = Command::new(BIN)
        .args(["print", "--on", "box", "--interval", "200ms", "--json"])
        .env("WAIT_ARRIBA_REMOTE", &template)
        .output()
        .unwrap();
    assert_eq!(code(&output), 0, "{output:?}");
    assert_eq!(json(&output)["on"], "box");

    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("remote.log");
    std::fs::write(&log, "ready\n").unwrap();
    let output = Command::new(BIN)
        .args([
            "log",
            &path(&log),
            "-p",
            "ready",
            "--existing",
            "--on",
            "box",
            "--timeout",
            "20s",
        ])
        .env("WAIT_ARRIBA_REMOTE", &template)
        .output()
        .unwrap();
    assert_eq!(code(&output), 0, "{output:?}");

    let output = Command::new(BIN)
        .args([
            "idle",
            "--on",
            "box",
            "--interval",
            "100ms",
            "--misses",
            "2",
        ])
        .env("WAIT_ARRIBA_REMOTE", "false {host}")
        .output()
        .unwrap();
    assert_eq!(code(&output), 4, "{output:?}");
    assert!(stdout(&output).starts_with("No answer from box in 2 checks in a row"));

    let output = Command::new(BIN)
        .args(["idle", "--on", "box", "--interval", "100ms"])
        .args(["--unanswered-for", "300ms"])
        .env("WAIT_ARRIBA_REMOTE", "false {host}")
        .output()
        .unwrap();
    assert_eq!(code(&output), 4, "{output:?}");
    assert!(stdout(&output).starts_with("No answer from box for 300ms"));

    // A missing program fails the first check rather than being tried again.
    for template in [
        "sh -c 'no-such-wait-arriba # {host}'",
        "no-such-ssh {host} wait-arriba",
    ] {
        let start = Instant::now();
        let output = Command::new(BIN)
            .args(["idle", "--on", "box"])
            .env("WAIT_ARRIBA_REMOTE", template)
            .output()
            .unwrap();
        assert_eq!(code(&output), 1, "{output:?}");
        assert!(start.elapsed() < Duration::from_secs(5));
    }
}

/// A stand-in for fly, which runs commands here and records its sessions.
#[cfg(unix)]
fn fake_fly(folder: &Path) -> String {
    use std::os::unix::fs::PermissionsExt;

    let fly = folder.join("fly");
    let script = format!(
        r#"#!/bin/sh
cd "{}"
[ "$1 $2 $3 $5" = "sprites exec -s --no-port-forward" ] || exit 9
[ "$4" = gone ] && {{ echo 'Error: failed to connect (HTTP 404): sprite not found' >&2; exit 1; }}
[ "$4" = bare ] && {{ echo 'executable file `wait-arriba` not found in $PATH' >&2; exit 1; }}
[ "$4$6" = shy--stdin ] && {{ echo refused >> sessions; exit 1; }}
[ "$6" = --stdin ] && {{ echo open >> sessions; cat; echo closed >> sessions; exit; }}
shift 8
exec {BIN} "$@"
"#,
        folder.display()
    );
    std::fs::write(&fly, script).unwrap();
    std::fs::set_permissions(&fly, std::fs::Permissions::from_mode(0o755)).unwrap();
    let path = std::env::var("PATH").unwrap();
    format!("{}:{path}", folder.display())
}

/// Whether something turns true within 10 seconds.
#[cfg(unix)]
fn until(mut done: impl FnMut() -> bool) -> bool {
    let start = Instant::now();
    while !done() {
        if start.elapsed() > Duration::from_secs(10) {
            return false;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    true
}

#[cfg(unix)]
#[test]
fn a_sprite_is_held_awake_while_a_wait_goes_on() {
    let dir = tempfile::tempdir().unwrap();
    let path_var = fake_fly(dir.path());
    let sessions = dir.path().join("sessions");
    let read = || std::fs::read_to_string(&sessions).unwrap_or_default();
    let wait = |file: &str| {
        let mut command = Command::new(BIN);
        command
            .args(["file", file, "--on", "sprite:web", "--interval", "100ms"])
            .env("PATH", &path_var)
            .env("WAIT_ARRIBA_REMOTE", "false {host}");
        command
    };

    // A wait that ends at its first check opens no session.
    let output = wait(&path(dir.path())).output().unwrap();
    assert_eq!(code(&output), 0, "{output:?}");
    assert_eq!(read(), "");

    // The session is closed by the time a wait has ended.
    let output = wait("no-such-file")
        .args(["--timeout", "500ms"])
        .output()
        .unwrap();
    assert_eq!(code(&output), 3, "{output:?}");
    assert_eq!(read(), "open\nclosed\n");
    std::fs::remove_file(&sessions).unwrap();

    let mut child = wait("no-such-file").spawn().unwrap();
    assert!(until(|| read() == "open\n"));
    child.kill().unwrap();
    child.wait().unwrap();
    assert!(until(|| read() == "open\nclosed\n"));
}

#[cfg(unix)]
#[test]
fn a_sprite_that_cannot_be_held_awake_is_warned_about_once() {
    let dir = tempfile::tempdir().unwrap();
    let output = Command::new(BIN)
        .args(["file", "no-such-file", "--on", "sprite:shy"])
        .args(["--interval", "100ms", "--timeout", "1s"])
        .env("PATH", fake_fly(dir.path()))
        .output()
        .unwrap();
    assert_eq!(code(&output), 3, "{output:?}");
    let tries = std::fs::read_to_string(dir.path().join("sessions")).unwrap();
    assert!(tries.lines().count() > 1, "{tries}");
    let err = String::from_utf8_lossy(&output.stderr);
    assert_eq!(err.matches("ended early").count(), 1, "{err}");
}

#[cfg(unix)]
#[test]
fn a_sprite_that_cannot_be_checked_fails_the_first_check() {
    let dir = tempfile::tempdir().unwrap();
    let path_var = fake_fly(dir.path());
    for (name, said) in [
        ("gone", "sprite not found"),
        ("bare", "fly sprites exec -s bare -- sh -c 'mkdir"),
        ("", "names no sprite"),
    ] {
        let output = Command::new(BIN)
            .args(["idle", "--on", &format!("sprite:{name}")])
            .env("PATH", &path_var)
            .output()
            .unwrap();
        assert_eq!(code(&output), 1, "{output:?}");
        let err = String::from_utf8_lossy(&output.stderr);
        assert!(err.contains(said), "{err}");
    }
}

/// A server that sends each new connection the next of `answers`, then the last one again. An empty
/// answer keeps the connection open without a word.
fn serve(answers: &'static [&'static str]) -> String {
    use std::io::{Read, Write};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    std::thread::spawn(move || {
        let mut open = Vec::new();
        for (at, stream) in listener.incoming().enumerate() {
            let mut stream = stream.unwrap();
            let answer = answers[at.min(answers.len() - 1)];
            if !answer.is_empty() {
                let _ = stream.read(&mut [0; 4096]);
                let (status, body) = answer.split_once(' ').unwrap_or((answer, ""));
                let length = body.len();
                let text = format!(
                    "HTTP/1.1 {status} X\r\nContent-Length: {length}\r\nConnection: close\r\n\r\n{body}"
                );
                stream.write_all(text.as_bytes()).unwrap();
            }
            open.push(stream);
        }
    });
    address.to_string()
}

#[test]
fn an_http_wait_ends_once_the_server_is_ready() {
    let server = serve(&["503", "200 v1", "200 v2"]);
    let output = wait_arriba(&[
        "http",
        &server,
        "--match",
        "v2",
        "--interval",
        "100ms",
        "--timeout",
        "20s",
        "--json",
    ]);
    assert_eq!(code(&output), 0, "{output:?}");
    let doc = json(&output);
    assert_eq!(doc["detail"]["status"], 200);
    assert_eq!(doc["lines"][0], "v2");
    let summary = format!("http://{server} answers 200 OK and matches 'v2'");
    assert!(doc["summary"].as_str().unwrap().starts_with(&summary));
}

#[test]
fn an_http_wait_says_what_it_last_got() {
    let server = serve(&["503"]);
    let output = wait_arriba(&["http", &server, "--timeout", "1s"]);
    assert_eq!(code(&output), 3, "{output:?}");
    let text = stdout(&output);
    assert!(text.ends_with(", with 503 Service Unavailable\n"), "{text}");
}

#[test]
fn a_server_that_hangs_does_not_outlast_the_timeout() {
    let server = serve(&[""]);
    let start = Instant::now();
    let output = wait_arriba(&["http", &server, "--timeout", "1s"]);
    assert_eq!(code(&output), 3, "{output:?}");
    let text = stdout(&output);
    assert!(text.ends_with(", with no answer within 5s\n"), "{text}");
    assert!(start.elapsed() < Duration::from_secs(12));
}

#[test]
fn an_http_wait_refuses_what_is_not_http() {
    for args in [
        ["http", "ftp://box", "--gone"],
        ["http", "box", "--status=700"],
        ["http", "box", "--header=Accept"],
    ] {
        let output = wait_arriba(&args);
        assert_eq!(code(&output), 2, "{output:?}");
    }
}

#[cfg(unix)]
#[test]
fn an_http_wait_asks_from_the_other_machine() {
    let server = serve(&["200 v1", "200 v1", "200 v2"]);
    let output = Command::new(BIN)
        .args(["http", &server, "-p", "v[0-9]", "--changed", "--on", "box"])
        .args(["--interval", "50ms", "--timeout", "20s", "--json"])
        .env(
            "WAIT_ARRIBA_REMOTE",
            format!("env WAIT_ARRIBA_HOST={{host}} {BIN}"),
        )
        .output()
        .unwrap();
    assert_eq!(code(&output), 0, "{output:?}");
    let detail = &json(&output)["detail"];
    assert_eq!(
        (&detail["before"], &detail["match"]),
        (&"v1".into(), &"v2".into())
    );
}

#[test]
fn a_cpu_average_takes_the_place_of_for() {
    let average = |more: &[&str]| {
        let args = ["cpu", "--above", "0%", "--average", "2s"];
        wait_arriba(&[&args[..], more].concat())
    };
    let over = average(&["--timeout", "30s"]);
    assert_eq!(code(&over), 0, "{over:?}");
    let said = String::from_utf8_lossy(&over.stderr).into_owned() + &stdout(&over);
    assert!(said.contains("on average over 2s"), "{said}");
    assert_eq!(code(&average(&["--for", "5s"])), 2);
}
