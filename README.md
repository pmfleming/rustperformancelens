# Rust Performance Lens

`rplens` measures reproducible workloads, connects CPU/memory/I/O demand to
semantic work and triggers, and compares a targeted intervention with its baseline.
It is a Rust CLI and an opt-in probe library. Runs are stored in embedded Turso databases with standalone HTML reports. JSON
is used for explicit exports and backend exchange; raw launch output is retained.

The first implementation covers the integrated plan's measurement and investigation
loop. Detailed allocation/syscall stack collectors, runtime-specific adapters,
automatic coverage-to-loop mapping, workload reduction, and revision bisection are
later work. `doctor` reports that boundary explicitly.

## Build and try it

Requires Rust 1.95+ and Cargo. Linux is the primary measurement platform.
On this NixOS workspace:

```sh
nix develop path:.
cargo build --release --locked
cargo test --all-targets --locked
cargo clippy --all-targets --locked -- -D warnings
```

The `path:.` flake reference also works before the new files are committed.
After entering the shell, run a complete built-in experiment:

```sh
cargo run --release --bin rplens -- --config examples/fixtures.toml doctor
cargo run --release --bin rplens -- --config examples/fixtures.toml experiment frequency --candidate fixed
```

The experiment randomizes the order of baseline/candidate launches within each
size/launch block. It writes both run directories and a comparison into the
candidate directory. This example declares **config-load count** as its primary
resource objective. Its count reduction does not by itself establish a latency win;
native wall/CPU observations are reported separately.

Other planted scenarios cover quadratic membership scans, repeated derived values,
allocation churn, and small writes. The `fixed` variant preserves each fixture's
output. These are instrumented acceptance fixtures, not estimates of real-project
optimization gains.

```sh
rplens --config examples/fixtures.toml measure all --variant fixed
rplens --config examples/fixtures.toml count frequency
rplens ledger --run target/rplens/fixtures/RUN
rplens check --run target/rplens/fixtures/RUN
rplens report --run target/rplens/fixtures/RUN
```

Use `target/release/rplens` in place of `rplens`, or install it:

```sh
cargo install --path . --locked --bin rplens
```

## Measure your project

`rplens init` creates `rplens.toml` without overwriting an existing file. Paths are
relative to `project_root`, which is relative to the configuration file. A command
is an argument array, executed directly with no shell interpolation:

```toml
schema_version = 1
project_name = "my-rust-project"
project_root = "."
output_dir = "target/rplens"
fingerprint_inputs = ["assets", "tests/data"]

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
hypothesis = "Reuse a prepared lookup table while preserving parsed output."

[scenarios.parse.variants.reuse]
command = ["target/release/my-app-reuse", "--rows", "{size}"]

[[scenarios.parse.budgets]]
metric = "wall_ms"
unit = "ms"
max = 1000.0
```

`{size}` and `{variant}` are the only command substitutions. `{variant}` may also
select the executable (`target/{variant}/my-app`); `{size}` may not, so pass sizes as
arguments. The executable must exist before a command run. It is executed through
the path as written, without resolving symlinks, so multi-call binaries, toolchain
proxies and virtualenv interpreters behave as they do in a shell; its content hash
covers the symlink target. The archived executable path is relative to
`project_root` when it lies inside it. `RPLENS_SIZE` and `RPLENS_VARIANT` also identify the
selected workload. A fixed `work_units = N` overrides the default work count of
`size` (use this for idle/no-op workloads with a declared observation unit).
`launches` defaults to 7.

Alternatively, let the runner build one Cargo target and discover its executable
from Cargo's compiler-artifact JSON. Builds receive the same scenario/variant
environment settings as launches, including `CARGO_TARGET_DIR` and `RUSTFLAGS`:

```toml
[scenarios.parse]
args = ["--rows", "{size}"]
# ...same obligations as above; do not also set command...

[scenarios.parse.cargo]
manifest_path = "Cargo.toml"
package = "my-app"
bin = "my-app"
profile = "release"
features = ["my-feature"]
timeout_ms = 600000
```

A Cargo target declares exactly one `bin` or `example`. Builds use `--locked`, so
prepare the measured project's lockfile first. Builds occur outside measured trials
and are stopped after `timeout_ms` (default 600000). Profile/features are part of
comparison compatibility; the build timeout is not. `args` can also be overridden
in a variant. Explicit `env` entries are retained for replay; reserve `RPLENS_*` for
the runner. Variants can change commands, arguments, or configuration through `env`.

