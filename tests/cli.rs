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

const FOR_A_MINUTE: &str = "import time; end = time.time() + 60\nwhile time.time() < end: pass";

/// What a test finds its own job by, apart from the job of another run of the tests.
fn job_token(name: &str) -> String {
    format!("pause-{name}-{}", std::process::id())
}

/// A job that keeps one CPU busy for at most a minute, with `token` on its command line.
fn busy(token: &str) -> Command {
    let mut command = match cfg!(windows) {
        true => Command::new("python"),
        false => Command::new("sh"),
    };
    match cfg!(windows) {
        true => command.args(["-c", FOR_A_MINUTE, token]),
        false => command.args(["-c", "ulimit -t 60; while :; do :; done", token]),
    };
    command.stdout(Stdio::null()).stderr(Stdio::null());
    command
}

/// wait-arriba with its list of paused jobs kept in `dir`.
fn pausing(dir: &Path, args: &[&str]) -> Command {
    let mut command = Command::new(BIN);
    command
        .args(args)
        .env("XDG_STATE_HOME", dir)
        .env("LOCALAPPDATA", dir);
    command
}

/// The busy jobs with `token` on their command lines, which a paused one is not among.
fn running(dir: &Path, token: &str) -> usize {
    let args = [
        "pause",
        "--full",
        token,
        "--above=1%",
        "--dry-run",
        "--json",
    ];
    let output = pausing(dir, &args).output().unwrap();
    json(&output)["jobs"].as_array().unwrap().len()
}

fn until(what: &str, mut met: impl FnMut() -> bool) {
    let start = Instant::now();
    while !met() {
        assert!(start.elapsed() < Duration::from_secs(30), "never {what}");
    }
}

#[test]
fn a_pause_stops_a_job_only_while_the_command_runs() {
    let dir = tempfile::tempdir().unwrap();
    let token = &job_token("one-job");
    let mut job = busy(token).spawn().unwrap();
    until("busy", || running(dir.path(), token) == 1);
    let check = [
        "pause",
        "--full",
        token,
        "--above=1%",
        "--",
        BIN,
        "pause",
        "--full",
        token,
        "--above=1%",
        "--dry-run",
        "--json",
    ];
    let output = pausing(dir.path(), &check).output().unwrap();
    let after = running(dir.path(), token);
    job.kill().unwrap();
    job.wait().unwrap();
    assert_eq!(code(&output), 0, "{output:?}");
    assert_eq!(json(&output)["jobs"], serde_json::json!([]), "{output:?}");
    assert_eq!(after, 1);
    assert!(!dir.path().join("wait-arriba/pause.json").exists());
}

#[test]
fn a_pause_ends_with_the_status_of_its_command() {
    let dir = tempfile::tempdir().unwrap();
    let never = path(&dir.path().join("never"));
    let args = [
        "pause",
        "no-such-job",
        "--",
        BIN,
        "file",
        &never,
        "--timeout=100ms",
    ];
    assert_eq!(code(&pausing(dir.path(), &args).output().unwrap()), 3);
    let args = ["pause", "no-such-job", "--", "no-such-program"];
    assert_eq!(code(&pausing(dir.path(), &args).output().unwrap()), 127);
}

#[test]
fn jobs_are_resumed_when_the_pause_is_killed() {
    let dir = tempfile::tempdir().unwrap();
    let token = &job_token("killed-job");
    let mut job = busy(token).spawn().unwrap();
    until("busy", || running(dir.path(), token) == 1);
    let never = path(&dir.path().join("never"));
    let args = [
        "pause",
        "--full",
        token,
        "--above=1%",
        "--",
        BIN,
        "file",
        &never,
        "--timeout=20s",
    ];
    let mut pause = pausing(dir.path(), &args)
        .stderr(Stdio::null())
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    until("paused", || running(dir.path(), token) == 0);
    let second = pausing(dir.path(), &["pause", "no-such-job", "--", BIN, "print"]);
    let second = { second }.output().unwrap();
    pause.kill().unwrap();
    pause.wait().unwrap();
    until("resumed", || running(dir.path(), token) == 1);
    job.kill().unwrap();
    job.wait().unwrap();
    assert_eq!(code(&second), 1, "{second:?}");
    assert!(String::from_utf8_lossy(&second.stderr).contains("already has jobs paused"));
}

