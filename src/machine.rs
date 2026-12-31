//! One measurement at a time, and only on a quiet machine.
//!
//! The lock is a `flock` on one file per user, so the kernel frees it however its
//! holder ends. The holder writes its PID into the file; that text is only consulted
//! while the lock is held. A measurement started by another one (a measured command
//! that itself runs `rplens`) runs under its ancestor's lock.
use crate::{artifacts::Admission, config::Machine, process};
use anyhow::{Context, Result, bail, ensure};
use std::{
    collections::BTreeMap,
    fmt,
    fs::{self, File, OpenOptions, TryLockError},
    io::{Seek, Write},
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

/// Overrides the lock file, for tests or to share a lock with another tool.
pub const LOCK_ENV: &str = "RPLENS_LOCK_FILE";
/// Reads `proc` and `sys` below this directory instead of `/`. For tests; the
/// substitution is printed and archived.
pub const ROOT_ENV: &str = "RPLENS_MACHINE_ROOT";
const POLL: Duration = Duration::from_secs(5);

/// The machine was locked or busy for the whole wait. Nothing was measured.
#[derive(Debug)]
pub struct Refused(pub String);
impl fmt::Display for Refused {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "refused to measure: {}", self.0)
    }
}
impl std::error::Error for Refused {}

/// A private per-user directory for the lock and driver sockets.
pub fn runtime_dir() -> Result<PathBuf> {
    let dir = match std::env::var_os("XDG_RUNTIME_DIR").filter(|v| !v.is_empty()) {
        Some(dir) => PathBuf::from(dir).join("rplens"),
        None => shared_runtime_dir(),
    };
    private_dir(&dir)?;
    Ok(dir)
}
#[cfg(unix)]
fn shared_runtime_dir() -> PathBuf {
    // SAFETY: geteuid has no preconditions.
    let user = unsafe { libc::geteuid() };
    std::env::temp_dir().join(format!("rplens-{user}"))
}
#[cfg(not(unix))]
fn shared_runtime_dir() -> PathBuf {
    std::env::temp_dir().join("rplens")
}
/// Create `dir` for this user only, or accept it if it already is.
pub(crate) fn private_dir(dir: &Path) -> Result<()> {
    let mut builder = fs::DirBuilder::new();
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    match builder.create(dir) {
        Err(e) if e.kind() != std::io::ErrorKind::AlreadyExists => {
            return Err(e).with_context(|| format!("create {}", dir.display()));
        }
        _ => {}
    }
    let metadata = fs::symlink_metadata(dir)?;
    ensure!(metadata.is_dir(), "{} is not a directory", dir.display());
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        // SAFETY: geteuid has no preconditions.
        ensure!(
            metadata.uid() == unsafe { libc::geteuid() },
            "{} belongs to another user",
            dir.display()
        );
    }
    Ok(())
}

