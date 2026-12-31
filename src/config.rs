use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    #[serde(default = "schema")]
    pub schema_version: u32,
    pub project_name: String,
    #[serde(default = "dot")]
    pub project_root: PathBuf,
    #[serde(default = "output")]
    pub output_dir: PathBuf,
    #[serde(default)]
    pub fingerprint_inputs: Vec<PathBuf>,
    /// The history store for resident runs, relative to `project_root`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub history: Option<PathBuf>,
    #[serde(default)]
    pub machine: Machine,
    pub scenarios: BTreeMap<String, Scenario>,
}
/// When a measurement may start: alone, and on a quiet machine.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Machine {
    pub lock_timeout_ms: u64,
    pub quiet_timeout_ms: u64,
    /// Share of the last ten seconds in which some task waited for a CPU.
    pub max_cpu_pressure_percent: f64,
    /// One-minute load average per logical CPU.
    pub max_load_per_cpu: f64,
    pub allow_battery: bool,
}
impl Default for Machine {
    fn default() -> Self {
        Self {
            lock_timeout_ms: 600_000,
            quiet_timeout_ms: 300_000,
            max_cpu_pressure_percent: 5.0,
            max_load_per_cpu: 0.5,
            allow_battery: false,
        }
    }
}
impl Machine {
    pub(crate) fn validate(&self) -> Result<()> {
        ensure!(
            [self.max_cpu_pressure_percent, self.max_load_per_cpu]
                .iter()
                .all(|v| v.is_finite() && *v >= 0.0),
            "invalid machine limits"
        );
        Ok(())
    }
}
fn enabled() -> bool {
    true
}
fn schema() -> u32 {
    1
}
fn dot() -> PathBuf {
    ".".into()
}
fn output() -> PathBuf {
    "target/rplens".into()
}
fn launches() -> usize {
    7
}
fn build_timeout() -> u64 {
    600_000
}
fn timeout() -> u64 {
    60_000
}
fn sizes() -> Vec<u64> {
    vec![1]
}
fn work_unit() -> String {
    "item".into()
}
fn command_exit() -> String {
    "command_exit".into()
}
fn uncontrolled() -> String {
    "uncontrolled".into()
}
fn wall() -> String {
    "wall_ms".into()
}
fn tolerance() -> f64 {
    5.0
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Scenario {
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub command: Vec<String>,
    pub cargo: Option<CargoTarget>,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    #[serde(default)]
    pub variants: BTreeMap<String, Variant>,
    #[serde(default = "sizes")]
    pub sizes: Vec<u64>,
    #[serde(default = "work_unit")]
    pub work_unit: String,
    /// When absent, the selected workload size is the completed work count.
    pub work_units: Option<f64>,
    #[serde(default = "launches")]
    pub launches: usize,
    #[serde(default)]
    pub warmups: usize,
    #[serde(default = "timeout")]
    pub timeout_ms: u64,
    #[serde(default = "command_exit")]
    pub endpoint: String,
    #[serde(default = "uncontrolled")]
    pub cache_state: String,
    #[serde(default)]
    pub state_version: String,
    #[serde(default)]
    pub fixtures: Vec<PathBuf>,
    #[serde(default)]
    pub validation: Validation,
    pub expected_digest: Option<String>,
    #[serde(default)]
    pub require_probes: bool,
    #[serde(default = "enabled")]
    pub collect_probes: bool,
    #[serde(default)]
    pub budgets: Vec<Budget>,
    #[serde(default = "wall")]
    pub objective: String,
    /// Restrict the objective to one operation's observations. Required for `phase.*`.
    pub objective_operation: Option<String>,
    pub objective_trigger: Option<String>,
    #[serde(default)]
    pub objective_direction: Direction,
    #[serde(default)]
    pub hypothesis: String,
    pub mechanism_expectation: Option<Budget>,
    #[serde(default = "tolerance")]
    pub practical_change_percent: f64,
    #[serde(default)]
    pub load_model: String,
    /// Present when the target keeps running; `rplens resident` measures it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resident: Option<Resident>,
}
/// How to drive a target that does not exit. See `driver` for the protocol.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Resident {
    /// What the history calls the target; the executable's file name when absent.
    pub target: Option<String>,
    #[serde(default)]
    pub ready: Readiness,
    /// Which processes CPU and memory cover. Absent: the whole tree of a launched
    /// target, and only the named process of an attached one.
    pub processes: Option<ProcessScope>,
    /// Sent in order, once per iteration.
    #[serde(default)]
    pub steps: Vec<ResidentStep>,
    /// Iterations run first and kept only as raw evidence.
    #[serde(default = "one")]
    pub warmup_iterations: usize,
    #[serde(default = "iterations")]
    pub iterations: usize,
    #[serde(default = "between")]
    pub between_ms: u64,
    /// Rest before the steps, and again before the idle window.
    #[serde(default = "settle")]
    pub settle_ms: u64,
    /// Zero disables the idle CPU metric.
    #[serde(default = "idle_window")]
    pub idle_window_ms: u64,
    /// How long a launched target may take to stop before it is killed.
    #[serde(default = "stop_timeout")]
    pub stop_timeout_ms: u64,
}
#[derive(Debug, Clone, Copy, Serialize, Deserialize, Default, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Readiness {
    /// `ready` on the driver socket.
    #[default]
    Socket,
    /// The target creates the file named by `RPLENS_READY_FILE`; no steps.
    File,
}
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ProcessScope {
    Process,
    Tree,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ResidentStep {
    /// Passed to the target verbatim.
    pub send: String,
    /// Records the step's duration under this name; absent for untimed steps.
    pub metric: Option<String>,
    /// The signal that ends the timing: `done`, or the name of a mark.
    #[serde(default = "done")]
    pub until: String,
}
fn one() -> usize {
    1
}
fn iterations() -> usize {
    30
}
fn between() -> u64 {
    100
}
fn settle() -> u64 {
    2_000
}
fn idle_window() -> u64 {
    10_000
}
fn stop_timeout() -> u64 {
    5_000
}
fn done() -> String {
    "done".into()
}
impl Resident {
    fn validate(&self, id: &str) -> Result<()> {
        ensure!(
            self.target.as_deref().is_none_or(is_name),
            "{id}: invalid resident target name"
        );
        ensure!(
            self.steps.is_empty() || self.ready == Readiness::Socket,
            "{id}: steps need ready = \"socket\""
        );
        ensure!(
            (1..=10_000).contains(&self.iterations) && self.warmup_iterations <= 1000,
            "{id}: invalid iterations"
        );
        ensure!(
            self.idle_window_ms == 0 || self.idle_window_ms >= 500,
            "{id}: an idle window below 500 ms cannot resolve idle CPU; use 0 to disable it"
        );
        for step in &self.steps {
            ensure!(
                !step.send.trim().is_empty() && !step.send.contains(char::is_control),
                "{id}: a step must send one nonempty line"
            );
            ensure!(
                is_name(&step.until) && (step.metric.is_some() || step.until == "done"),
                "{id}: `until` names the signal that ends a timed step"
            );
            if let Some(metric) = &step.metric {
                ensure!(
                    is_name(metric) && metric.ends_with("_ms") && metric != "cold_start_ms",
                    "{id}: a step metric is a duration of its own and ends in _ms"
                );
            }
        }
        Ok(())
    }
    /// The budgets used when a resident scenario declares none: those the QML shell's
    /// lens enforces, for whatever this scenario measures.
    pub fn starting_budgets(&self) -> Vec<Budget> {
        let budget = |metric: &str, unit: &str, max, percentile| Budget {
            metric: metric.into(),
            unit: unit.into(),
            max,
            percentile,
            per_work_unit: false,
            operation: None,
            trigger: None,
        };
        let mut budgets = vec![budget("pss_bytes", "bytes", 300.0 * 1024.0 * 1024.0, None)];
        if self.idle_window_ms > 0 {
            budgets.push(budget("idle_cpu_percent", "percent", 2.0, None));
        }
        if self
            .steps
            .iter()
            .any(|s| s.metric.as_deref() == Some("warm_open_ms"))
        {
            budgets.push(budget("warm_open_ms", "ms", 100.0, Some(95.0)));
        }
        budgets
    }
}
#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Validation {
    #[default]
    None,
    Stdout,
    Probe,
}
/// Which way the objective metric must move to count as an improvement.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, Default, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Direction {
    #[default]
    Lower,
    Higher,
}
impl Direction {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Lower => "lower",
            Self::Higher => "higher",
        }
    }
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CargoTarget {
    #[serde(default = "manifest")]
    pub manifest_path: PathBuf,
    pub package: Option<String>,
    pub bin: Option<String>,
    pub example: Option<String>,
    #[serde(default = "release")]
    pub profile: String,
    #[serde(default)]
    pub features: Vec<String>,
    #[serde(default)]
    pub no_default_features: bool,
    /// Build time limit; not part of the comparison contract.
    #[serde(default = "build_timeout")]
    pub timeout_ms: u64,
}
fn manifest() -> PathBuf {
    "Cargo.toml".into()
}
fn release() -> String {
    "release".into()
}
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct Variant {
    pub command: Option<Vec<String>>,
    pub args: Option<Vec<String>>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Budget {
    pub metric: String,
    pub unit: String,
    pub max: f64,
    /// Judge this nearest-rank percentile of all observations instead of the largest.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub percentile: Option<f64>,
    #[serde(default)]
    pub per_work_unit: bool,
    pub operation: Option<String>,
    pub trigger: Option<String>,
}

impl Config {
    pub fn load(path: &Path) -> Result<Self> {
        let absolute =
            fs::canonicalize(path).with_context(|| format!("read config {}", path.display()))?;
        let mut config: Self = toml::from_str(&fs::read_to_string(&absolute)?)
            .context("invalid rplens configuration")?;
        ensure!(
            config.schema_version == 1,
            "unsupported configuration schema"
        );
        let parent = absolute.parent().context("configuration has no parent")?;
        config.project_root = fs::canonicalize(parent.join(&config.project_root))
            .context("project_root does not exist")?;
        config.output_dir = absolute_lexical(&config.project_root.join(&config.output_dir))?;
        ensure!(
            config.output_dir != config.project_root
                && !config.project_root.starts_with(&config.output_dir),
            "output_dir cannot contain project_root"
        );
        ensure!(
            !config.project_name.trim().is_empty(),
            "project_name must not be empty"
        );
        ensure!(
            !config.scenarios.is_empty(),
            "declare at least one scenario"
        );
        config.machine.validate()?;
        config.history = config
            .history
            .map(|p| absolute_lexical(&config.project_root.join(p)))
            .transpose()?;
        for (id, scenario) in &config.scenarios {
            scenario.validate(id)?;
        }
        Ok(config)
    }
    pub fn scenario(&self, id: &str) -> Result<&Scenario> {
        self.scenarios
            .get(id)
            .with_context(|| format!("unknown scenario {id}"))
    }
}
pub fn absolute_lexical(path: &Path) -> Result<PathBuf> {
    let mut result = PathBuf::new();
    for part in path.components() {
        match part {
            std::path::Component::ParentDir => {
                ensure!(result.pop(), "invalid path");
            }
            std::path::Component::CurDir => {}
            _ => result.push(part.as_os_str()),
        }
    }
    Ok(result)
}
impl Scenario {
    pub(crate) fn validate(&self, id: &str) -> Result<()> {
        ensure!(
            !id.is_empty()
                && id
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_'),
            "invalid scenario ID {id}"
        );
        let attach_only =
            self.resident.is_some() && self.command.is_empty() && self.cargo.is_none();
        ensure!(
            attach_only || self.command.is_empty() != self.cargo.is_none(),
            "{id}: declare exactly one of command or cargo"
        );
        if let Some(resident) = &self.resident {
            resident.validate(id)?;
            ensure!(
                self.validation == Validation::None
                    && self.expected_digest.is_none()
                    && !self.require_probes
                    && self.endpoint == "command_exit"
                    && self.sizes.len() == 1,
                "{id}: a resident scenario takes one size and no output validation, probes or endpoint"
            );
        }
        ensure!(
            !self.command.first().is_some_and(|x| x.is_empty()),
            "empty executable"
        );
        let executables = self.command.first().into_iter().chain(
            self.variants
                .values()
                .filter_map(|v| v.command.as_ref()?.first()),
        );
        for executable in executables {
            ensure!(
                !executable.contains("{size}"),
                "{id}: the executable path cannot depend on {{size}}; pass the size as an argument"
            );
        }
        ensure!(!self.objective.is_empty(), "{id}: empty objective");
        ensure!(
            !self.objective.starts_with("phase.") || self.objective_operation.is_some(),
            "{id}: a phase.* objective must name objective_operation; nested phases would otherwise be summed"
        );
        ensure!(
            (1..=1000).contains(&self.launches),
            "{id}: launches must be 1..1000"
        );
        ensure!(
            self.warmups <= 1000 && self.timeout_ms > 0,
            "{id}: invalid warmups or timeout"
        );
        ensure!(
            !self.sizes.is_empty() && self.sizes.len() <= 1000 && self.sizes.iter().all(|n| *n > 0),
            "{id}: sizes must be positive"
        );
        let distinct: std::collections::BTreeSet<_> = self.sizes.iter().collect();
        ensure!(distinct.len() == self.sizes.len(), "{id}: duplicate sizes");
        ensure!(
            self.work_units.is_none_or(|n| n.is_finite() && n > 0.0),
            "invalid work_units"
        );
        ensure!(
            !self.endpoint.is_empty() && !self.work_unit.is_empty(),
            "empty endpoint or work_unit"
        );
        ensure!(
            self.practical_change_percent.is_finite() && self.practical_change_percent >= 0.0,
            "invalid practical threshold"
        );
        if let Some(d) = &self.expected_digest {
            ensure!(
                d.len() == 64 && d.bytes().all(|c| c.is_ascii_hexdigit()),
                "expected_digest must be SHA-256 hex"
            );
        }
        for b in self.budgets.iter().chain(self.mechanism_expectation.iter()) {
            ensure!(
                b.max.is_finite() && b.max >= 0.0 && !b.metric.is_empty() && !b.unit.is_empty(),
                "invalid budget"
            );
            ensure!(
                b.percentile.is_none_or(|p| p > 0.0 && p <= 100.0),
                "{id}: a budget percentile is above 0 and at most 100"
            );
            ensure!(
                !b.metric.starts_with("phase.") || b.operation.is_some(),
                "{id}: a phase.* budget must name an operation; nested phases would otherwise be summed"
            );
        }
        if let Some(cargo) = &self.cargo {
            ensure!(
                cargo.bin.is_some() != cargo.example.is_some(),
                "declare one cargo bin or example"
            );
            ensure!(!cargo.profile.is_empty(), "empty cargo profile");
            ensure!(cargo.timeout_ms > 0, "{id}: invalid cargo timeout");
        }
        for (name, v) in &self.variants {
            ensure!(
                name != "default" && !name.is_empty(),
                "reserved or empty variant"
            );
            if v.command
                .as_ref()
                .is_some_and(|c| c.is_empty() || c[0].is_empty())
            {
                bail!("empty variant command");
            }
            validate_env(&v.env)?;
        }
        ensure!(
            self.collect_probes
                || (!self.require_probes
                    && self.validation != Validation::Probe
                    && self.endpoint == "command_exit"),
            "disabled probes require command_exit and non-probe validation"
        );
        validate_env(&self.env)?;
        Ok(())
    }
    pub fn units(&self, size: u64) -> f64 {
        self.work_units.unwrap_or(size as f64)
    }
    /// The obligations two runs must share to be comparable. The destructuring is
    /// exhaustive, so a new field must be classified here before the crate compiles.
    pub fn contract(&self, id: &str) -> serde_json::Value {
        let Self {
            // Variant/execution details: these may legitimately differ between the
            // baseline and candidate, or are checked separately (fixture digest,
            // launch pairing).
            description: _,
            command: _,
            args: _,
            env: _,
            variants: _,
            launches: _,
            warmups: _,
            timeout_ms: _,
            fixtures: _,
            // Contract.
            cargo,
            sizes,
            work_unit,
            work_units,
            endpoint,
            cache_state,
            state_version,
            validation,
            expected_digest,
            require_probes,
            collect_probes,
            budgets,
            objective,
            objective_operation,
            objective_trigger,
            objective_direction,
            hypothesis,
            mechanism_expectation,
            practical_change_percent,
            load_model,
            resident,
        } = self;
        let cargo = cargo.as_ref().map(
            |CargoTarget {
                 manifest_path,
                 package,
                 bin,
                 example,
                 profile,
                 features,
                 no_default_features,
                 timeout_ms: _,
             }| {
                serde_json::json!({"manifest_path":manifest_path,"package":package,"bin":bin,"example":example,"profile":profile,"features":features,"no_default_features":no_default_features})
            },
        );
        let mut contract = serde_json::json!({"scenario_id":id,"cargo":cargo,"sizes":sizes,"work_unit":work_unit,"work_units":work_units,"endpoint":endpoint,"cache_state":cache_state,"state_version":state_version,"validation":validation,"expected_digest":expected_digest,"require_probes":require_probes,"collect_probes":collect_probes,"budgets":budgets,"objective":objective,"objective_operation":objective_operation,"objective_trigger":objective_trigger,"objective_direction":objective_direction,"hypothesis":hypothesis,"mechanism_expectation":mechanism_expectation,"practical_change_percent":practical_change_percent,"load_model":load_model});
        // Added only when declared, so other contracts keep their digest.
        if let Some(resident) = resident {
            contract["resident"] = serde_json::json!(resident);
        }
        contract
    }
    pub fn variant(&self, name: &str) -> Result<Variant> {
        if name == "default" {
            Ok(Variant::default())
        } else {
            self.variants
                .get(name)
                .cloned()
                .with_context(|| format!("unknown variant {name}"))
        }
    }
}
/// Names of targets, panels, marks and step metrics: short, without spaces.
pub(crate) fn is_name(text: &str) -> bool {
    (1..=80).contains(&text.len())
        && text
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "-_.".contains(c))
}
fn validate_env(env: &BTreeMap<String, String>) -> Result<()> {
    for k in env.keys() {
        ensure!(
            !k.starts_with("RPLENS_") && !k.contains('=') && !k.contains('\0') && !k.is_empty(),
            "reserved/invalid environment key {k}"
        );
    }
    Ok(())
}