`validation = "stdout"` hashes full stdout, so repeated output must be deterministic
for a comparison. `expected_digest` can additionally enforce a known SHA-256 result.
With `validation = "none"`, execution/resource collection remains useful, but the
lens refuses to claim a comparable correctness-preserving improvement. Project
validators should perform their checks before reporting a probe completion digest.

## Instrument an operation

Depend on this crate with `default-features = false` and use
`rust_performance_lens::probe::Probe`. The default `cli` feature adds Turso and the
command-line application; probe-only consumers do not build those dependencies. The probe does
nothing unless the runner opts in through its environment. A small complete example
is in `examples/instrumented.rs`:

```rust
use rust_performance_lens::probe::Probe;

fn workload() -> anyhow::Result<()> {
    let probe = Probe::from_env()?;
    probe.start("parse-1", None, "parse", Some("request"))?;
    let result = b"validated-result";
    probe.counter("config.loads", "calls", 1.0, Some("config"), Some("request"))?;
    probe.compute("derive", "input-key", "dependency-v1", result, true, Some("request"))?;
    probe.end("parse-1")?;
    probe.finish("result_complete", 1.0, result)?;
    Ok(())
}
```

Declare `validation = "probe"`, `require_probes = true`, and a matching endpoint and
completed work count in the scenario. Every emitting process must finish its stream;
the root process must report the requested endpoint and units. A missing footer,
unfinished interval, conflicting endpoint, lost event, or malformed value makes the
launch invalid. Counters are additive observations, not snapshots: aggregate hot-loop
counts locally rather than writing an event on every iteration. Reserved counter
prefixes are `operation.`, `phase.`, and `compute.`.

Each process writes its own JSONL stream using a process-monotonic clock. Operation
IDs are unique within a process. Parents must be active and contain child intervals.
Overlapping children are allowed, but no exclusive parent partition is invented.
Exclusive metrics for a repeated operation are omitted if any of its intervals
cannot be partitioned. Process clocks are never merged into a fabricated timeline.

Frequency budgets may select a named operation and trigger:

```toml
[[scenarios.parse.budgets]]
metric = "operation.starts"
unit = "calls"
operation = "parse"
trigger = "request"
max = 1.0
per_work_unit = true
```

A `phase.*` budget, mechanism expectation, or objective must name an operation;
otherwise every matching interval, including nested ones, would be summed.

Enabled probes buffer JSONL writes; `finish` flushes and syncs the stream before
returning. Disabled event helpers skip string construction, result hashing, and
event clock reads. An abrupt exit can lose buffered events; missing completion is
still incomplete evidence.

The SDK's `compute` event records a declared key/dependency version and result digest.
Repeat observations are **reuse candidates**, not proof of unnecessary work. Call
`invalidate(operation, key)` when a dependency epoch ends. Conflicting outputs for an
identity suppress reuse recommendations. Track relevant hidden state and side effects;
the lens cannot infer purity. `distinct_keys` counts new key/version identities within
invalidation epochs; reuse distance counts intervening compute-event positions.

Probe storage is bounded (32 MiB / 200,000 events per process stream, 100,000 tracked
key-state identities). Exceeding limits is incomplete evidence, never sampled success.
Numeric counter values use finite, nonnegative `f64`; exact large integers beyond
its integer precision must use a different qualified collector. Native timing with
probes includes their overhead; no automatic correction is applied. `--no-probes`
(or `collect_probes = false`) permits an observer-disabled command run, provided
its endpoint and validation do not require probes. Changing observer configuration
makes runs incomparable for a production improvement claim.

Async span entries are not logical invocations. Record starts/completions separately
from polls/wakes, and use explicit trigger IDs. The SDK does not install a tracing
subscriber or silently change the application's global allocator.

## Compare and confirm

```sh
rplens compare --baseline runs/A --candidate runs/B --output comparison.json
rplens --config rplens.toml experiment parse --candidate reuse --seed 42
rplens check --run runs/B --baseline runs/A
```

An experiment requires a predeclared scenario `hypothesis`. Optional
`mechanism_expectation` uses the same fields as one budget to predict a candidate
bound. Its verdict is reported independently of the primary objective.

The primary objective is `objective` (default `wall_ms`), optionally restricted with
`objective_operation` and `objective_trigger` to one operation's observations.
`objective_direction` is `lower` (default) or `higher`; "improved" always means
movement in the declared direction beyond `practical_change_percent`.

