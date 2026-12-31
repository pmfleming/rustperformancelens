# Rust Performance Lens

`rplens` tests whether a Rust optimization preserves results and improves a declared
resource objective. The CLI measures workloads; optional probes attribute work to
operations and triggers. Each run retains raw evidence, a Turso archive, and HTML reports.

```text
workload + contract → baseline / candidate → validate evidence → compare → enforce
                          randomized pairs       what ran?       effect?   budget?
```

## Start

Requires Rust 1.95+ and Cargo. Linux is the primary measurement platform. Run
`nix develop path:.` for this repository's Nix shell, then:

```sh
cargo install --path . --locked --bin rplens
rplens --config examples/fixtures.toml doctor
rplens --config examples/fixtures.toml experiment frequency --candidate fixed
```

`doctor` checks tools and supported collectors before measurement. The fixture checks
whether hoisting initialization reduces config loads while preserving output. Its
objective is a count; a reduction alone establishes no latency improvement.

## Declare the workload

`rplens init` creates a starter configuration. Declare sizes, completion, validation,
and an objective before collecting data. These constraints prevent changing the
question after observing results.

```toml
schema_version = 1
project_name = "my-project"
project_root = "."
output_dir = "target/rplens"
fingerprint_inputs = ["assets"]

[scenarios.parse]
command = ["target/release/my-app", "--rows", "{size}"]
sizes = [100, 1000, 10000]
work_unit = "rows"
launches = 7
warmups = 1
timeout_ms = 60000
endpoint = "command_exit"
validation = "stdout"
collect_probes = false
objective = "wall_ms"
objective_direction = "lower"
practical_change_percent = 5.0
hypothesis = "Reuse a lookup table while preserving parsed output."

[scenarios.parse.variants.reuse]
command = ["target/release/my-app-reuse", "--rows", "{size}"]

[[scenarios.parse.budgets]]
metric = "wall_ms"
unit = "ms"
max = 1000.0
```

Commands execute directly without shell interpolation. Build both executables first.
Paths resolve against `project_root`, relative to the config. Substitutions are
`{size}` and `{variant}`; only `{variant}` may select an executable. Alternatively,
configure `cargo` with exactly one `bin` or `example`, plus `args`. Cargo builds use
`--locked` outside measured trials; see [fixtures](examples/fixtures.toml).

## Measure a program that keeps running

`rplens resident SCENARIO --panel TAG` launches a desktop shell or service (or attaches to
one), waits for its readiness signal, drives it through steps, and enforces budgets on
cold start, step latency, idle CPU and memory. Runs accumulate in a history store.
[RESIDENT.md](RESIDENT.md) describes the protocol, the scenario and the history.

## Check correctness and completion

Output digests check equivalent results, so skipped work cannot masquerade as an
optimization. Use deterministic `validation = "stdout"`, optionally with
`expected_digest`. For application validation, use `validation = "probe"` and emit
the digest after checking results. `validation = "none"` prevents improvement claims.

Probe completion checks the requested endpoint and work count. Missing footers,
unfinished intervals, lost events, and malformed values invalidate evidence. Set
`require_probes = true`; every emitting process must finish. The root must report
the declared endpoint and units. Units default to `size`; `work_units` overrides them.

## Check resource scope

Native observations distinguish elapsed time, CPU, RSS, block I/O operations, and
page faults. Scope matters: RSS includes inherited memory, and block operations
are not bytes. Inspect units, scope, and collector with:

```sh
rplens measure parse
rplens ledger --run target/rplens/RUN
```

`wall_ms` measures launch-to-reap, regardless of completion endpoint. To check one
phase, instrument an interval and select `phase.inclusive_ms` with an operation.
Overlapping children prevent an exclusive partition. Process clocks remain separate.
Keep host load and cache conditions representative; inspect archived host observations.

