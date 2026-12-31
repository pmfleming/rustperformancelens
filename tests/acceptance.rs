use anyhow::{Context, Result, ensure};
use rust_performance_lens::{
    analysis,
    artifacts::{
        BudgetStatus, FindingKind, MechanismVerdict, Mode, Run, RunStatus, Severity, TrialStatus,
        ValidationStatus, Verdict,
    },
    config::{Config, Direction, Scenario, Validation},
    evidence, runner,
};
use std::{
    fs,
    path::PathBuf,
    process::{Command, Output},
};
struct Project {
    root: tempfile::TempDir,
    config: Config,
}
impl Project {
    fn new(mode: &str, budget: Option<(&str, &str, f64)>) -> Result<Self> {
        let root = tempfile::tempdir()?;
        let config: Config = toml::from_str(&format!(
            r#"
project_name = "acceptance"
project_root = {:?}
output_dir = {:?}
[scenarios.work]
command = [{:?}, {:?}]
sizes = [32,128]
launches = 1
endpoint = "operation_complete"
validation = "probe"
require_probes = true
[scenarios.work.variants.fixed]
env = {{ FIXTURE_CONTROL = "fixed" }}
"#,
            root.path().canonicalize()?,
            root.path().join("runs"),
            env!("CARGO_BIN_EXE_rplens-fixture"),
            mode
        ))?;
        let mut project = Self { root, config };
        if let Some((metric, unit, max)) = budget {
            let budget = format!("metric={metric:?}\nunit={unit:?}\nmax={max}");
            project.scenario()?.budgets.push(toml::from_str(&budget)?);
        }
        Ok(project)
    }
    fn scenario(&mut self) -> Result<&mut Scenario> {
        self.config.scenarios.get_mut("work").context("work")
    }
    fn run(&self, variant: &str) -> Result<(PathBuf, Run)> {
        let dir = runner::measure(&self.config, "work", variant, Mode::Native)?;
        let run = evidence::read_run(&dir)?;
        Ok((dir, run))
    }
    fn write_config(&self) -> Result<()> {
        fs::write(
            self.root.path().join("rplens.toml"),
            toml::to_string(&self.config)?,
        )?;
        Ok(())
    }
    /// The CLI with a machine lock and quiet readings of its own.
    fn lens(&self) -> Result<Command> {
        let machine = self.root.path().join("machine");
        fs::create_dir_all(machine.join("proc"))?;
        fs::write(machine.join("proc/loadavg"), "0.10 0 0 1/2 3\n")?;
        let mut c = Command::new(env!("CARGO_BIN_EXE_rplens"));
        c.current_dir(self.root.path())
            .env("RPLENS_LOCK_FILE", self.root.path().join("machine.lock"))
            .env("RPLENS_MACHINE_ROOT", machine);
        Ok(c)
    }
    fn cli(&self, args: &[&str]) -> Result<Output> {
        Ok(self.lens()?.args(args).output()?)
    }
}
fn success(output: Output) -> Result<String> {
    ensure!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(String::from_utf8(output.stdout)?)
}
fn finding(run: &Run, kind: FindingKind) -> bool {
    run.analysis.findings.iter().any(|f| f.kind == kind)
}
#[test]
fn planted_defects_and_controls_cover_cpu_frequency_reuse_memory_and_io() -> Result<()> {
    for (mode, budget) in [
        ("loop", ("loop.comparisons", "iterations", 128.0)),
        ("frequency", ("config.loads", "calls", 1.0)),
        ("redundant", ("derive.calls", "calls", 8.0)),
        ("memory", ("allocation.calls", "allocations", 1.0)),
        ("io", ("io.write_calls", "calls", 1.0)),
        ("delta", ("recompute.calls", "calls", 1.0)),
        ("idle", ("idle.polls", "polls", 1.0)),
    ] {
        let p = Project::new(mode, Some(budget))?;
        let (_, a) = p.run("default")?;
        let (_, b) = p.run("fixed")?;
        assert_eq!(a.status, RunStatus::Completed, "{mode}: {:?}", a.issues);
        assert_eq!(b.status, RunStatus::Completed, "{mode}: {:?}", b.issues);
        assert!(
            a.analysis
                .budgets
                .iter()
                .any(|v| v.status == BudgetStatus::Excess),
            "{mode}"
        );
        assert!(analysis::gate(&b), "{mode}");
        for (t, u) in a.trials.iter().zip(&b.trials) {
            assert_eq!(t.output_digest, u.output_digest);
            assert!(t.probes_complete && u.probes_complete);
        }
        if mode == "redundant" {
            assert!(finding(&a, FindingKind::ReuseCandidate));
            assert!(!finding(&b, FindingKind::ReuseCandidate));
            // One finding per operation, not one per launch.
            let reuse: Vec<_> = a
                .analysis
                .findings
                .iter()
                .filter(|f| f.kind == FindingKind::ReuseCandidate)
                .collect();
            assert_eq!(reuse.len(), 1);
            assert_eq!(reuse[0].trial_ids.len(), a.trials.len());
        }
        assert!(!a.analysis.ledger.is_empty());
        assert!(!a.analysis.scaling.is_empty());
    }
    Ok(())
}
#[test]
fn dependency_changes_and_required_work_are_not_waste() -> Result<()> {
    for mode in ["invalidation", "reuse-control", "quadratic-control"] {
        let p = Project::new(mode, None)?;
        let (_, a) = p.run("default")?;
        let (_, b) = p.run("fixed")?;
        assert_eq!(a.status, RunStatus::Completed);
        for (t, u) in a.trials.iter().zip(&b.trials) {
            assert_eq!(t.output_digest, u.output_digest);
        }
        assert!(a.analysis.budgets.is_empty());
        assert!(
            a.analysis
                .findings
                .iter()
                .all(|f| f.severity != Severity::Violation)
        );
        match mode {
            "invalidation" => assert!(b.trials.iter().all(|t| t.computations[0].calls == 16)),
            "reuse-control" => assert!(!finding(&a, FindingKind::ReuseCandidate)),
            _ => assert!(finding(&a, FindingKind::ScalingCandidate)),
        }
    }
    Ok(())
}
#[test]
fn failed_incomplete_and_changed_inputs_cannot_pass() -> Result<()> {
    for mode in ["fail", "malformed", "timeout", "mutate-source"] {
        let mut p = Project::new(mode, Some(("wall_ms", "ms", 1000.0)))?;
        p.scenario()?.sizes = vec![1];
        p.scenario()?.timeout_ms = 40;
        let (dir, r) = p.run("default")?;
        assert_eq!(r.status, RunStatus::Partial);
        assert!(!analysis::gate(&r));
        assert_eq!(r.analysis.budgets[0].status, BudgetStatus::Incomplete);
        assert!(dir.join("report.html").exists());
        if mode == "timeout" {
            assert_eq!(r.trials[0].status, TrialStatus::TimedOut);
        }
        if mode == "mutate-source" {
            assert_ne!(Some(&r.source_before), r.source_after.as_ref());
        }
    }
    let p = Project::new("noop", Some(("missing", "calls", 0.0)))?;
    let (_, r) = p.run("default")?;
    assert_eq!(r.analysis.budgets[0].status, BudgetStatus::Incomplete);
    assert!(!analysis::gate(&r));
    Ok(())
}
#[test]
fn archives_bind_summaries_and_raw_streams() -> Result<()> {
    let p = Project::new("noop", None)?;
    for kind in ["summary", "stdout", "probe"] {
        let (dir, r) = p.run("default")?;
        let path = match kind {
            "summary" => dir.join("run.db"),
            "stdout" => dir.join(&r.trials[0].stdout),
            _ => dir.join(&r.trials[0].probe_files[0]),
        };
        fs::write(path, "tampered")?;
        assert!(evidence::read_run(&dir).is_err(), "{kind}");
    }
    // Recorded evidence paths are run-relative, so an archive survives being moved.
    let (dir, r) = p.run("default")?;
    let t = &r.trials[0];
    for path in [&t.stdout, &t.stderr].into_iter().chain(&t.probe_files) {
        assert!(std::path::Path::new(path).is_relative(), "{path}");
    }
    let moved = p.root.path().join("moved-run");
    fs::rename(&dir, &moved)?;
    let r = evidence::read_run(&moved)?;
    assert_eq!(r.status, RunStatus::Completed);
    let export = serde_json::to_string(&r)?;
    assert!(!export.contains(dir.to_str().context("run path")?));
    Ok(())
}
#[test]
fn comparisons_check_identity_output_pairing_and_mechanism() -> Result<()> {
    let mut p = Project::new("frequency", None)?;
    p.scenario()?.launches = 6;
    let (_, mut a) = p.run("default")?;
    let (_, mut b) = p.run("fixed")?;
    for run in [&mut a, &mut b] {
        let base = if run.variant == "fixed" { 50.0 } else { 100.0 };
        for (i, t) in run.trials.iter_mut().enumerate() {
            t.metrics
                .iter_mut()
                .find(|m| m.name == "wall_ms")
                .context("wall time")?
                .value = base + (i % 3) as f64;
        }
    }
    let c = analysis::compare(&a, &b)?;
    assert_eq!(c.status, Verdict::Improved);
    assert!(c.points.iter().all(|p| p.pairs == 6));
    assert!(c.interval_method.contains("nominal"));
    // A higher-is-better objective reads the same lower values as a regression.
    let (mut higher_a, mut higher_b) = (a.clone(), b.clone());
    for r in [&mut higher_a, &mut higher_b] {
        r.scenario.objective_direction = Direction::Higher;
    }
    assert_eq!(
        analysis::compare(&higher_a, &higher_b)?.status,
        Verdict::Regressed
    );
    // The objective can be restricted to one operation's observations.
    for (operation, expected) in [
        ("config", Verdict::Improved),
        ("missing", Verdict::Incomparable),
    ] {
        let (mut op_a, mut op_b) = (a.clone(), b.clone());
        for r in [&mut op_a, &mut op_b] {
            r.scenario.objective = "config.loads".into();
            r.scenario.objective_operation = Some(operation.into());
        }
        assert_eq!(
            analysis::compare(&op_a, &op_b)?.status,
            expected,
            "{operation}"
        );
    }
    assert!(
        c.mechanism_changes
            .iter()
            .any(|m| m.metric == "config.loads" && m.candidate_median < m.baseline_median)
    );
    assert_eq!(analysis::compare(&a, &a)?.status, Verdict::NoMaterialChange);
    let mut rounded_sizes = a.clone();
    rounded_sizes.scenario.sizes = vec![1 << 63, (1 << 63) + 1];
    for (i, t) in rounded_sizes.trials.iter_mut().enumerate() {
        t.size = rounded_sizes.scenario.sizes[i / 6];
        t.work_units = t.size as f64;
    }
    assert!(
        analysis::analyze(&rounded_sizes)
            .scaling
            .iter()
            .flat_map(|s| &s.adjacent)
            .all(|s| s.observed_exponent.is_none())
    );
    for change in [
        |r: &mut Run| r.fixture_digest = "other".into(),
        |r: &mut Run| r.trials[0].output_digest = Some("f".repeat(64)),
        |r: &mut Run| r.environment.rustflags = Some("different".into()),
        |r: &mut Run| r.trials[1].launch = r.trials[0].launch,
        |r: &mut Run| {
            for t in &mut r.trials {
                for m in t.metrics.iter_mut().filter(|m| m.name == "wall_ms") {
                    m.scope = "different_endpoint".into();
                }
            }
        },
        |r: &mut Run| {
            for t in &mut r.trials {
                for m in t.metrics.iter_mut().filter(|m| m.name == "wall_ms") {
                    m.collector = "coverage_counts".into();
                }
            }
        },
    ] {
        let mut mismatch = b.clone();
        change(&mut mismatch);
        assert_eq!(
            analysis::compare(&a, &mismatch)?.status,
            Verdict::Incomparable
        );
    }
    for change in [
        |r: &mut Run| {
            r.trials.pop();
        },
        |r: &mut Run| r.trials[0].launch = r.scenario.launches,
        |r: &mut Run| r.trials[0].size = 999,
        |r: &mut Run| r.trials[0].status = TrialStatus::Failed,
        |r: &mut Run| r.trials[0].work_units *= 2.0,
        |r: &mut Run| {
            r.scenario
                .budgets
                .push(toml::from_str("metric='wall_ms'\nunit='ms'\nmax=0").unwrap());
        },
    ] {
        let mut invalid = a.clone();
        change(&mut invalid);
        assert!(
            !analysis::gate(&invalid),
            "incomplete evidence passed the gate"
        );
    }
    Ok(())
}
#[test]
fn cli_workflow_and_rejections_preserve_evidence() -> Result<()> {
    let p = Project::new("frequency", Some(("config.loads", "calls", 1.0)))?;
    success(p.cli(&["init"])?)?;
    assert!(!p.cli(&["init"])?.status.success());
    p.write_config()?;
    let path = success(p.cli(&["measure", "work", "--variant", "fixed"])?)?;
    let path = path.trim();
    for args in [
        vec!["check", "--run", path],
        vec!["report", "--run", path],
        vec!["ledger", "--run", path],
        vec!["catalog"],
        vec!["doctor"],
        vec!["count", "work"],
    ] {
        success(p.cli(&args)?)?;
    }
    for args in [
        vec!["count", "work", "--collector", "coverage"],
        vec!["measure", "missing"],
        vec!["measure", "work", "--sizes", "0"],
        vec!["measure", "work", "--launches", "0"],
        vec!["measure", "work", "--no-probes"],
    ] {
        assert!(!p.cli(&args)?.status.success());
    }
    assert_eq!(
        p.cli(&["check", "--run", path, "--baseline", path])?
            .status
            .code(),
        Some(3)
    );
    fs::write(p.root.path().join("stacks.txt"), "main;work 2\n")?;
    success(p.cli(&[
        "ingest",
        "folded",
        "--input",
        "stacks.txt",
        "--output",
        "import.json",
    ])?)?;
    assert!(
        !p.cli(&[
            "ingest",
            "folded",
            "--input",
            "stacks.txt",
            "--output",
            "import.json"
        ])?
        .status
        .success()
    );
    let result = p.cli(&[
        "compare",
        "--baseline",
        path,
        "--candidate",
        path,
        "--output",
        "comparison.json",
    ])?;
    assert_eq!(result.status.code(), Some(3));
    assert!(p.root.path().join("comparison.html").exists());
    Ok(())
}
#[test]
fn strict_config_rejects_invalid_contracts() -> Result<()> {
    let p = Project::new("noop", Some(("wall_ms", "ms", 1.0)))?;
    let text = toml::to_string(&p.config)?;
    for (from, to) in [
        ("launches = 1", "launchse = 1"),
        ("sizes = [32, 128]", "sizes = [32, 32]"),
        ("launches = 1", "launches = 0"),
        ("timeout_ms = 60000", "timeout_ms = 0"),
        ("work_unit = \"item\"", "work_unit = \"\""),
        ("max = 1.0", "max = -1.0"),
        // Phase metrics must select an operation or nested phases are summed.
        (
            "objective = \"wall_ms\"",
            "objective = \"phase.inclusive_ms\"",
        ),
        ("metric = \"wall_ms\"", "metric = \"phase.inclusive_ms\""),
        (
            "objective_direction = \"lower\"",
            "objective_direction = \"sideways\"",
        ),
    ] {
        assert!(text.contains(from), "missing mutation target: {from}");
        let file = p.root.path().join("invalid.toml");
        fs::write(&file, text.replace(from, to))?;
        assert!(Config::load(&file).is_err(), "{from}");
    }
    Ok(())
}
#[test]
fn randomized_experiments_check_declared_mechanisms() -> Result<()> {
    let mut p = Project::new("frequency", Some(("config.loads", "calls", 1.0)))?;
    let s = p.scenario()?;
    s.launches = 3;
    s.objective = "config.loads".into();
    s.hypothesis = "Hoist unchanged initialization.".into();
    s.mechanism_expectation = Some(s.budgets[0].clone());
    let (_, dir, c) = runner::experiment(&p.config, "work", "default", "fixed", 42)?;
    assert_eq!(c.status, Verdict::Improved);
    assert_eq!(c.mechanism_verdict, MechanismVerdict::ObservedAsPredicted);
    assert!(c.pairing.contains("randomized_blocked"));
    for page in ["comparison.html", "report.html"] {
        let html = fs::read_to_string(dir.join(page))?;
        assert!(!html.contains("Some(") && !html.contains("None"), "{page}");
    }
    Ok(())
}
#[cfg(unix)]
#[test]
fn interrupt_preserves_partial_evidence_and_stops_remaining_launches() -> Result<()> {
    let mut p = Project::new("timeout", None)?;
    p.scenario()?.launches = 5;
    p.write_config()?;
    let mut child = p
        .lens()?
        .args(["measure", "work"])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()?;
    let started = std::time::Instant::now();
    let pause = || {
        assert!(started.elapsed().as_secs() < 60);
        std::thread::sleep(std::time::Duration::from_millis(10));
    };
    while !p.config.output_dir.exists() || fs::read_dir(&p.config.output_dir)?.next().is_none() {
        pause();
    }
    let dir = fs::read_dir(&p.config.output_dir)?
        .next()
        .context("run directory")??
        .path();
    while !dir.join("trial-32-0/stdout").exists() {
        pause();
    }
    // SAFETY: signal only this test's child CLI.
    unsafe {
        libc::kill(child.id() as libc::pid_t, libc::SIGINT);
    }
    while child.try_wait()?.is_none() {
        pause();
    }
    let r = evidence::read_run(&dir)?;
    assert_eq!(r.status, RunStatus::Partial);
    assert!(r.trials.len() < 10);
    assert!(!analysis::gate(&r));
    Ok(())
}
#[test]
fn disabled_probes_preserve_observer_configuration() -> Result<()> {
    let mut p = Project::new("noop", None)?;
    let s = p.scenario()?;
    s.require_probes = false;
    s.endpoint = "command_exit".into();
    s.validation = Validation::Stdout;
    p.write_config()?;
    let dir = success(p.cli(&["measure", "--no-probes", "--sizes", "1", "--launches", "1"])?)?;
    let r = evidence::read_run(std::path::Path::new(dir.trim()))?;
    assert_eq!(r.status, RunStatus::Completed);
    assert!(!r.trials[0].probes_complete);
    assert!(r.trials[0].probe_files.is_empty());
    // No budgets and no baseline: check has nothing to enforce and must not pass.
    assert_eq!(
        p.cli(&["check", "--run", dir.trim()])?.status.code(),
        Some(1)
    );
    Ok(())
}
#[cfg(unix)]
#[test]
fn executables_keep_their_invocation_path_and_variant_selection() -> Result<()> {
    use std::os::unix::fs::{PermissionsExt, symlink};
    let mut p = Project::new("noop", None)?;
    let bin = p.root.path().join("bin");
    fs::create_dir(&bin)?;
    // A multi-call program: its output depends on the name it was invoked through.
    let script = bin.join("multi.sh");
    fs::write(&script, "#!/bin/sh\necho \"${0##*/}\"\n")?;
    fs::set_permissions(&script, fs::Permissions::from_mode(0o755))?;
    for name in ["tool-default", "tool-fast"] {
        symlink(&script, bin.join(name))?;
    }
    let s = p.scenario()?;
    s.command = vec!["bin/tool-{variant}".into()];
    s.sizes = vec![1];
    s.endpoint = "command_exit".into();
    s.validation = Validation::Stdout;
    s.require_probes = false;
    s.variants.insert("fast".into(), Default::default());
    for variant in ["default", "fast"] {
        let (_, r) = p.run(variant)?;
        assert_eq!(r.status, RunStatus::Completed, "{:?}", r.issues);
        assert_eq!(r.command[0], format!("bin/tool-{variant}"));
        assert_eq!(
            r.trials[0].output_digest,
            Some(evidence::hash(format!("tool-{variant}\n").as_bytes()))
        );
    }
    p.scenario()?.command = vec!["bin/tool-{size}".into()];
    assert!(p.run("default").is_err());
    Ok(())
}
#[test]
fn cargo_targets_use_the_declared_environment_and_preserve_build_evidence() -> Result<()> {
    let mut p = Project::new("noop", None)?;
    fs::create_dir_all(p.root.path().join("src"))?;
    fs::create_dir_all(p.root.path().join("examples"))?;
    fs::write(
        p.root.path().join("Cargo.toml"),
        "[package]\nname='tiny'\nversion='0.1.0'\nedition='2021'\n[features]\ntest-feature=[]\n",
    )?;
    fs::write(
        p.root.path().join("Cargo.lock"),
        "version=4\n[[package]]\nname='tiny'\nversion='0.1.0'\n",
    )?;
    for path in ["src/main.rs", "examples/demo.rs"] {
        fs::write(
            p.root.path().join(path),
            "fn main() { println!(\"measured\"); }",
        )?;
    }
    let target_dir = p.root.path().join("target").to_string_lossy().into_owned();
    let s = p.scenario()?;
    s.command.clear();
    s.sizes = vec![1];
    s.endpoint = "command_exit".into();
    s.validation = Validation::Stdout;
    s.require_probes = false;
    s.expected_digest = Some(evidence::hash(b"measured\n"));
    s.env.insert("CARGO_TARGET_DIR".into(), target_dir);
    for target in ["bin='tiny'", "example='demo'"] {
        p.scenario()?.cargo = Some(toml::from_str(&format!(
            "{target}\npackage='tiny'\nprofile='dev'\nfeatures=['test-feature']\nno_default_features=true"
        ))?);
        let (dir, r) = p.run("default")?;
        assert_eq!(r.status, RunStatus::Completed, "{:?}", r.issues);
        assert_eq!(r.trials[0].validation, ValidationStatus::Passed);
        assert!(
            fs::canonicalize(p.config.project_root.join(&r.command[0]))?
                .starts_with(fs::canonicalize(p.root.path().join("target"))?)
        );
        assert!(dir.join("build.jsonl").exists());
        assert!(r.builds.contains_key("cargo_build_settings"));
    }
    p.write_config()?;
    let doctor: serde_json::Value = serde_json::from_str(&success(p.cli(&["doctor"])?)?)?;
    assert_eq!(
        doctor["project"]["cargo_metadata"]["packages"][0]["name"],
        "tiny"
    );
    p.scenario()?
        .cargo
        .as_mut()
        .context("cargo target")?
        .example = Some("missing".into());
    assert!(p.run("default").is_err());
    Ok(())
}
#[cfg(unix)]
#[test]
fn simulated_profiler_states_remain_diagnostic_and_content_bound() -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let mut p = Project::new("noop", None)?;
    let bin = p.root.path().join("bin");
    fs::create_dir(&bin)?;
    p.scenario()?
        .env
        .insert("PATH".into(), bin.to_string_lossy().into());
    for status in ["unsupported", "failed", "partial", "completed"] {
        if status != "unsupported" {
            let perf = bin.join("perf");
            fs::write(
                &perf,
                r#"#!/bin/sh
case "$1" in
report) printf '<symbol>& source.rs:1\n'; exit 0;;
esac
case "$PROFILE_CASE" in
failed) exit 1;;
partial) exit 0;;
esac
while [ "$1" != '--' ]; do
  if [ "$1" = '-o' ]; then shift; output="$1"; fi
  shift