The comparator checks metric units, scope and collector across runs and launches,
and project/scenario, contract, fixtures, output equivalence,
build configuration, machine/toolchain identity, modes, and complete launch pairs.
The contract is every scenario field except variant/execution details (description,
command, args, env, variants, launches, warmups, timeouts, fixture paths); a new
scenario field joins the contract unless it is explicitly classified otherwise.
Source revisions and executable hashes may change between baseline and candidate;
each must remain stable during its own run. Effects are ratios of means. Samples that
are identical within each arm (deterministic counters) use their exact point-mass
interval from three pairs. Varying samples need at least six pairs; paired
launch-level percentile bootstrap resampling with a fixed analysis seed then
produces an interval at a **nominal** 95% level. Its real coverage is below 95% for
few pairs, so prefer more launches for small effects. Means, medians, and resampling
sums avoid overflow from large finite observations. These are
not request percentiles or a guarantee against measurement bias. Plan repetition
and practical thresholds before confirmation. Warmups are archived but excluded.
Experiment launch order is drawn from a splitmix64-seeded generator, so neighbouring
seeds give unrelated orders.

`compare` pairs historical launch indices and explicitly labels that weaker design.
`experiment` supplies randomized blocked collection. Every size retains its own
verdict: improved, regressed, no material change, inconclusive, or incomparable.
No-change controls may be either no material change or inconclusive. More work sizes
do not justify extrapolating complexity or a capacity ceiling. Inclusive costs and
candidate sets can overlap; there is no additive universal optimization score.

## CPU profiles and imported evidence

```sh
rplens --config rplens.toml profile parse --collector cpu
rplens ingest folded --input stacks.folded --output samples.json
rplens ingest criterion --input target/criterion --output criterion.json
rplens ingest coverage --input llvm-cov-export.json --output coverage.json
```

The Linux CPU adapter uses `perf record` with `cpu-clock`, 99 Hz, DWARF call graphs,
and a separate whole-process diagnostic run. It retains `perf.data`, a textual
symbol report when available, stderr, and source/build identity. Permissions and
collector failures are recorded; no sudo or system-policy change is attempted.
Symbol coverage and lost-sample totals remain unknown unless assessed from the raw
profile. The lens does not turn sampled weights into exact call counts. Profile
runs and imported artifacts cannot pass native-run budget gates.

Imports validate their backend layout and retain the source digest and raw data.
Criterion imports are estimates of batched iterations, not request p95/p99. LLVM
coverage imports preserve functions, source spans, region kinds, and instantiations;
versions 2.0.0, 3.0.0, and 3.1.0 are accepted. They do not infer caller edges,
trigger counts, or loop trip counts. Automatic `count --collector coverage` is
intentionally unqualified and returns an explicit error; semantic counters are
the working count collector. Folded stacks carry imported weights with unknown
sampling event/loss. Imports are marked `imported_unverified`, not fresh execution.

## Evidence integrity and limits

Every invocation writes a new run directory containing `run.db`, an embedded Turso
archive. Each checkpoint atomically appends new immutable trials and their typed
metric, phase, and computation rows, then updates the run metadata and content
seal. Previously committed checkpoints survive failed transactions; unfinished
runs stay incomplete. Readers verify the run seal, per-trial seals, and hashes of
raw stdout, stderr, probes, and build artifacts. The database and its WAL belong
together while a writer is active; close the writer before copying an archive.
There is no reader or migration path for previous JSON run stores.
Changing or deleting raw evidence invalidates it. Reports can be regenerated.
Digest binding detects changes; it is not an authenticity signature.

Source fingerprints cover Rust/Cargo inputs under the project root, excluding
`.git`, `target`, `.direnv`, `node_modules`, and the configured output directory.
Declare non-Rust inputs, generated assets, and relevant dependencies outside that
root through `fingerprint_inputs`; declare fixture files through scenario `fixtures`.
Symlink fixture inputs require explicit real paths. This is a declared-input model,
not a hermetic build proof. All commands execute trusted project code.

