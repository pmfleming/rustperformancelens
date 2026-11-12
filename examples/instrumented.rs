//! Run with `cargo run --example instrumented`; rplens opts in via its environment.
use anyhow::Result;
use rust_performance_lens::probe::Probe;
fn main() -> Result<()> {
    let probe = Probe::from_env()?;
    let size = std::env::var("RPLENS_SIZE")
        .unwrap_or_else(|_| "100".into())
        .parse::<u64>()?;
    probe.start("request-1", None, "parse", Some("request"))?;
    let result = (0..size).sum::<u64>();
    probe.counter(
        "input.items",
        "items",
        size as f64,
        Some("parse"),
        Some("request"),
    )?;
    probe.compute(
        "sum",
        "input",
        "fixture-v1",
        &result.to_le_bytes(),
        true,
        Some("request"),
    )?;
    probe.end("request-1")?;
    probe.finish("result_complete", size as f64, &result.to_le_bytes())?;
    println!("{result}");
    Ok(())
}
