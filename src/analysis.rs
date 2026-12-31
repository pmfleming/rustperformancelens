use crate::{
    artifacts::{
        Analysis, BudgetStatus, BudgetVerdict, Comparison, ComparisonPoint, Distribution, Finding,
        FindingKind, LedgerRow, MechanismChange, MechanismVerdict, Metric, Mode, Run, RunStatus,
        Scaling, ScalingPoint, ScalingStep, Severity, Trial, TrialStatus, ValidationStatus,
        Verdict,
    },
    config::{Budget, Direction, Validation},
    statistics,
};
use anyhow::Result;
use std::collections::{BTreeMap, BTreeSet};

type ComparisonResult<T> = std::result::Result<T, String>;
type Provenance<'a> = (&'a str, &'a str, &'a str);

type Identity<'a> = (
    &'a str,
    &'a str,
    &'a str,
    &'a str,
    Option<&'a str>,
    Option<&'a str>,
    u64,
);
fn metric_key(m: &Metric, size: u64) -> Identity<'_> {
    (
        &m.name,
        &m.unit,
        &m.scope,
        &m.collector,
        m.operation.as_deref(),
        m.trigger.as_deref(),
        size,
    )
}
fn row_key(r: &LedgerRow) -> Identity<'_> {
    (
        &r.metric,
        &r.unit,
        &r.scope,
        &r.collector,
        r.operation.as_deref(),
        r.trigger.as_deref(),
        r.size,
    )
}
fn completed(t: &Trial) -> bool {
    t.status == TrialStatus::Completed
}
fn ready(run: &Run) -> bool {
    run.status == RunStatus::Completed
        && run.issues.is_empty()
        && run.source_after.as_ref() == Some(&run.source_before)
        && complete_plan(run)
}
fn complete_plan(run: &Run) -> bool {
    let sizes: BTreeSet<_> = run.scenario.sizes.iter().copied().collect();
    if sizes.is_empty()
        || sizes.contains(&0)
        || sizes.len() != run.scenario.sizes.len()
        || run.scenario.launches == 0
    {
        return false;
    }
    let valid = |trials: &[Trial], launches: usize| {
        let mut identities = BTreeSet::new();
        trials.len() == sizes.len().saturating_mul(launches)
            && trials.iter().all(|t| {
                sizes.contains(&t.size)
                    && t.launch < launches
                    && identities.insert((t.size, t.launch))
                    && completed(t)
                    && t.issues.is_empty()
                    && t.work_units.is_finite()
                    && t.work_units > 0.0
                    && t.work_units == run.scenario.units(t.size)
                    && t.validation != ValidationStatus::Failed
                    && (run.scenario.validation == Validation::None || t.output_digest.is_some())
                    && (!(run.scenario.require_probes
                        || run.scenario.validation == Validation::Probe
                        || run.mode == Mode::Probe)
                        || t.probes_complete)
                    && t.metrics
                        .iter()
                        .all(|m| m.value.is_finite() && m.value >= 0.0)
            })
    };
    valid(&run.trials, run.scenario.launches) && valid(&run.warmups, run.scenario.warmups)
}