Linux/Unix process measurements use `wait4`: process-launch-to-reap wall time,
CPU including waited children, lifetime maximum RSS, block I/O operation counts,
and page faults. RSS can include the inherited pre-exec footprint and is neither
application-only allocation usage nor a concurrent process-tree peak; I/O operations are not
physical bytes. Unsupported observations remain absent. Selected host load,
CPU policy/frequency, memory, and pressure observations are archived before/after
launches; no universal environment-stability certificate is inferred. Keep the host
quiet, select representative cache conditions, and inspect controls for small wins.
Linux preserves resource usage across exec; see the [getrusage documentation](https://man7.org/linux/man-pages/man2/getrusage.2.html).

Timeouts and CLI SIGINT/SIGTERM terminate the launched Unix process group and retain
partial evidence. Commands that deliberately detach into new sessions are outside
that cleanup boundary. Source/fixture/executable changes during measurement invalidate
the run. Windows has a wall-time fallback with limited cleanup/resources and is not
qualified as a first-release measurement platform.

Execution statuses, evidence completeness, budgets, mechanism predictions, and
comparison outcomes are separate. `measure`/`count` collect report-only evidence:
budget excess does not turn successful publication into a process failure. Use
`check` for enforcement; it requires declared budgets or a `--baseline` and exits 1
when it has nothing to enforce. Exit codes are 0 for success, 1 for configuration/runtime
errors, 2 for failed/incomplete evidence or a rejected/regressed comparison, and
3 for an inconclusive comparison. CLI cancellation may return 130 when observed
between scenario launches. An undeclared budget is not an inferred performance pass.

The plan and research documents live in `docs/`; that directory is ignored by Git
as requested. Implementation instructions, public contracts, and supported limits
are kept here so they remain part of the tracked project.

An endpoint validates that the requested completion occurred. It does not change a
metric's timing scope: `wall_ms` always measures launch-to-reap, and a named
`phase.inclusive_ms` interval describes that phase. Select the metric matching the
budget you intend to enforce. CPU profiles also provide `cpu-profile.html`, with
the raw perf source/symbol report when supported by the backend.

## Quality checks

`.github/workflows/ci.yml` runs `cargo fmt --check`, clippy with `-D warnings`, the
probe-only library build, and `cargo test --all-targets --locked` on every push to
`main` and every pull request.

`rqlens.toml` measures `src`, `tests`, and `examples` with the local Rust Quality
Lens checkout. Its output stays under ignored `target/quality-review/current`.
Use a shell with rust-analyzer and cargo-llvm-cov plus matching LLVM tools for
semantic architecture and coverage measurements. In this workspace:

```sh
nix develop ../rust-quality-lens
lens=../rust-quality-lens/target/release/rqlens
for producer in hotspots clones escape-hatches reliability locality leverage module-cohesion test-quality coverage; do
  "$lens" measure "$producer" --config rqlens.toml
done
```

The coverage producer runs the full test suite. Syntax/architecture findings are
advisory; inspect each artifact's confidence and unsupported-input fields. A
repository without a Git commit has an incomplete input fingerprint even when
its syntax rows and dynamic coverage measurements complete successfully.

## Turso archives and exports

Run commands accept either a run directory or its `run.db` file. Native trials and
warmups are distinguished by `trials.kind` (0 and 1). The `metrics`, `phases`, and
`computations` tables reference trial ordinals and can be queried directly. Small
configuration/control structures remain JSON metadata columns inside Turso; full
run snapshots are not rewritten as JSON files.

`run.db` uses an application ID and schema version. Unknown or corrupt databases
are rejected. Content seals detect accidental changes; they are not signatures.
Completed trial records are immutable after checkpointing. The writer stops after
a failed checkpoint rather than guessing whether it can continue.

Recorded stdout, stderr, probe-stream, and CPU-profile file references are relative
to the run directory, so a closed archive can be moved or copied intact.
`rplens export --run runs/RUN --output run-export.json` creates a portable JSON
snapshot. Comparison and CPU-profile JSON files are diagnostic exports; HTML can
be regenerated from the database. An exported JSON snapshot is not a run store.

Example SQL (unsigned dimensions/timestamps are stored as exact decimal
text so values above the signed 64-bit limit are preserved):

```sql
SELECT t.size, m.name, m.value, m.unit, m.scope, m.collector
FROM trials AS t JOIN metrics AS m
  ON m.kind = t.kind AND m.trial = t.ordinal
WHERE t.kind = 0 AND m.name = 'cpu_ms';
```

## Self-measurement

`examples/self_measure.rs` and `examples/self-measure.toml` exercise probe writes,
disabled compute probes, bootstrap analysis, JSON interchange reads, and archive
checkpointing. Preserve a baseline executable at
`target/self-review/before/self-measure`, rebuild the candidate at
`target/self-review/after/self-measure`, and use `experiment SCENARIO --candidate
fixed` with that config. Prepare `target/self-review/input.json` as a JSON array
of integers 0 through 4095 and `target/self-review/run-input.json` using `export`
from a completed run before measuring the JSON/checkpoint scenarios.

Each experiment uses seven randomized launch pairs per size plus one warmup per
variant. Raw observations and comparisons stay under `target/self-review/runs`.
The checkpoint fixture is labeled `benchmark_fixture`; it is storage test data,
not fresh workload evidence. These workloads measure specific lens paths, not a
universal speedup or a production application improvement.
