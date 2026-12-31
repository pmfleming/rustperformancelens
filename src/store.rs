//! Embedded Turso run archives. Completed trials are immutable and appended once.
use crate::{
    artifacts::{Run, Trial},
    evidence,
};
use anyhow::{Context, Result, bail, ensure};
use futures_lite::future::block_on;
use serde::{Serialize, de::DeserializeOwned};
use serde_json::{Value as Json, json};
use std::{fs, io::Read, path::Path};
use turso::{Connection, IoBackend, Value, params};

const APPLICATION_ID: i64 = 0x5250_4c4e;
const VERSION: i64 = 1;
const SCHEMA: &str = r#"
CREATE TABLE archive(id INTEGER PRIMARY KEY CHECK(id=1),metadata TEXT NOT NULL,seal TEXT NOT NULL) STRICT;
CREATE TABLE trials(kind INTEGER NOT NULL CHECK(kind IN(0,1)),ordinal INTEGER NOT NULL,id TEXT NOT NULL,launch INTEGER NOT NULL,size TEXT NOT NULL,status TEXT NOT NULL,metadata TEXT NOT NULL,digest TEXT NOT NULL,PRIMARY KEY(kind,ordinal)) STRICT;
CREATE TABLE metrics(kind INTEGER NOT NULL,trial INTEGER NOT NULL,ordinal INTEGER NOT NULL,name TEXT NOT NULL,unit TEXT NOT NULL,scope TEXT NOT NULL,operation TEXT,"trigger" TEXT,value REAL NOT NULL,collector TEXT NOT NULL,PRIMARY KEY(kind,trial,ordinal),FOREIGN KEY(kind,trial) REFERENCES trials(kind,ordinal)) STRICT;
CREATE INDEX metric_identity ON metrics(name,unit,scope,collector);
CREATE TABLE phases(kind INTEGER NOT NULL,trial INTEGER NOT NULL,ordinal INTEGER NOT NULL,process_id INTEGER NOT NULL,id TEXT NOT NULL,parent TEXT,operation TEXT NOT NULL,"trigger" TEXT,start_ns TEXT NOT NULL,end_ns TEXT NOT NULL,exclusive_ns TEXT,PRIMARY KEY(kind,trial,ordinal),FOREIGN KEY(kind,trial) REFERENCES trials(kind,ordinal)) STRICT;
CREATE TABLE computations(kind INTEGER NOT NULL,trial INTEGER NOT NULL,ordinal INTEGER NOT NULL,operation TEXT NOT NULL,"trigger" TEXT,calls TEXT NOT NULL,distinct_keys TEXT NOT NULL,repeated_calls TEXT NOT NULL,eligible_repeats TEXT NOT NULL,conflicts TEXT NOT NULL,max_reuse_distance TEXT,PRIMARY KEY(kind,trial,ordinal),FOREIGN KEY(kind,trial) REFERENCES trials(kind,ordinal)) STRICT;
"#;
struct Records {
    table: &'static str,
    fields: &'static [&'static str],
}
const METRICS: Records = Records {
    table: "metrics",
    fields: &[
        "name",
        "unit",
        "scope",
        "operation",
        "trigger",
        "value",
        "collector",
    ],
};
const PHASES: Records = Records {
    table: "phases",
    fields: &[
        "process_id",
        "id",
        "parent",
        "operation",
        "trigger",
        "start_ns",
        "end_ns",
        "exclusive_ns",
    ],
};
const COMPUTATIONS: Records = Records {
    table: "computations",
    fields: &[
        "operation",
        "trigger",
        "calls",
        "distinct_keys",
        "repeated_calls",
        "eligible_repeats",
        "conflicts",
        "max_reuse_distance",
    ],
};
const UNSIGNED_FIELDS: &[&str] = &[
    "start_ns",
    "end_ns",
    "exclusive_ns",
    "calls",
    "distinct_keys",
    "repeated_calls",
    "eligible_repeats",
    "conflicts",
    "max_reuse_distance",
];

