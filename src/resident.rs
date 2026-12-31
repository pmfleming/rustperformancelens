//! Drives and measures a target that keeps running.
//!
//! One session is: ready → rest → steps → rest → idle window → stop. Memory is read
//! when the target is ready, after the steps and after the idle window. Everything the
//! lens sent, heard and read is kept in the trial's `session.jsonl`.
use crate::{
    artifacts::{Metric, TrialStatus},
    config::{ProcessScope, Readiness, Resident},
    driver::{self, Signal},
    machine, process, procfs,
};
use anyhow::{Context, Result, bail, ensure};
use serde_json::json;
use std::{
    collections::BTreeMap,
    fmt, fs,
    io::{ErrorKind, Read, Write},
    os::{
        fd::{AsRawFd, RawFd},
        unix::{
            net::{UnixListener, UnixStream},
            process::{CommandExt, ExitStatusExt},
        },
    },
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::atomic::{AtomicU32, Ordering},
    time::{Duration, Instant},
};

pub const DRIVER_COLLECTOR: &str = "resident_driver";
pub const PROCFS_COLLECTOR: &str = "resident_procfs";
/// How often a wait looks for interrupts and a dead target. Signals from the target
/// wake the lens at once; only a ready file is polled, every millisecond.
const CHECK: Duration = Duration::from_millis(50);

/// A target that was already running. It is never signalled.
#[derive(Debug, Clone)]
pub struct Attachment {
    pub process: procfs::Identity,
    /// The target's own driver socket; needed only for steps.
    pub socket: Option<PathBuf>,
}

/// Why a session ended early, when that is not an ordinary failure.
#[derive(Debug)]
struct Ended(TrialStatus, String);
impl fmt::Display for Ended {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.1)
    }
}
impl std::error::Error for Ended {}

/// Launch `argv`, measure it, and stop it with everything it started.
#[allow(
    clippy::too_many_arguments,
    reason = "mirrors process::execute plus the resident plan"
)]
pub fn launch(
    plan: &Resident,
    argv: &[String],
    cwd: &Path,
    env: &BTreeMap<String, String>,
    stdout: &Path,
    stderr: &Path,
    log: &Path,
    timeout: Duration,
) -> Result<process::Outcome> {
    ensure!(!argv.is_empty(), "empty process command");
    ensure!(!process::interrupted(), "measurement interrupted");
    let rendezvous = Rendezvous::new()?;
    let mut command = Command::new(&argv[0]);
    command
        .args(&argv[1..])
        .current_dir(cwd)
        .envs(env)
        .env_remove(driver::SOCKET_ENV)
        .env_remove(driver::READY_FILE_ENV)
        .stdin(Stdio::null())
        .stdout(fs::File::create(stdout)?)
        .stderr(fs::File::create(stderr)?)
        .process_group(0);
    let listener = match plan.ready {
        Readiness::Socket => {
            command.env(driver::SOCKET_ENV, rendezvous.path());
            let listener = UnixListener::bind(rendezvous.path())?;
            listener.set_nonblocking(true)?;
            Some(listener)
        }
        Readiness::File => {
            command.env(driver::READY_FILE_ENV, rendezvous.path());
            None
        }
    };
    let start = Instant::now();
    let child = command
        .spawn()
        .with_context(|| format!("spawn {}", argv[0]))?;
    let pid = child.id();
    let mut session = Session {
        plan,
        scope: plan.processes.unwrap_or(ProcessScope::Tree),
        target: Running::Launched(Launched { child, exit: None }),
        timeout,
        start,
        metrics: vec![],
        events: vec![],
    };
    session.event("launched", json!({"pid":pid}));
    let result = session.after_launch(&rendezvous, listener);
    session.finish(result, log)
}
/// Measure a running target and leave it running.
pub fn attach(
    plan: &Resident,
    to: &Attachment,
    log: &Path,
    timeout: Duration,
) -> Result<process::Outcome> {
    let mut session = Session {
        plan,
        scope: plan.processes.unwrap_or(ProcessScope::Process),
        target: Running::Attached(to.process.clone()),
        timeout,
        start: Instant::now(),
        metrics: vec![],
        events: vec![],
    };
    session.event(
        "attached",
        json!({"pid":to.process.pid,"start_ticks":to.process.start_ticks}),
    );
    let result = session.after_attach(to.socket.as_deref());
    session.finish(result, log)
}

