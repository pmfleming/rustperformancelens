//! Resident targets end to end, through the command line. Every process measured here
//! is this repository's own fixture, and every lock, reading and store is temporary.
#![cfg(target_os = "linux")]
use anyhow::{Context, Result, ensure};
use rust_performance_lens::{
    artifacts::{BudgetStatus, Mode, Run, RunStatus, TrialStatus},
    config::Config,
    evidence,
    history::{Filter, History},
};
use serde_json::Value;
use std::{
    fs,
    path::{Path, PathBuf},
    process::{Child, Command, Output, Stdio},
    time::{Duration, Instant},
};

const FIXTURE: &str = env!("CARGO_BIN_EXE_rplens-resident-fixture");
/// Budgets no healthy fixture exceeds, even on a loaded machine.
const LENIENT: &str = r#"
[[scenarios.panel.budgets]]
metric = "warm_open_ms"
unit = "ms"
max = 20000
percentile = 95
[[scenarios.panel.budgets]]
metric = "pss_bytes"
unit = "bytes"
max = 314572800
[[scenarios.panel.budgets]]
metric = "idle_cpu_percent"
unit = "percent"
max = 90
"#;
const OPEN_CLOSE: &str = r#"
[[scenarios.panel.resident.steps]]
send = "open bluetooth"
metric = "warm_open_ms"
until = "first_frame"
[[scenarios.panel.resident.steps]]
send = "close bluetooth"
"#;

