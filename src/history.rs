//! Runs across time, in one Turso database per user.
//!
//! A run directory holds the full evidence of one run; the history holds what is
//! needed to compare runs after those directories are gone. It is never recreated:
//! its schema is a list of steps that only add, each recorded with its checksum, and
//! triggers refuse to change or delete rows. A run enters in one transaction.
use crate::{
    analysis,
    artifacts::{Distribution, Run},
    config::Budget,
    evidence,
};
use anyhow::{Context, Result, bail, ensure};
use futures_lite::future::block_on;
use serde::Serialize;
use std::{
    fs,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};
use turso::{Connection, IoBackend, Row, Value, params};

const APPLICATION_ID: i64 = 0x5250_4c48;
/// Released steps never change; add new ones at the end.
const STEPS: &[&str] = &[include_str!("history/v1.sql")];
/// How long to wait for another process that has the store open.
const BUSY: Duration = Duration::from_secs(10);

/// `$XDG_STATE_HOME/rplens/perf.db`, or the same below `~/.local/state`.
pub fn default_path() -> Result<PathBuf> {
    let set = |name| std::env::var_os(name).filter(|v| !v.is_empty());
    let state = set("XDG_STATE_HOME")
        .map(PathBuf::from)
        .or_else(|| Some(PathBuf::from(set("HOME")?).join(".local/state")))
        .context("neither XDG_STATE_HOME nor HOME is set; name a store with --history")?;
    Ok(state.join("rplens").join("perf.db"))
}

#[derive(Debug, Clone, Default)]
pub struct Filter {
    pub project: Option<String>,
    pub target: Option<String>,
    pub scenario: Option<String>,
    pub panel: Option<String>,
    pub limit: usize,
}
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Entry {
    pub run_id: String,
    pub created_unix_ms: i64,
    pub project: String,
    pub target: String,
    pub scenario: String,
    pub variant: String,
    pub panel: Option<String>,
    pub commit: Option<String>,
    pub dirty: Option<bool>,
    pub lens_version: String,
    pub lens_build: Option<String>,
    pub machine: Option<String>,
    pub host: Option<String>,
    pub mode: String,
    pub status: String,
    pub passed: bool,
    pub quiet: Option<bool>,
    pub contract_digest: String,
    pub environment_digest: String,
    pub directory: String,
    pub metrics: Vec<Summary>,
    pub budgets: Vec<Verdict>,
}
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Summary {
    pub metric: String,
    pub unit: String,
    pub scope: String,
    pub collector: String,
    pub operation: Option<String>,
    pub trigger: Option<String>,
    pub size: i64,
    pub count: i64,
    pub min: f64,
    pub p50: f64,
    pub p90: f64,
    pub p95: f64,
    pub p99: f64,
    pub max: f64,
}
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Verdict {
    pub metric: String,
    pub unit: String,
    pub operation: Option<String>,
    pub percentile: Option<f64>,
    pub size: i64,
    pub max: f64,
    pub observed: Option<f64>,
    pub status: String,
}
/// A description of how two runs differ. It is not a statistical verdict.
#[derive(Debug, Clone, Serialize)]
pub struct Difference {
    pub baseline: String,
    pub candidate: String,
    /// Reasons other than the code why the numbers may differ.
    pub cautions: Vec<String>,
    pub metrics: Vec<Change>,
}
#[derive(Debug, Clone, Serialize)]
pub struct Change {
    pub metric: String,
    pub unit: String,
    pub operation: Option<String>,
    pub trigger: Option<String>,
    pub size: i64,
    pub baseline_p50: f64,
    pub candidate_p50: f64,
    pub p50_change_percent: Option<f64>,
    pub baseline_p95: f64,
    pub candidate_p95: f64,
    pub p95_change_percent: Option<f64>,
}