/// A private directory holding one launch's socket or ready file. Run directories can
/// exceed the length limit of socket addresses.
struct Rendezvous(PathBuf);
impl Rendezvous {
    fn new() -> Result<Self> {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let dir = machine::runtime_dir()?.join(format!("driver-{}-{n}", std::process::id()));
        machine::private_dir(&dir)?;
        let rendezvous = Self(dir);
        // An earlier process with this PID may have been killed before cleaning up.
        match fs::remove_file(rendezvous.path()) {
            Err(e) if e.kind() != ErrorKind::NotFound => Err(e.into()),
            _ => Ok(rendezvous),
        }
    }
    fn path(&self) -> PathBuf {
        self.0.join("ready")
    }
}
impl Drop for Rendezvous {
    fn drop(&mut self) {
        let _ = fs::remove_file(self.path());
        let _ = fs::remove_dir(&self.0);
    }
}

struct Launched {
    child: Child,
    exit: Option<std::process::ExitStatus>,
}
impl Launched {
    fn exited(&mut self) -> Result<bool> {
        if self.exit.is_none() {
            self.exit = self.child.try_wait()?;
        }
        Ok(self.exit.is_some())
    }
    fn signal_group(&self, signal: libc::c_int) {
        // SAFETY: a negative PID names the process group created for this child.
        unsafe {
            libc::kill(-(self.child.id() as libc::pid_t), signal);
        }
    }
    /// Ask the group to stop, wait, then kill what is left of it.
    fn stop(&mut self, grace: Duration) -> Result<&'static str> {
        let mut how = "already_exited";
        if !self.exited()? {
            how = "sigterm";
            self.signal_group(libc::SIGTERM);
            let asked = Instant::now();
            while !self.exited()? && asked.elapsed() < grace {
                std::thread::sleep(Duration::from_millis(5));
            }
        }
        self.signal_group(libc::SIGKILL);
        if self.exit.is_none() {
            how = "sigkill";
            self.exit = Some(self.child.wait()?);
        }
        Ok(how)
    }
}
impl Drop for Launched {
    /// Nothing the lens started outlives it, whatever went wrong.
    fn drop(&mut self) {
        if self.exit.is_none() {
            self.signal_group(libc::SIGKILL);
            let _ = self.child.wait();
        }
    }
}
enum Running {
    Launched(Launched),
    Attached(procfs::Identity),
}
impl Running {
    fn pid(&self) -> u32 {
        match self {
            Self::Launched(l) => l.child.id(),
            Self::Attached(identity) => identity.pid,
        }
    }
    fn check(&mut self) -> Result<()> {
        if process::interrupted() {
            bail!(Ended(
                TrialStatus::Interrupted,
                "measurement interrupted".into()
            ));
        }
        match self {
            Self::Launched(l) => {
                if l.exited()? {
                    let status = l.exit.map(|s| s.to_string()).unwrap_or_default();
                    bail!("the target exited during the measurement ({status})");
                }
                Ok(())
            }
            Self::Attached(identity) => identity
                .verify()
                .context("the target exited during the measurement"),
        }
    }
}

