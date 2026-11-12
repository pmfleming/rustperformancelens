//! Imports retain backend identities and are never certified as fresh native runs.
use crate::evidence;
use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};
use std::{collections::BTreeMap, fs, path::Path};
use walkdir::WalkDir;

pub fn ingest(kind: &str, input: &Path) -> Result<Value> {
    let data = match kind {
        "criterion" => criterion(input)?,
        "coverage" => coverage(input)?,
        "folded" => folded(input)?,
        _ => bail!("unsupported importer {kind}"),
    };
    Ok(
        json!({"schema_version":1,"kind":kind,"status":"imported_unverified","input":input.canonicalize()?,"collected_unix_ms":null,"imported_unix_ms":evidence::unix_ms(),"native_run_eligible":false,"limitations":["Import time is not collection time.","No scenario, source, executable or completion identity is inferred.","Imported diagnostics cannot satisfy native scenario gates."],"data":data}),
    )
}
fn number(v: &Value) -> Result<f64> {
    let x = v.as_f64().context("missing numeric estimate")?;
    ensure!(x.is_finite() && x >= 0.0, "invalid numeric estimate");
    Ok(x)
}
fn criterion(input: &Path) -> Result<Value> {
    ensure!(input.is_dir(), "Criterion input must be a run directory");
    let mut rows = Vec::new();
    for entry in WalkDir::new(input).follow_links(false) {
        let e = entry?;
        if e.file_name() != "estimates.json"
            || e.path()
                .parent()
                .and_then(Path::file_name)
                .and_then(|s| s.to_str())
                != Some("new")
        {
            continue;
        }
        let v: Value = evidence::read_json(e.path())?;
        let mean = &v["mean"];
        let point = number(&mean["point_estimate"])?;
        let low = number(&mean["confidence_interval"]["lower_bound"])?;
        let high = number(&mean["confidence_interval"]["upper_bound"])?;
        ensure!(
            low <= point && point <= high,
            "invalid Criterion estimate interval"
        );
        let confidence = number(&mean["confidence_interval"]["confidence_level"])?;
        ensure!(
            confidence > 0.0 && confidence < 1.0,
            "invalid confidence level"
        );
        let root = e
            .path()
            .parent()
            .and_then(Path::parent)
            .context("benchmark parent")?;
        let id = root.strip_prefix(input)?.to_string_lossy().into_owned();
        rows.push(json!({"id":id,"metric":"mean_iteration_estimate","unit":"ns","point_estimate":point,"confidence_interval":[low,high],"confidence_level":confidence,"source_sha256":evidence::hash_file(e.path())?,"latency_percentiles":null,"raw":v}));
    }
    rows.sort_by(|a, b| a["id"].as_str().cmp(&b["id"].as_str()));
    ensure!(
        !rows.is_empty(),
        "no Criterion new/estimates.json files found"
    );
    Ok(
        json!({"rows":rows,"scope":"batched_iteration_estimates_not_request_tails","expected_inventory":null}),
    )
}
fn coverage(input: &Path) -> Result<Value> {
    let v: Value = evidence::read_json(input)?;
    ensure!(
        v["type"] == "llvm.coverage.json.export",
        "not an llvm-cov JSON export"
    );
    let version = v["version"].as_str().context("missing coverage version")?;
    ensure!(
        ["2.0.0", "3.0.0", "3.1.0"].contains(&version),
        "unsupported LLVM coverage export version {version}"
    );
    let datasets = v["data"].as_array().context("missing coverage data")?;
    let mut functions = Vec::new();
    for (dataset, d) in datasets.iter().enumerate() {
        for f in d["functions"]
            .as_array()
            .context("missing function records; summary-only exports cannot provide counts")?
        {
            ensure!(
                f["count"].as_u64().is_some() && f["name"].is_string() && f["filenames"].is_array(),
                "invalid function identity/count"
            );
            let names = f["filenames"].as_array().context("missing filenames")?;
            let mut regions = Vec::new();
            for region in f["regions"].as_array().context("missing regions")? {
                let r = region.as_array().context("region must be an array")?;
                ensure!(
                    r.len() == 8 && r.iter().all(|x| x.as_u64().is_some()),
                    "unsupported region layout"
                );
                let file = r[5].as_u64().context("file ID")? as usize;
                ensure!(file < names.len(), "region file index out of range");
                ensure!(
                    (r[0].as_u64(), r[1].as_u64()) <= (r[2].as_u64(), r[3].as_u64()),
                    "invalid source span"
                );
                regions.push(json!({"file":names[file],"line_start":r[0],"column_start":r[1],"line_end":r[2],"column_end":r[3],"execution_count":r[4],"file_id":r[5],"expanded_file_id":r[6],"region_kind":r[7]}));
            }
            functions.push(json!({"dataset":dataset,"name":f["name"],"execution_count":f["count"],"filenames":names,"regions":regions,"branches":f.get("branches"),"raw":f}));
        }
    }
    ensure!(!functions.is_empty(), "no function-level coverage records");
    Ok(
        json!({"backend_version":version,"input_sha256":evidence::hash_file(input)?,"functions":functions,"caller_edges":null,"loop_mapping":"unqualified","scope":"coverage_functions_and_regions_not_semantic_invocations"}),
    )
}
fn folded(input: &Path) -> Result<Value> {
    let text = fs::read_to_string(input)?;
    let mut own: BTreeMap<String, u64> = BTreeMap::new();
    let mut inclusive: BTreeMap<String, u64> = BTreeMap::new();
    let mut total = 0u64;
    for (index, line) in text.lines().enumerate() {
        if line.trim().is_empty() {
            continue;
        }
        let (stack, count) = line
            .rsplit_once(' ')
            .with_context(|| format!("invalid folded line {}", index + 1))?;
        let count = count
            .parse::<u64>()
            .context("folded weight must be an unsigned integer")?;
        ensure!(count > 0 && !stack.is_empty(), "empty stack or zero weight");
        total = total.checked_add(count).context("sample weight overflow")?;
        let frames: Vec<_> = stack.split(';').collect();
        ensure!(frames.iter().all(|s| !s.is_empty()), "empty frame");
        let leaf = frames.last().context("empty stack")?.to_string();
        let x = own.entry(leaf).or_default();
        *x = x.checked_add(count).context("weight overflow")?;
        // A recursive symbol contributes once to a symbol-level inclusive share.
        let frames: std::collections::BTreeSet<_> = frames.into_iter().collect();
        for frame in frames {
            let n = inclusive.entry(frame.into()).or_default();
            *n = n.checked_add(count).context("weight overflow")?;
        }
    }
    ensure!(total > 0, "no folded samples");
    let rows:Vec<_>=inclusive.into_iter().map(|(symbol,count)|json!({"symbol":symbol,"inclusive_weight":count,"self_weight":own.get(&symbol).copied().unwrap_or(0),"inclusive_percent":count as f64/total as f64*100.0,"source_location":null})).collect();
    Ok(
        json!({"total_weight":total,"unit":"imported_weight","rows":rows,"input_sha256":evidence::hash_file(input)?,"lost_samples":null,"event":null,"scope":"folded_stack_weights_not_call_counts"}),
    )
}
