use crate::config::{Budget, Direction, Machine, Scenario};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

pub const SCHEMA_VERSION: u32 = 1;

/// Closed status vocabularies. Each serializes to the same snake_case string the
/// archive format has always stored, so content seals are unchanged.
macro_rules! labels {
    ($(#[$meta:meta])* $name:ident { $($(#[$vmeta:meta])* $variant:ident = $text:literal),+ $(,)? }) => {
        $(#[$meta])*
        #[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
        pub enum $name {
            $($(#[$vmeta])* #[serde(rename = $text)] $variant),+
        }
        impl $name {
            pub const fn as_str(self) -> &'static str {
                match self {
                    $(Self::$variant => $text),+
                }
            }
        }
        impl std::fmt::Display for $name {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str(self.as_str())
            }
        }
    };
}
labels!(RunStatus {
    Running = "running",
    Completed = "completed",
    Partial = "partial",
    DiagnosticOnly = "diagnostic_only",
    BenchmarkFixture = "benchmark_fixture",
});
labels!(Mode {
    Native = "native",
    Probe = "probe",
    DiagnosticCpu = "diagnostic_cpu",
    /// Launched and driven while it kept running.
    Resident = "resident",
    /// Already running; attached to, never signalled.
    ResidentAttached = "resident_attached",
});
labels!(
    #[derive(Default)]
    TrialStatus {
        Completed = "completed",
        #[default]
        Failed = "failed",
        TimedOut = "timed_out",
        Interrupted = "interrupted",
        Invalid = "invalid",
    }
);
labels!(
    #[derive(Default)]
    ValidationStatus {
        #[default]
        NotConfigured = "not_configured",
        Observed = "observed",
        Passed = "passed",
        Failed = "failed",
    }
);
labels!(ProfileStatus {
    Completed = "completed",
    Failed = "failed",
    TimedOut = "timed_out",
    Interrupted = "interrupted",
    Invalid = "invalid",
    Partial = "partial",
    Unsupported = "unsupported",
});
impl From<TrialStatus> for ProfileStatus {
    fn from(status: TrialStatus) -> Self {
        match status {
            TrialStatus::Completed => Self::Completed,
            TrialStatus::Failed => Self::Failed,
            TrialStatus::TimedOut => Self::TimedOut,
            TrialStatus::Interrupted => Self::Interrupted,
            TrialStatus::Invalid => Self::Invalid,
        }
    }
}
labels!(BudgetStatus {
    WithinBudget = "within_budget",
    Excess = "excess",
    Incomplete = "incomplete",
});
labels!(FindingKind {
    BudgetExcess = "budget_excess",
    ReuseConflict = "reuse_conflict",
    ReuseCandidate = "reuse_candidate",
    ScalingCandidate = "scaling_candidate",
});
labels!(Severity {
    Violation = "violation",
    Warning = "warning",
    Hypothesis = "hypothesis",
});
labels!(Verdict {
    Improved = "improved",
    Regressed = "regressed",
    NoMaterialChange = "no_material_change",
    Inconclusive = "inconclusive",
    Incomparable = "incomparable",
});
labels!(MechanismVerdict {
    NotDeclared = "not_declared",
    Incomplete = "incomplete",
    ObservedAsPredicted = "observed_as_predicted",
    NotObservedAsPredicted = "not_observed_as_predicted",
});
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
    pub mode: Mode,
    pub scenario: Scenario,
    pub contract_digest: String,
    pub fixture_digest: String,
    pub source_before: String,
    pub source_after: Option<String>,
    pub environment: Environment,
    pub builds: BTreeMap<String, String>,
    pub raw_artifacts: BTreeMap<String, String>,
    pub effective_env: BTreeMap<String, String>,
    /// The executable is relative to the project root when it lies inside it.
    pub command: Vec<String>,
    pub trials: Vec<Trial>,
    pub warmups: Vec<Trial>,
    pub issues: Vec<String>,
    pub status: RunStatus,
    pub analysis: Analysis,
    /// What was measured and with which lens. Absent in archives of earlier lenses.
    #[serde(default)]
    pub origin: Option<Origin>,
    /// How the machine admitted the run. Absent when nothing guarded it.
    #[serde(default)]
    pub admission: Option<Admission>,
}
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Origin {
    pub target: String,
    pub panel: Option<String>,
    pub commit: Option<String>,
    /// `git` (the project's checkout) or `declared` (the operator said so).
    pub commit_source: Option<String>,
    /// Whether the checkout differed from the commit; unknown for a declared one.
    pub dirty: Option<bool>,
    /// SHA-256 of the lens executable; versions do not identify development builds.
    pub lens_build: Option<String>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Admission {
    pub lock_file: String,
    /// A measurement above this one in the process tree held the lock.
    pub lock_inherited: bool,
    pub lock_waited_ms: u64,
    pub quiet: bool,
    pub quiet_waited_ms: u64,
    /// Nonempty only when measuring on a busy machine was requested.
    pub busy_reasons: Vec<String>,
    pub readings_root: String,
    pub readings: BTreeMap<String, f64>,
    pub limits: Machine,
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
    pub status: TrialStatus,
    pub exit_code: Option<i32>,
    pub output_digest: Option<String>,
    pub validation: ValidationStatus,
    /// Raw evidence paths are relative to the run directory.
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
    /// Repeated observations of one quantity, such as latencies or memory readings,
    /// are never summed; other metrics of one name in a launch are additive.
    pub fn is_observation(&self) -> bool {
        self.collector.starts_with("resident_")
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
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub distributions: Vec<Distribution>,
}
/// All measured observations of one metric, pooled across launches.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Distribution {
    pub metric: String,
    pub unit: String,
    pub scope: String,
    pub collector: String,
    pub operation: Option<String>,
    pub trigger: Option<String>,
    pub size: u64,
    pub count: usize,
    pub min: f64,
    pub p50: f64,
    pub p90: f64,
    pub p95: f64,
    pub p99: f64,
    pub max: f64,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BudgetVerdict {
    pub budget: Budget,
    pub size: u64,
    pub status: BudgetStatus,
    pub observed_min: Option<f64>,
    pub observed_max: Option<f64>,
    /// The value a percentile budget was judged on.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observed_percentile: Option<f64>,
    pub observed_trials: usize,
    pub expected_trials: usize,
    pub reason: Option<String>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Finding {
    pub kind: FindingKind,
    pub severity: Severity,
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
    pub status: Verdict,
    pub issues: Vec<String>,
    pub metric: String,
    pub operation: Option<String>,
    pub trigger: Option<String>,
    pub direction: Direction,
    pub practical_change_percent: f64,
    pub points: Vec<ComparisonPoint>,
    pub mechanism_changes: Vec<MechanismChange>,
    pub pairing: String,
    /// The interval procedure; its coverage is nominal, not guaranteed.
    pub interval_method: String,
    pub hypothesis: String,
    pub mechanism_verdict: MechanismVerdict,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ComparisonPoint {
    pub size: u64,
    pub pairs: usize,
    pub unit: String,
    pub status: Verdict,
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