enum Lock {
    Held(#[allow(dead_code, reason = "dropping the file releases the lock")] File),
    /// An ancestor process holds it for this one.
    Inherited,
}
/// Admits measurements one at a time once the machine is quiet.
pub struct Gate {
    pub lock_file: PathBuf,
    pub root: PathBuf,
    pub limits: Machine,
    pub poll: Duration,
    /// Measure on a busy machine anyway; the archive says so.
    pub allow_busy: bool,
    lock: Option<Lock>,
    lock_waited: Duration,
    quiet_waited: Duration,
}
impl Gate {
    pub fn new(limits: &Machine, allow_busy: bool) -> Result<Self> {
        limits.validate()?;
        let lock_file = match std::env::var_os(LOCK_ENV).filter(|v| !v.is_empty()) {
            Some(path) => path.into(),
            None => runtime_dir()?.join("machine.lock"),
        };
        let root = std::env::var_os(ROOT_ENV).filter(|v| !v.is_empty());
        if let Some(root) = &root {
            eprintln!(
                "rplens: {ROOT_ENV} is set; machine readings come from {}, not this machine",
                root.display()
            );
        }
        Ok(Self {
            lock_file,
            root: root.map_or_else(|| "/".into(), PathBuf::from),
            limits: limits.clone(),
            poll: POLL,
            allow_busy,
            lock: None,
            lock_waited: Duration::ZERO,
            quiet_waited: Duration::ZERO,
        })
    }
    /// Take the machine lock, waiting at most `lock_timeout_ms`. It is held until the
    /// gate is dropped, so builds, waits and launches of one command stay together.
    pub fn lock(&mut self, purpose: &str) -> Result<()> {
        if self.lock.is_some() {
            return Ok(());
        }
        let mut file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&self.lock_file)
            .with_context(|| format!("open the machine lock {}", self.lock_file.display()))?;
        let limit = Duration::from_millis(self.limits.lock_timeout_ms);
        let started = Instant::now();
        let mut announced = false;
        loop {
            match file.try_lock() {
                Ok(()) => break,
                Err(TryLockError::WouldBlock) => {}
                Err(TryLockError::Error(e)) => return Err(e).context("take the machine lock"),
            }
            let holder = fs::read_to_string(&self.lock_file).unwrap_or_default();
            if inherited(&holder) {
                self.lock = Some(Lock::Inherited);
                return Ok(());
            }
            let holder = holder.lines().next().unwrap_or("an unnamed process");
            if started.elapsed() >= limit {
                bail!(Refused(format!(
                    "another measurement held {} for {} ms ({holder})",
                    self.lock_file.display(),
                    limit.as_millis()
                )));
            }
            if !announced {
                eprintln!(
                    "rplens: waiting up to {} ms for another measurement ({holder})",
                    limit.as_millis()
                );
                announced = true;
            }
            pause((limit - started.elapsed().min(limit)).min(Duration::from_millis(100)))?;
        }
        self.lock_waited = started.elapsed();
        file.set_len(0)?;
        file.rewind()?;
        writeln!(file, "{} {}", std::process::id(), purpose)?;
        self.lock = Some(Lock::Held(file));
        Ok(())
    }
    /// Wait at most `quiet_timeout_ms` for a quiet machine. After a busy reading the
    /// machine must read quiet twice, one poll apart: averages lag the work they count.
    pub fn admit(&mut self) -> Result<Admission> {
        ensure!(
            self.lock.is_some(),
            "take the machine lock before measuring"
        );
        let limit = Duration::from_millis(self.limits.quiet_timeout_ms);
        let started = Instant::now();
        let mut needed = 1;
        let mut announced = false;
        loop {
            let readings = readings(&self.root);
            let reasons = busy(&readings, &self.limits);
            if reasons.is_empty() {
                needed -= 1;
            } else {
                needed = 2;
            }
            if needed == 0 || self.allow_busy {
                if !reasons.is_empty() {
                    eprintln!(
                        "rplens: measuring on a busy machine as requested ({})",
                        reasons.join(", ")
                    );
                }
                self.quiet_waited += started.elapsed();
                return Ok(self.admission(readings, reasons));
            }
            let why = if reasons.is_empty() {
                "quiet only just now".into()
            } else {
                reasons.join(", ")
            };
            if started.elapsed() >= limit {
                bail!(Refused(format!(
                    "the machine did not become quiet within {} ms ({why}); --allow-busy measures anyway and records that",
                    limit.as_millis()
                )));
            }
            if !announced {
                eprintln!(
                    "rplens: waiting up to {} ms for a quiet machine ({why})",
                    limit.as_millis()
                );
                announced = true;
            }
            pause(self.poll.min(limit - started.elapsed().min(limit)))?;
        }
    }
    fn admission(&self, readings: BTreeMap<String, f64>, reasons: Vec<String>) -> Admission {
        Admission {
            lock_file: self.lock_file.to_string_lossy().into(),
            lock_inherited: matches!(self.lock, Some(Lock::Inherited)),
            lock_waited_ms: self.lock_waited.as_millis() as u64,
            quiet: reasons.is_empty(),
            quiet_waited_ms: self.quiet_waited.as_millis() as u64,
            busy_reasons: reasons,
            readings_root: self.root.to_string_lossy().into(),
            readings,
            limits: self.limits.clone(),
        }
    }
}
#[cfg(target_os = "linux")]
fn inherited(holder: &str) -> bool {
    holder
        .split_whitespace()
        .next()
        .and_then(|pid| pid.parse().ok())
        .is_some_and(|pid| crate::procfs::ancestors().contains(&pid))
}
#[cfg(not(target_os = "linux"))]
fn inherited(_: &str) -> bool {
    false
}
/// Sleep in short pieces so that an interrupt ends the wait.
fn pause(duration: Duration) -> Result<()> {
    let until = Instant::now() + duration;
    loop {
        ensure!(!process::interrupted(), "measurement interrupted");
        let left = until.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Ok(());
        }
        std::thread::sleep(left.min(Duration::from_millis(50)));
    }
}

