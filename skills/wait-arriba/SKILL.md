---
name: wait-arriba
description: Wait for log lines, files, processes, systemd units, Docker containers, URLs, idle cores, an idle machine, or CPU, GPU, memory, disk space, battery, and power thresholds, here or on another machine, with the wait-arriba CLI. Use it instead of a sleep loop, an until loop, or a sleep followed by another check whenever a task has to wait for something.
---

# wait-arriba

`wait-arriba` blocks until something happens, then exits with a status that says what ended the
wait. One call replaces a `while` or `until ... sleep` loop, or a `sleep` followed by another check
in a later turn. This guide is written for AI agents and describes the version that printed it.

## Rules

- Use `wait-arriba` rather than a sleep loop or repeated checks. Each check sends your whole
  context again.
- Run a wait that may outlast your shell tool's limit as one background task, not as a series of
  short waits. You are woken when it ends, and so is a subagent.
- Replace `sleep 120; tail run.log` with a wait for the line you expect in the log.
- Pass `--timeout` to every wait, so a wait for something that never happens still ends.
- When what you wait for comes from a process, add `--while-pid` or `--while-proc`, so a crash
  ends the wait at once rather than at the timeout.
- Branch on the exit status, not on the output.

## Exit Status

| Status | Meaning | Next step |
|--------|---------|-----------|
| 0 | The wait ended as asked | Go on |
| 1 | wait-arriba failed, as on a bad pattern or a name it can't find | Read the error |
| 2 | Bad arguments | Fix the command |
| 3 | `--timeout` passed first | Find out why before waiting again |
| 4 | The `--on` machine stopped answering | Check the machine |
| 5 | What `--while-pid`, `--while-proc`, or `--while-unit` named stopped first, a container did before it was ready, or a reboot ended what the wait was for | Read its log for the failure |

A command after `--` runs once the wait ends with 0, and its status becomes wait-arriba's. Every
wait first prints `Waiting for ...` on stderr, and once it ends prints one line saying what ended
it. `--json` prints that as one JSON document instead.

## Logs and Files

```bash
wait-arriba log run.log -p 'converged|Traceback' --timeout 2h
wait-arriba log run.log -p '^done' -n 3 --timeout 1h
wait-arriba log run.log -p 'epoch 10' --while-pid 4242 --timeout 6h
wait-arriba log run.log -p 'e = 8 ' --full --while-proc pair_deltas --timeout 3h
wait-arriba file out/job.done --timeout 12h
wait-arriba file build.lock --gone --timeout 30m
```

- `log` counts only lines added after it starts, unless `--existing` counts those already there.
- The log need not exist yet, and a log that is truncated or replaced is read from its start.
- `log` prints the lines that matched, so there is no need to `tail` the log afterwards.
- With `--on`, quote a path under `~`, as in `'~/run.log'`, so it means the home folder there.
- A pattern is a regular expression, matched anywhere in a line unless anchored.

## Processes and Units

```bash
wait-arriba pid 4242 4243 --timeout 1h
wait-arriba pid 4242 4243 --any --timeout 1h
wait-arriba proc benchmark_zlib --for 30s --timeout 2h
wait-arriba proc --full 'dl.py core' --timeout 1h
wait-arriba proc --started --full 'serve --port 8080' --timeout 5m
wait-arriba unit bench-run.service --timeout 24h
```

- `pid` waits for every process to exit, or the first with `--any`. The kernel reports each
  exit, so the wait ends at once.
- `proc` matches process names, or whole command lines with `--full` as `pgrep -f` does. It never
  matches its own ancestors or any wait-arriba process, so wait for another wait-arriba with `pid`.
  Several waits can share one pattern. `--for` makes the state hold that long, so a
  queue that starts its next job at once does not end the wait. A script runs under its
  interpreter's name, so `proc train.py` fails while `python train.py` runs, and asks for `--full`.
- `unit` waits for a systemd unit to stop and prints its result, such as
  `failed (exit-code, status 1)`. It reads the user's units, or the system's with `--system`. A
  transient unit from `systemd-run` that is gone counts as stopped, but one the journal has no
  record of is an error, since its name is likely wrong.

## Docker Containers

```bash
wait-arriba docker migrate --timeout 30m
wait-arriba docker db cache --healthy --timeout 5m
wait-arriba docker web --started --timeout 5m
```

