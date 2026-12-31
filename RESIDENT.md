# Measuring a program that keeps running

`rplens resident` measures a target that does not exit, such as a desktop shell or a
service. It launches the target (or attaches to a running one), waits until it is ready,
drives it through declared steps, watches it idle, and stops what it started.

```text
lock → quiet machine → launch → ready → rest → steps × iterations → rest → idle window → stop
                         └ cold start ┘          └ warm open ┘             └ idle CPU ┘
                                      ↑ memory                ↑ memory                  ↑ memory
```

## Support the driver in a target

A target speaks lines of UTF-8 text over a Unix stream socket. When the lens launches it,
`RPLENS_DRIVER_SOCKET` names the socket to connect to. Without that variable it runs
as usual.

| Direction | Line | Meaning |
|---|---|---|
| target → lens | `ready 1` | Started and usable. `1` is the protocol version. |
| lens → target | `step ID TEXT` | Do this. `TEXT` is the scenario's `send`, verbatim. |
| target → lens | `mark ID NAME` | Optional: a named moment within the step, such as `first_frame`. |
| target → lens | `done ID` | The step is finished, and the next may be sent. |
| target → lens | `fail ID REASON` | The step could not be carried out. The run fails. |

The lens sends one step at a time. End of stream means it has finished. Anything else
(an unknown line, another step's number, a repeated mark) fails the run.

With this crate (`default-features = false`):

```rust
use rust_performance_lens::driver::Target;

if let Some(mut lens) = Target::from_env()? {
    std::thread::spawn(move || -> anyhow::Result<()> {
        lens.ready()?; // once the shell can take requests
        while let Some(step) = lens.next_step()? {
            // Hand `step.command` ("open bluetooth") and `lens.reporter()` to the
            // interface thread. When the panel's first frame is presented it calls
            // reporter.mark(step.id, "first_frame")? and, once settled,
            // reporter.done(step.id)?.
        }
        Ok(())
    });
}
```

Send each signal when the thing has happened, not when it was requested: a `first_frame`
sent before the frame is presented measures nothing. Times include the socket and the
thread that reads it, usually well under a millisecond.

A target that only needs cold start, idle CPU and memory can skip the socket. Declare
`ready = "file"` and create the file named by `RPLENS_READY_FILE` when ready:

```sh
[ -z "$RPLENS_READY_FILE" ] || : > "$RPLENS_READY_FILE"
```

A launched target must stay in the foreground and stop on `SIGTERM`. The lens signals its
process group, waits `stop_timeout_ms`, then kills what is left. Interrupting the lens does
the same; killing it with `SIGKILL` leaves the target running.

### Attach to a running target

To take steps while attached, the target listens on a socket of its own, sends `ready 1`
to each connection (`Target::new(stream)` serves an accepted one), and is given to the
lens with `--socket`. That socket controls the program: create it only on request, in a
directory only its user can enter. Without steps no socket is needed.

## Declare a scenario

[examples/resident.toml](examples/resident.toml) runs against this repository's fixture.

```toml
[scenarios.bluetooth]
command = ["target/release/shell"]
launches = 5            # one cold start each
timeout_ms = 10000      # longest wait for readiness, and for any one step

[scenarios.bluetooth.resident]
target = "shell"        # its name in the history; default: the executable's

[[scenarios.bluetooth.resident.steps]]
send = "open bluetooth"
metric = "warm_open_ms"
until = "first_frame"   # what ends the timing; default: done

[[scenarios.bluetooth.resident.steps]]
send = "close bluetooth"
```

| Resident key | Default | Meaning |
|---|---|---|
| `ready` | `"socket"` | or `"file"`, which allows no steps |
| `iterations` | 30 | Measured passes over the steps, per launch |
| `warmup_iterations` | 1 | Passes kept only as raw evidence: a first open is not a warm open |
| `between_ms` | 100 | Rest between passes |
| `settle_ms` | 2000 | Rest before the steps, and again before the idle window |
| `idle_window_ms` | 10000 | 0 disables idle CPU |
| `processes` | see below | `"tree"` or `"process"` |
| `stop_timeout_ms` | 5000 | Time to stop before being killed |

CPU and memory cover the whole process tree of a launched target, but only the named
process of an attached one: programs opened from a desktop shell are its children
without being part of it. `processes` overrides either.

## Metrics and budgets

| Metric | Unit | What it is |
|---|---|---|
| `cold_start_ms` | `ms` | Launch to the ready signal; one per launch, none when attached |
| a step's `metric` | `ms` | Step sent to its `until` signal; one per iteration |
| `idle_cpu_percent` | `percent` | Share of one CPU over the idle window, after the steps |
| `pss_bytes` | `bytes` | Sum of PSS when ready, after the steps and after idling |
| `rss_bytes` | `bytes` | The same for RSS, which counts shared pages once per process |

"Cold start" means a new process; the page cache is whatever the machine had. CPU time
advances in clock ticks, so a 10 s window resolves about 0.1%. Children that a target
starts and never waits for can escape the CPU sum.

A budget judges the largest observation of all launches, or a nearest-rank `percentile`:

```toml
[[scenarios.bluetooth.budgets]]
metric = "warm_open_ms"
unit = "ms"
max = 100.0
percentile = 95
```

With 20 observations the 95th percentile is the second largest; with fewer it is the
largest. A scenario that declares no budgets gets the starting budgets for what it
measures: `idle_cpu_percent` 2, `pss_bytes` 300 MiB, and `warm_open_ms` 100 at the 95th
percentile. Declaring any budget replaces all of them.

## Measure a panel

```sh
rplens resident bluetooth --panel bluetooth
rplens resident bluetooth --panel bluetooth --attach-name shell --socket "$XDG_RUNTIME_DIR/shell/lens.sock"
```

Attached targets are never signalled. An ambiguous name is refused with the PIDs.

`--panel` tags the run. The commit is the checkout's, with whether it had other changes.
Name the commit with `--commit` when the target was built elsewhere, which is usual when
attaching.

The first line printed is the run directory, with the usual `run.db` and `report.html`;
each trial's `session.jsonl` lists what was sent, heard and read. Percentiles, verdicts
and the change since the previous run of the same panel follow.

Exit codes: `0` within budget; `1` error; `2` over budget or incomplete; `4` refused
because the machine was locked or busy.

## One measurement at a time, on a quiet machine

`measure`, `count`, `experiment`, `profile` and `resident` hold one machine lock per user,
`$XDG_RUNTIME_DIR/rplens/machine.lock`. `measure`, `experiment` and `resident` then wait
for a quiet machine, and `resident` checks again before every launch. After a busy reading
the machine must read quiet twice, five seconds apart. When a wait runs out the lens
refuses with exit code 4; it never proceeds silently.

```toml
[machine]                       # defaults
lock_timeout_ms = 600000
quiet_timeout_ms = 300000
max_cpu_pressure_percent = 5.0  # /proc/pressure/cpu, some avg10
max_load_per_cpu = 0.5          # one-minute load
allow_battery = false           # laptops slow down on battery
```

`--lock-timeout-ms` and `--quiet-timeout-ms` override the waits. `--allow-busy` measures
regardless, and the report and history say so. The lock is this lens's own: point
`RPLENS_LOCK_FILE` at another tool's `flock` file to share one.

## History

Every resident run is added to `$XDG_STATE_HOME/rplens/perf.db` (normally
`~/.local/state/rplens/perf.db`), or to the config's `history`, or to `--history`.

```sh
rplens history list --panel bluetooth --limit 10
rplens history compare --baseline RUN_ID --candidate RUN_ID
rplens history record --run target/rplens/RUN   # a `measure` run, or a failed recording
```

| Table | Holds |
|---|---|
| `run` | project, target, scenario, variant, panel, commit, lens version and build, machine, mode, status, `passed`, `quiet`, digests, run directory |
| `observation` | every measured value, in order |
| `summary` | count, min, p50, p90, p95, p99 and max of each metric |
| `verdict` | each budget as it stood, what it was judged on, and the result |
| `schema_step` | applied schema steps with their checksums |

Rows are never changed or deleted; triggers refuse it. `compare` lists what else differed
(machine, lens build, declaration, quietness) beside the changes. It describes two runs
and is not a statistical verdict.