/// What the machine says about itself. Unreadable values are absent, never zero.
pub fn readings(root: &Path) -> BTreeMap<String, f64> {
    let mut values = BTreeMap::new();
    let mut insert = |name: &str, value: Option<f64>| {
        if let Some(value) = value.filter(|v| v.is_finite()) {
            values.insert(name.to_owned(), value);
        }
    };
    let read = |path: &str| fs::read_to_string(root.join(path)).ok();
    insert(
        "load_1m",
        read("proc/loadavg").and_then(|t| t.split_whitespace().next()?.parse().ok()),
    );
    insert(
        "cpu_pressure_avg10_percent",
        read("proc/pressure/cpu").and_then(|t| {
            t.lines()
                .find_map(|l| l.strip_prefix("some "))?
                .split_whitespace()
                .find_map(|f| f.strip_prefix("avg10="))?
                .parse()
                .ok()
        }),
    );
    insert(
        "logical_cpus",
        std::thread::available_parallelism()
            .ok()
            .map(|n| n.get() as f64),
    );
    insert(
        "on_battery",
        on_battery(root).map(|b| f64::from(u8::from(b))),
    );
    values
}
/// Known only when the machine has a battery: true when no other supply is online.
fn on_battery(root: &Path) -> Option<bool> {
    let mut battery = false;
    let mut external = false;
    for supply in fs::read_dir(root.join("sys/class/power_supply"))
        .ok()?
        .flatten()
    {
        let read = |name: &str| fs::read_to_string(supply.path().join(name)).unwrap_or_default();
        // A wireless mouse reports a battery too, with scope "Device".
        if read("type").trim() == "Battery" {
            battery |= read("scope").trim() != "Device";
        } else {
            external |= read("online").trim() == "1";
        }
    }
    battery.then_some(!external)
}
/// Why a machine with these readings is not quiet; empty when it is.
pub fn busy(readings: &BTreeMap<String, f64>, limits: &Machine) -> Vec<String> {
    let mut reasons = Vec::new();
    let load = readings.get("load_1m");
    let pressure = readings.get("cpu_pressure_avg10_percent");
    if load.is_none() && pressure.is_none() {
        reasons.push("neither load nor CPU pressure can be read".into());
    }
    if let Some(p) = pressure.filter(|p| **p > limits.max_cpu_pressure_percent) {
        reasons.push(format!(
            "CPU pressure {p}% > {}%",
            limits.max_cpu_pressure_percent
        ));
    }
    let allowed = limits.max_load_per_cpu * readings.get("logical_cpus").copied().unwrap_or(1.0);
    if let Some(load) = load.filter(|l| **l > allowed) {
        reasons.push(format!("load {load} > {allowed}"));
    }
    if !limits.allow_battery && readings.get("on_battery").is_some_and(|b| *b > 0.0) {
        reasons.push("running on battery".into());
    }
    reasons
}

#[cfg(test)]
mod tests {
    use super::*;
    /// A pretend machine: the lock and every reading live in a temporary directory.
    struct Fake(tempfile::TempDir);
    impl Fake {
        fn new() -> Result<Self> {
            let fake = Self(tempfile::tempdir()?);
            fs::create_dir_all(fake.0.path().join("proc/pressure"))?;
            fake.set("0.10", "0.00")?;
            Ok(fake)
        }
        fn set(&self, load: &str, pressure: &str) -> Result<()> {
            let proc = self.0.path().join("proc");
            fs::write(proc.join("loadavg"), format!("{load} 0 0 1/2 3\n"))?;
            fs::write(
                proc.join("pressure/cpu"),
                format!(
                    "some avg10={pressure} avg60=0.00 avg300=0.00 total=1\nfull avg10=99.00 avg60=0 avg300=0 total=0\n"
                ),
            )?;
            Ok(())
        }
        fn supply(&self, name: &str, files: &[(&str, &str)]) -> Result<()> {
            let dir = self.0.path().join("sys/class/power_supply").join(name);
            fs::create_dir_all(&dir)?;
            for (file, text) in files {
                fs::write(dir.join(file), format!("{text}\n"))?;
            }
            Ok(())
        }
        fn gate(&self, lock_ms: u64, quiet_ms: u64) -> Gate {
            Gate {
                lock_file: self.0.path().join("machine.lock"),
                root: self.0.path().into(),
                limits: Machine {
                    lock_timeout_ms: lock_ms,
                    quiet_timeout_ms: quiet_ms,
                    ..Default::default()
                },
                poll: Duration::from_millis(20),
                allow_busy: false,
                lock: None,
                lock_waited: Duration::ZERO,
                quiet_waited: Duration::ZERO,
            }
        }
    }
    /// Generous: another test's child may briefly share an open lock file.
    const SOON: u64 = 30_000;

