use anyhow::Result;
use rust_performance_lens::{imports, statistics};
use serde_json::json;
use std::fs;
#[test]
fn coverage_preserves_distinct_regions_and_instantiation_identity() -> Result<()> {
    let d = tempfile::tempdir()?;
    let p = d.path().join("coverage.json");
    fs::write(
        &p,
        serde_json::to_vec(
            &json!({"type":"llvm.coverage.json.export","version":"2.0.0","data":[{"functions":[{"name":"generic<u32>","count":4,"filenames":["lib.rs"],"regions":[[1,1,1,8,4,0,0,0],[1,9,1,20,2,0,0,0]]},{"name":"generic<u64>","count":7,"filenames":["lib.rs"],"regions":[[1,1,1,20,7,0,0,0]]}]}]}),
        )?,
    )?;
    let v = imports::ingest("coverage", &p)?;
    assert_eq!(v["status"], "imported_unverified");
    assert_eq!(v["native_run_eligible"], false);
    assert_eq!(
        v["data"]["functions"][0]["regions"][1]["execution_count"],
        2
    );
    assert_eq!(v["data"]["functions"][1]["execution_count"], 7);
    fs::write(
        &p,
        "{\"type\":\"llvm.coverage.json.export\",\"version\":\"99.0.0\"}",
    )?;
    assert!(imports::ingest("coverage", &p).is_err());
    Ok(())
}
#[test]
fn criterion_import_keeps_estimates_separate_from_tails_and_rejects_bad_intervals() -> Result<()> {
    let d = tempfile::tempdir()?;
    let dir = d.path().join("group/input/new");
    fs::create_dir_all(&dir)?;
    let p = dir.join("estimates.json");
    let mut v = json!({"mean":{"point_estimate":12.0,"confidence_interval":{"lower_bound":10.0,"upper_bound":14.0,"confidence_level":0.95}}});
    fs::write(&p, serde_json::to_vec(&v)?)?;
    let artifact = imports::ingest("criterion", d.path())?;
    assert_eq!(artifact["data"]["rows"][0]["unit"], "ns");
    assert_eq!(
        artifact["data"]["rows"][0]["latency_percentiles"],
        serde_json::Value::Null
    );
    v["mean"]["confidence_interval"]["lower_bound"] = 15.into();
    fs::write(p, serde_json::to_vec(&v)?)?;
    assert!(imports::ingest("criterion", d.path()).is_err());
    Ok(())
}
#[test]
fn folded_recursive_stacks_do_not_double_count_symbol_inclusive_weights() -> Result<()> {
    let d = tempfile::tempdir()?;
    let p = d.path().join("stacks.txt");
    fs::write(&p, "main;rec;rec 4\nmain;other 6\n")?;
    let v = imports::ingest("folded", &p)?;
    let rows = v["data"]["rows"].as_array().unwrap();
    let rec = rows.iter().find(|v| v["symbol"] == "rec").unwrap();
    assert_eq!(rec["inclusive_weight"], 4);
    assert_eq!(rec["self_weight"], 4);
    assert_eq!(v["data"]["total_weight"], 10);
    fs::write(p, "bad -1\n")?;
    assert!(imports::ingest("folded", &d.path().join("stacks.txt")).is_err());
    Ok(())
}
#[test]
fn paired_bootstrap_does_not_force_a_verdict_without_independent_launches() {
    assert!(statistics::paired_interval(&[1.0], &[0.5]).is_none());
    assert!(statistics::paired_interval(&[0.0; 5], &[1.0; 5]).is_none());
    let (effect, [lo, hi]) = statistics::paired_interval(&[100.0; 5], &[50.0; 5]).unwrap();
    assert_eq!(effect, -50.0);
    assert_eq!([lo, hi], [-50.0, -50.0]);
    let huge = statistics::paired_interval(&[1e308; 5], &[5e307; 5]).unwrap();
    assert_eq!(huge, (-50.0, [-50.0, -50.0]));
    assert_eq!(statistics::median(&[1e308; 5]), 1e308);
    assert_eq!(statistics::mean(&[1e308; 5]), 1e308);
    assert!(statistics::mean(&[f64::NAN]).is_nan());
}
#[test]
fn resampled_intervals_need_enough_pairs_and_seeds_are_mixed() {
    let a = [100.0, 101.0, 102.0, 100.0, 101.0, 102.0];
    let b = a.map(|v| v * 0.5);
    assert!(statistics::paired_interval(&a[..5], &b[..5]).is_none());
    let (effect, [lo, hi]) = statistics::paired_interval(&a, &b).unwrap();
    assert!((effect + 50.0).abs() < 1e-9 && lo <= effect && effect <= hi);
    // Neighbouring small seeds must not start with long runs of identical choices.
    for seed in 0..64 {
        let mut random = statistics::Random::new(seed);
        let choices: Vec<_> = (0..16).map(|_| random.next_bool()).collect();
        assert!(
            choices.contains(&true) && choices.contains(&false),
            "{seed}"
        );
    }
}
