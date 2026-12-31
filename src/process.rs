//! Process execution without shell interpolation; output is streamed to files.
use crate::artifacts::{Metric, TrialStatus};
use anyhow::{Context, Result, bail, ensure};
use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::{Duration, Instant},
};

pub struct Outcome {
    pub pid: u32,
    pub status: TrialStatus,
    pub exit_code: Option<i32>,
    pub metrics: Vec<Metric>,
    pub issues: Vec<String>,
}
pub fn execute(
    argv: &[String],
    cwd: &Path,
    env: &BTreeMap<String, String>,
    stdout: &Path,
    stderr: &Path,
    timeout: Duration,
) -> Result<Outcome> {
    ensure!(!argv.is_empty(), "empty process command");
    ensure!(!interrupted(), "measurement interrupted");
    let mut c = Command::new(&argv[0]);
    c.args(&argv[1..])
        .current_dir(cwd)
        .envs(env)
        .stdin(Stdio::null())
        .stdout(fs::File::create(stdout)?)
        .stderr(fs::File::create(stderr)?);
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        c.process_group(0);
    }
    let start = Instant::now();
    let mut child = c.spawn().with_context(|| format!("spawn {}", argv[0]))?;
    #[cfg(unix)]
    {
        wait_unix(&mut child, start, timeout)
    }
    #[cfg(not(unix))]
    {
        let mut timed_out = false;
        let status = loop {
            if let Some(s) = child.try_wait()? {
                break s;
            }
            if start.elapsed() >= timeout {
                timed_out = true;
                child.kill()?;
                break child.wait()?;
            }
            std::thread::sleep(Duration::from_millis(2));
        };
        Ok(Outcome {
            pid: child.id(),
            status: if timed_out {
                TrialStatus::TimedOut
            } else if status.success() {
                TrialStatus::Completed
            } else {
                TrialStatus::Failed
            },
            exit_code: status.code(),
            metrics: vec![Metric::process(
                "wall_ms",
                "ms",
                start.elapsed().as_secs_f64() * 1000.0,
                "process_launch_to_reap",
            )],
            issues: vec![],
        })
    }
}
#[cfg(unix)]
fn kill_group(pid: libc::pid_t) {
    // SAFETY: a negative child pid identifies the process group created above.
    unsafe {
        libc::kill(-pid, libc::SIGKILL);
    }
}

#[cfg(unix)]
static INTERRUPTED: std::sync::OnceLock<std::sync::Arc<std::sync::atomic::AtomicBool>> =
    std::sync::OnceLock::new();
/// Install CLI cancellation handling. Library callers may choose their own handlers.
pub fn install_interrupt_handler() -> Result<()> {
    #[cfg(unix)]
    {
        let flag = INTERRUPTED
            .get_or_init(|| std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)))
            .clone();
        signal_hook::flag::register(signal_hook::consts::SIGINT, flag.clone())?;
        signal_hook::flag::register(signal_hook::consts::SIGTERM, flag)?;
    }
    Ok(())
}
pub fn interrupted() -> bool {
    #[cfg(unix)]
    {
        INTERRUPTED
            .get()
            .is_some_and(|f| f.load(std::sync::atomic::Ordering::Relaxed))
    }
    #[cfg(not(unix))]
    {
        false
    }
}

#[cfg(feature = "cli")]
pub(crate) fn build(
    config: &crate::config::Config,
    target: &crate::config::CargoTarget,
    dir: &Path,
    env: &BTreeMap<String, String>,
) -> Result<PathBuf> {
    let mut args = vec![
        "cargo".into(),
        "build".into(),
        "--locked".into(),
        "--message-format=json-render-diagnostics".into(),
        "--manifest-path".into(),
        config
            .project_root
            .join(&target.manifest_path)
            .to_string_lossy()
            .into(),
        "--profile".into(),
        target.profile.clone(),
    ];
    if let Some(p) = &target.package {
        args.extend(["--package".into(), p.clone()]);
    }
    if let Some(bin) = &target.bin {
        args.extend(["--bin".into(), bin.clone()]);
    }
    if let Some(example) = &target.example {
        args.extend(["--example".into(), example.clone()]);
    }
    if !target.features.is_empty() {
        args.extend(["--features".into(), target.features.join(",")]);
    }
    if target.no_default_features {
        args.push("--no-default-features".into());
    }
    let stdout = dir.join("build.jsonl");
    let stderr = dir.join("build.stderr");
    let out = execute(
        &args,
        &config.project_root,
        env,
        &stdout,
        &stderr,
        Duration::from_millis(target.timeout_ms),
    )?;
    ensure!(
        out.status == TrialStatus::Completed,
        "cargo build failed; see {}",
        stderr.display()
    );
    let mut binaries = Vec::new();
    for line in fs::read_to_string(stdout)?.lines() {
        if let Ok(v) = serde_json::from_str::<serde_json::Value>(line)
            && v["reason"] == "compiler-artifact"
            && v["target"]["name"].as_str() == target.bin.as_deref().or(target.example.as_deref())
            && let Some(p) = v["executable"].as_str()
        {
            binaries.push(PathBuf::from(p));
        }
    }
    binaries.sort();
    binaries.dedup();
    ensure!(
        binaries.len() == 1,
        "Cargo did not identify exactly one requested executable"
    );
    Ok(binaries.remove(0))
}
/// Resolve a program to an absolute path without following symlinks. Multi-call
/// binaries (coreutils, busybox), toolchain proxies and virtualenv interpreters
/// dispatch on the path they are invoked through, so the link itself is executed;
/// hashing it still covers the target's content.
pub fn resolve_executable(program: &str, cwd: &Path, path: Option<&String>) -> Result<PathBuf> {
    let p = Path::new(program);
    if p.components().count() > 1 || p.is_absolute() {
        let candidate: PathBuf = cwd.join(p).components().collect();
        ensure!(candidate.is_file(), "executable {program} does not exist");
        return Ok(candidate);
    }
    let search = path
        .cloned()
        .or_else(|| std::env::var("PATH").ok())
        .unwrap_or_default();
    for dir in std::env::split_paths(&search) {
        let candidate: PathBuf = cwd.join(dir).join(program).components().collect();
        if candidate.is_file() {
            return Ok(candidate);
        }
    }
    bail!("executable {program} is not on PATH")
}