struct Lab(tempfile::TempDir);
impl Lab {
    /// `arguments` go to the fixture; `plan` continues the resident table.
    fn new(arguments: &[&str], plan: &str) -> Result<Self> {
        Self::with(arguments, 20_000, plan)
    }
    fn with(arguments: &[&str], timeout_ms: u64, plan: &str) -> Result<Self> {
        let lab = Self(tempfile::tempdir()?);
        fs::create_dir_all(lab.path("machine/proc/pressure"))?;
        fs::create_dir(lab.path("runtime"))?;
        lab.pressure("0.00")?;
        fs::write(lab.path("machine/proc/loadavg"), "0.10 0 0 1/2 3\n")?;
        let mut command = vec![FIXTURE];
        command.extend(arguments);
        fs::write(
            lab.path("rplens.toml"),
            format!(
                "project_name = \"lab\"\noutput_dir = \"runs\"\n[scenarios.panel]\ncommand = {command:?}\nlaunches = 1\ntimeout_ms = {timeout_ms}\n[scenarios.panel.resident]\nwarmup_iterations = 1\niterations = 3\nbetween_ms = 5\nsettle_ms = 20\nidle_window_ms = 600\nstop_timeout_ms = 1000\n{plan}"
            ),
        )?;
        Ok(lab)
    }
    fn path(&self, name: &str) -> PathBuf {
        self.0.path().join(name)
    }
    fn pressure(&self, percent: &str) -> Result<()> {
        fs::write(
            self.path("machine/proc/pressure/cpu"),
            format!("some avg10={percent} avg60=0.00 avg300=0.00 total=0\n"),
        )?;
        Ok(())
    }
    fn lens(&self, arguments: &[&str]) -> Command {
        let mut c = Command::new(env!("CARGO_BIN_EXE_rplens"));
        c.args(arguments)
            .current_dir(self.0.path())
            .env("XDG_STATE_HOME", self.path("state"))
            .env("XDG_RUNTIME_DIR", self.path("runtime"))
            .env("RPLENS_LOCK_FILE", self.path("machine.lock"))
            .env("RPLENS_MACHINE_ROOT", self.path("machine"));
        c
    }
    fn run(&self, arguments: &[&str]) -> Result<Output> {
        Ok(self.lens(arguments).output()?)
    }
    /// Measure the panel and check the exit code; the run is the first line printed.
    fn measure(&self, arguments: &[&str], code: i32) -> Result<(PathBuf, Run)> {
        let mut all = vec!["resident", "panel"];
        all.extend(arguments);
        let out = self.run(&all)?;
        let (stdout, stderr) = (text(&out.stdout), text(&out.stderr));
        ensure!(
            out.status.code() == Some(code),
            "expected exit {code}, got {}\n{stdout}\n{stderr}",
            out.status
        );
        let dir = PathBuf::from(stdout.lines().next().context("run directory")?);
        let run = evidence::read_run(&dir)?;
        Ok((dir, run))
    }
    fn history(&self) -> Result<History> {
        History::open_existing(&self.path("state/rplens/perf.db"))
    }
}
fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}
fn session(dir: &Path, trial: &str) -> Result<Vec<Value>> {
    fs::read_to_string(dir.join(trial).join("session.jsonl"))?
        .lines()
        .map(|l| Ok(serde_json::from_str(l)?))
        .collect()
}
fn event<'a>(session: &'a [Value], name: &str) -> Result<&'a Value> {
    session
        .iter()
        .find(|e| e["event"] == name)
        .map(|e| &e["data"])
        .with_context(|| format!("no {name} event"))
}
fn status(run: &Run, metric: &str) -> Option<BudgetStatus> {
    run.analysis
        .budgets
        .iter()
        .find(|v| v.budget.metric == metric)
        .map(|v| v.status)
}
/// Wait for something that takes a moment, however loaded the machine is.
fn eventually(what: &str, mut done: impl FnMut() -> bool) {
    let started = Instant::now();
    while !done() {
        assert!(started.elapsed() < Duration::from_secs(60), "{what}");
        std::thread::sleep(Duration::from_millis(10));
    }
}
/// Fixture processes working for this lab, found by the lab's path in their environment.
fn survivors(lab: &Lab) -> Vec<u32> {
    let marker = lab.path("runtime").to_string_lossy().into_owned();
    let pid = |e: fs::DirEntry| e.file_name().to_str()?.parse::<u32>().ok();
    fs::read_dir("/proc")
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(pid)
        .filter(|pid| {
            fs::read_link(format!("/proc/{pid}/exe")).is_ok_and(|p| p == Path::new(FIXTURE))
                && fs::read(format!("/proc/{pid}/environ"))
                    .is_ok_and(|e| text(&e).contains(&marker))
        })
        .collect()
}
/// A fixture this test started itself, for the lens to attach to.
struct Neighbour(Child);
impl Drop for Neighbour {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[test]
fn a_launched_target_is_measured_recorded_and_stopped() -> Result<()> {
    let lab = Lab::new(&[], &format!("{OPEN_CLOSE}{LENIENT}"))?;
    let (dir, run) = lab.measure(
        &[
            "--panel",
            "bluetooth",
            "--commit",
            "abc123",
            "--launches",
            "2",
        ],
        0,
    )?;
    assert_eq!(
        (run.mode, run.status),
        (Mode::Resident, RunStatus::Completed)
    );
    let origin = run.origin.as_ref().context("origin")?;
    assert_eq!(origin.panel.as_deref(), Some("bluetooth"));
    assert_eq!(origin.commit.as_deref(), Some("abc123"));
    assert_eq!(origin.target, "rplens-resident-fixture");
    let admission = run.admission.as_ref().context("admission")?;
    assert!(admission.quiet && !admission.lock_inherited);

    let find = |name: &str| {
        let found: Vec<_> = run
            .analysis
            .distributions
            .iter()
            .filter(|d| d.metric == name)
            .collect();
        assert!(!found.is_empty(), "{name}");
        found
    };
    assert_eq!(find("cold_start_ms")[0].count, 2);
    // Warmup iterations stay out of the metric: 2 launches of 3 iterations.
    let open = find("warm_open_ms")[0];
    assert_eq!(
        (open.count, open.operation.as_deref()),
        (6, Some("open bluetooth"))
    );
    assert!(open.min >= 1.0 && open.min <= open.p50 && open.p95 <= open.max);
    assert_eq!(find("idle_cpu_percent")[0].count, 2);
    let whens: Vec<_> = find("pss_bytes")
        .iter()
        .map(|d| d.trigger.clone().unwrap())
        .collect();
    assert_eq!(whens, ["after_idle", "after_steps", "ready"]);
    assert!(find("pss_bytes")[0].min > 0.0);
    assert!(find("rss_bytes")[0].min >= find("pss_bytes")[0].min);

    let log = session(&dir, "trial-1-0")?;
    let steps: Vec<_> = log.iter().filter(|e| e["event"] == "step").collect();
    assert_eq!(steps.len(), 8);
    assert_eq!(steps[0]["data"]["warmup"], true);
    let signals = &steps[2]["data"]["signals_ms"];
    // The timing ends at the first frame, not when the step finishes.
    assert_eq!(steps[2]["data"]["elapsed_ms"], signals["first_frame"]);
    assert!(signals["done"].as_f64() > signals["first_frame"].as_f64());
    assert_eq!(event(&log, "stopped")?["by"], "sigterm");
    assert!(survivors(&lab).is_empty());
    assert_eq!(fs::read_dir(lab.path("runtime/rplens"))?.count(), 0);

    let html = fs::read_to_string(dir.join("report.html"))?;
    for expected in ["warm_open_ms", "bluetooth", "abc123", "p95"] {
        assert!(html.contains(expected), "{expected}");
    }
    let dir = dir.to_str().context("path")?;
    for args in [
        ["check", "--run", dir],
        ["ledger", "--run", dir],
        ["report", "--run", dir],
    ] {
        assert_eq!(lab.run(&args)?.status.code(), Some(0), "{args:?}");
    }
    let entry = lab.history()?.get(&run.run_id)?;
    assert!(entry.passed && entry.quiet == Some(true));
    assert_eq!(entry.panel.as_deref(), Some("bluetooth"));
    assert_eq!(entry.lens_build, origin.lens_build);
    assert!(entry.machine.is_some() && entry.lens_build.is_some());
    assert_eq!(entry.metrics.len(), run.analysis.distributions.len());
    assert_eq!(entry.budgets.len(), 3);
    Ok(())
}
#[test]
fn starting_budgets_catch_a_busy_large_and_slow_target() -> Result<()> {
    let slow = OPEN_CLOSE.replace("open bluetooth", "open-slowly bluetooth");
    let lab = Lab::new(&["--burn", "--allocate-mib", "320"], &slow)?;
    let (dir, run) = lab.measure(&[], 2)?;
    assert_eq!(run.status, RunStatus::Completed, "{:?}", run.issues);
    for metric in ["pss_bytes", "idle_cpu_percent", "warm_open_ms"] {
        assert_eq!(status(&run, metric), Some(BudgetStatus::Excess), "{metric}");
    }
    let check = lab.run(&["check", "--run", dir.to_str().context("path")?])?;
    assert_eq!(check.status.code(), Some(2));
    // An excess is still evidence: it is recorded, as a failure.
    let entry = lab.history()?.get(&run.run_id)?;
    assert!(!entry.passed && entry.status == "completed");
    assert!(entry.budgets.iter().all(|b| b.status == "excess"));
    assert!(survivors(&lab).is_empty());
    Ok(())
}
#[test]
fn incomplete_sessions_fail_say_why_and_leave_nothing_running() -> Result<()> {
    let step = |send: &str, more: &str| {
        format!("{LENIENT}[[scenarios.panel.resident.steps]]\nsend = {send:?}\n{more}")
    };
    let unmarked = "metric = \"warm_open_ms\"\nuntil = \"second_frame\"\n";
    for (arguments, timeout, plan, expected, reason) in [
        (
            vec!["--never-ready"],
            500,
            String::new(),
            TrialStatus::TimedOut,
            "readiness",
        ),
        (
            vec!["--exit-early"],
            20_000,
            String::new(),
            TrialStatus::Failed,
            "exit status: 3",
        ),
        (
            vec![],
            3_000,
            step("hang", ""),
            TrialStatus::TimedOut,
            "step 1 (hang)",
        ),
        (
            vec![],
            20_000,
            step("crash", ""),
            TrialStatus::Failed,
            "exit status: 3",
        ),
        (
            vec![],
            20_000,
            step("refuse", ""),
            TrialStatus::Failed,
            "no such panel",
        ),
        (
            vec![],
            20_000,
            step("open x", unmarked),
            TrialStatus::Failed,
            "second_frame",
        ),
    ] {
        let lab = Lab::with(&arguments, timeout, &plan)?;
        let (dir, run) = lab.measure(&[], 2)?;
        let trial = &run.trials[0];
        assert_eq!(
            (run.status, trial.status),
            (RunStatus::Partial, expected),
            "{reason}"
        );
        assert!(trial.issues[0].contains(reason), "{:?}", trial.issues);
        assert!(!lab.history()?.get(&run.run_id)?.passed);
        event(&session(&dir, "trial-1-0")?, "stopped")?;
        assert!(survivors(&lab).is_empty(), "{reason}");
    }
    Ok(())
}
#[test]
fn stopping_reaches_stubborn_targets_and_their_children() -> Result<()> {
    let plan = "idle_window_ms = 600\n";
    let base = Lab::new(&["--ignore-term", "--burning-child"], "")?;
    assert!(fs::read_to_string(base.path("rplens.toml"))?.contains(plan));
    // The child's CPU counts for the tree a launched target is measured by.
    let (dir, run) = base.measure(&[], 2)?;
    assert_eq!(status(&run, "idle_cpu_percent"), Some(BudgetStatus::Excess));
    assert_eq!(status(&run, "pss_bytes"), Some(BudgetStatus::WithinBudget));
    let log = session(&dir, "trial-1-0")?;
    assert_eq!(event(&log, "stopped")?["by"], "sigkill");
    assert_eq!(
        event(&log, "memory")?["processes"].as_array().map(Vec::len),
        Some(2)
    );
    eventually("the child is killed", || survivors(&base).is_empty());
    // Asked for the process alone, the lens measures only the sleeping parent.
    let alone = Lab::new(&["--burning-child"], "processes = \"process\"\n")?;
    let (dir, _) = alone.measure(&[], 0)?;
    let log = session(&dir, "trial-1-0")?;
    assert_eq!(
        event(&log, "memory")?["processes"].as_array().map(Vec::len),
        Some(1)
    );
    eventually("the child is killed", || survivors(&alone).is_empty());
    Ok(())
}
#[test]
fn a_ready_file_is_enough_without_steps() -> Result<()> {
    let lab = Lab::new(&[], "ready = \"file\"\n")?;
    let (_, run) = lab.measure(&[], 0)?;
    let names: Vec<_> = run
        .analysis
        .distributions
        .iter()
        .map(|d| d.metric.as_str())
        .collect();
    assert_eq!(
        names,
        [
            "cold_start_ms",
            "idle_cpu_percent",
            "pss_bytes",
            "pss_bytes",
            "rss_bytes",
            "rss_bytes"
        ]
    );
    // Without steps there is no warm-open budget to leave unchecked.
    assert_eq!(status(&run, "warm_open_ms"), None);
    Ok(())
}
#[test]
fn a_running_target_is_measured_and_left_running() -> Result<()> {
    let cold = "[[scenarios.panel.budgets]]\nmetric = \"cold_start_ms\"\nunit = \"ms\"\nmax = 1\n";
    let lab = Lab::new(&[], &format!("{OPEN_CLOSE}{LENIENT}{cold}"))?;
    // A name of its own, so that no other process on this machine can match.
    let name = format!("rplens-neighbour-{}", std::process::id());
    let program = lab.path(&name);
    fs::copy(FIXTURE, &program)?;
    let socket = lab.path("target.sock");
    let mut neighbour = Neighbour(
        Command::new(&program)
            .arg("--listen")
            .arg(&socket)
            .stdout(Stdio::null())
            .spawn()?,
    );
    eventually("the target listens", || socket.exists());
    let pid = neighbour.0.id().to_string();
    let socket = socket.to_str().context("path")?;
    for target in [
        ["--attach-pid", pid.as_str()],
        ["--attach-name", name.as_str()],
    ] {
        let (dir, run) = lab.measure(&[target[0], target[1], "--socket", socket], 0)?;
        assert_eq!(run.mode, Mode::ResidentAttached);
        assert_eq!(run.origin.context("origin")?.target, name);
        assert_eq!(
            run.builds["native_executable_sha256"],
            evidence::hash_file(&program)?
        );
        assert!(
            run.analysis
                .distributions
                .iter()
                .all(|d| d.metric != "cold_start_ms")
        );
        assert!(
            run.analysis
                .budgets
                .iter()
                .all(|v| v.budget.metric != "cold_start_ms")
        );
        let log = session(&dir, "trial-1-0")?;
        assert_eq!(event(&log, "attached")?["pid"].to_string(), pid);
        assert!(event(&log, "stopped").is_err());
        assert!(neighbour.0.try_wait()?.is_none(), "the target must survive");
    }
    for refused in [
        vec!["--attach-pid", pid.as_str()],
        vec!["--attach-pid", "4194304000"],
        vec!["--attach-name", "no-process-has-this-name"],
        vec!["--socket", socket],
    ] {
        let mut args = vec!["resident", "panel"];
        args.extend(&refused);
        let out = lab.run(&args)?;
        assert!(!out.status.success(), "{refused:?}");
    }
    assert!(neighbour.0.try_wait()?.is_none());
    Ok(())
}
#[test]
fn a_locked_or_busy_machine_refuses_with_its_own_exit_code() -> Result<()> {
    let lab = Lab::new(&[], &format!("{OPEN_CLOSE}{LENIENT}"))?;
    let config = fs::read_to_string(lab.path("rplens.toml"))?;
    fs::write(
        lab.path("rplens.toml"),
        format!("{config}\n[scenarios.once]\ncommand = [\"true\"]\nlaunches = 1\n"),
    )?;
    let commands = [["resident", "panel"], ["measure", "once"]];
    let refused = |command: [&str; 2], reason: &str| -> Result<()> {
        let mut args = command.to_vec();
        args.extend(["--lock-timeout-ms", "100", "--quiet-timeout-ms", "100"]);
        let out = lab.run(&args)?;
        assert_eq!(out.status.code(), Some(4), "{}", text(&out.stderr));
        assert!(text(&out.stderr).contains(reason), "{}", text(&out.stderr));
        Ok(())
    };
    let held = fs::File::create(lab.path("machine.lock"))?;
    held.lock()?;
    for command in commands {
        refused(command, "another measurement")?;
    }
    assert!(
        !lab.path("runs").exists(),
        "nothing may run without the lock"
    );
    drop(held);

    lab.pressure("42.00")?;
    for command in commands {
        refused(command, "CPU pressure 42%")?;
    }
    for dir in fs::read_dir(lab.path("runs"))? {
        let run = evidence::read_run(&dir?.path())?;
        assert!(run.trials.is_empty() && run.status == RunStatus::Partial);
    }
    let all = Filter {
        limit: 100,
        ..Default::default()
    };
    assert!(lab.history()?.list(&all)?.is_empty());

    let (_, run) = lab.measure(&["--allow-busy"], 0)?;
    assert!(!run.admission.context("admission")?.quiet);
    assert_eq!(lab.history()?.get(&run.run_id)?.quiet, Some(false));
    Ok(())
}
#[test]
fn a_measured_command_may_itself_measure() -> Result<()> {
    let lab = Lab::new(&[], "")?;
    let scenario = |output: &str, command: &str| {
        format!(
            "project_name = \"nested\"\noutput_dir = {output:?}\n[scenarios.work]\nlaunches = 1\ncommand = {command}\n"
        )
    };
    fs::write(lab.path("inner.toml"), scenario("inner", "[\"true\"]"))?;
    let lens = env!("CARGO_BIN_EXE_rplens");
    let command = format!("[{lens:?}, \"--config\", \"inner.toml\", \"measure\", \"work\"]");
    fs::write(lab.path("outer.toml"), scenario("outer", &command))?;
    let out = lab.run(&[
        "--config",
        "outer.toml",
        "measure",
        "--lock-timeout-ms",
        "0",
    ])?;
    assert_eq!(out.status.code(), Some(0), "{}", text(&out.stderr));
    for (output, inherited) in [("outer", false), ("inner", true)] {
        let dir = fs::read_dir(lab.path(output))?.next().context("run")??;
        let admission = evidence::read_run(&dir.path())?.admission;
        assert_eq!(admission.context("admission")?.lock_inherited, inherited);
    }
    Ok(())
}
#[test]
fn an_interrupt_stops_the_target_and_keeps_partial_evidence() -> Result<()> {
    let lab = Lab::new(&[], "")?;
    let config = fs::read_to_string(lab.path("rplens.toml"))?;
    fs::write(
        lab.path("rplens.toml"),
        config.replace("idle_window_ms = 600", "idle_window_ms = 600000"),
    )?;
    let mut lens = lab
        .lens(&["resident", "panel"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;
    eventually("the target runs", || !survivors(&lab).is_empty());
    std::thread::sleep(Duration::from_millis(200));
    // SAFETY: signals only this test's own lens process.
    unsafe {
        libc::kill(lens.id() as libc::pid_t, libc::SIGINT);
    }
    eventually("the lens stops", || {
        lens.try_wait().is_ok_and(|s| s.is_some())
    });
    assert_eq!(lens.wait()?.code(), Some(2));
    let dir = fs::read_dir(lab.path("runs"))?
        .next()
        .context("run")??
        .path();
    let run = evidence::read_run(&dir)?;
    assert_eq!(run.trials[0].status, TrialStatus::Interrupted);
    assert!(survivors(&lab).is_empty());
    Ok(())
}
#[test]
fn history_accumulates_filters_compares_and_never_changes() -> Result<()> {
    let lab = Lab::new(&[], "ready = \"file\"\n")?;
    let mut ids = Vec::new();
    for panel in ["bluetooth", "network", "bluetooth"] {
        ids.push(lab.measure(&["--panel", panel], 0)?);
    }
    let list = |args: &[&str]| -> Result<Vec<Value>> {
        let mut all = vec!["history", "list"];
        all.extend(args);
        Ok(serde_json::from_slice(&lab.run(&all)?.stdout)?)
    };
    assert_eq!(list(&[])?.len(), 3);
    assert_eq!(
        list(&["--limit", "1"])?[0]["run_id"],
        ids[2].1.run_id.as_str()
    );
    let tagged = list(&["--panel", "bluetooth", "--scenario", "panel"])?;
    assert_eq!(tagged.len(), 2);
    assert!(list(&["--target", "something-else"])?.is_empty());

    let history = lab.history()?;
    // The previous run of the same panel, not merely the previous run.
    let previous = history.previous(&ids[2].1.run_id)?.context("previous")?;
    assert_eq!(previous.run_id, ids[0].1.run_id);
    assert!(history.previous(&ids[1].1.run_id)?.is_none());
    let out = lab.run(&[
        "history",
        "compare",
        "--baseline",
        &ids[0].1.run_id,
        "--candidate",
        &ids[1].1.run_id,
    ])?;
    let difference: Value = serde_json::from_slice(&out.stdout)?;
    assert_eq!(
        difference["cautions"],
        serde_json::json!(["different panels"])
    );
    assert_eq!(difference["metrics"].as_array().map(Vec::len), Some(6));

    // Recording again changes nothing, and runs can be added by hand.
    assert!(!history.record(&ids[0].1, &ids[0].0)?);
    let other = lab.path("other.db");
    let args = [
        "history",
        "record",
        "--run",
        ids[0].0.to_str().context("path")?,
        "--history",
        other.to_str().context("path")?,
    ];
    for expected in [" recorded", "already recorded"] {
        let out = lab.run(&args)?;
        assert!(
            text(&out.stdout).contains(expected),
            "{}",
            text(&out.stderr)
        );
    }
    drop(history);
    futures_lite::future::block_on(async {
        let db = turso::Builder::new_local(other.to_str().unwrap())
            .build()
            .await?;
        let c = db.connect()?;
        for sql in [
            "UPDATE run SET passed=0",
            "DELETE FROM summary",
            "DELETE FROM observation",
        ] {
            assert!(c.execute(sql, ()).await.is_err(), "{sql}");
        }
        turso::Result::Ok(())
    })?;
    Ok(())
}
#[test]
fn processes_can_record_into_one_history_at_once() -> Result<()> {
    let lab = Lab::new(&[], "ready = \"file\"\n")?;
    let mut runs = Vec::new();
    for _ in 0..3 {
        runs.push(lab.measure(&[], 0)?.0);
    }
    let store = lab.path("shared.db");
    let children: Vec<_> = runs
        .iter()
        .map(|run| {
            lab.lens(&["history", "record", "--run"])
                .arg(run)
                .arg("--history")
                .arg(&store)
                .stdout(Stdio::null())
                .stderr(Stdio::piped())
                .spawn()
        })
        .collect::<std::io::Result<_>>()?;
    for child in children {
        let out = child.wait_with_output()?;
        assert!(out.status.success(), "{}", text(&out.stderr));
    }
    let all = Filter {
        limit: 100,
        ..Default::default()
    };
    assert_eq!(History::open_existing(&store)?.list(&all)?.len(), 3);
    Ok(())
}
#[test]
fn foreign_databases_are_left_alone() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("theirs.db");
    futures_lite::future::block_on(async {
        let db = turso::Builder::new_local(path.to_str().unwrap())
            .build()
            .await?;
        db.connect()?
            .execute("CREATE TABLE theirs(x INTEGER)", ())
            .await
    })?;
    let error = History::open(&path).err().context("must refuse")?;
    assert!(
        format!("{error:#}").contains("another application"),
        "{error:#}"
    );
    Ok(())
}
#[test]
fn resident_scenarios_are_validated_and_kept_out_of_other_commands() -> Result<()> {
    let lab = Lab::new(&[], &format!("{OPEN_CLOSE}{LENIENT}"))?;
    let good = fs::read_to_string(lab.path("rplens.toml"))?;
    let file = lab.path("bad.toml");
    for (from, to) in [
        ("iterations = 3", "iterations = 0"),
        ("iterations = 3", "iteration = 3"),
        ("iterations = 3", "iterations = 3\nready = \"file\""),
        ("idle_window_ms = 600", "idle_window_ms = 100"),
        ("send = \"close bluetooth\"", "send = \" \""),
        (
            "send = \"close bluetooth\"",
            "send = \"close\"\nuntil = \"first_frame\"",
        ),
        (
            "metric = \"warm_open_ms\"\nuntil",
            "metric = \"warm_open\"\nuntil",
        ),
        ("percentile = 95", "percentile = 0"),
        ("launches = 1", "launches = 1\nvalidation = \"stdout\""),
        ("launches = 1", "launches = 1\nsizes = [1, 2]"),
    ] {
        assert!(good.contains(from), "missing mutation target: {from}");
        fs::write(&file, good.replacen(from, to, 1))?;
        assert!(Config::load(&file).is_err(), "{to}");
    }
    for args in [
        vec!["measure", "panel"],
        vec!["measure"],
        vec!["count", "panel"],
        vec!["profile", "panel"],
        vec!["resident", "missing"],
        vec!["resident", "panel", "--panel", "two words"],
    ] {
        assert!(!lab.run(&args)?.status.success(), "{args:?}");
    }
    assert!(!lab.path("runs").exists());
    Ok(())
}
