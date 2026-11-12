use crate::config::{Budget, Scenario};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

pub const SCHEMA_VERSION: u32 = 1;
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Run {
    pub schema_version: u32,
    pub generator_version: String,
    pub run_id: String,
    pub created_unix_ms: u128,
    pub project: String,
    pub scenario_id: String,
    pub variant: String,
    pub mode: String,
    pub scenario: Scenario,
    pub contract_digest: String,
    pub fixture_digest: String,
    pub source_before: String,
    pub source_after: Option<String>,
    pub environment: Environment,
    pub builds: BTreeMap<String, String>,
    pub raw_artifacts: BTreeMap<String, String>,
    pub effective_env: BTreeMap<String, String>,
    pub command: Vec<String>,
    pub trials: Vec<Trial>,
    pub warmups: Vec<Trial>,
    pub issues: Vec<String>,
    pub status: String,
    pub analysis: Analysis,
}
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Environment {
    pub os: String,
    pub arch: String,
    pub host: Option<String>,
    pub cpu: Option<String>,
    pub rustc: Option<String>,
    pub cargo: Option<String>,
    pub rustflags: Option<String>,
    pub encoded_rustflags: Option<String>,
    pub target: Option<String>,
    pub machine_id: Option<String>,
}
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct Trial {
    pub id: String,
    pub launch: usize,
    pub size: u64,
    pub work_units: f64,
    pub status: String,
    pub exit_code: Option<i32>,
    pub output_digest: Option<String>,
    pub validation: String,
    pub stdout: String,
    pub stderr: String,
    pub probe_files: Vec<String>,
    pub metrics: Vec<Metric>,
    pub phases: Vec<Phase>,
    pub computations: Vec<Computation>,
    pub issues: Vec<String>,
    pub probes_complete: bool,
    pub controls_before: BTreeMap<String, String>,
    pub controls_after: BTreeMap<String, String>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Metric {
    pub name: String,
    pub unit: String,
    pub scope: String,
    pub operation: Option<String>,
    pub trigger: Option<String>,
    #[serde(serialize_with = "serialize_metric_value")]
    pub value: f64,
    pub collector: String,
}
fn serialize_metric_value<S: serde::Serializer>(
    value: &f64,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    // SQL treats the two signed zeros as equal; content seals use the same convention.
    serializer.serialize_f64(if *value == 0.0 { 0.0 } else { *value })
}
impl Metric {
    pub fn process(name: &str, unit: &str, value: f64, scope: &str) -> Self {
        Self {
            name: name.into(),
            unit: unit.into(),
            scope: scope.into(),
            value,
            operation: None,
            trigger: None,
            collector: "native_process".into(),
        }
    }
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Phase {
    pub process_id: u32,
    pub id: String,
    pub parent: Option<String>,
    pub operation: String,
    pub trigger: Option<String>,
    pub start_ns: u64,
    pub end_ns: u64,
    pub exclusive_ns: Option<u64>,
}
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct Computation {
    pub operation: String,
    pub trigger: Option<String>,
    pub calls: u64,
    pub distinct_keys: u64,
    pub repeated_calls: u64,
    pub eligible_repeats: u64,
    pub conflicts: u64,
    pub max_reuse_distance: Option<u64>,
}
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct Analysis {
    pub budgets: Vec<BudgetVerdict>,
    pub findings: Vec<Finding>,
    pub scaling: Vec<Scaling>,
    pub ledger: Vec<LedgerRow>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BudgetVerdict {
    pub budget: Budget,
    pub size: u64,
    pub status: String,
    pub observed_min: Option<f64>,
    pub observed_max: Option<f64>,
    pub observed_trials: usize,
    pub expected_trials: usize,
    pub reason: Option<String>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Finding {
    pub kind: String,
    pub severity: String,
    pub operation: Option<String>,
    pub message: String,
    pub next_experiment: String,
    pub trial_ids: Vec<String>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Scaling {
    pub metric: String,
    pub unit: String,
    pub operation: Option<String>,
    pub trigger: Option<String>,
    pub points: Vec<ScalingPoint>,
    pub adjacent: Vec<ScalingStep>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ScalingPoint {
    pub size: u64,
    pub median: f64,
    pub min: f64,
    pub max: f64,
    pub trials: usize,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ScalingStep {
    pub from: u64,
    pub to: u64,
    pub workload_ratio: f64,
    pub demand_ratio: Option<f64>,
    pub observed_exponent: Option<f64>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LedgerRow {
    pub metric: String,
    pub unit: String,
    pub scope: String,
    pub collector: String,
    pub operation: Option<String>,
    pub trigger: Option<String>,
    pub size: u64,
    pub median: f64,
    pub min: f64,
    pub max: f64,
    pub per_work_unit: f64,
    pub observations: usize,
    pub complete: bool,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Comparison {
    pub schema_version: u32,
    pub baseline: String,
    pub candidate: String,
    pub status: String,
    pub issues: Vec<String>,
    pub metric: String,
    pub practical_change_percent: f64,
    pub points: Vec<ComparisonPoint>,
    pub mechanism_changes: Vec<MechanismChange>,
    pub pairing: String,
    pub hypothesis: String,
    pub mechanism_verdict: String,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ComparisonPoint {
    pub size: u64,
    pub pairs: usize,
    pub unit: String,
    pub status: String,
    pub baseline_mean: Option<f64>,
    pub candidate_mean: Option<f64>,
    pub change_percent: Option<f64>,
    pub interval_percent: Option<[f64; 2]>,
    pub confidence_level: f64,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MechanismChange {
    pub metric: String,
    pub unit: String,
    pub operation: Option<String>,
    pub trigger: Option<String>,
    pub size: u64,
    pub baseline_median: f64,
    pub candidate_median: f64,
}