#[test]
fn resume_ends_a_pause_early_and_its_command_goes_on() {
    let dir = tempfile::tempdir().unwrap();
    let token = &job_token("resumed-job");
    let mut job = busy(token).spawn().unwrap();
    until("busy", || running(dir.path(), token) == 1);
    let done = dir.path().join("done");
    let args = ["pause", "--full", token, "--above=1%", "--"];
    let command = [BIN, "file", &path(&done), "--timeout=60s"];
    let mut pause = pausing(dir.path(), &args)
        .args(command)
        .stderr(Stdio::null())
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    until("paused", || running(dir.path(), token) == 0);
    let resume = pausing(dir.path(), &["resume", "--json"]).output().unwrap();
    until("resumed", || running(dir.path(), token) == 1);
    let early = pause.try_wait().unwrap();
    std::fs::write(&done, "").unwrap();
    let status = pause.wait().unwrap();
    let after = running(dir.path(), token);
    job.kill().unwrap();
    job.wait().unwrap();
    assert_eq!(json(&resume)["resumed"], 1, "{resume:?}");
    assert_eq!((early, status.code(), after), (None, Some(0), 1));
}

/// A signal resumes the jobs even while the command goes on.
#[cfg(unix)]
#[test]
fn a_signal_resumes_the_jobs_when_the_command_ignores_it() {
    let dir = tempfile::tempdir().unwrap();
    let token = &job_token("signaled-job");
    let mut job = busy(token).spawn().unwrap();
    until("busy", || running(dir.path(), token) == 1);
    let done = path(&dir.path().join("done"));
    let started = dir.path().join("started");
    let mark = path(&started);
    let deaf = format!("trap '' TERM; : > {mark}; {BIN} file {done} --timeout 60s");
    let mut pause = pausing(dir.path(), &["pause", "--full", token, "--above=1%", "--"])
        .args(["sh", "-c", &deaf])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    until("started", || started.exists());
    let stopped = running(dir.path(), token) == 0;
    let pid = pause.id().to_string();
    Command::new("kill").args(["-TERM", &pid]).status().unwrap();
    until("resumed", || running(dir.path(), token) == 1);
    let early = pause.try_wait().unwrap();
    std::fs::write(&done, "").unwrap();
    let status = pause.wait().unwrap();
    job.kill().unwrap();
    job.wait().unwrap();
    assert!(stopped);
    assert_eq!((early, status.code()), (None, Some(0)));
}

#[test]
fn no_job_is_paused_past_at_most() {
    let dir = tempfile::tempdir().unwrap();
    let token = &job_token("late-job");
    let mut job = busy(token).spawn().unwrap();
    until("busy", || running(dir.path(), token) == 1);
    let args = ["pause", "--full", token, "--above=1%", "--at-most=100ms"];
    let output = pausing(dir.path(), &args)
        .args(["--", BIN, "print"])
        .output()
        .unwrap();
    job.kill().unwrap();
    job.wait().unwrap();
    assert_eq!(code(&output), 0, "{output:?}");
    let said = String::from_utf8_lossy(&output.stderr).into_owned();
    assert!(!said.contains("  Paused"), "{said}");
}

/// Such a shell exits with 147 or 145 once its child is stopped, and takes the job with it. One
/// that runs a script by itself goes by the script's name.
#[cfg(unix)]
#[test]
fn a_shell_with_job_control_outlives_a_pause_of_its_job() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let token = &job_token("job-control");
    let job = format!("sh -c 'ulimit -t 60; while :; do :; done' {token}");
    let script = dir.path().join("job-script");
    let text = format!("#!/bin/bash\nset -m\n{job}\nexit 9\n");
    std::fs::write(&script, text).unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    let mut shell = Command::new(&script).spawn().unwrap();
    until("busy", || running(dir.path(), token) == 1);
    let never = path(&dir.path().join("never"));
    let output = pausing(dir.path(), &["pause", "--full", token, "--above=1%", "--"])
        .args([BIN, "file", &never, "--timeout=1s"])
        .output()
        .unwrap();
    let after = running(dir.path(), token);
    let early = shell.try_wait().unwrap();
    let listed = String::from_utf8_lossy(&output.stderr).into_owned();
    Command::new("pkill").args(["-f", token]).status().unwrap();
    shell.wait().unwrap();
    assert!(listed.contains("the shell that started"), "{listed}");
    assert_eq!((early, after), (None, 1), "{listed}");
}
