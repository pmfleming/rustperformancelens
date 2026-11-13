//! Workloads for measuring the lens itself; identical inputs/output across builds.
use anyhow::{Context, Result, bail, ensure};
use rust_performance_lens::{evidence, probe::Probe, statistics};
use std::hint::black_box;

fn main() -> Result<()> {
    let mode = std::env::args().nth(1).context("workload mode")?;
    let n: usize = std::env::var("RPLENS_SIZE")?.parse()?;
    let probe = Probe::from_env()?;
    match mode.as_str() {
        "emit" => {
            for _ in 0..n {
                black_box(&probe).counter(
                    "self.events",
                    "calls",
                    1.0,
                    Some("emit"),
                    Some("loop"),
                )?;
            }
        }
        "disabled" => {
            let result = black_box([9u8; 16_384]);
            for _ in 0..n {
                black_box(&probe).compute("derive", "key", "v1", &result, true, None)?;
            }
        }
        "read_json" => {
            let path = std::env::args().nth(2).context("JSON fixture")?;
            for _ in 0..n {
                let value: serde_json::Value = evidence::read_json(std::path::Path::new(&path))?;
                ensure!(
                    value.as_array().is_some_and(|v| v.len() == 4096),
                    "incorrect JSON input"
                );
                black_box(value);
            }
        }
        "checkpoint" => {
            let path = std::env::args().nth(2).context("run fixture")?;
            let mut run: rust_performance_lens::artifacts::Run =
                evidence::read_json(std::path::Path::new(&path))?;
            let sample = run.trials.first().cloned().context("trial fixture")?;
            run.trials.clear();
            run.warmups.clear();
            run.raw_artifacts.clear();
            run.analysis = Default::default();
            run.status = rust_performance_lens::artifacts::RunStatus::BenchmarkFixture;
            let probes = std::path::PathBuf::from(
                std::env::var_os("RPLENS_PROBE_DIR").context("trial directory")?,
            );
            let dir = probes.parent().context("trial parent")?.join("checkpoints");
            std::fs::create_dir(&dir)?;
            let mut store = rust_performance_lens::store::Store::create(&dir)?;
            probe.start("append", None, "append_checkpoints", Some("trial"))?;
            for launch in 0..n {
                let mut t = sample.clone();
                t.id = format!("checkpoint-{launch}");
                t.launch = launch;
                run.trials.push(t);
                store.checkpoint(&run)?;
            }
            probe.end("append")?;
            drop(store);
            probe.start("readback", None, "validate_archive", Some("readback"))?;
            ensure!(
                evidence::read_run(&dir)?.trials.len() == n,
                "checkpoint history mismatch"
            );
            probe.end("readback")?;
        }
        "constant" | "variable" => {
            let a: Vec<_> = (0..64)
                .map(|i| {
                    100.0
                        + if mode == "variable" {
                            (i % 7) as f64
                        } else {
                            0.0
                        }
                })
                .collect();
            let b: Vec<_> = a.iter().map(|v| v * 0.5).collect();
            for _ in 0..n {
                let (effect, [lo, hi]) = statistics::paired_interval(black_box(&a), black_box(&b))
                    .context("qualified interval")?;
                ensure!(
                    effect.is_finite() && (effect + 50.0).abs() < 1e-9 && lo <= hi,
                    "incorrect paired estimate"
                );
                black_box((effect, lo, hi));
            }
        }
        _ => bail!("unknown self-measurement workload"),
    }
    let output = format!("self:{mode}:{n}");
    probe.finish("command_exit", n as f64, output.as_bytes())?;
    println!("{output}");
    Ok(())
}