pub fn select_metric(
    t: &Trial,
    name: &str,
    unit: Option<&str>,
    operation: Option<&str>,
    trigger: Option<&str>,
) -> Option<(f64, String)> {
    observed_metric(t, name, unit, operation, trigger)
        .map(|(value, (unit, _, _))| (value, unit.into()))
}
fn observed_metric<'a>(
    t: &'a Trial,
    name: &str,
    unit: Option<&str>,
    operation: Option<&str>,
    trigger: Option<&str>,
) -> Option<(f64, Provenance<'a>)> {
    let matching = matching_metrics(t, name, unit, operation, trigger)?;
    let first = matching[0];
    let value = launch_value(matching.iter().map(|m| (*m, m.value)))?;
    Some((value, (&first.unit, &first.scope, &first.collector)))
}
/// The metrics a name selects in one launch, when they share one meaning.
fn matching_metrics<'a>(
    t: &'a Trial,
    name: &str,
    unit: Option<&str>,
    operation: Option<&str>,
    trigger: Option<&str>,
) -> Option<Vec<&'a Metric>> {
    let matching: Vec<_> = t
        .metrics
        .iter()
        .filter(|m| {
            m.name == name
                && unit.is_none_or(|u| m.unit == u)
                && operation.is_none_or(|o| m.operation.as_deref() == Some(o))
                && trigger.is_none_or(|v| m.trigger.as_deref() == Some(v))
        })
        .collect();
    let first = matching.first()?;
    matching
        .iter()
        .all(|m| {
            m.unit == first.unit
                && m.scope == first.scope
                && m.collector == first.collector
                && m.value.is_finite()
                && m.value >= 0.0
        })
        .then_some(matching)
}
/// One launch's value: the sum of additive metrics, the median of observations.
fn launch_value<'a>(metrics: impl Iterator<Item = (&'a Metric, f64)>) -> Option<f64> {
    let mut observed = false;
    let values: Vec<_> = metrics
        .map(|(m, value)| {
            observed |= m.is_observation();
            value
        })
        .collect();
    let value = if observed {
        statistics::median(&values)
    } else {
        values.iter().sum()
    };
    value.is_finite().then_some(value)
}
/// What a budget judges in one launch: each observation, or the one additive total.
fn budget_values(t: &Trial, b: &Budget) -> Option<Vec<f64>> {
    let matching = matching_metrics(
        t,
        &b.metric,
        Some(&b.unit),
        b.operation.as_deref(),
        b.trigger.as_deref(),
    )?;
    if !matching[0].is_observation() {
        return Some(vec![budget_value(t, b)?]);
    }
    let units = if b.per_work_unit { t.work_units } else { 1.0 };
    Some(matching.iter().map(|m| m.value / units).collect())
}
fn budget_value(t: &Trial, b: &Budget) -> Option<f64> {
    let (v, _) = observed_metric(
        t,
        &b.metric,
        Some(&b.unit),
        b.operation.as_deref(),
        b.trigger.as_deref(),
    )?;
    let value = if b.per_work_unit { v / t.work_units } else { v };
    value.is_finite().then_some(value)
}
fn budget_verdict(run: &Run, budget: &Budget, size: u64, ready: bool) -> BudgetVerdict {
    let trials: Vec<_> = run.trials.iter().filter(|t| t.size == size).collect();
    let values: Vec<_> = trials
        .iter()
        .filter(|t| completed(t))
        .filter_map(|t| budget_values(t, budget))
        .collect();
    let launches: BTreeSet<_> = trials.iter().map(|t| t.launch).collect();
    let complete = ready
        && values.len() == run.scenario.launches
        && launches.len() == run.scenario.launches
        && trials.len() == values.len();
    let pooled: Vec<_> = values.concat();
    let max = pooled.iter().copied().reduce(f64::max);
    let percentile = budget
        .percentile
        .filter(|_| !pooled.is_empty())
        .map(|p| statistics::percentile(&pooled, p));
    let status = match (complete, percentile.or(max)) {
        (false, _) => BudgetStatus::Incomplete,
        (true, Some(v)) if v > budget.max => BudgetStatus::Excess,
        _ => BudgetStatus::WithinBudget,
    };
    BudgetVerdict {
        budget: budget.clone(),
        size,
        status,
        observed_min: pooled.iter().copied().reduce(f64::min),
        observed_max: max,
        observed_percentile: percentile,
        observed_trials: values.len(),
        expected_trials: run.scenario.launches,
        reason: (!complete).then(|| {
            "missing/incompatible metric, failed launch, changed inputs, or incomplete run".into()
        }),
    }
}
fn finding(
    kind: FindingKind,
    severity: Severity,
    operation: Option<&str>,
    message: String,
    next: &str,
    ids: Vec<String>,
) -> Finding {
    Finding {
        kind,
        severity,
        operation: operation.map(str::to_owned),
        message,
        next_experiment: next.into(),
        trial_ids: ids,
    }
}
fn budget_finding(run: &Run, v: &BudgetVerdict) -> Finding {
    let b = &v.budget;
    let ids = run
        .trials
        .iter()
        .filter(|t| {
            t.size == v.size && budget_values(t, b).is_some_and(|v| v.iter().any(|x| *x > b.max))
        })
        .map(|t| t.id.clone())
        .collect();
    finding(
        FindingKind::BudgetExcess,
        Severity::Violation,
        b.operation.as_deref(),
        format!(
            "{}{} at size {} exceeds declared max {} {}{}",
            b.percentile.map_or_else(String::new, |p| format!("p{p} ")),
            b.metric,
            v.size,
            b.max,
            b.unit,
            if b.per_work_unit {
                " per work unit"
            } else {
                ""
            }
        ),
        "Inspect triggering operations and test a single change preserving correctness, freshness, and completion.",
        ids,
    )
}
#[derive(Default)]
struct ReuseEvidence<'a> {
    conflict_trials: Vec<&'a str>,
    candidate_trials: Vec<&'a str>,
    min_repeats: u64,
    max_repeats: u64,
}
/// One finding per operation across all completed launches, rather than one per trial.
fn reuse_findings(run: &Run) -> Vec<Finding> {
    let mut operations: BTreeMap<&str, ReuseEvidence<'_>> = BTreeMap::new();
    for t in run.trials.iter().filter(|t| completed(t)) {
        let mut per_trial: BTreeMap<&str, (u64, u64)> = BTreeMap::new();
        for c in &t.computations {
            let entry = per_trial.entry(&c.operation).or_default();
            entry.0 += c.conflicts;
            entry.1 += c.eligible_repeats;
        }
        for (operation, (conflicts, repeats)) in per_trial {
            let evidence = operations.entry(operation).or_default();
            if conflicts > 0 {
                evidence.conflict_trials.push(&t.id);
            } else if repeats > 0 {
                if evidence.candidate_trials.is_empty() {
                    evidence.min_repeats = repeats;
                }
                evidence.min_repeats = evidence.min_repeats.min(repeats);
                evidence.max_repeats = evidence.max_repeats.max(repeats);
                evidence.candidate_trials.push(&t.id);
            }
        }
    }
    let ids = |trials: &[&str]| trials.iter().map(|&id| id.to_owned()).collect();
    operations
        .into_iter()
        .filter_map(|(operation, e)| {
            if !e.conflict_trials.is_empty() {
                Some(finding(
                    FindingKind::ReuseConflict,
                    Severity::Warning,
                    Some(operation),
                    format!(
                        "Identical key/dependency version produced different results in {} launch(es); reuse is unsafe under this identity.",
                        e.conflict_trials.len()
                    ),
                    "Identify hidden state or nondeterminism and correct dependency/invalidation keys before caching.",
                    ids(&e.conflict_trials),
                ))
            } else if !e.candidate_trials.is_empty() {
                let repeats = if e.min_repeats == e.max_repeats {
                    e.min_repeats.to_string()
                } else {
                    format!("{}–{}", e.min_repeats, e.max_repeats)
                };
                Some(finding(
                    FindingKind::ReuseCandidate,
                    Severity::Hypothesis,
                    Some(operation),
                    format!(
                        "{repeats} repeated computations per launch, across {} launch(es), have matching key, dependency version and result, with declared reuse eligibility",
                        e.candidate_trials.len()
                    ),
                    "Test bounded memoization or narrower recomputation; validate invalidation, native effect and retained memory. Candidate sets can overlap frequency findings; do not sum savings.",
                    ids(&e.candidate_trials),
                ))
            } else {
                None
            }
        })
        .collect()
}
fn ledger(run: &Run, ready: bool) -> Vec<LedgerRow> {
    let mut groups: BTreeMap<Identity<'_>, BTreeMap<usize, (f64, f64)>> = BTreeMap::new();
    for t in run.trials.iter().filter(|t| completed(t)) {
        let mut metrics: BTreeMap<Identity<'_>, Vec<&Metric>> = BTreeMap::new();
        for m in &t.metrics {
            metrics.entry(metric_key(m, t.size)).or_default().push(m);
        }
        for (k, v) in metrics {
            // A nonfinite total still reaches the finiteness check below.
            let v = launch_value(v.into_iter().map(|m| (m, m.value))).unwrap_or(f64::NAN);
            groups
                .entry(k)
                .or_default()
                .insert(t.launch, (v, t.work_units));
        }
    }
    groups
        .into_iter()
        .filter_map(
            |((metric, unit, scope, collector, operation, trigger, size), values)| {
                let raw: Vec<_> = values.values().map(|(v, _)| *v).collect();
                let normalized: Vec<_> = values.values().map(|(v, u)| v / u).collect();
                if raw.iter().chain(&normalized).any(|v| !v.is_finite()) {
                    return None;
                }
                Some(LedgerRow {
                    metric: metric.into(),
                    unit: unit.into(),
                    scope: scope.into(),
                    collector: collector.into(),
                    operation: operation.map(str::to_owned),
                    trigger: trigger.map(str::to_owned),
                    size,
                    median: statistics::median(&raw),
                    min: raw.iter().copied().reduce(f64::min)?,
                    max: raw.iter().copied().reduce(f64::max)?,
                    per_work_unit: statistics::median(&normalized),
                    observations: raw.len(),
                    complete: ready && raw.len() == run.scenario.launches,
                })
            },
        )
        .collect()
}
/// Percentiles of each metric over all measured launches: of every observation where a
/// launch observes it repeatedly, and of the launch totals where it is additive.
pub fn distributions(run: &Run) -> Vec<Distribution> {
    let mut groups: BTreeMap<Identity<'_>, Vec<f64>> = BTreeMap::new();
    for t in run.trials.iter().filter(|t| completed(t)) {
        let mut additive: BTreeMap<Identity<'_>, f64> = BTreeMap::new();
        for m in &t.metrics {
            let key = metric_key(m, t.size);
            if m.is_observation() {
                groups.entry(key).or_default().push(m.value);
            } else {
                *additive.entry(key).or_default() += m.value;
            }
        }
        for (key, total) in additive {
            groups.entry(key).or_default().push(total);
        }
    }
    groups
        .into_iter()
        .filter(|(_, values)| values.iter().all(|v| v.is_finite()))
        .map(
            |((metric, unit, scope, collector, operation, trigger, size), values)| {
                let at = |p| statistics::percentile(&values, p);
                Distribution {
                    metric: metric.into(),
                    unit: unit.into(),
                    scope: scope.into(),
                    collector: collector.into(),
                    operation: operation.map(str::to_owned),
                    trigger: trigger.map(str::to_owned),
                    size,
                    count: values.len(),
                    min: values.iter().copied().fold(f64::INFINITY, f64::min),
                    p50: at(50.0),
                    p90: at(90.0),
                    p95: at(95.0),
                    p99: at(99.0),
                    max: at(100.0),
                }
            },
        )
        .collect()
}
fn scaling_step(pair: &[&LedgerRow]) -> ScalingStep {
    let (a, b) = (pair[0], pair[1]);
    let ratio = b.size as f64 / a.size as f64;
    let demand = (a.median > 0.0)
        .then(|| b.median / a.median)
        .filter(|v| v.is_finite());
    ScalingStep {
        from: a.size,
        to: b.size,
        workload_ratio: ratio,
        demand_ratio: demand,
        observed_exponent: demand
            .filter(|v| *v > 0.0 && ratio > 1.0)
            .map(|v| v.ln() / ratio.ln())
            .filter(|v| v.is_finite()),
    }
}
fn scaling(ledger: &[LedgerRow]) -> Vec<Scaling> {
    let mut groups: BTreeMap<_, Vec<&LedgerRow>> = BTreeMap::new();
    for r in ledger.iter().filter(|r| r.complete) {
        groups
            .entry((&r.metric, &r.unit, &r.operation, &r.trigger))
            .or_default()
            .push(r);
    }
    groups
        .into_values()
        .filter_map(|mut rows| {
            rows.sort_by_key(|r| r.size);
            let first = rows[0];
            if rows.len() < 2
                || rows
                    .iter()
                    .any(|r| r.scope != first.scope || r.collector != first.collector)
            {
                return None;
            }
            Some(Scaling {
                metric: first.metric.clone(),
                unit: first.unit.clone(),
                operation: first.operation.clone(),
                trigger: first.trigger.clone(),
                points: rows
                    .iter()
                    .map(|r| ScalingPoint {
                        size: r.size,
                        median: r.median,
                        min: r.min,
                        max: r.max,
                        trials: r.observations,
                    })
                    .collect(),
                adjacent: rows.windows(2).map(scaling_step).collect(),
            })
        })
        .collect()
}
pub fn analyze(run: &Run) -> Analysis {
    let ready = ready(run);
    let budgets: Vec<_> = run
        .scenario
        .budgets
        .iter()
        .flat_map(|b| {
            run.scenario
                .sizes
                .iter()
                .map(move |size| budget_verdict(run, b, *size, ready))
        })
        .collect();
    let mut findings: Vec<_> = budgets
        .iter()
        .filter(|v| v.status == BudgetStatus::Excess)
        .map(|v| budget_finding(run, v))
        .collect();
    findings.extend(reuse_findings(run));
    let ledger = ledger(run, ready);
    let scaling = scaling(&ledger);
    for s in scaling.iter().filter(|s| {
        s.adjacent
            .iter()
            .any(|p| p.observed_exponent.is_some_and(|e| e > 1.2))
    }) {
        findings.push(finding(FindingKind::ScalingCandidate,Severity::Hypothesis,s.operation.as_deref(),format!("{} shows superlinear growth over at least one observed size step; this does not prove complexity or unnecessary work",s.metric),"Inspect the growing phase/loop, vary distributions, and compare an algorithm or representation change with equivalent output.",run.trials.iter().map(|t|t.id.clone()).collect()));
    }
    Analysis {
        budgets,
        findings,
        scaling,
        ledger,
        distributions: if run.scenario.resident.is_some() {
            distributions(run)
        } else {
            vec![]
        },
    }
}
pub fn gate(run: &Run) -> bool {
    ready(run)
        && run.scenario.budgets.iter().all(|b| {
            run.scenario.sizes.iter().all(|size| {
                budget_verdict(run, b, *size, true).status == BudgetStatus::WithinBudget
            })
        })
}
fn compatibility(a: &Run, b: &Run) -> Vec<String> {
    [
        (
            a.generator_version == b.generator_version,
            "generator version mismatch",
        ),
        (
            ready(a) && ready(b),
            "runs must be complete, inputs stable and issues resolved",
        ),
        (
            a.mode == b.mode && matches!(a.mode, Mode::Native | Mode::Probe),
            "run modes differ or are diagnostic-only",
        ),
        (
            a.project == b.project && a.scenario_id == b.scenario_id,
            "project/scenario mismatch",
        ),
        (
            a.contract_digest == b.contract_digest,
            "scenario contract mismatch",
        ),
        (
            a.fixture_digest == b.fixture_digest,
            "fixture digest mismatch",
        ),
        (
            a.environment == b.environment,
            "machine, toolchain or build environment mismatch",
        ),
        (
            a.scenario.validation != Validation::None && b.scenario.validation != Validation::None,
            "output equivalence validation was not configured",
        ),
    ]
    .into_iter()
    .filter(|(ok, _)| !*ok)
    .map(|(_, reason)| reason.into())
    .collect()
}
fn launch_pairs<'a>(
    a: &'a Run,
    b: &'a Run,
    size: u64,
) -> ComparisonResult<Vec<(&'a Trial, &'a Trial)>> {
    let index = |r: &'a Run| -> ComparisonResult<BTreeMap<usize, &'a Trial>> {
        let mut map = BTreeMap::new();
        for t in r.trials.iter().filter(|t| t.size == size) {
            if t.launch >= r.scenario.launches || map.insert(t.launch, t).is_some() {
                return Err("duplicate or out-of-range launch identity".into());
            }
        }
        if map.len() != r.scenario.launches {
            return Err("planned pair coverage mismatch".into());
        }
        Ok(map)
    };
    let at = index(a)?;
    let bt = index(b)?;
    if at.keys().ne(bt.keys()) {
        return Err("planned pair coverage mismatch".into());
    }
    Ok(at.into_iter().map(|(launch, t)| (t, bt[&launch])).collect())
}
fn pair_values<'a>(
    t: &'a Trial,
    u: &'a Trial,
    run: &Run,
) -> ComparisonResult<(f64, f64, Provenance<'a>)> {
    if !completed(t)
        || !completed(u)
        || t.validation == ValidationStatus::Failed
        || u.validation == ValidationStatus::Failed
    {
        return Err("invalid launch in comparison".into());
    }
    if t.output_digest.is_none() || t.output_digest != u.output_digest {
        return Err("output mismatch or missing validation".into());
    }
    let s = &run.scenario;
    let objective = |trial| {
        observed_metric(
            trial,
            &s.objective,
            None,
            s.objective_operation.as_deref(),
            s.objective_trigger.as_deref(),
        )
    };
    match (objective(t), objective(u)) {
        (Some((x, xu)), Some((y, yu))) if xu == yu => Ok((x, y, xu)),
        _ => Err("missing or incompatible objective metric".into()),
    }
}
/// Classify an interval of percent change. For a higher-is-better objective the
/// interval is mirrored so that "improved" always means movement in the declared
/// direction beyond the practical threshold.
fn verdict(interval: Option<[f64; 2]>, threshold: f64, direction: Direction) -> Verdict {
    let Some([lo, hi]) = interval else {
        return Verdict::Inconclusive;
    };
    let (lo, hi) = match direction {
        Direction::Lower => (lo, hi),
        Direction::Higher => (-hi, -lo),
    };
    if hi < -threshold {
        Verdict::Improved
    } else if lo > threshold {
        Verdict::Regressed
    } else if lo >= -threshold && hi <= threshold {
        Verdict::NoMaterialChange
    } else {
        Verdict::Inconclusive
    }
}
fn compare_size(a: &Run, b: &Run, size: u64) -> ComparisonResult<ComparisonPoint> {
    let pairs = launch_pairs(a, b, size)?;
    let values: Vec<_> = pairs
        .iter()
        .map(|(t, u)| pair_values(t, u, a))
        .collect::<ComparisonResult<_>>()?;
    let provenance = values.first().map(|v| v.2).unwrap_or(("", "", ""));
    if values.iter().any(|v| v.2 != provenance) {
        return Err("objective units, scope or collector varied across launches".into());
    }
    let digests: BTreeSet<_> = pairs
        .iter()
        .map(|(t, _)| t.output_digest.as_deref())
        .collect();
    if digests.len() != 1 {
        return Err("output varied across repeated launches".into());
    }
    let av: Vec<_> = values.iter().map(|v| v.0).collect();
    let bv: Vec<_> = values.iter().map(|v| v.1).collect();
    let estimate = statistics::paired_interval(&av, &bv);
    Ok(ComparisonPoint {
        size,
        pairs: av.len(),
        unit: provenance.0.into(),
        status: verdict(
            estimate.map(|v| v.1),
            a.scenario.practical_change_percent,
            a.scenario.objective_direction,
        ),
        baseline_mean: (!av.is_empty()).then(|| statistics::mean(&av)),
        candidate_mean: (!bv.is_empty()).then(|| statistics::mean(&bv)),
        change_percent: estimate.map(|v| v.0),
        interval_percent: estimate.map(|v| v.1),
        confidence_level: 0.95,
    })
}
fn mechanism_changes(a: &Run, b: &Run) -> Vec<MechanismChange> {
    let candidate: BTreeMap<_, _> = b
        .analysis
        .ledger
        .iter()
        .filter(|r| r.complete)
        .map(|r| (row_key(r), r))
        .collect();
    a.analysis
        .ledger
        .iter()
        .filter(|r| r.complete)
        .filter_map(|x| {
            let y = candidate.get(&row_key(x))?;
            Some(MechanismChange {
                metric: x.metric.clone(),
                unit: x.unit.clone(),
                operation: x.operation.clone(),
                trigger: x.trigger.clone(),
                size: x.size,
                baseline_median: x.median,
                candidate_median: y.median,
            })
        })
        .collect()
}
fn mechanism_verdict(run: &Run) -> MechanismVerdict {
    let Some(b) = &run.scenario.mechanism_expectation else {
        return MechanismVerdict::NotDeclared;
    };
    let values: Option<Vec<_>> = run.trials.iter().map(|t| budget_value(t, b)).collect();
    match values {
        None => MechanismVerdict::Incomplete,
        Some(v) if v.iter().all(|x| *x <= b.max) => MechanismVerdict::ObservedAsPredicted,
        _ => MechanismVerdict::NotObservedAsPredicted,
    }
}
fn overall(points: &[ComparisonPoint]) -> Verdict {
    [Verdict::Regressed, Verdict::Inconclusive, Verdict::Improved]
        .into_iter()
        .find(|s| points.iter().any(|p| p.status == *s))
        .unwrap_or(if points.is_empty() {
            Verdict::Inconclusive
        } else {
            Verdict::NoMaterialChange
        })
}
pub fn compare(a: &Run, b: &Run) -> Result<Comparison> {
    let mut out = Comparison {
        schema_version: 1,
        baseline: a.run_id.clone(),
        candidate: b.run_id.clone(),
        status: Verdict::Incomparable,
        issues: compatibility(a, b),
        metric: a.scenario.objective.clone(),
        operation: a.scenario.objective_operation.clone(),
        trigger: a.scenario.objective_trigger.clone(),
        direction: a.scenario.objective_direction,
        practical_change_percent: a.scenario.practical_change_percent,
        points: vec![],
        mechanism_changes: vec![],
        pairing: "historical_launch_index_pairs_not_randomized".into(),
        interval_method: statistics::INTERVAL_METHOD.into(),
        hypothesis: a.scenario.hypothesis.clone(),
        mechanism_verdict: MechanismVerdict::NotDeclared,
    };
    if !out.issues.is_empty() {
        return Ok(out);
    }
    for size in &a.scenario.sizes {
        match compare_size(a, b, *size) {
            Ok(p) => out.points.push(p),
            Err(e) => out.issues.push(format!("size {size}: {e}")),
        }
    }
    if out.issues.is_empty() {
        out.mechanism_changes = mechanism_changes(a, b);
        out.mechanism_verdict = mechanism_verdict(b);
        out.status = overall(&out.points);
    }
    Ok(out)
}
