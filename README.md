# wait-arriba

[![Build](https://github.com/arriba-tools/wait/actions/workflows/build.yml/badge.svg)](https://github.com/arriba-tools/wait/actions/workflows/build.yml)
[![Lint](https://github.com/arriba-tools/wait/actions/workflows/lint.yml/badge.svg)](https://github.com/arriba-tools/wait/actions/workflows/lint.yml)
[![codecov](https://codecov.io/gh/arriba-tools/wait/graph/badge.svg)](https://codecov.io/gh/arriba-tools/wait)

Waits until something happens, then exits with a status that says what ended the wait. Works the same
on Linux, macOS, and Windows, and can watch another machine over ssh, or a Fly.io sprite. It
replaces the `until ... sleep` loops people and coding agents write by hand.

```
wait-arriba log run.log -p 'converged|Traceback' --while-pid 4242 --timeout 6h
wait-arriba http localhost:8080/health --timeout 1m -- ./smoke-test
wait-arriba cores --for 30s --timeout 2h -- taskset -c {cpus} ./bench
wait-arriba idle --on build-box --for 1m --timeout 6h
```

- [Install](#install)
- [Commands](#commands): [log](#log), [file](#file), [pid](#pid), [proc](#proc), [unit](#unit),
  [docker](#docker), [http](#http), [idle](#idle), [cores](#cores), [cpu](#cpu), [mem](#mem), [gpu](#gpu),
  [disk](#disk), [battery](#battery), [power](#power), [print](#print), [upgrade](#upgrade)
- [Options for every wait](#options-for-every-wait)
- [Running a command after the wait](#running-a-command-after-the-wait)
- [Another machine](#another-machine), or a [Fly.io sprite](#flyio-sprites)
- [Exit status](#exit-status)
- [How it measures](#how-it-measures)
- [Use with Claude](#use-with-claude)

## Install

Download a binary from the [releases](https://github.com/arriba-tools/wait/releases) and put it
on your `PATH`, or build it from source:

```
cargo install --git https://github.com/arriba-tools/wait
```

## Commands

| Command | Waits until |
|---------|-------------|
| [`log`](#log) | A matching line is added to a log |
| [`file`](#file) | A file exists, or is gone |
| [`pid`](#pid) | Processes exit, by PID |
| [`proc`](#proc) | No process matches a pattern, or one does |
| [`unit`](#unit) | A systemd unit stops |
| [`docker`](#docker) | Containers stop, run, or turn healthy |
| [`http`](#http) | A URL answers, matches, changes, or stops answering |
| [`idle`](#idle) | Every CPU is idle |
| [`cores`](#cores) | Some physical cores are idle |
| [`cpu`](#cpu) | CPU use goes above or below a share |
| [`mem`](#mem) | Memory goes above or below an amount |
| [`gpu`](#gpu) | GPU use goes above or below a share |
| [`disk`](#disk) | Disk space goes above or below an amount |
| [`battery`](#battery) | The battery's charge goes above or below a share |
| [`power`](#power) | The machine draws more or less than some watts |

| Command | Does |
|---------|------|
| [`print`](#print) | Prints the CPU, memory, disk, GPU, battery, and power numbers the waits compare against |
| [`upgrade`](#upgrade) | Installs the latest release |

Every wait takes the [same options](#options-for-every-wait), such as `--timeout` and `--on`, and can
[run a command](#running-a-command-after-the-wait) once it ends.

### log

```
wait-arriba log <FILE> -p <PATTERN> [OPTIONS]
```

| Option | Does |
|--------|------|
| `-p`, `--pattern <PATTERN>` | The regular expression a line must match |
| `-n`, `--count <N>` | Waits for this many matching lines, 1 by default |
| `--existing` | Counts the lines already in the log too, not only new ones |

```
$ wait-arriba log train.log -p 'converged|Traceback' --timeout 12h
Waiting for a line matching 'converged|Traceback' in train.log
train.log has a line matching 'converged|Traceback', after 2h14m at 23:48 UTC
  epoch 12 loss 0.031 converged
```

- The log need not exist yet. One that is truncated or replaced is read again from its start.
- A line is read only once it ends.
- Add `--while-pid` or `--while-proc` to stop when the program writing the log dies.

### file

```
wait-arriba file <PATH> [OPTIONS]
```

| Option | Does |
|--------|------|
| `--gone` | Waits for the file to be removed instead |
| `--for <DURATION>` | How long it must stay that way, 0 s by default |

A path that starts with a quoted `~`, here or in any other command, is in the home folder of the
machine being checked.

### pid

```
wait-arriba pid <PID>... [OPTIONS]
```

| Option | Does |
|--------|------|
| `--any` | Ends once any of them exits, rather than all |

It learns of each exit from the kernel, so it returns at once.

### proc

```
wait-arriba proc <PATTERN> [OPTIONS]
```

| Option | Does |
|--------|------|
| `--started` | Waits for a matching process to start instead |
| `--full` | Matches whole command lines, as `pgrep -f` does, not only names |
| `--for <DURATION>` | How long it must stay that way, 0 s by default |

| Example | Waits until |
|---------|-------------|
| `proc benchmark --for 1m` | No benchmark has run for a minute |
| `proc --full 'train\.py'` | No command line matches |
| `proc postgres --started` | One is running |

Never matched:

- its own ancestors, and any wait-arriba process. Wait for another wait-arriba by its PID.
- with `--full`, shells that match only because they run a wait for the same pattern

A script runs under its interpreter's name. `proc train.py` fails while `python train.py` runs, and
asks for `--full`.

### unit

```
wait-arriba unit <UNIT> [OPTIONS]
```

| Option | Does |
|--------|------|
| `--system` | Reads the system's units rather than your own |

- Linux only. Prints how the unit ended.
- A transient unit that is gone counts as stopped. One the journal has no record of is an error, since
  its name is likely wrong.

### docker

```
wait-arriba docker <CONTAINER>... [OPTIONS]
```

| Option | Waits until |
|--------|-------------|
| none | Every container has stopped, and prints each one's exit status |
| `--started` | Every container is running |
| `--healthy` | Every container's health check passes |

- Uses the `docker` command, so it follows the current context and `DOCKER_HOST`.
- A container that failed to start or is gone counts as stopped.
- `--started` and `--healthy` also wait for Docker itself to start and for a container to be created.
  They exit 5 when a container stops first.
- For a container that had stopped before the wait, `--healthy` exits 5 and `--started` waits for it to
  be started again.

### http

```
wait-arriba http <URL> [OPTIONS]
```

| Option | Does |
|--------|------|
| `--status <STATUS>` | The statuses to wait for, as in `200,404` or `5xx`. `2xx` by default |
| `-p`, `--pattern <PATTERN>` | The body must also match this regular expression, line by line |
| `--changed` | Waits for the body to differ from the first answer, or with `-p` its first match |
| `--gone` | Waits for the URL to stop answering this way. No answer counts too |
| `-H`, `--header <HEADER>` | Sends this header, as in `'Accept: text/plain'` |
| `--data <BODY>` | Sends this in a POST |
| `--for <DURATION>` | How long it must stay that way, 0 s by default |

| Example | Waits until |
|---------|-------------|
| `http localhost:8080/health` | A server is up |
| `http https://example.com/version.json -p '"build":"1b67666"'` | A build is live |
| `http https://example.com/version.json -p '"build":"[^"]+"' --changed` | The next build is live |
| `http localhost:8080 --gone` | A server is down |

- `-H @FILE` and `--data @FILE` read from a file, which keeps a token off the command line. With
  `--on`, the other machine makes the request and reads the file.
- A server that is down, unknown, or slow is asked again until `--timeout`. The last answer is
  printed then.
- Each request gets the time that is left, but at least 5 s and at most 30 s. A server that hangs can
  end the wait up to 5 s late.
- Redirects are followed unless `--status` asks for one.
- With `-p`, the first match is printed, cut to 200 characters.

### idle

```
wait-arriba idle [OPTIONS]
```

| Option | Does |
|--------|------|
| `--below <PERCENT>` | The busy share every CPU stays below, 10% by default |
| `--for <DURATION>` | How long every CPU must stay idle, 10 s by default |

One busy check starts the time in `--for` again, here and in the waits below.

### cores

```
wait-arriba cores [OPTIONS]
```

| Option | Does |
|--------|------|
| `-n`, `--count <N>` | How many idle cores to wait for, 1 by default |
| `--below <PERCENT>` | The busy share every CPU of a core stays below, 10% by default |
| `--cpus <LIST>` | Only cores holding one of these CPUs, as in `2` or `0-3,8` |
| `--pcore` | Only performance cores |
| `--for <DURATION>` | How long the cores must stay idle, 10 s by default |

Run a benchmark pinned to the core that was found:

```
wait-arriba cores --for 30s --timeout 2h -- taskset -c {cpus} ./bench
```

A core is idle only when all its hyperthreads are, so the benchmark has the core to itself.

### cpu

```
wait-arriba cpu <--below <PERCENT> | --above <PERCENT>> [OPTIONS]
```

| Option | Does |
|--------|------|
| `--below <PERCENT>` | Waits for CPU use below this share, where 100% is every CPU busy |
| `--above <PERCENT>` | Waits for CPU use above it |
| `--cpus <LIST>` | Measures only these CPUs, as in `2` or `0-3,8` |
| `--for <DURATION>` | How long CPU use must stay there, 10 s by default |
| `--average <DURATION>` | Compares the average over this long instead, so bursts and lulls even out |

### mem

```
wait-arriba mem <--available-above | --available-below | --used-above | --used-below> <AMOUNT> [OPTIONS]
```

| Option | Does |
|--------|------|
| `--available-above <AMOUNT>`, `--available-below <AMOUNT>` | Compares the memory that is free to use |
| `--used-above <AMOUNT>`, `--used-below <AMOUNT>` | Compares the memory in use |
| `--for <DURATION>` | How long memory must stay there, 10 s by default |

An amount is a share, as `50%`, or a size, as `8GiB`. Start a large job once there is room for it:

```
wait-arriba mem --available-above 16GiB --for 30s --timeout 1h -- ./big-job
```

### gpu

```
wait-arriba gpu <--below <PERCENT> | --above <PERCENT>> [OPTIONS]
```

| Option | Does |
|--------|------|
| `--below <PERCENT>` | Waits for the use of every GPU below this share |
| `--above <PERCENT>` | Waits for the use of any GPU above it |
| `--name <PATTERN>` | Measures only GPUs whose name matches, as in `RTX` |
| `--for <DURATION>` | How long GPU use must stay there, 10 s by default |
| `--average <DURATION>` | Compares the average over this long instead, so bursts and lulls even out |

Start a render once the GPU is free:

```
wait-arriba gpu --below 10% --for 30s --timeout 2h -- ./render
```

A render that works in bursts drops to 0% between them. Find out when it has run dry:

```
wait-arriba gpu --below 5% --average 2m --name RTX
```

The wait fails at once on a machine with no GPU it [can read](#gpus).

### disk

```
wait-arriba disk [PATH] <--available-above | --available-below> <AMOUNT> [OPTIONS]
```

| Option | Does |
|--------|------|
| `--available-above <AMOUNT>` | Waits for more space than this, as in `10%` or `20GiB` |
| `--available-below <AMOUNT>` | Waits for less space than this |
| `--for <DURATION>` | How long the space must stay there, 10 s by default |

It checks the disk that holds `PATH`, the current folder by default. Stop a job before it fills one:

```
wait-arriba disk /data --available-below 20GiB --while-pid 4242 --timeout 24h -- kill 4242
```

### battery

```
wait-arriba battery <--below <PERCENT> | --above <PERCENT>> [OPTIONS]
```

| Option | Does |
|--------|------|
| `--below <PERCENT>` | Waits for less charge than this share of a full battery |
| `--above <PERCENT>` | Waits for more charge than this share |
| `--for <DURATION>` | How long the charge must stay there, 10 s by default |

Stop a job before it drains the battery:

```
wait-arriba battery --below 20% --while-pid 4242 --timeout 24h -- kill 4242
```

Several batteries in one machine count as one, by their size. The wait fails at once on a machine
with no battery.

### power

```
wait-arriba power <--below <WATTS> | --above <WATTS>> [OPTIONS]
```

| Option | Does |
|--------|------|
| `--below <WATTS>` | Waits for the whole machine to draw less than this, as in `100W` |
| `--above <WATTS>` | Waits for it to draw more than this |
| `--for <DURATION>` | How long the draw must stay there, 10 s by default |

Start a job once a busy machine has calmed down:

```
wait-arriba power --below 40W --for 30s --timeout 2h -- ./long-job
```

The wait fails at once where nothing [measures the whole machine](#power-draw).

### print

```
wait-arriba print [PATH] [OPTIONS]
```

Prints the CPU, memory, disk, GPU, battery, and power numbers the waits compare against, and exits. It
lists every disk, or with `PATH` only the one holding that path. Network drives, read-only disks, and
on Windows disks without a drive letter are listed only by `PATH`.

```
$ wait-arriba print
CPU     72.7% busy over 1s, 10 CPUs in 10 cores
Memory  26.4 GiB used of 32.0 GiB (82.6%), 5.6 GiB available
Disk    34.1 GiB available of 926.3 GiB (3.7%), on /
Disk    112.6 GiB available of 238.4 GiB (47.2%), on /Volumes/Backup
GPU     84.0% busy, Apple M5
Battery 63.0% left, on battery power
Power   17.9 W

Core  CPUs  Kind         Busy
0     0     efficiency   100%
...
9     9     performance  9%
```

In `--json`, `watts` under `cpu` is what the processor alone draws, which only Windows lets every user
read. It is the average between two readings of its meter, about `--interval` apart, and `null` where it
can't be read.

`--json` lists each GPU under `gpus` with its `name`, `busy_percent`, `memory`, which is `null` for one
that shares the machine's memory, and `watts`, which is `null` for all but NVIDIA's. `gpus` is empty
when none can be read.

`disks` lists every disk with its `path`, `total`, `available`, and `available_percent`. `disk` is
the one holding `PATH`, or the current folder, and is `null` on a filesystem that reports no size,
such as `/proc`.

`battery` holds `percent`, `charging`, and `plugged_in`, and is `null` on a machine with no battery.
`power` holds `watts`, what the whole machine draws, and is `null` where nothing
[measures it](#power-draw). Each of the five is `null` when the `--on` machine has a wait-arriba too old
to say.

### upgrade

| Command | Does |
|---------|------|
| `upgrade` | Installs the latest release, checked against GitHub's digest, and exports installed skills again |
| `upgrade --check` | Only says whether a newer release is out |

Set `GH_TOKEN` to lift GitHub's rate limit for anonymous calls.

## Options for every wait

| Option | Does |
|--------|------|
| `--timeout <DURATION>` | Gives up after this long, as in `30m` or `1h30m`, and exits 3 |
| `--interval <DURATION>` | Time between checks: 1 s, or 10 s with `--on` or for a URL not on `localhost` |
| `--while-pid <PID>` | Stops with exit 5 once this process exits |
| `--while-proc <PATTERN>` | Stops with exit 5 once no process matches |
| `--while-unit <UNIT>` | Stops with exit 5 once this systemd unit stops |
| `--full` | Matches process patterns against whole command lines |
| `--system` | Reads the system's systemd units rather than your own |
| `--on <HOST>` | Checks [another machine](#another-machine) |
| `--json` | Prints the outcome as JSON |

Wait for training to converge, but stop if it dies:

```
wait-arriba log train.log -p 'converged|Traceback' --full --while-proc 'train\.py' --timeout 12h
```

## Running a command after the wait

A command after `--` runs only when the wait ends as asked. Its exit status becomes wait-arriba's.

After `cores`, these stand for the cores that were found:

| In the command | Becomes |
|----------------|---------|
| `{cpus}` | Their CPUs, as `2,6` for `taskset -c` |
| `{mask}` | Their affinity mask, as `0x44` for `start /affinity` on Windows |

## Another machine

```
wait-arriba unit nightly-build.service --on build-box --timeout 24h
```

| Option | Does |
|--------|------|
| `--on <HOST>` | The machine to check, over ssh, or `sprite:NAME` for a [sprite](#flyio-sprites) |
| `--unanswered-for <DURATION>` | Exits 4 once it has not answered for this long, 10 minutes by default |
| `--misses <N>` | Exits 4 after this many checks in a row without an answer instead |

- wait-arriba must be installed on both machines.
- The waiting stays on this machine, and each check is a short call. A machine that reboots is picked
  up again, and nothing is left running there.
- When a reboot ends the process or unit a wait is for, it exits 5 rather than 0. Windows machines
  don't report a reboot.
- Time this machine was asleep does not count toward `--unanswered-for`.

The checks go through `ssh -o BatchMode=yes -o ConnectTimeout=10 {host} wait-arriba`. Set
`WAIT_ARRIBA_REMOTE` to reach machines another way, with `{host}` where the name goes:

```
export WAIT_ARRIBA_REMOTE='ssh -p 2222 {host} .cargo/bin/wait-arriba'
```

### Fly.io sprites

```
wait-arriba log '~/build.log' -p '^done|error' --on sprite:my-app --timeout 3h
```

- The checks go through `fly sprites exec`, so [flyctl](https://fly.io/docs/flyctl/) must be installed
  and logged in here.
- A sprite pauses its processes seconds after its last session closes. A wait holds one session open,
  so what it waits for keeps running, and closes it when the wait ends or is killed.
- An awake sprite is billed, so give `--timeout`.
- Start the job detached, as with `setsid nohup`. A job started in a session ends with it.

Install wait-arriba on the sprite first:

```
fly sprites exec -s my-app -- sh -c 'mkdir -p ~/.local/bin && curl -fsSL https://github.com/arriba-tools/wait/releases/latest/download/wait-arriba-linux-amd64 -o ~/.local/bin/wait-arriba && chmod 755 ~/.local/bin/wait-arriba'
```

## Exit status

| Status | Meaning |
|--------|---------|
| 0 | The wait ended as asked |
| 1 | wait-arriba failed, as on a bad pattern, a name it can't find, or when it is not installed on the `--on` machine |
| 2 | Bad arguments |
| 3 | `--timeout` passed first |
| 4 | The `--on` machine did not answer for `--unanswered-for` |
| 5 | What `--while-pid`, `--while-proc`, or `--while-unit` named stopped first, a container did before it was ready, or a reboot ended what the wait was for |

## How it measures

| | Linux | macOS | Windows |
|-|-------|-------|---------|
| CPU time | `/proc/stat` | `host_processor_info` | `NtQuerySystemInformation` |
| Cores | `thread_siblings_list`, and `cpu_core` or `cpu_capacity` for kinds | `hw.perflevel` counts | `GetLogicalProcessorInformationEx` |
| Available memory | `MemAvailable` | Total less app, wired, and compressed memory, as Activity Monitor counts it | `GlobalMemoryStatusEx` |
| GPU use | [By driver](#gpus) | Time awake, or IOKit's `Device Utilization %` on Intel Macs | `D3DKMTQueryStatistics`, for the busiest engine |
| Disk space | `statvfs` | `statfs` | `GetDiskFreeSpaceExW` |
| Battery | `/sys/class/power_supply` | `IOPSCopyPowerSourcesInfo` | `GetSystemPowerStatus` |
| Power draw | [The battery](#power-draw) | The power controller's `PSTR` key | [The battery](#power-draw) |
| Processes | `/proc` | `libproc`, and `KERN_PROCARGS2` for command lines | Toolhelp, and the process's command line |
| Process exit | pidfd | kqueue | Process handle |

Intel Macs do not say which CPUs share a core, so each counts as its own. On Windows machines with
more than 64 CPUs, only the first processor group is read.

### GPUs

None of these needs special rights.

| GPU on Linux | Read from | Busy means |
|--------------|-----------|------------|
| AMD | `gpu_busy_percent` | At work |
| Intel, with the `i915` driver | `rc6_residency_ms` | Awake, since only root can read its engines |
| NVIDIA | `nvidia-smi` | At work |
| Raspberry Pi 4 and 5 | `gpu_stats` | Its busiest queue is at work |

On Windows and macOS, every GPU with a driver is read. A GPU measured by the time it is awake may show
more use than its work alone takes, since drawing a desktop wakes it often.

### Power draw

A Mac measures its own total, plugged in or not. A Linux or Windows laptop is read only on battery
power, from the rate its battery drains, and a desktop not at all. Linux also counts what the CPU
package uses, but only for root, and that leaves out the rest of the machine.

On Windows, `print` shows what the processor alone draws, from the performance counters named `Energy
Meter`. Many processors have that meter, but not every machine passes it on.

NVIDIA's `nvidia-smi` gives what each of its GPUs draws, which `print` shows with them. On Windows it
leaves out two of the same model, which can't be told apart.

If all you need is to wait for PIDs, sleep, or run a command under a time limit that stops its
whole process tree, [standby](https://github.com/epistates/standby) does those three well.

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

Add this line to `~/.claude/CLAUDE.md` so Claude Code reaches for `wait-arriba` rather than a
sleep loop:

```
* Use `wait-arriba` whenever a task waits for something, such as a log line, a file, a process or systemd unit ending, a Docker container, a URL, an idle core or machine, or a CPU, GPU, memory, disk space, battery, or power threshold, here or on another machine, rather than a sleep loop. Run `wait-arriba --skill` for a guide to the commands.
```

## Development

```
cargo build --release
cargo test
```

## License

MIT