- `docker` waits for every container to stop and prints each exit status, as in
  `migrate exited (status 1)`. The wait itself still exits 0, so read that status. A container that
  failed to start or is gone counts as stopped, so check the name first.
- `--healthy` waits for health checks to pass and `--started` for containers to run. Both also wait
  for Docker itself to start and for the container to be created. A container without a health check
  makes `--healthy` exit 1, so use `--started`.
- When a container stops before it is ready the wait exits 5 at once. Read `docker logs` for why.
  One that had already stopped before the wait also ends `--healthy`, but `--started` waits for it to
  be started again, so a container that crashed before the wait runs into `--timeout`.

## URLs

```bash
wait-arriba http localhost:8799 --while-pid 4242 --timeout 1m
wait-arriba http https://example.com/version.json -p '"build":"1b67666"' --timeout 10m
wait-arriba http https://example.com/feed.yml -p '^version: .*' --changed --timeout 30m
wait-arriba http https://example.com/old-page --status 404 --timeout 10m
wait-arriba http https://api.example.com/balance -H @auth.txt -p '"balance":[^,}]+' --changed --timeout 1h
wait-arriba http localhost:9444/eval --data 'location.href' -p 'skin://' --timeout 1m
```

- `http` waits for a 2xx answer, or a status in `--status` such as `200,404` or `5xx`. With `-p` the
  body must match too, and the first match is printed, cut to 200 characters with a `…`.
- `--changed` compares each such answer with the first one. Pass `-p` with the part that matters,
  since pages often hold a time or a random value. A change made before the wait is not seen, so wait
  for the new value itself when you know it.
- `--gone` waits for it to stop answering that way. No answer counts, so add `--for` when one failed
  request should not end the wait.
- A server that is down or answers with another status is asked again until `--timeout`. The line
  printed then holds the last answer, as in `with 503 Service Unavailable`. Each request gets at least
  5 s, so a server that hangs can end the wait that much late.
- Redirects are followed unless `--status` asks for one.
- `-H` sends a header and `--data` a POST. Give a token as `-H @FILE`, a file with a line such as
  `Authorization: Bearer ...`, to keep it off the command line. With `--on`, the other machine makes
  the request and reads the file.
- `localhost` and loopback addresses are checked every second and other hosts every 10 s, unless
  `--interval` is given.

## Busy Machines

Before a benchmark, wait for the machine to go quiet instead of checking `uptime` or `top`:

```bash
wait-arriba print
wait-arriba idle --for 1m --timeout 2h
wait-arriba cores --timeout 2h -- taskset -c {cpus} ./bench
wait-arriba cores -n 2 --pcore --below 5% --for 30s --timeout 2h
wait-arriba cores --cpus 2 --timeout 1h
wait-arriba cpu --below 20% --for 30s --timeout 1h
wait-arriba mem --available-above 8GiB --for 1m --timeout 1h
wait-arriba mem --used-below 50% --timeout 1h
wait-arriba gpu --below 10% --for 30s --timeout 2h -- ./render
wait-arriba gpu --above 50% --name RTX --timeout 10m
wait-arriba gpu --below 5% --average 2m --name RTX --timeout 2h
```

- `print` shows the numbers these waits compare against: each core's CPUs and how busy each one
  was over a second, total CPU use, memory, the space on every disk, GPUs, the battery, and the power
  drawn. Read it before picking thresholds. `print /data` shows only the disk holding that path. In
  `--json`, `disks` lists every disk, and `disk` is the one holding the path or the current folder.
- `idle` waits for every CPU to stay below `--below`, 10% unless set, for `--for`, 10 s unless set.
- `cores` waits for physical cores whose every CPU, hyperthreads included, stays idle. It names
  them, and fills `{cpus}` (as `2,6`) and `{mask}` (as `0x44`) into the command after `--`.
  `{mask}` suits `start /affinity` on Windows. `--cpus 2` waits for the core holding CPU 2, and
  `--pcore` skips efficiency cores.
- `cpu` measures every CPU together, or those in `--cpus`, where 100% means all of them busy.
- `mem` takes one of `--used-below`, `--used-above`, `--available-below`, or `--available-above`,
  as a share such as `50%` or a size such as `8GiB`.
