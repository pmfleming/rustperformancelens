pub use crate::process::resolve_executable;
use crate::{
    analysis,
    artifacts::{
        Analysis, Mode, Origin, ProfileStatus, Run, RunStatus, SCHEMA_VERSION, Trial, TrialStatus,
        ValidationStatus,
    },
    config::{Config, Scenario, Validation},
    evidence,
    machine::Gate,
    probe, process,
    store::Store,
};
#[cfg(unix)]
use crate::{
    config::is_name,
    resident::{self, Attachment},
};
use anyhow::{Context, Result, ensure};
use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
    time::Duration,
};

/// What the operator says about a resident run.
#[cfg(unix)]
#[derive(Debug, Clone, Default)]
pub struct ResidentRequest {
    pub variant: Option<String>,
    pub panel: Option<String>,
    /// The commit the target was built from, when the checkout does not tell.
    pub commit: Option<String>,
    /// Measure this running process instead of launching the scenario's command.
    pub attach: Option<Attachment>,
}

struct Session<'a> {
    pub dir: PathBuf,
    pub run: Run,
    config: &'a Config,
    store: Store,
    /// Where the measured executable is read; not its archived path when attached.
    executable: PathBuf,
    #[cfg(unix)]
    attached: Option<Attachment>,
}
/// The program of a process that is already running.
struct Running {
    path: PathBuf,
    /// Where to read the executable; the file at `path` may have been replaced.
    image: PathBuf,
}
fn prepare<'a>(config: &'a Config, id: &str, variant: &str, mode: Mode) -> Result<Session<'a>> {
    let scenario = config.scenario(id)?;
    ensure!(
        scenario.resident.is_none(),
        "{id} does not exit; measure it with `rplens resident {id}`"
    );
    prepare_scenario(config, id, scenario, variant, mode, None)
}
fn prepare_scenario<'a>(
    config: &'a Config,
    id: &str,
    scenario: &Scenario,
    variant: &str,
    mode: Mode,
    running: Option<Running>,
) -> Result<Session<'a>> {
    scenario.validate(id)?;
    let (commit, dirty) = evidence::commit(config);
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
    let (mut command, executable) = if let Some(running) = running {
        (vec![running.path.to_string_lossy().into()], running.image)
    } else {
        if let Some(target) = &scenario.cargo {
            builds.insert("cargo_build_settings".into(), evidence::json_hash(target)?);
        }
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
        command[0] = executable.to_string_lossy().into();
        (command, executable)
    };
    builds.insert(
        "native_executable_sha256".into(),
        evidence::hash_file(&executable)?,
    );
    // Keep archives free of the checkout location when the executable lives inside it.
    let path = PathBuf::from(&command[0]);
    command[0] = path
        .strip_prefix(&config.project_root)
        .unwrap_or(&path)
        .to_string_lossy()
        .into();
    let target = scenario
        .resident
        .as_ref()
        .and_then(|r| r.target.clone())
        .or_else(|| Some(path.file_name()?.to_string_lossy().into_owned()))
        .context("the executable has no file name")?;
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
        origin: Some(Origin {
            target,
            panel: None,
            commit_source: commit.is_some().then(|| "git".into()),
            commit,
            dirty,
            lens_build: evidence::lens_build(),
        }),
        admission: None,
    };
    let mut store = Store::create(&dir)?;
    store.checkpoint(&run)?;
    Ok(Session {
        dir,
        run,
        config,
        store,
        executable,
        #[cfg(unix)]
        attached: None,
    })
}
/// Wait for a quiet machine. A refusal archives the runs it leaves unmeasured.
fn admit<'a, const N: usize>(
    mut sessions: [Session<'a>; N],
    gate: Option<&mut Gate>,
) -> Result<[Session<'a>; N]> {
    let Some(gate) = gate else {
        return Ok(sessions);
    };
    match gate.admit() {
        Ok(admission) => {
            for s in &mut sessions {
                s.run.admission = Some(admission.clone());
            }
            Ok(sessions)
        }
        Err(e) => {
            for mut s in sessions {
                s.run.issues.push(format!("{e:#}"));
                s.finish()?;
            }
            Err(e)
        }
    }
}
impl Session<'_> {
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
        args[0] = self.executable.to_string_lossy().into();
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
        // A resident target never finishes a probe stream, so it would always be incomplete.
        let probes = probes && self.run.scenario.resident.is_none();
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
        let mut env = self.environment(size, self.run.scenario.collect_probes);
        env.insert("RPLENS_PROBE_DIR".into(), probes.to_string_lossy().into());
        let before = evidence::controls();
        let outcome = self.execute(size, &env, &trial_dir, &stdout, &stderr);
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
    fn execute(
        &self,
        size: u64,
        env: &BTreeMap<String, String>,
        #[cfg_attr(not(unix), expect(unused_variables))] trial_dir: &Path,
        stdout: &Path,
        stderr: &Path,
    ) -> Result<process::Outcome> {
        let timeout = Duration::from_millis(self.run.scenario.timeout_ms);
        #[cfg(unix)]
        if let Some(plan) = &self.run.scenario.resident {
            let log = trial_dir.join("session.jsonl");
            if let Some(to) = &self.attached {
                // The process owns its output; these stay empty.
                fs::File::create(stdout)?;
                fs::File::create(stderr)?;
                return resident::attach(plan, to, &log, timeout);
            }
            return resident::launch(
                plan,
                &self.command(size),
                &self.config.project_root,
                env,
                stdout,
                stderr,
                &log,
                timeout,
            );
        }
        process::execute(
            &self.command(size),
            &self.config.project_root,
            env,
            stdout,
            stderr,
            timeout,
        )
    }
    fn observe_trial(&self, t: &mut Trial, out: process::Outcome, probes: &Path) -> Result<()> {
        let run = &self.run;
        t.status = out.status;
        t.exit_code = out.exit_code;
        t.metrics = out.metrics;
        t.issues = out.issues;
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
        if evidence::hash_file(&self.executable).ok().as_ref()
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
/// Measure without a machine lock or quiet wait; the archive records no admission.
pub fn measure(config: &Config, id: &str, variant: &str, mode: Mode) -> Result<PathBuf> {
    measure_gated(config, id, variant, mode, None)
}
pub fn measure_gated(
    config: &Config,
    id: &str,
    variant: &str,
    mode: Mode,
    gate: Option<&mut Gate>,
) -> Result<PathBuf> {
    let [mut s] = admit([prepare(config, id, variant, mode)?], gate)?;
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
/// Launch or attach to a resident target and measure it while it runs. The gate is
/// asked again before every launch, since a session can last minutes.
#[cfg(unix)]
pub fn resident(
    config: &Config,
    id: &str,
    request: &ResidentRequest,
    mut gate: Option<&mut Gate>,
) -> Result<PathBuf> {
    let variant = request.variant.as_deref().unwrap_or("default");
    let mut scenario = config.scenario(id)?.clone();
    let plan = scenario.resident.clone().with_context(|| {
        format!("{id} declares no [scenarios.{id}.resident] table; use `rplens measure`")
    })?;
    if let Some(panel) = &request.panel {
        ensure!(is_name(panel), "invalid panel tag {panel:?}");
    }
    if let Some(commit) = &request.commit {
        ensure!(is_name(commit), "invalid commit {commit:?}");
    }
    if scenario.budgets.is_empty() {
        eprintln!("rplens: {id} declares no budgets; the starting budgets apply");
        scenario.budgets = plan.starting_budgets();
    }
    let mut mode = Mode::Resident;
    let mut running = None;
    if let Some(to) = &request.attach {
        ensure!(
            to.socket.is_some() || plan.steps.is_empty(),
            "{id} has steps; name the running target's driver socket with --socket"
        );
        to.process.verify()?;
        mode = Mode::ResidentAttached;
        scenario.launches = 1;
        scenario.warmups = 0;
        let declared = scenario.budgets.len();
        scenario.budgets.retain(|b| b.metric != "cold_start_ms");
        if scenario.budgets.len() < declared {
            eprintln!("rplens: a running target has no cold start; its budget is not checked");
        }
        // The file may have been replaced since the process started; this link has not.
        running = Some(Running {
            path: to.process.executable.clone(),
            image: format!("/proc/{}/exe", to.process.pid).into(),
        });
    } else {
        ensure!(
            !scenario.command.is_empty()
                || scenario.cargo.is_some()
                || scenario.variant(variant)?.command.is_some(),
            "{id} declares no command to launch; attach to a running target"
        );
    }
    let mut s = prepare_scenario(config, id, &scenario, variant, mode, running)?;
    s.attached = request.attach.clone();
    if let Some(origin) = &mut s.run.origin {
        origin.panel = request.panel.clone();
        if let Some(commit) = &request.commit {
            origin.commit = Some(commit.clone());
            origin.commit_source = Some("declared".into());
            origin.dirty = None;
        }
    }
    let [mut s] = admit([s], gate.as_deref_mut())?;
    let size = s.run.scenario.sizes[0];
    let (warmups, launches) = (s.run.scenario.warmups, s.run.scenario.launches);
    for n in 0..warmups + launches {
        if process::interrupted() {
            break;
        }
        if n > 0
            && let Some(gate) = gate.as_deref_mut()
        {
            match gate.admit() {
                Ok(admission) => note_admission(&mut s.run, admission),
                Err(e) => {
                    s.run.issues.push(format!("{e:#}"));
                    break;
                }
            }
        }
        let warmup = n < warmups;
        s.launch(size, if warmup { n } else { n - warmups }, warmup)?;
    }
    s.finish()
}
/// Keep the first admission's readings, but never call a run quiet that was not
/// quiet throughout.
#[cfg(unix)]
fn note_admission(run: &mut Run, later: crate::artifacts::Admission) {
    if let Some(first) = &mut run.admission {
        first.quiet &= later.quiet;
        first.quiet_waited_ms = later.quiet_waited_ms;
        for reason in later.busy_reasons {
            if !first.busy_reasons.contains(&reason) {
                first.busy_reasons.push(reason);
            }
        }
    }
}
/// Compare two variants without a machine lock or quiet wait.
pub fn experiment(
    config: &Config,
    id: &str,
    baseline: &str,
    candidate: &str,
    seed: u64,
) -> Result<(PathBuf, PathBuf, crate::artifacts::Comparison)> {
    experiment_gated(config, id, baseline, candidate, seed, None)
}
pub fn experiment_gated(
    config: &Config,
    id: &str,
    baseline: &str,
    candidate: &str,
    seed: u64,
    gate: Option<&mut Gate>,
) -> Result<(PathBuf, PathBuf, crate::artifacts::Comparison)> {
    ensure!(baseline != candidate, "experiment variants must differ");
    ensure!(
        !config.scenario(id)?.hypothesis.trim().is_empty(),
        "declare a scenario hypothesis before running a confirmation experiment"
    );
    let sessions = [
        prepare(config, id, baseline, Mode::Native)?,
        prepare(config, id, candidate, Mode::Native)?,
    ];
    let [mut a, mut b] = admit(sessions, gate)?;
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