    #[test]
    fn a_second_measurement_waits_then_is_refused_and_a_released_lock_is_taken() -> Result<()> {
        let fake = Fake::new()?;
        let mut first = fake.gate(SOON, SOON);
        first.lock("first run")?;
        first.lock("still the first run")?;
        let started = Instant::now();
        let error = fake.gate(200, SOON).lock("second").unwrap_err();
        assert!(started.elapsed() >= Duration::from_millis(200));
        assert!(error.is::<Refused>(), "{error:#}");
        let holder = format!("{} first run", std::process::id());
        assert!(error.to_string().contains(&holder), "{error:#}");
        let release = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(100));
            drop(first);
        });
        let mut second = fake.gate(SOON, SOON);
        second.lock("second")?;
        release.join().unwrap();
        assert!(second.admit()?.lock_waited_ms > 0);
        Ok(())
    }
    #[test]
    fn nothing_is_admitted_without_the_lock() -> Result<()> {
        assert!(Fake::new()?.gate(0, 0).admit().is_err());
        Ok(())
    }
    #[test]
    fn a_busy_machine_is_refused_unless_busy_is_allowed() -> Result<()> {
        let fake = Fake::new()?;
        fake.set("0.10", "40.00")?;
        let mut gate = fake.gate(SOON, 100);
        gate.lock("test")?;
        let error = gate.admit().unwrap_err();
        assert!(error.is::<Refused>());
        assert!(error.to_string().contains("CPU pressure 40%"), "{error:#}");
        gate.allow_busy = true;
        let admitted = gate.admit()?;
        assert!(!admitted.quiet && admitted.busy_reasons.len() == 1);
        Ok(())
    }
    #[test]
    fn a_wait_ends_once_the_machine_reads_quiet_twice() -> Result<()> {
        let fake = Fake::new()?;
        fake.set("900", "40.00")?;
        let mut gate = fake.gate(SOON, SOON);
        gate.lock("test")?;
        let admitted = std::thread::scope(|scope| {
            scope.spawn(|| {
                std::thread::sleep(Duration::from_millis(100));
                fake.set("0.10", "0.00").unwrap();
            });
            gate.admit()
        })?;
        assert!(admitted.quiet && admitted.quiet_waited_ms >= 100);
        assert_eq!(admitted.readings["load_1m"], 0.1);
        Ok(())
    }
    #[test]
    fn unreadable_and_battery_machines_are_not_quiet() -> Result<()> {
        let limits = Machine::default();
        let empty = tempfile::tempdir()?;
        assert_eq!(busy(&readings(empty.path()), &limits).len(), 1);
        let fake = Fake::new()?;
        let why = || busy(&readings(fake.0.path()), &limits);
        fake.supply("mouse", &[("type", "Battery"), ("scope", "Device")])?;
        assert!(why().is_empty());
        fake.supply("BAT0", &[("type", "Battery")])?;
        fake.supply("AC", &[("type", "Mains"), ("online", "0")])?;
        assert_eq!(why(), ["running on battery"]);
        fake.supply("AC", &[("online", "1")])?;
        assert!(why().is_empty());
        // One readable value is enough; a nonsensical one is not a reading.
        fake.set("nan", "0.00")?;
        assert!(!readings(fake.0.path()).contains_key("load_1m"));
        assert!(why().is_empty());
        Ok(())
    }
}
