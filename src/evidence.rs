use crate::{
    artifacts::{Environment, Run, SCHEMA_VERSION},
    config::Config,
};
use anyhow::{Context, Result, ensure};
use serde::{Serialize, de::DeserializeOwned};
use sha2::{Digest, Sha256};
use std::{
    fs,
    io::{BufReader, Read, Write},
    path::Path,
    process::Command,
};
use walkdir::WalkDir;

pub fn hash(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}
pub fn hash_file(path: &Path) -> Result<String> {
    let mut file = fs::File::open(path).with_context(|| format!("read {}", path.display()))?;
    let mut digest = Sha256::new();
    let mut buffer = [0; 64 * 1024];
    loop {
        let n = file.read(&mut buffer)?;
        if n == 0 {
            break;
        }
        digest.update(&buffer[..n]);
    }
    Ok(format!("{:x}", digest.finalize()))
}
pub fn json_hash(value: &impl Serialize) -> Result<String> {
    Ok(hash(&serde_json::to_vec(value)?))
}
pub fn write_json(path: &Path, value: &impl Serialize) -> Result<()> {
    let data = serde_json::to_vec_pretty(value)?;
    let temp = path.with_extension(format!("tmp-{}", std::process::id()));
    let mut f = fs::File::create_new(&temp)?;
    f.write_all(&data)?;
    f.sync_all()?;
    fs::rename(temp, path)?;
    Ok(())
}
pub fn read_json<T: DeserializeOwned>(path: &Path) -> Result<T> {
    serde_json::from_reader(BufReader::new(
        fs::File::open(path).with_context(|| format!("read {}", path.display()))?,
    ))
    .with_context(|| format!("invalid artifact {}", path.display()))
}
#[cfg(feature = "cli")]
pub fn read_run(path: &Path) -> Result<Run> {
    let run = crate::store::Store::read(path)?;
    validate_run(&run)?;
    let dir = if path.is_dir() {
        path
    } else {
        path.parent().context("run parent")?
    };
    for (relative, digest) in &run.raw_artifacts {
        let p = Path::new(relative);
        ensure!(
            !p.is_absolute()
                && p.components()
                    .all(|c| matches!(c, std::path::Component::Normal(_))),
            "invalid raw artifact path"
        );
        ensure!(
            hash_file(&dir.join(p))? == *digest,
            "raw artifact changed: {relative}"
        );
    }
    Ok(run)
}
#[cfg(feature = "cli")]
pub(crate) fn raw_artifacts(dir: &Path) -> Result<std::collections::BTreeMap<String, String>> {
    let mut artifacts = std::collections::BTreeMap::new();
    for entry in WalkDir::new(dir).follow_links(false) {
        let entry = entry?;
        ensure!(
            !entry.file_type().is_symlink(),
            "raw artifact symlinks cannot be archived"
        );
        if entry.file_type().is_file() {
            let relative = entry.path().strip_prefix(dir)?.to_string_lossy();
            if !relative.starts_with("run.db")
                && !["report.html", "cpu-profile.html"].contains(&relative.as_ref())
            {
                artifacts.insert(relative.into_owned(), hash_file(entry.path())?);
            }
        }
    }
    Ok(artifacts)
}
pub fn validate_run(run: &Run) -> Result<()> {
    ensure!(
        run.schema_version == SCHEMA_VERSION,
        "unsupported run schema"
    );
    ensure!(
        run.scenario.sizes.len() <= 1000 && run.trials.len() <= 1_000_000,
        "oversized run"
    );
    for t in run.trials.iter().chain(&run.warmups) {
        ensure!(
            t.work_units.is_finite() && t.work_units > 0.0,
            "invalid trial work_units"
        );
        ensure!(
            t.metrics
                .iter()
                .all(|m| m.value.is_finite() && m.value >= 0.0),
            "invalid metric value"
        );
    }
    Ok(())
}
fn fingerprint_paths(
    root: &Path,
    paths: impl IntoIterator<Item = impl AsRef<Path>>,
) -> Result<String> {
    let mut files = Vec::new();
    for path in paths {
        let path = root.join(path);
        ensure!(
            path.exists(),
            "missing fingerprint input {}",
            path.display()
        );
        for entry in WalkDir::new(&path)
            .follow_links(false)
            .follow_root_links(false)
        {
            let entry = entry?;
            ensure!(
                !entry.file_type().is_symlink(),
                "symlink fixture/input requires an explicit real path"
            );
            if entry.file_type().is_file() {
                files.push(entry.into_path());
            }
        }
    }
    files.sort();
    files.dedup();
    let mut digest = Sha256::new();
    for p in files {
        let name = p.strip_prefix(root).unwrap_or(&p).to_string_lossy();
        digest.update(name.len().to_le_bytes());
        digest.update(name.as_bytes());
        digest.update(hash_file(&p)?.as_bytes());
    }
    Ok(format!("{:x}", digest.finalize()))
}
pub fn fixtures(config: &Config, scenario: &crate::config::Scenario) -> Result<String> {
    fingerprint_paths(&config.project_root, &scenario.fixtures)
}
pub fn source(config: &Config) -> Result<String> {
    let mut paths = Vec::new();
    for entry in WalkDir::new(&config.project_root)
        .follow_links(false)
        .into_iter()
        .filter_entry(|e| {
            let n = e.file_name().to_string_lossy();
            ![".git", "target", ".direnv", "node_modules"].contains(&n.as_ref())
                && !e.path().starts_with(&config.output_dir)
        })
    {
        let e = entry?;
        if e.file_type().is_file() {
            let p = e.path();
            if matches!(
                p.extension().and_then(|x| x.to_str()),
                Some("rs" | "toml" | "lock")
            ) {
                paths.push(p.to_owned());
            }
        }
    }
    let a = fingerprint_paths(&config.project_root, paths)?;
    let b = fingerprint_paths(&config.project_root, &config.fingerprint_inputs)?;
    Ok(hash(format!("{a}{b}").as_bytes()))
}
pub fn command_text(program: &str, args: &[&str]) -> Option<String> {
    Command::new(program)
        .args(args)
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().into())
}
/// The checkout's commit and whether its files differ from it, ignoring the lens's output.
pub fn commit(config: &Config) -> (Option<String>, Option<bool>) {
    let root = config.project_root.to_string_lossy();
    let git = |args: &[&str]| {
        // Never take the index lock: the checkout may be in use.
        let mut all = vec!["--no-optional-locks", "-C", &root];
        all.extend(args);
        command_text("git", &all)
    };
    let Some(commit) = git(&["rev-parse", "--verify", "HEAD"]) else {
        return (None, None);
    };
    let mut status = vec!["status", "--porcelain", "--", "."];
    let output = config
        .output_dir
        .strip_prefix(&config.project_root)
        .ok()
        .map(|p| format!(":(exclude,literal){}", p.display()));
    status.extend(output.as_deref());
    (Some(commit), git(&status).map(|s| !s.is_empty()))
}
/// SHA-256 of the running lens, read once.
pub fn lens_build() -> Option<String> {
    static BUILD: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    BUILD
        .get_or_init(|| hash_file(&std::env::current_exe().ok()?).ok())
        .clone()
}
pub fn environment() -> Environment {
    Environment {
        os: std::env::consts::OS.into(),
        arch: std::env::consts::ARCH.into(),
        host: fs::read_to_string("/proc/sys/kernel/hostname")
            .ok()
            .map(|s| s.trim().into()),
        cpu: fs::read_to_string("/proc/cpuinfo").ok().and_then(|s| {
            s.lines()
                .find(|l| l.starts_with("model name") || l.starts_with("Hardware"))
                .map(str::to_owned)
        }),
        rustc: command_text("rustc", &["-vV"]),
        cargo: command_text("cargo", &["-V"]),
        rustflags: std::env::var("RUSTFLAGS").ok(),
        encoded_rustflags: std::env::var("CARGO_ENCODED_RUSTFLAGS").ok(),
        target: std::env::var("CARGO_BUILD_TARGET").ok(),
        machine_id: fs::read_to_string("/etc/machine-id")
            .ok()
            .map(|s| hash(s.trim().as_bytes())),
    }
}
pub fn controls() -> std::collections::BTreeMap<String, String> {
    let mut values = std::collections::BTreeMap::new();
    for (name, path) in [
        ("loadavg", "/proc/loadavg"),
        ("meminfo", "/proc/meminfo"),
        (
            "cpu0_governor",
            "/sys/devices/system/cpu/cpu0/cpufreq/scaling_governor",
        ),
        (
            "cpu0_frequency_khz",
            "/sys/devices/system/cpu/cpu0/cpufreq/scaling_cur_freq",
        ),
        ("cpu_pressure", "/proc/pressure/cpu"),
        ("io_pressure", "/proc/pressure/io"),
    ] {
        if let Ok(v) = fs::read_to_string(path) {
            values.insert(name.into(), v.trim().into());
        }
    }
    values
}
pub fn unix_ms() -> u128 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
}