struct Session<'a> {
    plan: &'a Resident,
    scope: ProcessScope,
    target: Running,
    timeout: Duration,
    start: Instant,
    metrics: Vec<Metric>,
    /// Written at the end, so that logging does not disturb what is timed.
    events: Vec<serde_json::Value>,
}
impl Session<'_> {
    fn event(&mut self, event: &str, data: serde_json::Value) {
        let at_ms = self.start.elapsed().as_secs_f64() * 1000.0;
        self.events
            .push(json!({"at_ms":at_ms,"event":event,"data":data}));
    }
    fn after_launch(
        &mut self,
        rendezvous: &Rendezvous,
        listener: Option<UnixListener>,
    ) -> Result<()> {
        let deadline = self.start + self.timeout;
        let (ready_at, connection) = match listener {
            Some(listener) => {
                let (ready_at, connection) = self.accept(&listener, deadline)?;
                (ready_at, Some(connection))
            }
            None => (self.wait_for_file(&rendezvous.path(), deadline)?, None),
        };
        let cold = milliseconds(ready_at - self.start);
        self.event("ready", json!({"cold_start_ms":cold}));
        self.metrics.push(Metric {
            collector: DRIVER_COLLECTOR.into(),
            ..Metric::process("cold_start_ms", "ms", cold, "process_launch_to_ready")
        });
        self.scenario(connection)
    }
    fn after_attach(&mut self, socket: Option<&Path>) -> Result<()> {
        let connection = match socket {
            Some(path) => {
                let stream = UnixStream::connect(path).with_context(|| {
                    format!("connect to the target's driver socket {}", path.display())
                })?;
                let mut connection = Connection::new(stream);
                self.expect_ready(&mut connection, Instant::now() + self.timeout)?;
                Some(connection)
            }
            None => None,
        };
        self.scenario(connection)
    }
    fn accept(
        &mut self,
        listener: &UnixListener,
        deadline: Instant,
    ) -> Result<(Instant, Connection)> {
        loop {
            self.wait_readable(listener.as_raw_fd(), deadline, "readiness")?;
            match listener.accept() {
                Ok((stream, _)) => {
                    let mut connection = Connection::new(stream);
                    let at = self.expect_ready(&mut connection, deadline)?;
                    return Ok((at, connection));
                }
                Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::Interrupted) => {}
                Err(e) => return Err(e).context("accept the target's connection"),
            }
        }
    }
    fn wait_for_file(&mut self, path: &Path, deadline: Instant) -> Result<Instant> {
        let mut checked = Instant::now();
        while !path.exists() {
            let now = Instant::now();
            if now >= deadline {
                return Err(self.timed_out("readiness"));
            }
            if now - checked >= CHECK {
                self.target.check()?;
                checked = now;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        Ok(Instant::now())
    }
    fn expect_ready(&mut self, from: &mut Connection, deadline: Instant) -> Result<Instant> {
        match self.hear(from, deadline, "readiness")? {
            (Signal::Ready, at) => Ok(at),
            (other, _) => bail!("the target sent {other:?} before it was ready"),
        }
    }
    fn timed_out(&self, what: &str) -> anyhow::Error {
        anyhow::Error::new(Ended(
            TrialStatus::TimedOut,
            format!(
                "timed out after {} ms waiting for {what}",
                self.timeout.as_millis()
            ),
        ))
    }
    /// Block until `fd` is readable, noticing interrupts and a dead target.
    fn wait_readable(&mut self, fd: RawFd, deadline: Instant, what: &str) -> Result<()> {
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            let mut poll = libc::pollfd {
                fd,
                events: libc::POLLIN,
                revents: 0,
            };
            // Round up so the last fraction of a millisecond does not spin.
            let wait = left.min(CHECK).as_millis() as libc::c_int + 1;
            // SAFETY: `poll` is one valid pollfd for the duration of the call.
            let ready = unsafe { libc::poll(&mut poll, 1, wait) };
            if ready > 0 {
                return Ok(());
            }
            if ready < 0 {
                let error = std::io::Error::last_os_error();
                if error.kind() != ErrorKind::Interrupted {
                    return Err(error).context("wait for the target");
                }
            }
            self.target.check()?;
            if left.is_zero() {
                return Err(self.timed_out(what));
            }
        }
    }
    /// The next signal and the moment it arrived.
    fn hear(
        &mut self,
        from: &mut Connection,
        deadline: Instant,
        what: &str,
    ) -> Result<(Signal, Instant)> {
        loop {
            if let Some((line, at)) = from.take_line()? {
                return Ok((Signal::parse(&line)?, at));
            }
            self.wait_readable(from.stream.as_raw_fd(), deadline, what)?;
            if !from.fill()? {
                // A crash closes the socket a moment before the process can be reaped.
                std::thread::sleep(Duration::from_millis(20));
                self.target.check()?;
                bail!("the target closed its driver connection while the lens waited for {what}");
            }
        }
    }
    fn scenario(&mut self, connection: Option<Connection>) -> Result<()> {
        self.read_memory("ready")?;
        if !self.plan.steps.is_empty() {
            let mut connection = connection
                .context("the scenario has steps, but the target has no driver socket")?;
            self.rest(self.plan.settle_ms)?;
            self.steps(&mut connection)?;
            self.read_memory("after_steps")?;
            // The connection stays open: closing it could wake an idle target.
            self.idle()?;
        } else {
            self.idle()?;
        }
        self.target.check()
    }
    fn steps(&mut self, connection: &mut Connection) -> Result<()> {
        let plan = self.plan;
        let mut id = 0;
        for iteration in 0..plan.warmup_iterations + plan.iterations {
            let warmup = iteration < plan.warmup_iterations;
            for step in &plan.steps {
                id += 1;
                let (elapsed, marks) = self
                    .step(connection, id, step)
                    .with_context(|| format!("step {id} ({})", step.send))?;
                self.event(
                    "step",
                    json!({"id":id,"iteration":iteration,"warmup":warmup,"send":step.send,"until":step.until,"elapsed_ms":elapsed,"signals_ms":marks}),
                );
                if let Some(name) = step.metric.as_ref().filter(|_| !warmup) {
                    self.metrics.push(Metric {
                        operation: Some(step.send.clone()),
                        collector: DRIVER_COLLECTOR.into(),
                        ..Metric::process(
                            name,
                            "ms",
                            elapsed,
                            &format!("step_sent_to_{}", step.until),
                        )
                    });
                }
            }
            self.rest(plan.between_ms)?;
        }
        Ok(())
    }
    /// Send one step; return its duration and when each of its signals arrived.
    fn step(
        &mut self,
        connection: &mut Connection,
        id: u64,
        step: &crate::config::ResidentStep,
    ) -> Result<(f64, BTreeMap<String, f64>)> {
        let line = format!("step {id} {}\n", step.send);
        let sent = Instant::now();
        connection.stream.write_all(line.as_bytes())?;
        let deadline = sent + self.timeout;
        let mut signals = BTreeMap::new();
        loop {
            let (signal, at) = self.hear(connection, deadline, "the step to finish")?;
            let at = milliseconds(at - sent);
            match signal {
                Signal::Mark { id: of, name } if of == id => {
                    ensure!(
                        name != "done" && signals.insert(name.clone(), at).is_none(),
                        "the target repeated or misused mark {name}"
                    );
                }
                Signal::Done { id: of } if of == id => {
                    signals.insert("done".into(), at);
                    let elapsed = *signals.get(&step.until).with_context(|| {
                        format!("the target finished without the mark {}", step.until)
                    })?;
                    return Ok((elapsed, signals));
                }
                Signal::Fail { id: of, reason } if of == id => {
                    bail!("the target reported failure: {reason}")
                }
                other => bail!("unexpected signal {other:?}"),
            }
        }
    }
    fn rest(&mut self, ms: u64) -> Result<()> {
        let until = Instant::now() + Duration::from_millis(ms);
        loop {
            self.target.check()?;
            let left = until.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Ok(());
            }
            std::thread::sleep(left.min(CHECK));
        }
    }
    fn members(&self) -> Result<BTreeMap<u32, procfs::Stat>> {
        let pid = self.target.pid();
        let members = match self.scope {
            ProcessScope::Process => BTreeMap::from([(pid, procfs::stat(pid)?)]),
            ProcessScope::Tree => {
                let group = matches!(self.target, Running::Launched(_)).then_some(pid);
                procfs::tree(pid, group)?
            }
        };
        ensure!(
            members.get(&pid).is_some_and(|s| !s.zombie),
            "the target exited during the measurement"
        );
        ensure!(
            !members.contains_key(&std::process::id()),
            "the lens runs inside the target's process tree; use processes = \"process\""
        );
        Ok(members)
    }
    fn scope_name(&self) -> &'static str {
        match self.scope {
            ProcessScope::Process => "process",
            ProcessScope::Tree => "process_tree",
        }
    }
    fn observe(&mut self, name: &str, unit: &str, value: f64, scope: &str, trigger: Option<&str>) {
        self.metrics.push(Metric {
            trigger: trigger.map(str::to_owned),
            collector: PROCFS_COLLECTOR.into(),
            ..Metric::process(name, unit, value, &format!("{}_{scope}", self.scope_name()))
        });
    }
    fn read_memory(&mut self, when: &str) -> Result<()> {
        let mut total = procfs::Memory { pss: 0, rss: 0 };
        let mut processes = vec![];
        for (pid, _) in self.members()?.into_iter().filter(|(_, s)| !s.zombie) {
            let memory = match procfs::memory(pid) {
                Ok(memory) => memory,
                // A child that exited after it was listed uses no memory.
                Err(_) if pid != self.target.pid() && procfs::stat(pid).is_err() => continue,
                Err(e) => return Err(e),
            };
            total.pss += memory.pss;
            total.rss += memory.rss;
            processes.push(json!({"pid":pid,"name":procfs::name(pid),"pss_bytes":memory.pss,"rss_bytes":memory.rss}));
        }
        self.event("memory", json!({"when":when,"processes":processes}));
        self.observe("pss_bytes", "bytes", total.pss as f64, "sum", Some(when));
        // Pages shared between processes count once in each.
        self.observe("rss_bytes", "bytes", total.rss as f64, "sum", Some(when));
        Ok(())
    }
    /// Clock ticks used so far. In a tree, finished children count once reaped.
    fn cpu_ticks(&self) -> Result<u64> {
        let tree = self.scope == ProcessScope::Tree;
        Ok(self
            .members()?
            .values()
            .map(|s| s.own_ticks + if tree { s.reaped_ticks } else { 0 })
            .sum())
    }
    fn idle(&mut self) -> Result<()> {
        self.rest(self.plan.settle_ms)?;
        if self.plan.idle_window_ms > 0 {
            let before = self.cpu_ticks()?;
            let from = Instant::now();
            self.rest(self.plan.idle_window_ms)?;
            let window = from.elapsed();
            let after = self.cpu_ticks()?;
            let used = after
                .checked_sub(before)
                .context("a process left the target during the idle window; its CPU is unknown")?;
            let seconds = used as f64 / procfs::ticks_per_second()?;
            let percent = seconds / window.as_secs_f64() * 100.0;
            self.event(
                "idle",
                json!({"window_ms":milliseconds(window),"cpu_ticks":used,"cpu_percent":percent}),
            );
            self.observe(
                "idle_cpu_percent",
                "percent",
                percent,
                "share_of_one_cpu",
                None,
            );
        }
        self.read_memory("after_idle")
    }
    /// Stop a launched target, write the evidence, and say how the session went.
    fn finish(mut self, result: Result<()>, log: &Path) -> Result<process::Outcome> {
        let (status, issues) = match &result {
            Ok(()) => (TrialStatus::Completed, vec![]),
            Err(e) => (
                e.downcast_ref::<Ended>()
                    .map_or(TrialStatus::Failed, |ended| ended.0),
                vec![format!("{e:#}")],
            ),
        };
        let mut exit_code = None;
        if let Running::Launched(launched) = &mut self.target {
            let how = launched.stop(Duration::from_millis(self.plan.stop_timeout_ms))?;
            let exit = launched.exit;
            exit_code = exit.and_then(|s| s.code());
            let signal = exit.and_then(|s| s.signal());
            self.event(
                "stopped",
                json!({"by":how,"exit_code":exit_code,"signal":signal}),
            );
        }
        let mut lines = String::new();
        for event in &self.events {
            lines.push_str(&event.to_string());
            lines.push('\n');
        }
        fs::write(log, lines)?;
        Ok(process::Outcome {
            pid: self.target.pid(),
            status,
            exit_code,
            metrics: self.metrics,
            issues,
        })
    }
}
fn milliseconds(duration: Duration) -> f64 {
    duration.as_secs_f64() * 1000.0
}