done
shift
printf 'simulated capture' > "$output"
"$@"
"#,
            )?;
            fs::set_permissions(perf, fs::Permissions::from_mode(0o755))?;
        }
        p.scenario()?
            .env
            .insert("PROFILE_CASE".into(), status.into());
        p.write_config()?;
        let result = p.cli(&["profile", "work"])?;
        assert_eq!(
            result.status.code(),
            Some(if status == "completed" { 0 } else { 2 })
        );
        let dir = PathBuf::from(String::from_utf8(result.stdout)?.trim());
        let r = evidence::read_run(&dir)?;
        let artifact: serde_json::Value = evidence::read_json(&dir.join("cpu-profile.json"))?;
        assert_eq!(artifact["status"], status);
        assert_eq!(r.status, RunStatus::DiagnosticOnly);
        assert!(!analysis::gate(&r));
        assert!(r.raw_artifacts.contains_key("cpu-profile.json"));
        if status == "completed" {
            assert!(
                fs::read_to_string(dir.join("cpu-profile.html"))?.contains("&lt;symbol&gt;&amp;")
            );
        }
    }
    Ok(())
}
#[test]
fn turso_checkpoints_are_incremental_queryable_and_sealed() -> Result<()> {
    use futures_lite::future::block_on;
    use rust_performance_lens::store::Store;
    let p = Project::new("frequency", None)?;
    let (dir, run) = p.run("default")?;
    assert!(dir.join("run.db").is_file());
    assert!(!dir.join("run.json").exists());
    let read = evidence::read_run(&dir.join("run.db"))?;
    assert_eq!(serde_json::to_value(&run)?, serde_json::to_value(&read)?);
    let archive = p.root.path().join("checkpoint");
    fs::create_dir(&archive)?;
    let mut store = Store::create(&archive)?;
    let mut partial = run.clone();
    partial.status = RunStatus::Running;
    partial.trials.clear();
    partial.raw_artifacts.clear();
    partial.analysis = Default::default();
    store.checkpoint(&partial)?;
    for t in &run.trials {
        let mut t = t.clone();
        t.phases[0].start_ns = 0;
        t.phases[0].end_ns = u64::MAX;
        t.phases[0].exclusive_ns = Some(u64::MAX);
        t.metrics[0].value = -0.0;
        partial.trials.push(t);
        store.checkpoint(&partial)?;
    }
    store.checkpoint(&partial)?;
    let mut invalid = partial.clone();
    let mut invalid_trial = invalid.trials[0].clone();
    invalid_trial.metrics[0].value = f64::NAN;
    invalid.trials.push(invalid_trial);
    assert!(store.checkpoint(&invalid).is_err());
    assert!(store.checkpoint(&partial).is_err());
    drop(store);
    let recovered = evidence::read_run(&archive)?;
    assert_eq!(recovered.trials.len(), run.trials.len());
    assert_eq!(recovered.trials[0].phases[0].end_ns, u64::MAX);
    assert!(!analysis::gate(&recovered));
    block_on(async {
        let db =
            turso::Builder::new_local(archive.join("run.db").to_str().context("archive path")?)
                .with_io(turso::IoBackend::Syscall)
                .build()
                .await?;
        let conn = db.connect()?;
        let row = conn
            .query("SELECT COUNT(*) FROM metrics WHERE name='config.loads'", ())
            .await?
            .next()
            .await?
            .context("metric count")?;
        assert_eq!(row.get::<i64>(0)?, run.trials.len() as i64);
        conn.execute(
            "UPDATE metrics SET value=value+1 WHERE name='config.loads'",
            (),
        )
        .await?;
        anyhow::Ok(())
    })?;
    assert!(evidence::read_run(&archive).is_err());
    p.write_config()?;
    success(p.cli(&[
        "export",
        "--run",
        dir.to_str().context("run path")?,
        "--output",
        "run-export.json",
    ])?)?;
    let exported: Run = evidence::read_json(&p.root.path().join("run-export.json"))?;
    assert_eq!(serde_json::to_value(&run)?, serde_json::to_value(exported)?);
    assert!(evidence::read_run(&p.root.path().join("run-export.json")).is_err());
    Ok(())
}
