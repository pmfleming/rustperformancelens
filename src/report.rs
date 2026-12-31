use crate::artifacts::{BudgetStatus, BudgetVerdict, Comparison, Run, ScalingPoint};
use anyhow::Result;
use std::{
    fmt::{Display, Write},
    fs,
    path::Path,
};

pub fn escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;")
}
fn page(title: &str, body: &str) -> String {
    format!(
        r##"<!doctype html><html lang="en"><head><meta charset="utf-8"><meta name="viewport" content="width=device-width,initial-scale=1"><title>{}</title><style>
:root{{color-scheme:dark light}}*{{box-sizing:border-box}}body{{font:15px/1.6 system-ui,sans-serif;margin:24px auto;padding:0 18px;max-width:1100px}}h1,h2,h3{{line-height:1.2}}h2{{margin-top:36px}}.muted,small{{opacity:.75}}table{{border-collapse:collapse;width:100%;font-size:13px}}th,td{{text-align:left;padding:9px;border-bottom:1px solid #78889a55;vertical-align:top}}.table{{overflow:auto}}.card{{border:1px solid #78889a55;border-radius:10px;padding:14px;margin:12px 0}}code,pre{{font-family:ui-monospace,monospace}}pre{{white-space:pre-wrap;overflow-wrap:anywhere}}a{{color:light-dark(#126a58,#82dfc5)}}.violation,.warning{{border-left:4px solid #dca648}}.grid{{display:grid;grid-template-columns:repeat(auto-fit,minmax(270px,1fr));gap:14px}}svg{{display:block;width:100%;height:auto}}input{{font:inherit;padding:8px;width:100%;margin:10px 0}}.bar{{fill:#599dbb}}.axis{{stroke:currentColor;opacity:.45}}.label{{fill:currentColor;font:12px system-ui}}@media print{{input{{display:none}}body{{max-width:none}}.card{{break-inside:avoid}}}}</style></head><body>{}<footer><hr><small>Rust Performance Lens {} · Measurements retain their scope. Unknown evidence is never zero. This report works offline.</small></footer></body></html>"##,
        escape(title),
        body,
        env!("CARGO_PKG_VERSION")
    )
}
/// Shortest round-trip decimal; unknown values are shown explicitly, never as zero.
fn number(value: Option<f64>) -> String {
    value.map_or_else(|| "unknown".into(), |v| v.to_string())
}
fn rounded(value: Option<f64>) -> String {
    number(value.map(|v| (v * 1000.0).round() / 1000.0))
}
fn interval(value: Option<[f64; 2]>) -> String {
    value.map_or_else(|| "unknown".into(), |[lo, hi]| format!("[{lo}, {hi}]"))
}
fn row<const N: usize>(cells: [&dyn Display; N]) -> String {
    let mut s = "<tr>".to_owned();
    for cell in cells {
        let _ = write!(s, "<td>{}</td>", escape(&cell.to_string()));
    }
    s.push_str("</tr>");
    s
}
fn table(headers: &str, rows: impl IntoIterator<Item = String>) -> String {
    let mut s = "<div class=\"table\"><table><thead><tr>".to_owned();
    for h in headers.split('|') {
        let _ = write!(s, "<th>{}</th>", escape(h));
    }
    s.push_str("</tr></thead><tbody>");
    for row in rows {
        s.push_str(&row);
    }
    s.push_str("</tbody></table></div>");
    s
}
/// What a verdict judged: the largest observation, or the declared percentile.
fn observed(v: &BudgetVerdict) -> String {
    let range = format!("{} … {}", number(v.observed_min), number(v.observed_max));
    match v.budget.percentile {
        Some(p) => format!("p{p} {} ({range})", number(v.observed_percentile)),
        None => range,
    }
}
/// Where a run came from and how the machine admitted it.
fn origin(run: &Run) -> String {
    let known = |v: &Option<String>| escape(v.as_deref().unwrap_or("unknown"));
    let mut s = String::new();
    if let Some(o) = &run.origin {
        let state = match o.dirty {
            Some(true) => " (checkout had other changes)",
            Some(false) => "",
            None => " (checkout state unknown)",
        };
        let _ = write!(
            s,
            "<p>Target: <strong>{}</strong> · Panel: {} · Commit: {}{state}</p>",
            escape(&o.target),
            escape(o.panel.as_deref().unwrap_or("untagged")),
            known(&o.commit)
        );
    }
    match &run.admission {
        None => s.push_str("<p>No machine lock or quiet wait guarded this run.</p>"),
        Some(a) if a.quiet => {
            let _ = write!(
                s,
                "<p>Admitted alone on a quiet machine after waiting {} ms.</p>",
                a.lock_waited_ms + a.quiet_waited_ms
            );
        }
        Some(a) => {
            let _ = write!(
                s,
                "<p class=\"card warning\">Measured on a busy machine as requested: {}</p>",
                escape(&a.busy_reasons.join(", "))
            );
        }
    }
    s
}
pub fn write_run(run: &Run, path: &Path) -> Result<()> {
    let endpoint = run.scenario.resident.as_ref().map_or_else(
        || run.scenario.endpoint.clone(),
        |r| {
            format!(
                "ready, then {} iterations of {} steps, then idle for {} ms",
                r.iterations,
                r.steps.len(),
                r.idle_window_ms
            )
        },
    );
    let mut body = format!(
        "<p class=\"muted\">Reproducible performance investigation</p><h1>{} / {}</h1><p>Variant: <strong>{}</strong> · Execution/evidence: <strong>{}</strong> · Mode: {}</p><p>Endpoint: {} · Work unit: {} · Cache condition: {}</p>",
        escape(&run.project),
        escape(&run.scenario_id),
        escape(&run.variant),
        run.status,
        run.mode,
        escape(&endpoint),
        escape(&run.scenario.work_unit),
        escape(&run.scenario.cache_state)
    );
    body.push_str(&origin(run));
    body.push_str("<div class=\"card\"><strong>Interpretation:</strong> native process timing includes any enabled semantic probe overhead. Process CPU, process-lifetime RSS, and I/O operation counts have different scopes. RSS can include the inherited pre-exec footprint; it does not isolate application allocations or a concurrent process-tree peak. Profile sample shares and coverage counts are separate diagnostics. A candidate is not a confirmed optimization.</div>");
    for issue in &run.issues {
        let _ = write!(body, "<p class=\"card warning\">{}</p>", escape(issue));
    }
    body.push_str("<h2>Budget verdicts</h2>");
    if run.analysis.budgets.is_empty() {
        body.push_str("<p>No budgets were declared. No performance budget pass is inferred.</p>");
    }
    body.push_str(&table(
        "Metric / operation / trigger|Size|Maximum|Observed range|Evidence|Verdict",
        run.analysis.budgets.iter().map(|v| {
            row([
                &format!(
                    "{} / {} / {}",
                    v.budget.metric,
                    v.budget.operation.as_deref().unwrap_or("all"),
                    v.budget.trigger.as_deref().unwrap_or("all")
                ),
                &v.size,
                &format!(
                    "{} {}{}",
                    v.budget.max,
                    v.budget.unit,
                    if v.budget.per_work_unit {
                        " / work unit"
                    } else {
                        ""
                    }
                ),
                &observed(v),
                &format!("{}/{} trials", v.observed_trials, v.expected_trials),
                &v.status,
            ])
        }),
    ));
    if !run.analysis.distributions.is_empty() {
        body.push_str("<h2>Observed distributions</h2><p class=\"muted\">Nearest-rank percentiles of every measured observation, pooled across launches. With few observations a high percentile is the maximum. Times end when the lens reads the target's signal. RSS counts shared pages once per process; PSS divides them.</p>");
        body.push_str(&table(
            "Metric|Unit / scope|Operation / trigger|Observations|min|p50|p90|p95|p99|max",
            run.analysis.distributions.iter().map(|d| {
                row([
                    &d.metric,
                    &format!("{} / {}", d.unit, d.scope),
                    &format!(
                        "{} / {}",
                        d.operation.as_deref().unwrap_or("target"),
                        d.trigger.as_deref().unwrap_or("all")
                    ),
                    &d.count,
                    &rounded(Some(d.min)),
                    &rounded(Some(d.p50)),
                    &rounded(Some(d.p90)),
                    &rounded(Some(d.p95)),
                    &rounded(Some(d.p99)),
                    &rounded(Some(d.max)),
                ])
            }),
        ));
    }
    body.push_str("<h2>Findings and next experiments</h2>");
    if run.analysis.findings.is_empty() {
        body.push_str("<p>No finding was established in this workload and available evidence. This is not a universal clean bill of performance.</p>");
    }
    for f in &run.analysis.findings {
        let _ = write!(
            body,
            "<article class=\"card {}\"><small>{} · {}</small><h3>{}</h3><p>{}</p><p><strong>Next experiment:</strong> {}</p><small>Trials: {}</small></article>",
            f.severity,
            f.severity,
            f.kind,
            escape(f.operation.as_deref().unwrap_or("scenario")),
            escape(&f.message),
            escape(&f.next_experiment),
            escape(&f.trial_ids.join(", "))
        );
    }
    body.push_str("<h2>Resource ledger</h2><p class=\"muted\">Per-unit medians are normalized within each trial. Inclusive phases can overlap; do not sum their costs or add unlike resource units. Missing rows mean unobserved metrics.</p>");
    body.push_str(&table(
        "Metric|Unit / scope / collector|Operation / trigger|Size|Median [min, max]|Per work unit|Coverage",
        run.analysis.ledger.iter().map(|r| {
            row([
                &r.metric,
                &format!("{} / {} / {}", r.unit, r.scope, r.collector),
                &format!(
                    "{} / {}",
                    r.operation.as_deref().unwrap_or("process"),
                    r.trigger.as_deref().unwrap_or("unknown")
                ),
                &r.size,
                &format!("{:.4} [{:.4}, {:.4}]", r.median, r.min, r.max),
                &format!("{:.6}", r.per_work_unit),
                &format!("{} trials; complete={}", r.observations, r.complete),
            ])
        }),
    ));
    body.push_str("<h2>Observed scaling</h2><p>Charts show observed launch medians with min/max ranges. These ranges are not confidence intervals or latency percentiles. Growth is descriptive within measured sizes.</p><div class=\"grid\">");
    for scale in &run.analysis.scaling {
        let _ = write!(
            body,
            "<article class=\"card\"><h3>{} / {}</h3><small>{} · {}</small>",
            escape(&scale.metric),
            escape(scale.operation.as_deref().unwrap_or("process")),
            escape(&scale.unit),
            escape(scale.trigger.as_deref().unwrap_or("all triggers"))
        );
        body.push_str(&scaling_chart(&scale.points, &scale.unit));
        for step in &scale.adjacent {
            let _ = write!(
                body,
                "<small>{} → {}: demand ratio {}; observed exponent {}</small><br>",
                step.from,
                step.to,
                rounded(step.demand_ratio),
                rounded(step.observed_exponent)
            );
        }
        body.push_str("</article>");
    }
    body.push_str("</div>");
    body.push_str("<h2>Raw launch evidence</h2>");
    body.push_str(&table(
        "Trial|Size / units|Execution|Validation|Probe complete|Issues",
        run.trials.iter().map(|t| {
            row([
                &t.id,
                &format!("{} / {}", t.size, t.work_units),
                &t.status,
                &t.validation,
                &t.probes_complete,
                &t.issues.join("; "),
            ])
        }),
    ));
    body.push_str("<h2>Provenance and replay</h2><p>Raw stdout, stderr, and probe streams are retained in each trial directory alongside this report; their recorded paths are relative to the run directory, and the executable is relative to the project root when it lies inside it. The source fingerprint covers Rust/Cargo inputs plus explicitly declared inputs; declare generated assets and fixtures explicitly. Archived evidence is content-bound, not authenticated.</p>");
    let _ = write!(
        body,
        "<pre>{}</pre>",
        escape(&serde_json::to_string_pretty(
            &serde_json::json!({"run_id":run.run_id,"command":run.command,"scenario":run.scenario,"source_before":run.source_before,"source_after":run.source_after,"fixture_digest":run.fixture_digest,"contract_digest":run.contract_digest,"builds":run.builds,"environment":run.environment})
        )?)
    );
    fs::write(path, page("Performance investigation", &body))?;
    Ok(())
}
fn scaling_chart(points: &[ScalingPoint], unit: &str) -> String {
    let height = points.len() * 36 + 35;
    let max = points
        .iter()
        .map(|p| p.max)
        .fold(0.0, f64::max)
        .max(f64::EPSILON);
    let mut s = format!(
        "<svg viewBox=\"0 0 520 {height}\" role=\"img\" aria-label=\"Observed demand by workload size, median bars and min-max whiskers\"><line class=\"axis\" x1=\"80\" x2=\"80\" y1=\"8\" y2=\"{}\"/>",
        height - 20
    );
    for (i, p) in points.iter().enumerate() {
        let y = i * 36 + 17;
        let width = p.median / max * 310.0;
        let xlow = 80.0 + p.min / max * 310.0;
        let xhigh = 80.0 + p.max / max * 310.0;
        let _ = write!(
            s,
            "<text class=\"label\" x=\"4\" y=\"{}\">{}</text><rect class=\"bar\" x=\"80\" y=\"{}\" width=\"{width}\" height=\"17\"/><line class=\"axis\" x1=\"{xlow}\" x2=\"{xhigh}\" y1=\"{}\" y2=\"{}\"/><text class=\"label\" x=\"400\" y=\"{}\">{:.3}</text>",
            y + 13,
            p.size,
            y,
            y + 8,
            y + 8,
            y + 13,
            p.median
        );
    }
    let _ = write!(
        s,
        "<text class=\"label\" x=\"80\" y=\"{}\">0 → {:.3} {}</text></svg>",
        height - 3,
        max,
        escape(unit)
    );
    s
}
pub fn write_comparison(c: &Comparison, path: &Path) -> Result<()> {
    let mut body = format!(
        "<h1>Performance comparison</h1><p><strong>{}</strong> · Metric: {} / {} / {} ({} is better) · Practical threshold: {}%</p><p>Baseline: {}<br>Candidate: {}</p><p class=\"muted\">Pairing: {}. Intervals are paired launch-level percentile bootstrap estimates at a <em>nominal</em> 95% level; actual coverage is lower for few launch pairs. Method: {}. Historical launch pairing does not establish randomized control.</p>",
        c.status,
        escape(&c.metric),
        escape(c.operation.as_deref().unwrap_or("all operations")),
        escape(c.trigger.as_deref().unwrap_or("all triggers")),
        c.direction.as_str(),
        c.practical_change_percent,
        escape(&c.baseline),
        escape(&c.candidate),
        escape(&c.pairing),
        escape(&c.interval_method)
    );
    for issue in &c.issues {
        let _ = write!(body, "<p class=\"card warning\">{}</p>", escape(issue));
    }
    body.push_str(&table(
        "Size|Pairs|Baseline mean|Candidate mean|Change %|Nominal 95% interval %|Verdict",
        c.points.iter().map(|p| {
            row([
                &p.size,
                &p.pairs,
                &format!("{} {}", number(p.baseline_mean), p.unit),
                &format!("{} {}", number(p.candidate_mean), p.unit),
                &number(p.change_percent),
                &interval(p.interval_percent),
                &p.status,
            ])
        }),
    ));
    let max = c
        .points
        .iter()
        .filter_map(|p| p.interval_percent)
        .flatten()
        .map(f64::abs)
        .fold(c.practical_change_percent.max(1.0), f64::max)
        * 1.15;
    let height = c.points.len() * 40 + 50;
    let mut chart = format!(
        "<svg viewBox=\"0 0 650 {height}\" role=\"img\" aria-label=\"Percent change by workload size with nominal 95 percent intervals; {} is better\"><line class=\"axis\" x1=\"340\" x2=\"340\" y1=\"10\" y2=\"{}\"/>",
        c.direction.as_str(),
        height - 25
    );
    for (i, p) in c.points.iter().enumerate() {
        let y = i * 40 + 25;
        let _ = write!(
            chart,
            "<text class=\"label\" x=\"4\" y=\"{y}\">size {}</text>",
            p.size
        );
        if let (Some(e), Some([lo, hi])) = (p.change_percent, p.interval_percent) {
            let x = |v: f64| 340.0 + v / max * 220.0;
            let _ = write!(
                chart,
                "<line class=\"axis\" x1=\"{}\" x2=\"{}\" y1=\"{y}\" y2=\"{y}\"/><circle class=\"bar\" cx=\"{}\" cy=\"{y}\" r=\"5\"/>",
                x(lo),
                x(hi),
                x(e)
            );
        }
    }
    let _ = write!(
        chart,
        "<text class=\"label\" x=\"110\" y=\"{}\">Lower value ← 0% → Higher value ({} is better)</text></svg>",
        height - 4,
        c.direction.as_str()
    );
    body.push_str(&chart);
    let _ = write!(
        body,
        "<p><strong>Hypothesis:</strong> {}<br><strong>Mechanism prediction:</strong> {}</p>",
        escape(&c.hypothesis),
        c.mechanism_verdict
    );
    body.push_str("<h2>Mechanism observations</h2><p>Changes below are descriptive. They do not establish removable work or net latency savings on their own.</p>");
    body.push_str(&table(
        "Metric|Operation / trigger|Size|Baseline median|Candidate median|Unit",
        c.mechanism_changes.iter().map(|m| {
            row([
                &m.metric,
                &format!(
                    "{} / {}",
                    m.operation.as_deref().unwrap_or("process"),
                    m.trigger.as_deref().unwrap_or("all")
                ),
                &m.size,
                &m.baseline_median,
                &m.candidate_median,
                &m.unit,
            ])
        }),
    ));
    fs::write(path, page("Performance comparison", &body))?;
    Ok(())
}

/// File references in `artifact` are relative to the directory holding `path`.
pub fn write_profile(artifact: &serde_json::Value, path: &Path) -> Result<()> {
    let dir = path.parent().unwrap_or(Path::new("."));
    let mut body = format!(
        "<h1>CPU profile</h1><p>Status: <strong>{}</strong></p><p>Whole-process diagnostic sample attribution; this is not a native latency measurement. Symbol coverage and lost-sample totals remain unknown unless verified from the retained capture.</p>",
        escape(artifact["status"].as_str().unwrap_or("unknown"))
    );
    for (key, title) in [
        (
            "symbol_report",
            "Sampled self/inclusive cost and source attribution",
        ),
        ("stderr", "Collector diagnostics"),
    ] {
        if let Some(file) = artifact[key].as_str()
            && let Ok(text) = fs::read_to_string(dir.join(file))
        {
            let _ = write!(body, "<h2>{title}</h2><pre>{}</pre>", escape(&text));
        }
    }
    let _ = write!(
        body,
        "<h2>Collector metadata</h2><pre>{}</pre>",
        escape(&serde_json::to_string_pretty(artifact)?)
    );
    fs::write(path, page("CPU profile", &body))?;
    Ok(())
}
/// A few lines for the terminal after a run.
pub fn summarize(run: &Run) -> String {
    let mut out = String::new();
    let name = |metric: &str, operation: &Option<String>, trigger: &Option<String>| {
        [Some(metric), operation.as_deref(), trigger.as_deref()]
            .into_iter()
            .flatten()
            .collect::<Vec<_>>()
            .join(" / ")
    };
    for d in &run.analysis.distributions {
        let _ = writeln!(
            out,
            "{}: p50 {:.3}, p95 {:.3}, max {:.3} {} ({} observations)",
            name(&d.metric, &d.operation, &d.trigger),
            d.p50,
            d.p95,
            d.max,
            d.unit,
            d.count
        );
    }
    for v in &run.analysis.budgets {
        let what = v
            .budget
            .percentile
            .map_or_else(|| "max".into(), |p| format!("p{p}"));
        let observed = v
            .observed_percentile
            .or(v.observed_max)
            .map_or_else(|| "unknown".into(), |v| format!("{v:.3}"));
        let _ = writeln!(
            out,
            "budget {} {what} {observed} of {} {}: {}",
            name(&v.budget.metric, &v.budget.operation, &v.budget.trigger),
            v.budget.max,
            v.budget.unit,
            match v.status {
                BudgetStatus::WithinBudget => "pass",
                BudgetStatus::Excess => "EXCEEDED",
                BudgetStatus::Incomplete => "INCOMPLETE",
            }
        );
    }
    out
}
