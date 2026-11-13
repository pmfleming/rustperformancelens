pub use crate::process::resolve_executable;
use crate::{
    analysis,
    artifacts::{
        Analysis, Mode, ProfileStatus, Run, RunStatus, SCHEMA_VERSION, Trial, TrialStatus,
        ValidationStatus,
    },
    config::{Config, Validation},
    evidence, probe, process,
    store::Store,
};
use anyhow::{Context, Result, ensure};
use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
    time::Duration,
};

struct Session<'a> {
    pub dir: PathBuf,
    pub run: Run,
    config: &'a Config,
    store: Store,
}
fn prepare<'a>(config: &'a Config, id: &str, variant: &str, mode: Mode) -> Result<Session<'a>> {
    let scenario = config.scenario(id)?;
    scenario.validate(id)?;
    let variant_config = scenario.variant(variant)?;
    fs::create_dir_all(&config.output_dir)?;
    let prefix = format!(
        "{}-{id}-{variant}-{}",
        evidence::unix_ms(),
        std::process::id()
    );
    let mut dir = config.output_dir.join(&prefix);
    for n in 0..1000 {
        if !dir.exists() {
            break;
        }
        dir = config.output_dir.join(format!("{prefix}-{n}"));
    }
    fs::create_dir(&dir)?;
    let dir = fs::canonicalize(dir)?;
    let mut env = scenario.env.clone();
    env.extend(variant_config.env);
    let mut builds = BTreeMap::new();
    let mut command = if let Some(command) = variant_config.command {
        command
    } else if let Some(target) = &scenario.cargo {
        vec![
            process::build(config, target, &dir, &env)?
                .display()
                .to_string(),
        ]
    } else {
        scenario.command.clone()
    };
    command.extend(variant_config.args.unwrap_or_else(|| scenario.args.clone()));
    // `{variant}` is fixed for the whole run, so it can select the executable itself.
    let program = command[0].replace("{variant}", variant);
    let executable = resolve_executable(&program, &config.project_root, env.get("PATH"))?;
    builds.insert(
        "native_executable_sha256".into(),
        evidence::hash_file(&executable)?,
    );
    // Keep archives free of the checkout location when the executable lives inside it.
    command[0] = executable
        .strip_prefix(&config.project_root)
        .unwrap_or(&executable)
        .to_string_lossy()
        .into();
    if let Some(target) = &scenario.cargo {
        builds.insert("cargo_build_settings".into(), evidence::json_hash(target)?);
    }
    let run = Run {
        schema_version: SCHEMA_VERSION,
        generator_version: env!("CARGO_PKG_VERSION").into(),
        run_id: dir
            .file_name()
            .context("run directory")?
            .to_string_lossy()
            .into(),
        created_unix_ms: evidence::unix_ms(),
        project: config.project_name.clone(),
        scenario_id: id.into(),
        variant: variant.into(),
        mode,
        scenario: scenario.clone(),
        contract_digest: evidence::json_hash(&scenario.contract(id))?,
        fixture_digest: evidence::fixtures(config, scenario)?,
        source_before: evidence::source(config)?,
        source_after: None,
        environment: evidence::environment(),
        builds,
        raw_artifacts: BTreeMap::new(),
        effective_env: env,
        command,
        trials: vec![],
        warmups: vec![],
        issues: vec![],
        status: RunStatus::Running,
        analysis: Analysis::default(),
    };
    let mut store = Store::create(&dir)?;
    store.checkpoint(&run)?;
    Ok(Session {
        dir,
        run,
        config,
        store,
    })
}
impl Session<'_> {
    fn executable(&self) -> PathBuf {
        self.config.project_root.join(&self.run.command[0])
    }
    /// The recorded command for `size`, with the executable as archived.
    fn recorded_command(&self, size: u64) -> Vec<String> {
        self.run
            .command
            .iter()
            .map(|s| {
                s.replace("{size}", &size.to_string())
                    .replace("{variant}", &self.run.variant)
            })
            .collect()
    }
    /// The command to execute, with an absolute executable path.
    fn command(&self, size: u64) -> Vec<String> {
        let mut args = self.recorded_command(size);
        args[0] = self.executable().to_string_lossy().into();
        args
    }
    fn relative(&self, path: &Path) -> String {
        path.strip_prefix(&self.dir)
            .unwrap_or(path)
            .to_string_lossy()
            .into()
    }
    fn environment(&self, size: u64, probes: bool) -> BTreeMap<String, String> {
        let mut env = self.run.effective_env.clone();
        env.insert("RPLENS_SIZE".into(), size.to_string());
        env.insert("RPLENS_VARIANT".into(), self.run.variant.clone());
        env.insert("RPLENS_PROBE_ENABLED".into(), u8::from(probes).to_string());
        env
    }
    pub fn launch(&mut self, size: u64, launch: usize, warmup: bool) -> Result<()> {
        let prefix = if warmup { "warmup" } else { "trial" };
        let id = format!("{prefix}-{size}-{launch}");
        let trial_dir = self.dir.join(&id);
        fs::create_dir(&trial_dir)?;
        let probes = trial_dir.join("probes");
        fs::create_dir(&probes)?;
        let stdout = trial_dir.join("stdout");
        let stderr = trial_dir.join("stderr");
        let args = self.command(size);
        let mut env = self.environment(size, self.run.scenario.collect_probes);
        env.insert("RPLENS_PROBE_DIR".into(), probes.to_string_lossy().into());
        let before = evidence::controls();
        let outcome = process::execute(
            &args,
            &self.config.project_root,
            &env,
            &stdout,
            &stderr,
            Duration::from_millis(self.run.scenario.timeout_ms),
        );
        let mut t = Trial {
            id,
            launch,
            size,
            work_units: self.run.scenario.units(size),
            status: TrialStatus::Failed,
            validation: ValidationStatus::NotConfigured,
            stdout: self.relative(&stdout),
            stderr: self.relative(&stderr),
            controls_before: before,
            controls_after: evidence::controls(),
            ..Default::default()
        };
        match outcome {
            Err(e) => t.issues.push(format!("{e:#}")),
            Ok(out) => self.observe_trial(&mut t, out, &probes)?,
        }
        if !t.issues.is_empty() && t.status == TrialStatus::Completed {
            t.status = TrialStatus::Invalid;
        }
        if warmup {
            self.run.warmups.push(t);
        } else {
            self.run.trials.push(t);
        }
        self.store.checkpoint(&self.run)?;
        Ok(())
    }
    fn observe_trial(&self, t: &mut Trial, out: process::Outcome, probes: &Path) -> Result<()> {
        let run = &self.run;
        t.status = out.status;
        t.exit_code = out.exit_code;
        t.metrics = out.metrics;
        let has_probes = fs::read_dir(probes)?.next().is_some();
        let required = run.scenario.require_probes
            || run.scenario.validation == Validation::Probe
            || run.scenario.endpoint != "command_exit"
            || run.mode == Mode::Probe;
        if has_probes || required {
            let data = probe::collect(probes, out.pid, &run.scenario.endpoint, t.work_units);
            t.probes_complete = data.complete;
            t.output_digest = data.output_digest;
            t.metrics.extend(data.metrics);
            t.phases = data.phases;
            t.computations = data.computations;
            t.probe_files = data
                .files
                .iter()
                .map(|f| self.relative(Path::new(f)))
                .collect();
            t.issues.extend(data.issues);
        }
        t.validation = match run.scenario.validation {
            Validation::None => ValidationStatus::NotConfigured,
            Validation::Stdout => {
                t.output_digest = Some(evidence::hash_file(&self.dir.join(&t.stdout))?);
                ValidationStatus::Observed
            }
            Validation::Probe if t.probes_complete => ValidationStatus::Observed,
            Validation::Probe => ValidationStatus::Failed,
        };
        if let Some(expected) = &run.scenario.expected_digest {
            if t.output_digest.as_ref() == Some(&expected.to_lowercase()) {
                t.validation = ValidationStatus::Passed;
            } else {
                t.validation = ValidationStatus::Failed;
                t.issues.push("expected output digest mismatch".into());
            }
        }
        Ok(())
    }
    pub fn finish(mut self) -> Result<PathBuf> {
        match evidence::source(self.config) {
            Ok(f) => self.run.source_after = Some(f),
            Err(e) => self
                .run
                .issues
                .push(format!("cannot revalidate source: {e:#}")),
        };
        if self.run.source_after.as_ref() != Some(&self.run.source_before) {
            self.run
                .issues
                .push("source fingerprint changed during measurement".into());
        }
        if evidence::fixtures(self.config, &self.run.scenario)
            .ok()
            .as_ref()
            != Some(&self.run.fixture_digest)
        {
            self.run
                .issues
                .push("fixture fingerprint changed during measurement".into());
        }
        if evidence::hash_file(&self.executable()).ok().as_ref()
            != self.run.builds.get("native_executable_sha256")
        {
            self.run
                .issues
                .push("measured executable changed during collection".into());
        }
        self.run.raw_artifacts = evidence::raw_artifacts(&self.dir)?;
        let expected = self.run.scenario.sizes.len() * self.run.scenario.launches;
        if self.run.trials.len() != expected {
            self.run.issues.push("incomplete planned launches".into());
        }
        if self
            .run
            .trials
            .iter()
            .chain(&self.run.warmups)
            .any(|t| t.status != TrialStatus::Completed)
        {
            self.run
                .issues
                .push("one or more launches failed, timed out, or were invalid".into());
        }
        self.run.status = if self.run.issues.is_empty() {
            RunStatus::Completed
        } else {
            RunStatus::Partial
        };
        self.run.analysis = analysis::analyze(&self.run);
        self.store.checkpoint(&self.run)?;
        crate::report::write_run(&self.run, &self.dir.join("report.html"))?;
        Ok(self.dir)
    }
}
pub fn measure(config: &Config, id: &str, variant: &str, mode: Mode) -> Result<PathBuf> {
    let mut s = prepare(config, id, variant, mode)?;
    'sizes: for size in s.run.scenario.sizes.clone() {
        for launch in 0..s.run.scenario.warmups {
            if process::interrupted() {
                break 'sizes;
            }
            s.launch(size, launch, true)?;
        }
        for launch in 0..s.run.scenario.launches {
            if process::interrupted() {
                break 'sizes;
            }
            s.launch(size, launch, false)?;
        }
    }
    s.finish()
}
pub fn experiment(
    config: &Config,
    id: &str,
    baseline: &str,
    candidate: &str,
    seed: u64,
) -> Result<(PathBuf, PathBuf, crate::artifacts::Comparison)> {
    ensure!(baseline != candidate, "experiment variants must differ");
    ensure!(
        !config.scenario(id)?.hypothesis.trim().is_empty(),
        "declare a scenario hypothesis before running a confirmation experiment"
    );
    let mut a = prepare(config, id, baseline, Mode::Native)?;
    let mut b = prepare(config, id, candidate, Mode::Native)?;
    let mut random = crate::statistics::Random::new(seed);
    'sizes: for size in a.run.scenario.sizes.clone() {
        for i in 0..a.run.scenario.warmups {
            if process::interrupted() {
                break 'sizes;
            }
            a.launch(size, i, true)?;
            b.launch(size, i, true)?;
        }
        for i in 0..a.run.scenario.launches {
            if process::interrupted() {
                break 'sizes;
            }
            if random.next_bool() {
                a.launch(size, i, false)?;
                b.launch(size, i, false)?;
            } else {
                b.launch(size, i, false)?;
                a.launch(size, i, false)?;
            }
        }
    }
    let ad = a.finish()?;
    let bd = b.finish()?;
    let ar = evidence::read_run(&ad)?;
    let br = evidence::read_run(&bd)?;
    let mut comparison = analysis::compare(&ar, &br)?;
    comparison.pairing = format!("randomized_blocked_launch_pairs_seed_{seed}");
    evidence::write_json(&bd.join("comparison.json"), &comparison)?;
    crate::report::write_comparison(&comparison, &bd.join("comparison.html"))?;
    Ok((ad, bd, comparison))
}
const PERF_RECORD: [&str; 8] = [
    "record",
    "-e",
    "cpu-clock",
    "-F",
    "99",
    "--call-graph",
    "dwarf",
    "-o",
];
/// Paths in the returned artifact are relative to the run directory.
fn capture_cpu(s: &Session<'_>, perf: PathBuf) -> Result<serde_json::Value> {
    let profile = s.dir.join("perf.data");
    let stdout = s.dir.join("profile.stdout");
    let stderr = s.dir.join("profile.stderr");
    let size = s.run.scenario.sizes[0];
    let mut args = vec![perf.to_string_lossy().into_owned()];
    args.extend(PERF_RECORD.map(str::to_owned));
    args.extend([profile.to_string_lossy().into(), "--".into()]);
    args.extend(s.command(size));
    let profile_env = s.environment(size, false);
    let outcome = process::execute(
        &args,
        &s.config.project_root,
        &profile_env,
        &stdout,
        &stderr,
        Duration::from_millis(s.run.scenario.timeout_ms),
    );
    let mut artifact = serde_json::json!({"schema_version":1,"collector":"perf_record","collector_args":PERF_RECORD,"event":"cpu-clock","frequency_hz":99,"call_graph":"dwarf","scenario_id":s.run.scenario_id,"size":size,"command":s.recorded_command(size),"builds":s.run.builds,"source_fingerprint":s.run.source_before,"raw_profile":"perf.data","stdout":"profile.stdout","stderr":"profile.stderr","status":ProfileStatus::Failed,"symbol_coverage":null,"lost_samples":null,"scope":"whole_process_diagnostic_only","native_latency":null});
    let mut status = match outcome {
        Ok(o) => o.status.into(),
        Err(e) => {
            artifact["error"] = format!("{e:#}").into();
            ProfileStatus::Failed
        }
    };
    if status == ProfileStatus::Completed
        && (!profile.is_file() || fs::metadata(&profile)?.len() == 0)
    {
        status = ProfileStatus::Partial;
        artifact["error"] = "perf succeeded without producing a nonempty raw profile".into();
    }
    artifact["status"] = serde_json::to_value(status)?;
    if status == ProfileStatus::Completed {
        let report = s.dir.join("perf-report.txt");
        let errors = s.dir.join("perf-report.stderr");
        let argv = vec![
            perf.to_string_lossy().into(),
            "report".into(),
            "--stdio".into(),
            "--percent-limit".into(),
            "0".into(),
            "--children".into(),
            "--sort".into(),
            "symbol,srcline".into(),
            "-i".into(),
            profile.to_string_lossy().into(),
        ];
        if let Ok(o) = process::execute(
            &argv,
            &s.config.project_root,
            &s.run.effective_env,
            &report,
            &errors,
            Duration::from_secs(60),
        ) {
            artifact["symbol_report_status"] = o.status.as_str().into();
            artifact["symbol_report"] = "perf-report.txt".into();
        }
    }
    Ok(artifact)
}
pub fn profile(config: &Config, id: &str, variant: &str) -> Result<(PathBuf, ProfileStatus)> {
    let mut s = prepare(config, id, variant, Mode::DiagnosticCpu)?;
    let mut artifact = match resolve_executable(
        "perf",
        &config.project_root,
        s.run.effective_env.get("PATH"),
    ) {
        Ok(perf) => capture_cpu(&s, perf)?,
        Err(e) => {
            serde_json::json!({"schema_version":1,"collector":"perf_record","status":ProfileStatus::Unsupported,"reason":format!("{e:#}"),"native_latency":null})
        }
    };
    let after = evidence::source(config)?;
    if after != s.run.source_before {
        artifact["status"] = serde_json::to_value(ProfileStatus::Partial)?;
        artifact["error"] = "source changed during collection".into();
    }
    let status = serde_json::from_value(artifact["status"].clone())?;
    evidence::write_json(&s.dir.join("cpu-profile.json"), &artifact)?;
    crate::report::write_profile(&artifact, &s.dir.join("cpu-profile.html"))?;
    s.run.raw_artifacts = evidence::raw_artifacts(&s.dir)?;
    s.run.status = RunStatus::DiagnosticOnly;
    s.run.source_after = Some(after);
    s.run.issues.push("CPU profile is separate from native timing; coverage and lost-sample totals require inspection of raw perf output".into());
    s.store.checkpoint(&s.run)?;
    Ok((s.dir, status))
}