Commands that run a workload take a machine lock, so two measurements never overlap.
`measure`, `experiment` and `resident` also wait for a quiet machine and refuse when it
stays busy; `--allow-busy` measures anyway and records that. See
[RESIDENT.md](RESIDENT.md#one-measurement-at-a-time-on-a-quiet-machine) for the limits.

## Check frequency, scaling, and reuse

Operation counts expose work repeated per request or item. Record additive counters
and explicit triggers, then run `rplens count SCENARIO`. Depend on this crate with
`default-features = false`; see [the probe example](examples/instrumented.rs).
Aggregate hot-loop counts locally to limit observer overhead.

For a probe-enabled scenario, enforce counts per completed work unit:

```toml
[[scenarios.parse.budgets]]
metric = "operation.starts"
unit = "calls"
operation = "parse"
trigger = "request"
max = 1.0
per_work_unit = true
```

Scaling compares observations across declared sizes to locate disproportionate growth.
Inspect `rplens report --run RUN`, then vary input distributions. Observed growth does
not prove asymptotic complexity.

Compute events compare key, dependency version, and result digest to identify reuse
candidates. Record `compute(...)` for evaluations; call `invalidate(operation, key)`
at dependency changes.
Conflicting outputs suppress recommendations. Validate hidden state, side effects,
and retained memory before memoizing.

Observer configuration is checked across runs because instrumentation can change cost.
Native timing includes probe overhead. Use `--no-probes` for a separate observation
when endpoint and validation allow it. Changing observers makes runs incomparable.
Stream or tracking limits produce incomplete evidence; they never silently sample events.

## Check the intervention

Comparability checks reject mismatched contracts, fixtures, outputs, metric provenance,
build settings, machine/toolchain identity, modes, and incomplete pairs. This prevents
attributing unrelated changes to an optimization. Sources and executables may differ
between variants but must remain stable within each run.

```sh
rplens experiment parse --candidate reuse --seed 42
rplens compare --baseline runs/A --candidate runs/B --output comparison.json
```

`experiment` randomizes variant order within each size/launch block. Historical
`compare` pairs launch indices and labels that weaker design. Effects use ratios of
means. Constant samples need three pairs; varying samples need six for a paired
bootstrap interval. Nominal coverage is 95%, with lower coverage at small sample counts.
Use more launches for small effects; warmups are excluded.

Verdicts apply per size and use the declared direction and practical threshold.
Optional `mechanism_expectation` checks a predicted resource bound independently.
A mechanism change alone does not establish improvement in the primary objective.

## Enforce budgets and preserve evidence

Budgets check every measured launch against declared limits. Collection remains
report-only, except for `resident`; enforce limits or reject regressions with:

```sh
rplens check --run runs/B --baseline runs/A
```

Exit codes: `0` pass, `1` configuration/runtime error or nothing to enforce,
`2` failed/incomplete evidence or regressed/incomparable result, `3` inconclusive,
`4` refused because the machine was locked or busy.

Archive readers verify content seals and raw artifact hashes to detect changed evidence.
Preserve the entire run directory; close writers before copying. Declare non-Rust
inputs through `fingerprint_inputs` and scenario data through `fixtures`. Hashes detect
changes, not authenticity. Use `report` to regenerate HTML or `export --output FILE`
with `--run RUN` for JSON.

## Diagnose and verify

CPU profiles locate sampled hotspots for investigation. Run `rplens profile SCENARIO
--collector cpu` on Linux for a separate `perf` collection. Samples are not exact
call counts. `rplens ingest criterion|coverage|folded --input PATH --output FILE` imports
unverified diagnostics; profiles and imports cannot satisfy native budget gates.
Allocation/syscall stacks and automatic coverage-to-loop mapping remain unsupported.

CI checks formatting, lint diagnostics, probe-only dependencies, and behavior to catch
integration failures. Run its checks locally:

```sh
cargo fmt --check
cargo clippy --all-targets --locked -- -D warnings
cargo build --locked --no-default-features --lib
cargo test --all-targets --locked
```