- `gpu` measures the busiest GPU, or the busiest whose name matches `--name`. It fails at once where
  no GPU can be read. Apple's GPUs, and Intel's on Linux, count as busy whenever they are awake.
- A busy check during `--for` starts the count again, so a short burst is never averaged away.
- `cpu` and `gpu` take `--average 30s` in place of `--for` to compare the average over that long. Use
  it for work that comes in bursts, such as a render that leaves the GPU idle between frames.

## Disk Space

```bash
wait-arriba disk /data --available-below 20GiB --while-pid 4242 --timeout 24h -- kill 4242
wait-arriba disk ~/Downloads --available-above 50GiB --timeout 12h
```

- `disk` waits on the space left on the disk holding a path, the current folder unless given. It
  takes `--available-below` or `--available-above`, as a share of the disk such as `10%` or a size
  such as `20GiB`, and holds for `--for`, 10 s unless set.
- To stop a long job before it fills its disk, wait for `--available-below` with `--while-pid` on
  the job, and stop it in the command after `--`.

## Battery

```bash
wait-arriba battery --below 20% --while-pid 4242 --timeout 24h -- kill 4242
wait-arriba battery --above 80% --timeout 4h -- ./long-job
```

- `battery` waits for the charge left to go below `--below` or above `--above`, a share of a full
  battery, and holds for `--for`, 10 s unless set. It fails at once on a machine with no battery.
- `print` says whether the machine is charging, plugged in, or on battery power. In `--json` that is
  `battery`, with `percent`, `charging`, and `plugged_in`, or `null` where there is none.
- Before a long job on a laptop, read `print`. A laptop that runs out of charge or goes to sleep stops
  the job, and the wait with it.

## Power Draw

```bash
wait-arriba power --below 40W --for 30s --timeout 2h -- ./long-job
```

- `power` waits for the whole machine to draw less than `--below` or more than `--above`, in watts, and
  holds for `--for`, 10 s unless set.
- A Mac always gives its total. A Linux or Windows laptop gives it only on battery power, and a desktop
  never does. The wait fails at once where it can't be read.
- `print` shows the total and what each NVIDIA GPU draws, and on Windows what the processor draws. In
  `--json` these are `power.watts`, `watts` on each of `gpus`, and `cpu.watts`, `null` where they can't
  be read.

## Another Machine

```bash
wait-arriba print --on build-box
wait-arriba idle --on build-box --for 1m --timeout 6h
wait-arriba log /srv/runs/a.log -p done --on build-box --timeout 12h
wait-arriba unit bench.service --on build-box --unanswered-for 1h --timeout 24h
wait-arriba log '~/build.log' -p '^done|error' --on sprite:my-app --timeout 3h
```

- `--on` runs `wait-arriba print --raw` on the machine at each check, through
  `ssh -o BatchMode=yes {host} wait-arriba`, so wait-arriba must be installed there too. The
  waiting stays here, and no single remote call runs longer than a minute.
- `WAIT_ARRIBA_REMOTE` replaces that command, with `{host}` where the machine's name goes, as in
  `ssh -p 2222 {host} .cargo/bin/wait-arriba`.
- `--on sprite:NAME` checks a Fly.io sprite through `fly sprites exec`. A sprite pauses its processes
  seconds after its last session closes, so the wait holds one open until it ends. Pass `--timeout`,
  since an awake sprite is billed, and start the job there with `setsid nohup`.
- Checks go every 10 s unless `--interval` says otherwise. Once the machine has not answered for
  `--unanswered-for`, 10 minutes unless set, the wait exits 4. Time this machine was asleep does
  not count.
- When wait-arriba is not found on the machine, the wait exits 1 at the first check. Its folder may
  be missing from the PATH that ssh gives commands, so name its full path in `WAIT_ARRIBA_REMOTE`.

## Upgrade

`wait-arriba upgrade --check` reports whether a newer release is out. `wait-arriba upgrade` installs
it in place and exports the installed skills again. Run it only when the user asks.

## Gotchas

1. **A wait without `--timeout` can run forever.** Always pass one.
2. **`log` ignores what is already in the log.** Pass `--existing` when the line may have been
   written before the wait started.
3. **A process name is at most 15 characters on Linux**, so match longer names with `--full`.
4. **`{cpus}` and `{mask}` come only from `cores`.** Any other wait refuses them.
5. **CPU waits need two checks** before the first reading, so they take at least one interval.