pub struct Store {
    connection: Connection,
    _database: turso::Database,
    blocked: bool,
}
impl Store {
    pub fn create(dir: &Path) -> Result<Self> {
        let path = dir.join("run.db");
        fs::File::create_new(&path)?;
        block_on(async {
            let store = Self::open(&path, false).await?;
            store.connection.execute_batch(&format!("BEGIN IMMEDIATE; {SCHEMA} PRAGMA application_id={APPLICATION_ID}; PRAGMA user_version={VERSION}; COMMIT;")).await?;
            Ok(store)
        })
    }
    async fn open(path: &Path, read_only: bool) -> Result<Self> {
        let database =
            turso::Builder::new_local(path.to_str().context("database path must be UTF-8")?)
                .with_io(IoBackend::Syscall)
                .read_only(read_only)
                .build()
                .await?;
        let connection = database.connect()?;
        connection.execute("PRAGMA foreign_keys=ON", ()).await?;
        Ok(Self {
            connection,
            _database: database,
            blocked: false,
        })
    }
    /// Append new completed trials and atomically replace the small run checkpoint.
    /// Previously published trials must remain immutable; shrinking history is rejected.
    pub fn checkpoint(&mut self, run: &Run) -> Result<()> {
        ensure!(
            !self.blocked,
            "archive writer stopped after a failed checkpoint"
        );
        let result = block_on(async {
            self.connection.execute("BEGIN IMMEDIATE", ()).await?;
            let saved = self.save(run).await;
            match saved {
                Ok(()) => {
                    self.connection.execute("COMMIT", ()).await?;
                    Ok(())
                }
                Err(error) => {
                    self.connection
                        .execute("ROLLBACK", ())
                        .await
                        .context("rollback failed")?;
                    Err(error)
                }
            }
        });
        self.blocked = result.is_err();
        result
    }
    async fn digests(&self) -> Result<[Vec<String>; 2]> {
        let mut digests = [Vec::new(), Vec::new()];
        let mut rows = self
            .connection
            .query(
                "SELECT kind,ordinal,digest FROM trials ORDER BY kind,ordinal",
                (),
            )
            .await?;
        while let Some(row) = rows.next().await? {
            let kind: i64 = row.get(0)?;
            let list = digests
                .get_mut(usize::try_from(kind)?)
                .context("invalid trial kind")?;
            ensure!(
                row.get::<i64>(1)? == list.len() as i64,
                "noncontiguous trial history"
            );
            list.push(row.get(2)?);
        }
        Ok(digests)
    }
    async fn save(&self, run: &Run) -> Result<()> {
        let mut digests = self.digests().await?;
        for (kind, trials) in [&run.trials, &run.warmups].into_iter().enumerate() {
            ensure!(
                trials.len() >= digests[kind].len(),
                "cannot remove published trials"
            );
            for (ordinal, t) in trials.iter().enumerate().skip(digests[kind].len()) {
                let digest = evidence::json_hash(t)?;
                self.connection
                    .execute(
                        "INSERT INTO trials VALUES(?1,?2,?3,?4,?5,?6,?7,?8)",
                        params![
                            kind as i64,
                            ordinal as i64,
                            t.id.as_str(),
                            t.launch as i64,
                            t.size.to_string(),
                            t.status.as_str(),
                            trial_metadata(t).to_string(),
                            digest.as_str()
                        ],
                    )
                    .await?;
                self.save_records(&METRICS, kind, ordinal, &t.metrics)
                    .await?;
                self.save_records(&PHASES, kind, ordinal, &t.phases).await?;
                self.save_records(&COMPUTATIONS, kind, ordinal, &t.computations)
                    .await?;
                digests[kind].push(digest);
            }
        }
        let metadata = run_metadata(run).to_string();
        let seal = evidence::json_hash(&(&metadata, &digests))?;
        self.connection.execute("INSERT INTO archive VALUES(1,?1,?2) ON CONFLICT(id) DO UPDATE SET metadata=excluded.metadata,seal=excluded.seal", params![metadata,seal]).await?;
        Ok(())
    }
    async fn save_records<T: Serialize>(
        &self,
        records: &Records,
        kind: usize,
        trial: usize,
        values: &[T],
    ) -> Result<()> {
        if values.is_empty() {
            return Ok(());
        }
        let columns = records
            .fields
            .iter()
            .map(|f| format!("\"{f}\""))
            .collect::<Vec<_>>()
            .join(",");
        let placeholders = (1..=records.fields.len() + 3)
            .map(|n| format!("?{n}"))
            .collect::<Vec<_>>()
            .join(",");
        let mut insert = self
            .connection
            .prepare(&format!(
                "INSERT INTO {}(kind,trial,ordinal,{columns}) VALUES({placeholders})",
                records.table
            ))
            .await?;
        for (ordinal, value) in values.iter().enumerate() {
            let value = serde_json::to_value(value)?;
            let mut params = vec![
                Value::Integer(kind as i64),
                Value::Integer(trial as i64),
                Value::Integer(ordinal as i64),
            ];
            for field in records.fields {
                params.push(sql_value(&value[field])?);
            }
            insert.execute(params).await?;
        }
        Ok(())
    }
    pub fn read(path: &Path) -> Result<Run> {
        let file = if path.is_dir() {
            path.join("run.db")
        } else {
            path.to_owned()
        };
        let mut header = [0; 16];
        fs::File::open(&file)?.read_exact(&mut header)?;
        ensure!(&header == b"SQLite format 3\0", "not a Turso run archive");
        block_on(async {
            let store = Self::open(&file, true).await?;
            let app = store
                .connection
                .query("PRAGMA application_id", ())
                .await?
                .next()
                .await?
                .context("application ID")?;
            let version = store
                .connection
                .query("PRAGMA user_version", ())
                .await?
                .next()
                .await?
                .context("archive version")?;
            ensure!(
                app.get::<i64>(0)? == APPLICATION_ID && version.get::<i64>(0)? == VERSION,
                "unsupported Turso archive schema"
            );
            store.connection.execute("BEGIN", ()).await?;
            let result = store.read_snapshot().await;
            store.connection.execute("ROLLBACK", ()).await?;
            result
        })
        .with_context(|| format!("read Turso archive {}", file.display()))
    }
    async fn read_snapshot(&self) -> Result<Run> {
        let row = self
            .connection
            .query("SELECT metadata,seal FROM archive WHERE id=1", ())
            .await?
            .next()
            .await?
            .context("missing committed run checkpoint")?;
        let metadata: String = row.get(0)?;
        let digests = self.digests().await?;
        ensure!(
            row.get::<String>(1)? == evidence::json_hash(&(&metadata, &digests))?,
            "archive content seal mismatch"
        );
        let mut run: Run = serde_json::from_str(&metadata)?;
        ensure!(
            run.trials.is_empty() && run.warmups.is_empty(),
            "embedded trial snapshots are invalid"
        );
        let mut rows = self.connection.query("SELECT kind,ordinal,id,launch,size,status,metadata FROM trials ORDER BY kind,ordinal", ()).await?;
        while let Some(row) = rows.next().await? {
            let mut value: Json = serde_json::from_str(&row.get::<String>(6)?)?;
            value["id"] = row.get::<String>(2)?.into();
            value["launch"] = u64::try_from(row.get::<i64>(3)?)?.into();
            value["size"] = row.get::<String>(4)?.parse::<u64>()?.into();
            value["status"] = row.get::<String>(5)?.into();
            let trials = trials_mut(&mut run, row.get(0)?)?;
            ensure!(
                row.get::<i64>(1)? == trials.len() as i64,
                "noncontiguous trial history"
            );
            trials.push(serde_json::from_value(value)?);
        }
        self.load_records(&METRICS, &mut run, |t| &mut t.metrics)
            .await?;
        self.load_records(&PHASES, &mut run, |t| &mut t.phases)
            .await?;
        self.load_records(&COMPUTATIONS, &mut run, |t| &mut t.computations)
            .await?;
        for (trials, seals) in [&run.trials, &run.warmups].into_iter().zip(digests) {
            ensure!(trials.len() == seals.len(), "trial seal coverage mismatch");
            for (trial, seal) in trials.iter().zip(seals) {
                ensure!(
                    evidence::json_hash(trial)? == seal,
                    "trial content seal mismatch: {}",
                    trial.id
                );
            }
        }
        Ok(run)
    }
    async fn load_records<T: DeserializeOwned>(
        &self,
        records: &Records,
        run: &mut Run,
        select: fn(&mut Trial) -> &mut Vec<T>,
    ) -> Result<()> {
        let columns = records
            .fields
            .iter()
            .map(|f| format!("\"{f}\""))
            .collect::<Vec<_>>()
            .join(",");
        let mut rows = self
            .connection
            .query(
                &format!(
                    "SELECT kind,trial,ordinal,{columns} FROM {} ORDER BY kind,trial,ordinal",
                    records.table
                ),
                (),
            )
            .await?;
        while let Some(row) = rows.next().await? {
            let t = trials_mut(run, row.get(0)?)?
                .get_mut(usize::try_from(row.get::<i64>(1)?)?)
                .context("orphan observation")?;
            let values = select(t);
            ensure!(
                row.get::<i64>(2)? == values.len() as i64,
                "noncontiguous observations"
            );
            let mut value = serde_json::Map::new();
            for (i, field) in records.fields.iter().enumerate() {
                value.insert((*field).into(), json_value(row.get_value(i + 3)?, field)?);
            }
            values.push(serde_json::from_value(Json::Object(value))?);
        }
        Ok(())
    }
}
fn trials_mut(run: &mut Run, kind: i64) -> Result<&mut Vec<Trial>> {
    match kind {
        0 => Ok(&mut run.trials),
        1 => Ok(&mut run.warmups),
        _ => bail!("invalid trial kind"),
    }
}
fn sql_value(value: &Json) -> Result<Value> {
    Ok(match value {
        Json::Null => Value::Null,
        Json::String(s) => Value::Text(s.clone()),
        Json::Number(n) => {
            if let Some(v) = n.as_i64() {
                Value::Integer(v)
            } else if let Some(v) = n.as_u64() {
                Value::Text(v.to_string())
            } else {
                Value::Real(n.as_f64().context("invalid numeric observation")?)
            }
        }
        _ => bail!("unsupported observation type"),
    })
}
fn json_value(value: Value, field: &str) -> Result<Json> {
    Ok(match value {
        Value::Null => Json::Null,
        Value::Integer(v) => v.into(),
        Value::Real(v) => serde_json::Number::from_f64(v)
            .context("nonfinite stored observation")?
            .into(),
        Value::Text(v) if UNSIGNED_FIELDS.contains(&field) => v.parse::<u64>()?.into(),
        Value::Text(v) => v.into(),
        _ => bail!("unsupported stored observation type"),
    })
}
/// Run fields outside the trial tables. Destructuring is exhaustive so that a new
/// `Run` field cannot be silently dropped from the archive.
fn run_metadata(r: &Run) -> Json {
    let Run {
        schema_version,
        generator_version,
        run_id,
        created_unix_ms,
        project,
        scenario_id,
        variant,
        mode,
        scenario,
        contract_digest,
        fixture_digest,
        source_before,
        source_after,
        environment,
        builds,
        raw_artifacts,
        effective_env,
        command,
        trials: _,
        warmups: _,
        issues,
        status,
        analysis,
        origin,
        admission,
    } = r;
    json!({"schema_version":schema_version,"generator_version":generator_version,"run_id":run_id,"created_unix_ms":created_unix_ms,"project":project,"scenario_id":scenario_id,"variant":variant,"mode":mode,"scenario":scenario,"contract_digest":contract_digest,"fixture_digest":fixture_digest,"source_before":source_before,"source_after":source_after,"environment":environment,"builds":builds,"raw_artifacts":raw_artifacts,"effective_env":effective_env,"command":command,"trials":[],"warmups":[],"issues":issues,"status":status,"analysis":analysis,"origin":origin,"admission":admission})
}
/// Trial fields outside the indexed columns and observation tables (exhaustive).
fn trial_metadata(t: &Trial) -> Json {
    let Trial {
        id: _,
        launch: _,
        size: _,
        status: _,
        metrics: _,
        phases: _,
        computations: _,
        work_units,
        exit_code,
        output_digest,
        validation,
        stdout,
        stderr,
        probe_files,
        issues,
        probes_complete,
        controls_before,
        controls_after,
    } = t;
    json!({"work_units":work_units,"exit_code":exit_code,"output_digest":output_digest,"validation":validation,"stdout":stdout,"stderr":stderr,"probe_files":probe_files,"metrics":[],"phases":[],"computations":[],"issues":issues,"probes_complete":probes_complete,"controls_before":controls_before,"controls_after":controls_after})
}
