use anyhow::{Context, Result};
use rust_performance_lens::{evidence, probe};
use serde_json::{Value, json};
use std::{fs, io::Write, path::Path};
fn stream(dir: &Path, events: &[Value]) -> Result<()> {
    let mut f = fs::File::create(dir.join("42.jsonl"))?;
    for e in events {
        serde_json::to_writer(&mut f, e)?;
        writeln!(f)?;
    }
    Ok(())
}
// Exercise the public wire format independently of the SDK's Event serializer.
fn header() -> Value {
    json!({"event":"header","schema_version":1,"process_id":42,"clock":"process_monotonic_ns"})
}
fn finish(n: u64) -> Value {
    json!({"event":"finish","endpoint":"done","work_units":1.0,"output_digest":evidence::hash(b"result"),"event_count":n,"dropped":0})
}
fn start(id: &str, parent: Option<&str>, time: u64) -> Value {
    json!({"event":"start","id":id,"parent":parent,"operation":id,"trigger":"input","at_ns":time})
}
fn end(id: &str, time: u64) -> Value {
    json!({"event":"end","id":id,"at_ns":time})
}
fn compute(version: &str, result: &[u8]) -> Value {
    json!({"event":"compute","operation":"derive","trigger":null,"key":"x","dependency_version":version,"result_digest":evidence::hash(result),"reuse_eligible":true})
}
fn decode(body: Vec<Value>) -> Result<probe::ProbeData> {
    let d = tempfile::tempdir()?;
    let count = body.len() as u64 + 1;
    let events: Vec<_> = std::iter::once(header())
        .chain(body)
        .chain(std::iter::once(finish(count)))
        .collect();
    stream(d.path(), &events)?;
    Ok(probe::collect(d.path(), 42, "done", 1.0))
}
#[test]
fn partitions_preserve_remainders_and_abstain_on_overlap() -> Result<()> {
    for overlap in [false, true] {
        let mut body = vec![start("root", None, 0), start("a", Some("root"), 10)];
        if overlap {
            body.extend([start("b", Some("root"), 20), end("a", 50), end("b", 60)]);
        } else {
            body.push(end("a", 30));
        }
        body.push(end("root", 100));
        let p = decode(body)?;
        assert!(p.complete, "{:?}", p.issues);
        let root = p
            .phases
            .iter()
            .find(|p| p.id == "root")
            .context("root phase")?;
        assert_eq!(root.exclusive_ns, if overlap { None } else { Some(80) });
    }
    Ok(())
}
#[test]
fn reuse_requires_consistent_results_and_current_dependencies() -> Result<()> {
    for conflict in [false, true] {
        let mut body = vec![
            compute("v1", b"one"),
            compute("v1", if conflict { b"two" } else { b"one" }),
        ];
        if !conflict {
            body.extend([
                json!({"event":"invalidate","operation":"derive","key":"x"}),
                compute("v1", b"one"),
                compute("v2", b"two"),
            ]);
        }
        let p = decode(body)?;
        assert!(p.complete, "{:?}", p.issues);
        let c = &p.computations[0];
        let expected = if conflict { (0, 1, 1) } else { (1, 3, 0) };
        assert_eq!((c.eligible_repeats, c.distinct_keys, c.conflicts), expected);
    }
    Ok(())
}
#[test]
fn malformed_streams_and_invalid_completion_contracts_fail_closed() -> Result<()> {
    let d = tempfile::tempdir()?;
    for events in [
        vec![header(), start("root", None, 0)],
        vec![header(), finish(8)],
        vec![header(), start("root", None, 0), finish(2)],
        vec![header(), header(), finish(2)],
        vec![
            header(),
            json!({"event":"end","id":"x","at_ns":0,"unknown":true}),
            finish(2),
        ],
        vec![header(), end("missing", 0), finish(2)],
    ] {
        stream(d.path(), &events)?;
        assert!(!probe::collect(d.path(), 42, "done", 1.0).complete);
    }
    stream(d.path(), &[header(), finish(1)])?;
    assert!(!probe::collect(d.path(), 42, "wrong", 1.0).complete);
    assert!(!probe::collect(d.path(), 42, "done", 2.0).complete);
    for body in [
        vec![
            json!({"event":"counter","metric":"alloc","unit":"calls","value":-1.0,"operation":null,"trigger":null}),
        ],
        vec![
            start("root", None, 10),
            start("child", Some("root"), 5),
            end("child", 20),
            end("root", 30),
        ],
    ] {
        assert!(!decode(body)?.complete);
    }
    Ok(())
}
#[test]
fn overlapping_intervals_suppress_exclusive_totals_across_processes() -> Result<()> {
    let d = tempfile::tempdir()?;
    stream(
        d.path(),
        &[
            header(),
            start("root", None, 0),
            end("root", 100),
            finish(3),
        ],
    )?;
    let mut h = header();
    h["process_id"] = 43.into();
    let events = [
        h,
        start("root", None, 0),
        start("a", Some("root"), 10),
        start("b", Some("root"), 20),
        end("a", 50),
        end("b", 60),
        end("root", 100),
        finish(7),
    ];
    let mut f = fs::File::create(d.path().join("43.jsonl"))?;
    for e in events {
        writeln!(f, "{e}")?;
    }
    let p = probe::collect(d.path(), 42, "done", 1.0);
    assert!(p.complete, "{:?}", p.issues);
    assert_eq!(p.phases.iter().filter(|p| p.operation == "root").count(), 2);
    assert!(
        !p.metrics
            .iter()
            .any(|m| m.name == "phase.exclusive_ms" && m.operation.as_deref() == Some("root"))
    );
    assert_eq!(
        p.metrics
            .iter()
            .filter(|m| m.name == "phase.inclusive_ms" && m.operation.as_deref() == Some("root"))
            .count(),
        2
    );
    Ok(())
}
#[test]
fn tracked_identity_limit_allows_repeats_but_rejects_new_keys() -> Result<()> {
    use std::io::BufWriter;
    let d = tempfile::tempdir()?;
    for new_key in [false, true] {
        let mut f = BufWriter::new(fs::File::create(d.path().join("42.jsonl"))?);
        writeln!(f, "{}", header())?;
        let mut e = compute("v1", b"result");
        for i in 0..100_000 {
            e["key"] = format!("k{i}").into();
            writeln!(f, "{e}")?;
        }
        e["key"] = if new_key { "new" } else { "k0" }.into();
        writeln!(f, "{e}\n{}", finish(100_002))?;
        f.flush()?;
        let p = probe::collect(d.path(), 42, "done", 1.0);
        assert_eq!(p.complete, !new_key, "{:?}", p.issues);
        if !new_key {
            assert_eq!(p.computations[0].eligible_repeats, 1);
            assert_eq!(p.computations[0].distinct_keys, 100_000);
        } else {
            assert!(p.issues.iter().any(|i| i.contains("key tracking limit")));
        }
    }
    Ok(())
}
