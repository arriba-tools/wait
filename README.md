# wait-arriba

[![Build](https://github.com/arriba-tools/wait/actions/workflows/build.yml/badge.svg)](https://github.com/arriba-tools/wait/actions/workflows/build.yml)
[![Lint](https://github.com/arriba-tools/wait/actions/workflows/lint.yml/badge.svg)](https://github.com/arriba-tools/wait/actions/workflows/lint.yml)
[![codecov](https://codecov.io/gh/arriba-tools/wait/graph/badge.svg)](https://codecov.io/gh/arriba-tools/wait)

A CLI that blocks until something happens: a line in a log, a file, a process or a systemd unit
ending, a Docker container stopping or turning healthy, a URL answering or changing, an idle core, an
idle machine, or CPU use, memory use, or disk space crossing a threshold and staying there. It can
also pause the jobs that keep a machine busy while a benchmark runs.
It works the same on Linux, macOS, and Windows, and can watch another machine over ssh.

It replaces the `until ... sleep` loops scripts and coding agents write by hand. Each wait is one
call that ends with an exit status saying what ended it, and a wait for a log line can stop at once
when the process writing the log dies.

```
wait-arriba log run.log -p 'converged|Traceback' --while-pid 4242 --timeout 6h
wait-arriba http localhost:8080/health --timeout 1m -- ./smoke-test
wait-arriba cores --for 30s --timeout 2h -- taskset -c {cpus} ./bench
wait-arriba idle --on build-box --for 1m --timeout 6h
```

## Install

Download a binary from the [releases](https://github.com/arriba-tools/wait/releases) and put it
on your `PATH`, or build it from source:

```
cargo install --git https://github.com/arriba-tools/wait
```

`wait-arriba upgrade` replaces the binary with the latest release, once it matches the digest
GitHub publishes for it and runs. It then exports the installed skills again. `--check` only reports
whether a newer release is out. Set `GH_TOKEN` to lift GitHub's rate limit for anonymous calls.

## Use with Claude

`wait-arriba --skill` prints a guide written for coding agents: when to wait instead of polling,
every command, and what each exit status asks the agent to do next. It always describes the
installed version.

The guide is a skill, served through the flags of the
[Skillflag](https://github.com/osolmaz/skillflag) convention:

| Command | Prints |
|---------|--------|
| `wait-arriba --skill list` | Each skill's ID and summary, or with `--json` its version and digest too |
| `wait-arriba --skill show <ID>` | One skill's `SKILL.md` |
| `wait-arriba --skill export <ID>` | One skill's directory as a tar stream |

| Skill | Use |
|-------|-----|
| `wait-arriba` | The guide to the commands, which `--skill` alone prints |

An agent reads a skill with `show`. To install one instead, unpack an export into the agent's
skills directory, or pipe it to a Skillflag installer:

```
mkdir -p ~/.claude/skills
wait-arriba --skill export wait-arriba | tar -x -C ~/.claude/skills
```

An installed copy does not follow the binary. `wait-arriba upgrade` exports the skills under
`~/.claude/skills` again, and after any other upgrade, export them again yourself.

Add these lines to `~/.claude/CLAUDE.md` so Claude Code reaches for `wait-arriba` rather than a
sleep loop or `kill -STOP`:

```
* Use `wait-arriba` whenever a task waits for something, such as a log line, a file, a process or systemd unit ending, a Docker container, a URL, an idle core or machine, or a CPU, memory, or disk space threshold, here or on another machine, rather than a sleep loop. Run `wait-arriba --skill` for a guide to the commands.
* Use `wait-arriba pause -- COMMAND` to pause a machine's busy jobs while a benchmark runs, and `wait-arriba resume` to end a pause early. Never stop jobs with `kill -STOP`, since a job's shell may exit and take the job with it.
```

## Usage

```
wait-arriba <command> [options] [-- COMMAND...]
```

### Logs and files

| Command | Waits until |
|---------|-------------|
| `log <FILE> -p <PATTERN>` | A line matching the regular expression is added, or `-n` of them |
| `file <PATH>` | The file exists, or with `--gone` it does not |

`log` counts only lines added after it starts, unless `--existing` counts those already there too.
The log need not exist yet, a truncated or replaced log is read again from its start, and a line is
read only once it ends. The lines that matched are printed once the wait ends.

A path that starts with a quoted `~`, here or in any other command, is in the home folder of the
machine that `--on` names, or of this one.

### Processes and units

| Command | Waits until |
|---------|-------------|
| `pid <PID>...` | Every process exits, or the first with `--any` |
| `proc <PATTERN>` | No process matches, or with `--started` one does |
| `unit <UNIT>` | The systemd unit stops, on Linux, and prints how it ended |

`pid` learns of each exit from the kernel, through a pidfd on Linux, a kqueue on macOS, and a
process handle on Windows, so it returns at once. `proc` matches the process name, or with `--full`
the whole command line as `pgrep -f` does. It never matches its own ancestors or any
wait-arriba process, so wait for another wait-arriba by its PID. With `--full` it also skips shells
that match only because they run a wait for the same pattern, so several waits can share one.
`unit` reads the user's units, or the system's with `--system`, and counts a transient unit that is
gone as stopped.

### Docker containers

| Command | Waits until |
|---------|-------------|
| `docker <CONTAINER>...` | Every container has stopped, and prints each one's exit status |
| `docker --started <CONTAINER>...` | Every container is running |
| `docker --healthy <CONTAINER>...` | Every container's health check passes |

`docker` asks the `docker` command, so it follows the current context and `DOCKER_HOST`. A container
that failed to start or is gone counts as stopped. `--started` and `--healthy` also wait for Docker
itself to start and for a container to be created. They exit 5 at once when a container stops first.
One that had already stopped before the wait also ends `--healthy`, while `--started` waits for it to
be started again.

### URLs

| Command | Waits until |
|---------|-------------|
| `http <URL>` | The URL answers with a 2xx status, or one in `--status`, such as `200,404` or `5xx` |
| `http <URL> -p <PATTERN>` | The body of such an answer also matches the regular expression, line by line |
| `http <URL> --changed` | The body differs from that of the first such answer, or with `-p` the first match in it does |
| `http <URL> --gone` | It stops answering that way, where no answer counts too |

A server that is down, unknown, or slow to answer is asked again until `--timeout`, and the last answer
is printed then. Each request gets the time that is left, but at least 5 s and at most 30 s, so a
server that hangs can end the wait up to 5 s late. Redirects are followed unless `--status` asks for
one. `localhost` and loopback addresses are checked every second, and other hosts every 10 s.

With `-p`, the first match is printed once the wait ends, cut to 200 characters with a `…`.

`-H 'NAME: VALUE'` sends a header, and `--data BODY` sends a POST. Either takes `@FILE` to read from a
file instead, which keeps a token off the command line. With `--on`, the other machine makes the
request and reads the file.

### Busy machines

| Command | Waits until |
|---------|-------------|
| `idle` | Every CPU stays below `--below`, 10% by default |
| `cores` | `-n` physical cores, one by default, have every CPU below `--below` |
| `cpu --below <PCT>` or `--above <PCT>` | CPU use, of all CPUs or of `--cpus`, crosses the line |
| `mem --available-above <AMOUNT>` | Memory crosses the line, with `--used-below`, `--used-above`, and `--available-below` too |
| `disk [PATH] --available-below <AMOUNT>` | The space left on the disk holding `PATH`, the current folder by default, crosses the line, with `--available-above` too |
| `print` | Nothing: it prints the CPU and memory numbers these waits compare against, and exits |

Each of these must hold for `--for`, 10 s by default, and one busy check in that time starts the
count again. A CPU's use is its busy share of the time between two checks, and `cpu` counts 100% as
every measured CPU busy. `cores` counts a core as idle only when every one of its hyperthreads is,
so a benchmark pinned to it has the core to itself. `--pcore` skips efficiency cores, and `--cpus`
picks the cores holding the CPUs listed. An amount is a share of memory or of the disk, as `50%`,
or a size, as `8GiB`.

### Pausing busy jobs

| Command | Does |
|---------|------|
| `pause -- COMMAND...` | Pauses this user's busy jobs while the command runs, then resumes them |
| `pause <PATTERN> -- COMMAND...` | Pauses only the busy jobs that match, by name or with `--full` by command line |
| `pause --dry-run` | Prints the jobs a pause would stop, and stops none |
| `resume` | Resumes the jobs a pause stopped, to end it early or after it was killed |

`pause` is for a benchmark on a machine that never goes idle. A job is busy above `--above`, 20% of one
CPU by default, and jobs that turn busy while the command runs are paused too. `--except <PATTERN>`
leaves a job running. The jobs are resumed when the command ends, after `--at-most` (2 hours by
default), or when wait-arriba is stopped or killed. The command's exit status becomes wait-arriba's.

Only processes of the user who runs it are paused. System programs, installed apps, terminals,
remote sessions, and coding agents go on running, and so does what the command starts, unless it
detaches within seconds. On Windows compilers and apps are installed in the same place, so only
Microsoft's own apps are known as such, and others need `--except`.

A shell with job control stops waiting for a job that is paused, and may exit and take the job with
it. So the shell that started a job is paused before it and resumed after it. A job is left running,
and named, when its shell cannot stay paused: when that shell also runs `pause`, or sits in a tmux or
screen window, which resumes it at once.

A paused job is not harmed, but clocks go on: a time limit on it, or a server it talks to, may run
out. The jobs paused right now are listed in `~/.local/state/wait-arriba/pause.json`, under
`$XDG_STATE_HOME` instead of `~/.local/state` when that is set, or in `%LOCALAPPDATA%\wait-arriba` on
Windows. Look there before treating a stopped job as broken.
`pause` has no `--on`. To pause jobs on another machine, run it there, as in
`ssh box wait-arriba pause -- ./bench`.

### Options

These apply to every wait.

| Option | Description |
|--------|-------------|
| `--timeout <DURATION>` | Give up after this long, as in `30m` or `1h30m`, and exit 3 |
| `--interval <DURATION>` | Time between checks, 1 s by default, or 10 s with `--on` or for a URL not on `localhost` |
| `--while-pid <PID>` | Stop with exit 5 once this process exits |
| `--while-proc <PATTERN>` | Stop with exit 5 once no process matches |
| `--while-unit <UNIT>` | Stop with exit 5 once this systemd unit stops |
| `--full` | Match process patterns against whole command lines |
| `--system` | Read system units rather than the user's own |
| `--on <HOST>` | Check another machine |
| `--unanswered-for <DURATION>` | With `--on`, exit 4 once the machine has not answered for this long, 10 minutes by default. Time this machine was asleep does not count |
| `--misses <N>` | With `--on`, exit 4 after this many checks in a row get no answer instead |
| `-- COMMAND...` | Run a command once the wait ends as asked |
| `--json` | Print the outcome as JSON |
| `--skill [<REQUEST> <ID>]` | Print a guide for AI agents, or the bundled skills with `list`, `show ID`, or `export ID` |

A command after `--` runs only when the wait ends as asked, and its exit status becomes
wait-arriba's. After `cores`, `{cpus}` in it becomes the cores' CPUs, as `2,6` for `taskset -c`,
and `{mask}` their affinity mask, as `0x44` for `start /affinity` on Windows.

## Exit status

| Status | Meaning |
|--------|---------|
| 0 | The wait ended as asked |
| 1 | wait-arriba failed, as on a bad pattern or when it is not installed on the `--on` machine |
| 2 | Bad arguments |
| 3 | `--timeout` passed first |
| 4 | The `--on` machine did not answer for `--unanswered-for` |
| 5 | What `--while-pid`, `--while-proc`, or `--while-unit` named stopped first, or a container did before it was ready |

## Another machine

With `--on`, each check runs `wait-arriba print --raw` on the other machine and reads back its JSON,
while the waiting stays on this one. So no remote call runs longer than a minute, a machine that
reboots mid-wait is picked up again, and nothing is left running there when the wait ends.
wait-arriba must be installed on both.

The checks go through `ssh -o BatchMode=yes -o ConnectTimeout=10 {host} wait-arriba`. Set
`WAIT_ARRIBA_REMOTE` to reach machines another way, with `{host}` where the name goes:

```
export WAIT_ARRIBA_REMOTE='ssh -p 2222 {host} .cargo/bin/wait-arriba'
```

## Examples

Wait for a training run to converge, but stop if it crashes:

```
wait-arriba log train.log -p 'converged|Traceback' --full --while-proc 'train.py' --timeout 12h
```

Run a benchmark pinned to an idle core once one has stayed idle for 30 s:

```
wait-arriba cores --for 30s --timeout 2h -- taskset -c {cpus} ./bench
```

Pause whatever keeps the machine busy, then run a benchmark on a performance core that is idle:

```
wait-arriba pause -- wait-arriba cores --pcore --timeout 5m -- taskset -c {cpus} ./bench
```

Wait until no other benchmark has run for a minute, then check the machine:

```
wait-arriba proc benchmark --for 1m --timeout 3h && wait-arriba print
```

Wait for a job on a build server to finish, and print how it ended:

```
wait-arriba unit nightly-build.service --on build-box --timeout 24h
```

Wait for a deploy to go live, by its build or once the build is no longer the current one:

```
wait-arriba http https://example.com/version.json -p '"build":"1b67666"' --timeout 10m
wait-arriba http https://example.com/version.json -p '"build":"[^"]+"' --changed --timeout 10m
```

Wait for memory to free up before starting a large job:

```
wait-arriba mem --available-above 16GiB --for 30s --timeout 1h -- ./big-job
```

Stop a job before it fills its disk:

```
wait-arriba disk /data --available-below 20GiB --while-pid 4242 --timeout 24h -- kill 4242
```

## How it measures

| | Linux | macOS | Windows |
|-|-------|-------|---------|
| CPU time | `/proc/stat` | `host_processor_info` | `NtQuerySystemInformation` |
| Cores | `thread_siblings_list`, and `cpu_core` or `cpu_capacity` for kinds | `hw.perflevel` counts | `GetLogicalProcessorInformationEx` |
| Available memory | `MemAvailable` | Total less app, wired, and compressed memory, as Activity Monitor counts it | `GlobalMemoryStatusEx` |
| Disk space | `statvfs` | `statfs` | `GetDiskFreeSpaceExW` |
| Processes | `/proc` | `libproc`, and `KERN_PROCARGS2` for command lines | Toolhelp, and the process's command line |
| Process exit | pidfd | kqueue | Process handle |
| Pausing a process | `SIGSTOP` | `SIGSTOP` | `NtSuspendProcess` |

Intel Macs do not say which CPUs share a core, so each counts as its own. On Windows machines with
more than 64 CPUs, only the first processor group is read.

If all you need is to wait for PIDs, sleep, or run a command under a time limit that stops its
whole process tree, [standby](https://github.com/epistates/standby) does those three well.

## Development

```
cargo build --release
cargo test
```

## License

MIT