pub struct History {
    connection: Connection,
    _database: turso::Database,
    path: PathBuf,
}
impl History {
    /// Open the store, creating it or adding the schema steps it lacks.
    pub fn open(path: &Path) -> Result<Self> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let deadline = Instant::now() + BUSY;
        loop {
            // Turso refuses an open while another process is opening the same file.
            match block_on(Self::connect(path)) {
                Ok(history) => {
                    history
                        .transaction(|h| h.prepare_schema())
                        .with_context(|| format!("open the history {}", path.display()))?;
                    return Ok(history);
                }
                Err(_) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(50));
                }
                Err(e) => {
                    return Err(e).with_context(|| format!("open the history {}", path.display()));
                }
            }
        }
    }
    pub fn open_existing(path: &Path) -> Result<Self> {
        ensure!(path.is_file(), "no history at {}", path.display());
        Self::open(path)
    }
    async fn connect(path: &Path) -> Result<Self> {
        let database =
            turso::Builder::new_local(path.to_str().context("history path must be UTF-8")?)
                .with_io(IoBackend::Syscall)
                .experimental_multiprocess_wal(true)
                .build()
                .await?;
        let connection = database.connect()?;
        connection.busy_timeout(BUSY)?;
        connection.execute("PRAGMA foreign_keys=ON", ()).await?;
        Ok(Self {
            connection,
            _database: database,
            path: path.into(),
        })
    }
    fn transaction<T>(&self, work: impl FnOnce(&Self) -> Result<T>) -> Result<T> {
        block_on(self.connection.execute("BEGIN IMMEDIATE", ()))
            .context("another process kept the history busy")?;
        match work(self) {
            Ok(value) => {
                block_on(self.connection.execute("COMMIT", ()))?;
                Ok(value)
            }
            Err(error) => {
                block_on(self.connection.execute("ROLLBACK", ())).context("rollback failed")?;
                Err(error)
            }
        }
    }
    fn rows<T>(
        &self,
        sql: &str,
        parameters: impl turso::IntoParams,
        read: impl Fn(&Row) -> Result<T>,
    ) -> Result<Vec<T>> {
        block_on(async {
            let mut rows = self.connection.query(sql, parameters).await?;
            let mut out = Vec::new();
            while let Some(row) = rows.next().await? {
                out.push(read(&row)?);
            }
            Ok(out)
        })
    }
    fn integer(&self, sql: &str) -> Result<i64> {
        self.rows(sql, (), |r| Ok(r.get(0)?))?
            .pop()
            .context("missing database value")
    }
    fn prepare_schema(&self) -> Result<()> {
        let id = self.integer("PRAGMA application_id")?;
        if id != APPLICATION_ID {
            ensure!(
                id == 0 && self.integer("SELECT COUNT(*) FROM sqlite_schema")? == 0,
                "{} is another application's database; it is left as it is",
                self.path.display()
            );
            block_on(self.connection.execute_batch(&format!(
                "CREATE TABLE schema_step(version INTEGER PRIMARY KEY,checksum TEXT NOT NULL,applied_unix_ms INTEGER NOT NULL,lens_version TEXT NOT NULL) STRICT; PRAGMA application_id={APPLICATION_ID};"
            )))?;
        }
        let applied: Vec<String> = self.rows(
            "SELECT checksum FROM schema_step ORDER BY version",
            (),
            |r| Ok(r.get(0)?),
        )?;
        ensure!(
            applied.len() <= STEPS.len(),
            "a newer rplens extended this history; use that version"
        );
        for (n, sql) in STEPS.iter().enumerate() {
            let checksum = evidence::hash(sql.as_bytes());
            match applied.get(n) {
                Some(recorded) => ensure!(
                    *recorded == checksum,
                    "schema step {} of this history differs from this lens's; history is never rewritten",
                    n + 1
                ),
                None => {
                    block_on(self.connection.execute_batch(sql))
                        .with_context(|| format!("apply schema step {}", n + 1))?;
                    self.insert(
                        "INSERT INTO schema_step VALUES(?1,?2,?3,?4)",
                        params![
                            n as i64 + 1,
                            checksum,
                            evidence::unix_ms() as i64,
                            env!("CARGO_PKG_VERSION")
                        ],
                    )?;
                }
            }
        }
        Ok(())
    }
    fn insert(&self, sql: &str, parameters: impl turso::IntoParams) -> Result<()> {
        block_on(self.connection.execute(sql, parameters))?;
        Ok(())
    }
    /// Add a finished run. Recording the same run again changes nothing.
    pub fn record(&self, run: &Run, directory: &Path) -> Result<bool> {
        let origin = run
            .origin
            .as_ref()
            .context("the run predates origins; its target and lens build are unknown")?;
        ensure!(
            run.status != crate::artifacts::RunStatus::Running,
            "the run has not finished"
        );
        let environment = evidence::json_hash(&run.environment)?;
        self.transaction(|h| {
            let known: Vec<String> = h.rows(
                "SELECT contract_digest FROM run WHERE run_id=?1",
                params![run.run_id.as_str()],
                |r| Ok(r.get(0)?),
            )?;
            if let Some(digest) = known.first() {
                ensure!(
                    *digest == run.contract_digest,
                    "another run called {} is already recorded",
                    run.run_id
                );
                return Ok(false);
            }
            let values = vec![
                Value::Text(run.run_id.clone()),
                Value::Integer(i64::try_from(run.created_unix_ms)?),
                Value::Text(run.project.clone()),
                Value::Text(origin.target.clone()),
                Value::Text(run.scenario_id.clone()),
                Value::Text(run.variant.clone()),
                text(&origin.panel),
                text(&origin.commit),
                text(&origin.commit_source),
                flag(origin.dirty),
                Value::Text(run.generator_version.clone()),
                text(&origin.lens_build),
                text(&run.environment.machine_id),
                text(&run.environment.host),
                Value::Text(run.mode.as_str().into()),
                Value::Text(run.status.as_str().into()),
                flag(Some(analysis::gate(run))),
                flag(run.admission.as_ref().map(|a| a.quiet)),
                text(&run.builds.get("native_executable_sha256").cloned()),
                Value::Text(run.source_before.clone()),
                Value::Text(run.contract_digest.clone()),
                Value::Text(environment),
                Value::Text(serde_json::to_string(&run.issues)?),
                Value::Text(directory.to_string_lossy().into()),
            ];
            h.insert(
                &format!(
                    "INSERT INTO run({RUN_COLUMNS}) VALUES({})",
                    placeholders(values.len())
                ),
                values,
            )?;
            h.record_metrics(run)?;
            Ok(true)
        })
        .with_context(|| format!("record {} in {}", run.run_id, self.path.display()))
    }
    fn record_metrics(&self, run: &Run) -> Result<()> {
        let id = run.run_id.as_str();
        let mut ordinal = 0;
        for t in &run.trials {
            for m in &t.metrics {
                self.insert(
                    "INSERT INTO observation VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12)",
                    vec![
                        Value::Text(id.into()),
                        Value::Integer(ordinal),
                        Value::Integer(i64::try_from(t.launch)?),
                        Value::Integer(i64::try_from(t.size)?),
                        Value::Text(t.status.as_str().into()),
                        Value::Text(m.name.clone()),
                        Value::Text(m.unit.clone()),
                        Value::Text(m.scope.clone()),
                        Value::Text(m.collector.clone()),
                        text(&m.operation),
                        text(&m.trigger),
                        Value::Real(m.value),
                    ],
                )?;
                ordinal += 1;
            }
        }
        for (n, d) in analysis::distributions(run).into_iter().enumerate() {
            let Distribution {
                metric,
                unit,
                scope,
                collector,
                operation,
                trigger,
                size,
                count,
                min,
                p50,
                p90,
                p95,
                p99,
                max,
            } = d;
            let mut values = vec![
                Value::Text(id.into()),
                Value::Integer(n as i64),
                Value::Text(metric),
                Value::Text(unit),
                Value::Text(scope),
                Value::Text(collector),
                text(&operation),
                text(&trigger),
                Value::Integer(i64::try_from(size)?),
                Value::Integer(i64::try_from(count)?),
            ];
            values.extend([min, p50, p90, p95, p99, max].map(Value::Real));
            self.insert(
                &format!("INSERT INTO summary VALUES({})", placeholders(values.len())),
                values,
            )?;
        }
        for (n, v) in analysis::analyze(run).budgets.iter().enumerate() {
            let Budget {
                metric,
                unit,
                max,
                percentile,
                per_work_unit,
                operation,
                trigger,
            } = &v.budget;
            let real = |v: Option<f64>| v.map_or(Value::Null, Value::Real);
            self.insert(
                "INSERT INTO verdict VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12)",
                vec![
                    Value::Text(id.into()),
                    Value::Integer(n as i64),
                    Value::Text(metric.clone()),
                    Value::Text(unit.clone()),
                    text(operation),
                    text(trigger),
                    real(*percentile),
                    flag(Some(*per_work_unit)),
                    Value::Integer(i64::try_from(v.size)?),
                    Value::Real(*max),
                    real(v.observed_percentile.or(v.observed_max)),
                    Value::Text(v.status.as_str().into()),
                ],
            )?;
        }
        Ok(())
    }
    /// Matching runs with their percentiles and budget verdicts, newest first.
    pub fn list(&self, filter: &Filter) -> Result<Vec<Entry>> {
        self.entries(
            "(?1 IS NULL OR project=?1) AND (?2 IS NULL OR target=?2) AND (?3 IS NULL OR scenario=?3) AND (?4 IS NULL OR panel=?4) ORDER BY created_unix_ms DESC,run_id DESC LIMIT ?5",
            vec![
                text(&filter.project),
                text(&filter.target),
                text(&filter.scenario),
                text(&filter.panel),
                Value::Integer(i64::try_from(filter.limit)?),
            ],
        )
    }
    pub fn get(&self, run_id: &str) -> Result<Entry> {
        self.entries("run_id=?1", vec![Value::Text(run_id.into())])?
            .pop()
            .with_context(|| format!("no run {run_id} in {}", self.path.display()))
    }
    /// The latest complete run before `run_id` that measured the same thing on the same machine.
    pub fn previous(&self, run_id: &str) -> Result<Option<Entry>> {
        Ok(self
            .entries(
                "status='completed' AND run_id<>?1 AND EXISTS(SELECT 1 FROM run r WHERE r.run_id=?1 AND r.project=run.project AND r.target=run.target AND r.scenario=run.scenario AND r.variant=run.variant AND r.panel IS run.panel AND r.mode=run.mode AND r.machine IS run.machine AND r.contract_digest=run.contract_digest AND run.created_unix_ms<=r.created_unix_ms) ORDER BY created_unix_ms DESC,run_id DESC LIMIT 1",
                vec![Value::Text(run_id.into())],
            )?
            .pop())
    }
    fn entries(&self, condition: &str, parameters: Vec<Value>) -> Result<Vec<Entry>> {
        let mut entries = self.rows(
            &format!("SELECT {RUN_COLUMNS} FROM run WHERE {condition}"),
            parameters,
            |r| {
                Ok(Entry {
                    run_id: r.get(0)?,
                    created_unix_ms: r.get(1)?,
                    project: r.get(2)?,
                    target: r.get(3)?,
                    scenario: r.get(4)?,
                    variant: r.get(5)?,
                    panel: r.get(6)?,
                    commit: r.get(7)?,
                    dirty: r.get::<Option<i64>>(9)?.map(|v| v != 0),
                    lens_version: r.get(10)?,
                    lens_build: r.get(11)?,
                    machine: r.get(12)?,
                    host: r.get(13)?,
                    mode: r.get(14)?,
                    status: r.get(15)?,
                    passed: r.get::<i64>(16)? != 0,
                    quiet: r.get::<Option<i64>>(17)?.map(|v| v != 0),
                    contract_digest: r.get(20)?,
                    environment_digest: r.get(21)?,
                    directory: r.get(23)?,
                    metrics: vec![],
                    budgets: vec![],
                })
            },
        )?;
        for entry in &mut entries {
            entry.metrics = self.rows(
                "SELECT metric,unit,scope,collector,operation,\"trigger\",size,count,min,p50,p90,p95,p99,max FROM summary WHERE run_id=?1 ORDER BY ordinal",
                params![entry.run_id.as_str()],
                |r| {
                    Ok(Summary {
                        metric: r.get(0)?,
                        unit: r.get(1)?,
                        scope: r.get(2)?,
                        collector: r.get(3)?,
                        operation: r.get(4)?,
                        trigger: r.get(5)?,
                        size: r.get(6)?,
                        count: r.get(7)?,
                        min: r.get(8)?,
                        p50: r.get(9)?,
                        p90: r.get(10)?,
                        p95: r.get(11)?,
                        p99: r.get(12)?,
                        max: r.get(13)?,
                    })
                },
            )?;
            entry.budgets = self.rows(
                "SELECT metric,unit,operation,percentile,size,maximum,observed,status FROM verdict WHERE run_id=?1 ORDER BY ordinal",
                params![entry.run_id.as_str()],
                |r| {
                    Ok(Verdict {
                        metric: r.get(0)?,
                        unit: r.get(1)?,
                        operation: r.get(2)?,
                        percentile: r.get(3)?,
                        size: r.get(4)?,
                        max: r.get(5)?,
                        observed: r.get(6)?,
                        status: r.get(7)?,
                    })
                },
            )?;
        }
        Ok(entries)
    }
}
const RUN_COLUMNS: &str = "run_id,created_unix_ms,project,target,scenario,variant,panel,commit_id,commit_source,dirty,lens_version,lens_build,machine,host,mode,status,passed,quiet,executable_sha256,source_fingerprint,contract_digest,environment_digest,issues,directory";
fn placeholders(n: usize) -> String {
    (1..=n)
        .map(|n| format!("?{n}"))
        .collect::<Vec<_>>()
        .join(",")
}
fn text(value: &Option<String>) -> Value {
    value.clone().map_or(Value::Null, Value::Text)
}
fn flag(value: Option<bool>) -> Value {
    value.map_or(Value::Null, |v| Value::Integer(v.into()))
}

