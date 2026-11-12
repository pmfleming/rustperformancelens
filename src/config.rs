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
    pub scenarios: BTreeMap<String, Scenario>,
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
    5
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
    #[serde(default)]
    pub hypothesis: String,
    pub mechanism_expectation: Option<Budget>,
    #[serde(default = "tolerance")]
    pub practical_change_percent: f64,
    #[serde(default)]
    pub load_model: String,
}
#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Validation {
    #[default]
    None,
    Stdout,
    Probe,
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
        ensure!(
            self.command.is_empty() != self.cargo.is_none(),
            "{id}: declare exactly one of command or cargo"
        );
        ensure!(
            !self.command.first().is_some_and(|x| x.is_empty()),
            "empty executable"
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
        }
        if let Some(cargo) = &self.cargo {
            ensure!(
                cargo.bin.is_some() != cargo.example.is_some(),
                "declare one cargo bin or example"
            );
            ensure!(!cargo.profile.is_empty(), "empty cargo profile");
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
fn validate_env(env: &BTreeMap<String, String>) -> Result<()> {
    for k in env.keys() {
        ensure!(
            !k.starts_with("RPLENS_") && !k.contains('=') && !k.contains('\0') && !k.is_empty(),
            "reserved/invalid environment key {k}"
        );
    }
    Ok(())
}
