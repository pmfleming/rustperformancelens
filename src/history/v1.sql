-- Step 1. Released steps never change: add another file for later additions.
CREATE TABLE run(
    run_id TEXT PRIMARY KEY,
    created_unix_ms INTEGER NOT NULL,
    project TEXT NOT NULL,
    target TEXT NOT NULL,
    scenario TEXT NOT NULL,
    variant TEXT NOT NULL,
    panel TEXT,
    commit_id TEXT,
    commit_source TEXT CHECK(commit_source IN('git','declared')),
    dirty INTEGER CHECK(dirty IN(0,1)),
    lens_version TEXT NOT NULL,
    lens_build TEXT,
    machine TEXT,
    host TEXT,
    mode TEXT NOT NULL,
    status TEXT NOT NULL,
    passed INTEGER NOT NULL CHECK(passed IN(0,1)),
    quiet INTEGER CHECK(quiet IN(0,1)),
    executable_sha256 TEXT,
    source_fingerprint TEXT NOT NULL,
    contract_digest TEXT NOT NULL,
    environment_digest TEXT NOT NULL,
    issues TEXT NOT NULL,
    directory TEXT NOT NULL
) STRICT;
CREATE INDEX run_key ON run(target,scenario,panel,created_unix_ms);
-- Every measured observation, in the order it was made.
CREATE TABLE observation(
    run_id TEXT NOT NULL REFERENCES run(run_id),
    ordinal INTEGER NOT NULL,
    launch INTEGER NOT NULL,
    size INTEGER NOT NULL,
    trial_status TEXT NOT NULL,
    metric TEXT NOT NULL,
    unit TEXT NOT NULL,
    scope TEXT NOT NULL,
    collector TEXT NOT NULL,
    operation TEXT,
    "trigger" TEXT,
    value REAL NOT NULL,
    PRIMARY KEY(run_id,ordinal)
) STRICT;
CREATE INDEX observation_metric ON observation(metric,run_id);
-- Percentiles of completed launches.
CREATE TABLE summary(
    run_id TEXT NOT NULL REFERENCES run(run_id),
    ordinal INTEGER NOT NULL,
    metric TEXT NOT NULL,
    unit TEXT NOT NULL,
    scope TEXT NOT NULL,
    collector TEXT NOT NULL,
    operation TEXT,
    "trigger" TEXT,
    size INTEGER NOT NULL,
    count INTEGER NOT NULL,
    min REAL NOT NULL,
    p50 REAL NOT NULL,
    p90 REAL NOT NULL,
    p95 REAL NOT NULL,
    p99 REAL NOT NULL,
    max REAL NOT NULL,
    PRIMARY KEY(run_id,ordinal)
) STRICT;
-- Each budget as it stood, with what it was judged on.
CREATE TABLE verdict(
    run_id TEXT NOT NULL REFERENCES run(run_id),
    ordinal INTEGER NOT NULL,
    metric TEXT NOT NULL,
    unit TEXT NOT NULL,
    operation TEXT,
    "trigger" TEXT,
    percentile REAL,
    per_work_unit INTEGER NOT NULL CHECK(per_work_unit IN(0,1)),
    size INTEGER NOT NULL,
    maximum REAL NOT NULL,
    observed REAL,
    status TEXT NOT NULL,
    PRIMARY KEY(run_id,ordinal)
) STRICT;
CREATE TRIGGER run_fixed BEFORE UPDATE ON run BEGIN SELECT RAISE(ABORT,'history is never changed'); END;
CREATE TRIGGER run_kept BEFORE DELETE ON run BEGIN SELECT RAISE(ABORT,'history is never deleted'); END;
CREATE TRIGGER observation_fixed BEFORE UPDATE ON observation BEGIN SELECT RAISE(ABORT,'history is never changed'); END;
CREATE TRIGGER observation_kept BEFORE DELETE ON observation BEGIN SELECT RAISE(ABORT,'history is never deleted'); END;
CREATE TRIGGER summary_fixed BEFORE UPDATE ON summary BEGIN SELECT RAISE(ABORT,'history is never changed'); END;
CREATE TRIGGER summary_kept BEFORE DELETE ON summary BEGIN SELECT RAISE(ABORT,'history is never deleted'); END;
CREATE TRIGGER verdict_fixed BEFORE UPDATE ON verdict BEGIN SELECT RAISE(ABORT,'history is never changed'); END;
CREATE TRIGGER verdict_kept BEFORE DELETE ON verdict BEGIN SELECT RAISE(ABORT,'history is never deleted'); END;
