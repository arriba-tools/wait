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
    let found = &json(&output)["detail"]["processes"];
    assert_eq!(found[0]["pid"], child.id());
    child.wait().unwrap();
    let output = wait_arriba(&["proc", "--full", &regex_escape(&token), "--timeout", "10s"]);
    assert_eq!(code(&output), 0, "{output:?}");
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
    assert_eq!(
        doc["cpu"]["cores"].as_u64().unwrap() as usize,
        doc["cores"].as_array().unwrap().len()
    );

    let text = stdout(&wait_arriba(&["print", "--interval", "200ms"]));
    assert!(text.starts_with("CPU "), "{text}");
    assert!(text.contains("\nCore  CPUs"), "{text}");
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
