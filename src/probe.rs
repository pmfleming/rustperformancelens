//! Opt-in JSONL probes. Disabled SDK calls skip event construction and hashing.
//! A process must call `finish`; an unfinished/lost stream is incomplete evidence.
use crate::{
    artifacts::{Computation, Metric, Phase},
    evidence,
};
use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    fs::{self, File},
    io::{BufRead, BufReader, BufWriter, Write},
    path::{Path, PathBuf},
    sync::Mutex,
    time::Instant,
};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case", deny_unknown_fields)]
pub enum Event {
    Header {
        schema_version: u32,
        process_id: u32,
        clock: String,
    },
    Start {
        id: String,
        parent: Option<String>,
        operation: String,
        trigger: Option<String>,
        at_ns: u64,
    },
    End {
        id: String,
        at_ns: u64,
    },
    Counter {
        metric: String,
        unit: String,
        value: f64,
        operation: Option<String>,
        trigger: Option<String>,
    },
    Compute {
        operation: String,
        trigger: Option<String>,
        key: String,
        dependency_version: String,
        result_digest: String,
        reuse_eligible: bool,
    },
    Invalidate {
        operation: String,
        key: Option<String>,
    },
    Finish {
        endpoint: String,
        work_units: f64,
        output_digest: String,
        event_count: u64,
        dropped: u64,
    },
}
struct Writer {
    file: BufWriter<File>,
    count: u64,
    failed: bool,
    finished: bool,
}
pub struct Probe {
    writer: Option<Mutex<Writer>>,
    start: Instant,
}
impl Probe {
    pub fn from_env() -> Result<Self> {
        let writer = if std::env::var("RPLENS_PROBE_ENABLED").ok().as_deref() == Some("0") {
            None
        } else if let Some(dir) = std::env::var_os("RPLENS_PROBE_DIR") {
            let p = PathBuf::from(dir).join(format!("{}.jsonl", std::process::id()));
            let file = File::create_new(p)?;
            Some(Mutex::new(Writer {
                file: BufWriter::new(file),
                count: 0,
                failed: false,
                finished: false,
            }))
        } else {
            None
        };
        let probe = Self {
            writer,
            start: Instant::now(),
        };
        probe.emit_with(|| Event::Header {
            schema_version: 1,
            process_id: std::process::id(),
            clock: "process_monotonic_ns".into(),
        })?;
        Ok(probe)
    }
    pub fn now_ns(&self) -> u64 {
        self.start.elapsed().as_nanos().min(u64::MAX as u128) as u64
    }
    pub fn emit(&self, event: Event) -> Result<()> {
        let Some(w) = &self.writer else { return Ok(()) };
        let mut w = w
            .lock()
            .map_err(|_| anyhow::anyhow!("probe writer poisoned"))?;
        ensure!(!w.finished, "event after probe finish");
        let written = serde_json::to_writer(&mut w.file, &event)
            .map_err(anyhow::Error::from)
            .and_then(|()| Ok(w.file.write_all(b"\n")?));
        if let Err(e) = written {
            w.failed = true;
            return Err(e);
        }
        w.count += 1;
        Ok(())
    }
    fn emit_with(&self, event: impl FnOnce() -> Event) -> Result<()> {
        if self.writer.is_none() {
            return Ok(());
        }
        self.emit(event())
    }
    pub fn start(
        &self,
        id: &str,
        parent: Option<&str>,
        operation: &str,
        trigger: Option<&str>,
    ) -> Result<()> {
        self.emit_with(|| Event::Start {
            id: id.into(),
            parent: parent.map(str::to_owned),
            operation: operation.into(),
            trigger: trigger.map(str::to_owned),
            at_ns: self.now_ns(),
        })
    }
    pub fn end(&self, id: &str) -> Result<()> {
        self.emit_with(|| Event::End {
            id: id.into(),
            at_ns: self.now_ns(),
        })
    }
    pub fn counter(
        &self,
        metric: &str,
        unit: &str,
        value: f64,
        operation: Option<&str>,
        trigger: Option<&str>,
    ) -> Result<()> {
        self.emit_with(|| Event::Counter {
            metric: metric.into(),
            unit: unit.into(),
            value,
            operation: operation.map(str::to_owned),
            trigger: trigger.map(str::to_owned),
        })
    }
    pub fn compute(
        &self,
        operation: &str,
        key: &str,
        version: &str,
        result: &[u8],
        reuse_eligible: bool,
        trigger: Option<&str>,
    ) -> Result<()> {
        self.emit_with(|| Event::Compute {
            operation: operation.into(),
            trigger: trigger.map(str::to_owned),
            key: key.into(),
            dependency_version: version.into(),
            result_digest: evidence::hash(result),
            reuse_eligible,
        })
    }
    pub fn invalidate(&self, operation: &str, key: Option<&str>) -> Result<()> {
        self.emit_with(|| Event::Invalidate {
            operation: operation.into(),
            key: key.map(str::to_owned),
        })
    }
    pub fn finish(&self, endpoint: &str, work_units: f64, output: &[u8]) -> Result<()> {
        let Some(w) = &self.writer else { return Ok(()) };
        let mut w = w
            .lock()
            .map_err(|_| anyhow::anyhow!("probe writer poisoned"))?;
        ensure!(
            !w.finished && !w.failed,
            "probe already finished or lost events"
        );
        let event = Event::Finish {
            endpoint: endpoint.into(),
            work_units,
            output_digest: evidence::hash(output),
            event_count: w.count,
            dropped: 0,
        };
        serde_json::to_writer(&mut w.file, &event)?;
        w.file.write_all(b"\n")?;
        w.file.flush()?;
        w.file.get_ref().sync_all()?;
        w.finished = true;
        Ok(())
    }
}
#[derive(Debug, Default)]
pub struct ProbeData {
    pub metrics: Vec<Metric>,
    pub phases: Vec<Phase>,
    pub computations: Vec<Computation>,
    pub output_digest: Option<String>,
    pub files: Vec<String>,
    pub issues: Vec<String>,
    pub complete: bool,
}
struct Seen<'a> {
    result: &'a str,
    index: u64,
    eligible: bool,
}
struct Operation<'a> {
    parent: Option<&'a str>,
    name: &'a str,
    trigger: Option<&'a str>,
    start: u64,
    end: Option<u64>,
}
type CounterKey<'a> = (&'a str, &'a str, Option<&'a str>, Option<&'a str>);
#[derive(Default)]
struct Decoder<'a> {
    operations: HashMap<&'a str, Operation<'a>>,
    counters: BTreeMap<CounterKey<'a>, f64>,
    seen: HashMap<(&'a str, &'a str, &'a str), Seen<'a>>,
    reuse: BTreeMap<(&'a str, Option<&'a str>), Computation>,
    index: u64,
}
impl<'a> Decoder<'a> {
    fn count(
        &mut self,
        name: &'a str,
        unit: &'a str,
        value: f64,
        operation: Option<&'a str>,
        trigger: Option<&'a str>,
    ) -> Result<()> {
        ensure!(
            !name.is_empty() && !unit.is_empty() && value.is_finite() && value >= 0.0,
            "invalid counter"
        );
        let total = self
            .counters
            .entry((name, unit, operation, trigger))
            .or_default();
        *total += value;
        ensure!(total.is_finite(), "counter overflow");
        Ok(())
    }
    fn start(
        &mut self,
        id: &'a str,
        parent: Option<&'a str>,
        name: &'a str,
        trigger: Option<&'a str>,
        at: u64,
    ) -> Result<()> {
        ensure!(
            !id.is_empty() && !name.is_empty() && !self.operations.contains_key(id),
            "duplicate/empty operation start"
        );
        if let Some(parent) = parent {
            ensure!(
                self.operations.get(parent).is_some_and(|p| p.end.is_none()),
                "parent not active"
            );
        }
        self.operations.insert(
            id,
            Operation {
                parent,
                name,
                trigger,
                start: at,
                end: None,
            },
        );
        self.count("operation.starts", "calls", 1.0, Some(name), trigger)
    }
    fn end(&mut self, id: &str, at: u64) -> Result<()> {
        let op = self.operations.get_mut(id).context("end without start")?;
        ensure!(
            op.end.is_none() && at >= op.start,
            "duplicate end or negative interval"
        );
        op.end = Some(at);
        let (name, trigger) = (op.name, op.trigger);
        self.count("operation.completions", "calls", 1.0, Some(name), trigger)
    }
    fn compute(&mut self, event: &'a Event) -> Result<()> {
        let Event::Compute {
            operation,
            trigger,
            key,
            dependency_version,
            result_digest,
            reuse_eligible,
        } = event
        else {
            bail!("expected computation event")
        };
        ensure!(
            !operation.is_empty()
                && !key.is_empty()
                && !dependency_version.is_empty()
                && is_digest(result_digest),
            "computation needs operation, key, dependency version and result digest"
        );
        let row = self
            .reuse
            .entry((operation, trigger.as_deref()))
            .or_default();
        row.calls += 1;
        let identity = (
            operation.as_str(),
            key.as_str(),
            dependency_version.as_str(),
        );
        if let Some(previous) = self.seen.get(&identity) {
            row.repeated_calls += 1;
            if previous.result != result_digest {
                row.conflicts += 1;
            } else if previous.eligible && *reuse_eligible {
                row.eligible_repeats += 1;
            }
            row.max_reuse_distance = Some(
                row.max_reuse_distance
                    .unwrap_or(0)
                    .max(self.index - previous.index),
            );
        } else {
            ensure!(
                self.seen.len() < 100_000,
                "key tracking limit exceeded; collection is incomplete"
            );
            row.distinct_keys += 1;
        }
        self.seen.insert(
            identity,
            Seen {
                result: result_digest,
                index: self.index,
                eligible: *reuse_eligible,
            },
        );
        self.index += 1;
        Ok(())
    }
    fn accept(&mut self, event: &'a Event) -> Result<()> {
        match event {
            Event::Start {
                id,
                parent,
                operation,
                trigger,
                at_ns,
            } => self.start(id, parent.as_deref(), operation, trigger.as_deref(), *at_ns),
            Event::End { id, at_ns } => self.end(id, *at_ns),
            Event::Counter {
                metric,
                unit,
                value,
                operation,
                trigger,
            } => {
                ensure!(
                    !["operation.", "phase.", "compute."]
                        .iter()
                        .any(|p| metric.starts_with(p)),
                    "reserved counter prefix"
                );
                self.count(
                    metric,
                    unit,
                    *value,
                    operation.as_deref(),
                    trigger.as_deref(),
                )
            }
            Event::Compute { .. } => self.compute(event),
            Event::Invalidate { operation, key } => {
                self.seen.retain(|(op, k, _), _| {
                    *op != operation || key.as_deref().is_some_and(|x| x != *k)
                });
                Ok(())
            }
            _ => bail!("unexpected header or finish in stream"),
        }
    }
    fn finish(self, pid: u32, digest: String) -> Result<ProbeData> {
        let mut data = ProbeData {
            output_digest: Some(digest),
            ..Default::default()
        };
        for (id, op) in self.operations {
            data.phases.push(Phase {
                process_id: pid,
                id: id.into(),
                parent: op.parent.map(str::to_owned),
                operation: op.name.into(),
                trigger: op.trigger.map(str::to_owned),
                start_ns: op.start,
                end_ns: op.end.context("unfinished operation intervals")?,
                exclusive_ns: None,
            });
        }
        data.phases.sort_by(|a, b| a.id.cmp(&b.id));
        partition_phases(&mut data)?;
        data.metrics.extend(self.counters.into_iter().map(
            |((name, unit, operation, trigger), value)| Metric {
                name: name.into(),
                unit: unit.into(),
                operation: operation.map(str::to_owned),
                trigger: trigger.map(str::to_owned),
                scope: "declared_semantic_counter".into(),
                collector: "probe".into(),
                value,
            },
        ));
        data.computations = self
            .reuse
            .into_iter()
            .map(|((operation, trigger), mut row)| {
                row.operation = operation.into();
                row.trigger = trigger.map(str::to_owned);
                row
            })
            .collect();
        Ok(data)
    }
}
pub fn collect(dir: &Path, root_pid: u32, endpoint: &str, units: f64) -> ProbeData {
    let mut data = ProbeData::default();
    let files = match fs::read_dir(dir).and_then(|entries| {
        entries
            .map(|e| e.map(|e| e.path()))
            .collect::<std::io::Result<Vec<_>>>()
    }) {
        Ok(mut files) => {
            files.sort();
            files
        }
        Err(e) => {
            data.issues.push(e.to_string());
            return data;
        }
    };
    let mut observed = HashSet::new();
    for path in files
        .into_iter()
        .filter(|p| p.extension().and_then(|e| e.to_str()) == Some("jsonl"))
    {
        data.files.push(path.to_string_lossy().into());
        match parse(&path, root_pid, endpoint, units) {
            Ok((pid, mut p)) => {
                if !observed.insert(pid) {
                    data.issues.push("duplicate process probe identity".into());
                    continue;
                }
                if pid == root_pid {
                    data.output_digest = p.output_digest;
                }
                data.metrics.append(&mut p.metrics);
                data.phases.append(&mut p.phases);
                data.computations.append(&mut p.computations);
            }
            Err(e) => data.issues.push(format!(
                "{}: {e:#}",
                path.file_name().unwrap_or_default().to_string_lossy()
            )),
        }
    }
    if !observed.contains(&root_pid) {
        data.issues
            .push("missing complete root process probe stream".into());
    }
    data.metrics.extend(phase_metrics(&data.phases));
    data.complete = data.issues.is_empty();
    data
}
fn parse(path: &Path, root_pid: u32, endpoint: &str, units: f64) -> Result<(u32, ProbeData)> {
    ensure!(
        fs::metadata(path)?.len() <= 32 * 1024 * 1024,
        "probe stream exceeds 32 MiB limit"
    );
    let events: Vec<Event> = BufReader::new(File::open(path)?)
        .lines()
        .enumerate()
        .map(|(i, line)| {
            let mut event: Event =
                serde_json::from_str(&line?).with_context(|| format!("event line {}", i + 1))?;
            match &mut event {
                Event::Compute { result_digest, .. } => result_digest.make_ascii_lowercase(),
                Event::Finish { output_digest, .. } => output_digest.make_ascii_lowercase(),
                _ => {}
            }
            Ok(event)
        })
        .collect::<Result<_>>()?;
    ensure!(
        events.len() >= 2 && events.len() <= 200_000,
        "invalid probe stream length"
    );
    let pid = match &events[0] {
        Event::Header {
            schema_version: 1,
            process_id,
            clock,
        } if clock == "process_monotonic_ns" => *process_id,
        _ => bail!("missing/unsupported probe header or clock"),
    };
    let digest = finish_digest(
        events.last().context("missing footer")?,
        events.len(),
        pid == root_pid,
        endpoint,
        units,
    )?;
    let mut decoder = Decoder::default();
    for event in &events[1..events.len() - 1] {
        decoder.accept(event)?;
    }
    Ok((pid, decoder.finish(pid, digest)?))
}
fn finish_digest(
    event: &Event,
    len: usize,
    root: bool,
    endpoint: &str,
    units: f64,
) -> Result<String> {
    let Event::Finish {
        endpoint: actual,
        work_units,
        output_digest,
        event_count,
        dropped,
    } = event
    else {
        bail!("missing probe finish event")
    };
    ensure!(
        *event_count == len as u64 - 1 && *dropped == 0,
        "lost, truncated or inconsistent probe events"
    );
    ensure!(is_digest(output_digest), "invalid output digest");
    if root {
        ensure!(actual == endpoint, "completion endpoint mismatch");
        ensure!(*work_units == units, "completed work count mismatch");
    }
    Ok(output_digest.clone())
}
fn partition_phases(data: &mut ProbeData) -> Result<()> {
    let mut children: HashMap<&str, Vec<(u64, u64)>> = HashMap::new();
    for p in &data.phases {
        if let Some(parent) = p.parent.as_deref() {
            children
                .entry(parent)
                .or_default()
                .push((p.start_ns, p.end_ns));
        }
    }
    let partitions: Vec<_> = data
        .phases
        .iter()
        .map(|p| {
            let mut spans = children.remove(p.id.as_str()).unwrap_or_default();
            spans.sort_unstable();
            ensure!(
                spans
                    .iter()
                    .all(|(start, end)| *start >= p.start_ns && *end <= p.end_ns),
                "child outside parent interval"
            );
            Ok(spans
                .windows(2)
                .all(|w| w[0].1 <= w[1].0)
                .then(|| p.end_ns - p.start_ns - spans.iter().map(|(s, e)| e - s).sum::<u64>()))
        })
        .collect::<Result<_>>()?;
    for (phase, exclusive) in data.phases.iter_mut().zip(partitions) {
        phase.exclusive_ns = exclusive;
    }
    Ok(())
}
fn phase_metrics(phases: &[Phase]) -> Vec<Metric> {
    let unpartitioned: HashSet<_> = phases
        .iter()
        .filter(|p| p.exclusive_ns.is_none())
        .map(|p| (&p.operation, &p.trigger))
        .collect();
    let mut metrics = Vec::with_capacity(phases.len() * 2);
    for p in phases {
        metrics.push(phase_metric(
            p,
            "phase.inclusive_ms",
            p.end_ns - p.start_ns,
            "overlapping_operation_intervals",
        ));
        if let Some(n) = p
            .exclusive_ns
            .filter(|_| !unpartitioned.contains(&(&p.operation, &p.trigger)))
        {
            metrics.push(phase_metric(
                p,
                "phase.exclusive_ms",
                n,
                "nonoverlapping_child_partition",
            ));
        }
    }
    metrics
}
fn phase_metric(p: &Phase, name: &str, ns: u64, scope: &str) -> Metric {
    Metric {
        name: name.into(),
        unit: "ms".into(),
        scope: scope.into(),
        operation: Some(p.operation.clone()),
        trigger: p.trigger.clone(),
        value: ns as f64 / 1e6,
        collector: "probe".into(),
    }
}
fn is_digest(d: &str) -> bool {
    d.len() == 64 && d.bytes().all(|c| c.is_ascii_hexdigit())
}
