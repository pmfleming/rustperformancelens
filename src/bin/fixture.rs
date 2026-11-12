//! Planted performance defects and equivalent fixed controls for acceptance testing.
use anyhow::{Result, bail};
use rust_performance_lens::probe::Probe;
use std::{
    collections::{HashMap, HashSet},
    hint::black_box,
    io::Write,
};
fn kernel(x: u64) -> u64 {
    (0..128).fold(x, |y, _| {
        black_box(y.wrapping_mul(6364136223846793005).wrapping_add(1))
    })
}
struct Work<'a> {
    probe: &'a Probe,
    n: usize,
    fixed: bool,
}
impl Work<'_> {
    fn count(
        &self,
        name: &str,
        unit: &str,
        value: usize,
        operation: &str,
        trigger: &str,
    ) -> Result<()> {
        self.probe
            .counter(name, unit, value as f64, Some(operation), Some(trigger))
    }
    fn repeated(
        &self,
        seed: u64,
        metric: &str,
        unit: &str,
        operation: &str,
        trigger: &str,
    ) -> Result<u64> {
        let calls = if self.fixed { 1 } else { self.n };
        for _ in 0..calls {
            black_box(kernel(seed));
        }
        self.count(metric, unit, calls, operation, trigger)?;
        Ok(kernel(seed))
    }
    fn dedupe(&self) -> Result<u64> {
        let mut comparisons = 0;
        let mut unique = Vec::new();
        let mut set = HashSet::new();
        for i in 0..self.n {
            let value = i % (self.n / 2).max(1);
            let exists = if self.fixed {
                comparisons += 1;
                !set.insert(value)
            } else {
                unique.iter().any(|old| {
                    comparisons += 1;
                    black_box(*old) == value
                })
            };
            if !exists {
                unique.push(value);
            }
        }
        self.count(
            "loop.comparisons",
            "iterations",
            comparisons,
            "dedupe",
            "load",
        )?;
        Ok(unique.iter().map(|x| *x as u64).sum())
    }
    fn derive(&self, mode: &str) -> Result<u64> {
        let mut cache = HashMap::new();
        let mut calls = 0;
        let mut output = 0u64;
        for i in 0..self.n {
            let key = i % 8;
            let version = if mode == "invalidation" && i >= self.n / 2 {
                "v2"
            } else {
                "v1"
            };
            let identity = (key, version);
            let cached = self.fixed.then(|| cache.get(&identity).copied()).flatten();
            let value = match cached {
                Some(v) => v,
                None => {
                    let value = kernel(key as u64 + u64::from(version == "v2"));
                    self.probe.compute(
                        "derive",
                        &key.to_string(),
                        version,
                        &value.to_le_bytes(),
                        mode != "reuse-control",
                        Some("row"),
                    )?;
                    calls += 1;
                    cache.insert(identity, value);
                    value
                }
            };
            output = output.wrapping_add(value);
        }
        self.count("derive.calls", "calls", calls, "derive", "row")?;
        Ok(output)
    }
    fn memory(&self) -> Result<u64> {
        let mut count = usize::from(self.fixed);
        let mut reuse = if self.fixed {
            vec![0u8; 1024]
        } else {
            Vec::new()
        };
        let mut output = 0;
        for i in 0..self.n {
            if self.fixed {
                reuse.fill(i as u8);
                output += black_box(reuse[0]) as u64;
            } else {
                let v = vec![i as u8; 1024];
                count += 1;
                output += black_box(v[0]) as u64;
            }
        }
        self.count("allocation.calls", "allocations", count, "buffer", "row")?;
        self.count(
            "allocation.requested_bytes",
            "bytes",
            count * 1024,
            "buffer",
            "row",
        )?;
        Ok(output)
    }
    fn io(&self) -> Result<u64> {
        let dir = std::env::var_os("RPLENS_PROBE_DIR")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(std::env::temp_dir);
        let path = dir.join(format!("rplens-fixture-{}.payload", std::process::id()));
        let mut file = std::fs::File::create(&path)?;
        let bytes = vec![b'x'; if self.fixed { self.n } else { 1 }];
        let calls = if self.fixed { 1 } else { self.n };
        for _ in 0..calls {
            file.write_all(&bytes)?;
            file.sync_all()?;
        }
        let output = std::fs::read(&path)?.iter().map(|x| *x as u64).sum();
        drop(file);
        std::fs::remove_file(path)?;
        for metric in ["io.write_calls", "io.commit_calls"] {
            self.count(metric, "calls", calls, "store", "batch")?;
        }
        self.count("io.logical_bytes", "bytes", self.n, "store", "batch")?;
        Ok(output)
    }
}
fn main() -> Result<()> {
    let mode = std::env::args().nth(1).unwrap_or_else(|| "loop".into());
    let n = std::env::var("RPLENS_SIZE")
        .unwrap_or_else(|_| "128".into())
        .parse()?;
    let fixed = std::env::var("RPLENS_VARIANT").unwrap_or_default() == "fixed";
    let probe = Probe::from_env()?;
    probe.start("root", None, "workload", Some(&mode))?;
    let work = Work {
        probe: &probe,
        n,
        fixed,
    };
    let output = match mode.as_str() {
        "loop" | "quadratic-control" => work.dedupe()?,
        "frequency" => work.repeated(42, "config.loads", "calls", "config", "row")?,
        "redundant" | "invalidation" | "reuse-control" => work.derive(&mode)?,
        "memory" => work.memory()?,
        "io" => work.io()?,
        "delta" => work.repeated(5, "recompute.calls", "calls", "update", "edit")?,
        "idle" => {
            work.repeated(0, "idle.polls", "polls", "watcher", "timer")?;
            1
        }
        "noop" => {
            work.count("noop.work", "calls", 0, "refresh", "unchanged")?;
            1
        }
        "mutate-source" => {
            std::fs::write("generated.rs", "// changed during measurement\n")?;
            1
        }
        "malformed" => {
            probe.end("root")?;
            return Ok(());
        }
        "fail" => bail!("intentional fixture failure"),
        "timeout" => {
            std::thread::sleep(std::time::Duration::from_secs(10));
            0
        }
        _ => bail!("unknown fixture mode {mode}"),
    };
    probe.end("root")?;
    probe.finish("operation_complete", n as f64, &output.to_le_bytes())?;
    println!("result:{output}");
    Ok(())
}