#[cfg(unix)]
fn wait_child(child: &mut std::process::Child) -> Result<(i32, libc::rusage)> {
    let pid = child.id() as libc::pid_t;
    let mut status = 0;
    let mut usage = std::mem::MaybeUninit::uninit();
    loop {
        // SAFETY: both pointers are valid. Successful wait4 initializes usage before it is read.
        unsafe {
            if libc::wait4(pid, &mut status, 0, usage.as_mut_ptr()) == pid {
                return Ok((status, usage.assume_init()));
            }
        }
        let error = std::io::Error::last_os_error();
        if error.kind() == std::io::ErrorKind::Interrupted {
            continue;
        }
        kill_group(pid);
        let _ = child.wait();
        return Err(error.into());
    }
}
#[cfg(unix)]
fn wait_unix(
    child: &mut std::process::Child,
    start: Instant,
    timeout: Duration,
) -> Result<Outcome> {
    let pid = child.id();
    use std::sync::atomic::{AtomicBool, Ordering};
    let finished = AtomicBool::new(false);
    let (result, wall_ms, reason) = std::thread::scope(|scope| -> Result<_> {
        let monitor = scope.spawn(|| {
            while !finished.load(Ordering::Acquire) {
                let reason = if interrupted() {
                    Some(TrialStatus::Interrupted)
                } else if start.elapsed() >= timeout {
                    Some(TrialStatus::TimedOut)
                } else {
                    None
                };
                if let Some(reason) = reason {
                    kill_group(pid as libc::pid_t);
                    return reason;
                }
                std::thread::park_timeout(
                    timeout
                        .saturating_sub(start.elapsed())
                        .min(Duration::from_millis(10)),
                );
            }
            TrialStatus::Completed
        });
        let result = wait_child(child);
        let wall_ms = start.elapsed().as_secs_f64() * 1000.0;
        finished.store(true, Ordering::Release);
        monitor.thread().unpark();
        let reason = monitor
            .join()
            .map_err(|_| anyhow::anyhow!("process watchdog panicked"))?;
        Ok((result, wall_ms, reason))
    })?;
    kill_group(pid as libc::pid_t);
    let (status, usage) = result?;
    let code = libc::WIFEXITED(status).then(|| libc::WEXITSTATUS(status));
    let status = if reason != TrialStatus::Completed {
        reason
    } else if code == Some(0) {
        TrialStatus::Completed
    } else {
        TrialStatus::Failed
    };
    Ok(Outcome {
        pid,
        status,
        exit_code: code,
        metrics: resource_metrics(wall_ms, &usage),
        issues: vec![],
    })
}
#[cfg(unix)]
fn resource_metrics(wall_ms: f64, u: &libc::rusage) -> Vec<Metric> {
    let ms = |t: libc::timeval| t.tv_sec as f64 * 1000.0 + t.tv_usec as f64 / 1000.0;
    let rss = u.ru_maxrss as f64
        * if cfg!(target_os = "macos") {
            1.0
        } else {
            1024.0
        };
    [
        ("wall_ms", "ms", wall_ms, "process_launch_to_reap"),
        (
            "cpu_ms",
            "ms",
            ms(u.ru_utime) + ms(u.ru_stime),
            "waited_process_tree_cpu",
        ),
        (
            "peak_rss_bytes",
            "bytes",
            rss,
            "wait4_lifetime_max_rss_includes_pre_exec_not_concurrent_tree_peak",
        ),
        (
            "block_input_ops",
            "operations",
            u.ru_inblock as f64,
            "waited_process_tree_io",
        ),
        (
            "block_output_ops",
            "operations",
            u.ru_oublock as f64,
            "waited_process_tree_io",
        ),
        (
            "minor_faults",
            "faults",
            u.ru_minflt as f64,
            "waited_process_tree",
        ),
        (
            "major_faults",
            "faults",
            u.ru_majflt as f64,
            "waited_process_tree",
        ),
    ]
    .into_iter()
    .map(|(name, unit, value, scope)| Metric::process(name, unit, value, scope))
    .collect()
}