/// Compare the percentiles two runs share. Refuses unrelated runs.
pub fn difference(a: &Entry, b: &Entry) -> Result<Difference> {
    if (&a.project, &a.target, &a.scenario) != (&b.project, &b.target, &b.scenario) {
        bail!(
            "{} and {} measured different targets or scenarios",
            a.run_id,
            b.run_id
        );
    }
    let mut cautions = Vec::new();
    for (same, caution) in [
        (a.machine == b.machine, "different machines"),
        (
            a.environment_digest == b.environment_digest,
            "different machine, toolchain or build environments",
        ),
        (a.lens_build == b.lens_build, "different lens builds"),
        (
            a.contract_digest == b.contract_digest,
            "the scenario's declaration changed",
        ),
        (
            a.mode == b.mode,
            "one was launched and the other attached to",
        ),
        (a.variant == b.variant, "different variants"),
        (a.panel == b.panel, "different panels"),
        (
            a.quiet == Some(true) && b.quiet == Some(true),
            "a run was not known to be on a quiet machine",
        ),
        (
            a.status == "completed" && b.status == "completed",
            "a run is incomplete",
        ),
    ] {
        if !same {
            cautions.push(caution.to_owned());
        }
    }
    let change = |a: f64, b: f64| (a > 0.0).then(|| (b / a - 1.0) * 100.0);
    let metrics = a
        .metrics
        .iter()
        .filter_map(|x| {
            let y = b.metrics.iter().find(|y| {
                (&x.metric, &x.unit, &x.scope, &x.collector)
                    == (&y.metric, &y.unit, &y.scope, &y.collector)
                    && (&x.operation, &x.trigger, x.size) == (&y.operation, &y.trigger, y.size)
            })?;
            Some(Change {
                metric: x.metric.clone(),
                unit: x.unit.clone(),
                operation: x.operation.clone(),
                trigger: x.trigger.clone(),
                size: x.size,
                baseline_p50: x.p50,
                candidate_p50: y.p50,
                p50_change_percent: change(x.p50, y.p50),
                baseline_p95: x.p95,
                candidate_p95: y.p95,
                p95_change_percent: change(x.p95, y.p95),
            })
        })
        .collect();
    Ok(Difference {
        baseline: a.run_id.clone(),
        candidate: b.run_id.clone(),
        cautions,
        metrics,
    })
}