/// Splits the target's bytes into lines, remembering when each arrived.
struct Connection {
    stream: UnixStream,
    pending: Vec<u8>,
    read_at: Instant,
}
impl Connection {
    fn new(stream: UnixStream) -> Self {
        Self {
            stream,
            pending: vec![],
            read_at: Instant::now(),
        }
    }
    fn take_line(&mut self) -> Result<Option<(String, Instant)>> {
        let Some(end) = self.pending.iter().position(|b| *b == b'\n') else {
            ensure!(
                self.pending.len() <= driver::MAX_LINE,
                "the target sent an overlong line"
            );
            return Ok(None);
        };
        let line: Vec<u8> = self.pending.drain(..=end).collect();
        let line = String::from_utf8(line).context("the target sent invalid UTF-8")?;
        Ok(Some((line.trim_end().into(), self.read_at)))
    }
    /// Read what is available; false at end of stream.
    fn fill(&mut self) -> Result<bool> {
        let mut buffer = [0; 4096];
        let n = match self.stream.read(&mut buffer) {
            Ok(n) => n,
            Err(e) if e.kind() == ErrorKind::Interrupted => return Ok(true),
            Err(e) if e.kind() == ErrorKind::ConnectionReset => 0,
            Err(e) => return Err(e).context("read from the target"),
        };
        self.read_at = Instant::now();
        self.pending.extend_from_slice(&buffer[..n]);
        Ok(n > 0)
    }
}
