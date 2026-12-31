use crate::{
    analysis,
    artifacts::{Mode, ProfileStatus, RunStatus, Verdict},
    config::Config,
    evidence, imports,
    machine::{self, Gate},
    report, runner,
};
#[cfg(unix)]
use crate::{
    history::{self, History},
    procfs, resident,
};
use anyhow::{Context, Result, bail, ensure};
use clap::{Args, Parser, Subcommand};
use std::{collections::BTreeMap, fs, path::PathBuf};

#[derive(Parser)]
#[command(
    name = "rplens",
    version,
    about = "Measure Rust workloads, isolate resource cost, and verify improvements"
)]
pub struct Cli {
    #[arg(long, global = true, default_value = "rplens.toml")]
    config: PathBuf,
    #[command(subcommand)]
    command: Commands,
}
#[derive(Subcommand)]
enum Commands {
    /// Create a starter config without overwriting an existing file.
    Init,
    /// Inspect tools and project metadata without running a workload.
    Doctor,
    /// List declared workload contracts.
    Catalog,
    /// Run independent native launches and publish raw evidence plus a report.
    Measure(RunArgs),
    /// Launch a target that keeps running, or attach to one, and enforce its budgets.
    #[cfg(unix)]
    Resident(ResidentArgs),
    /// Inspect and compare runs recorded across time.
    #[cfg(unix)]
    History {
        /// The store; default: the config's `history`, then
        /// $XDG_STATE_HOME/rplens/perf.db.
        #[arg(long, global = true)]
        history: Option<PathBuf>,
        #[command(subcommand)]
        command: HistoryCommands,
    },
    /// Run semantic probes. Coverage imports are available separately.
    Count {
        #[command(flatten)]
        run: RunArgs,
        #[arg(long, default_value = "probe")]
        collector: String,
    },
    /// Capture a separate Linux perf CPU profile (not native latency evidence).
    Profile {
        scenario: String,
        #[arg(long, default_value = "default")]
        variant: String,
        #[arg(long, default_value = "cpu")]
        collector: String,
        #[command(flatten)]
        gate: GateArgs,
    },
    /// Compare two archived complete runs using matched launch indices.
    Compare {
        #[arg(long)]
        baseline: PathBuf,
        #[arg(long)]
        candidate: PathBuf,
        #[arg(long)]
        output: Option<PathBuf>,
    },
    /// Run randomized, blocked A/B launches for two declared variants.
    Experiment {
        scenario: String,
        #[arg(long, default_value = "default")]
        baseline: String,
        #[arg(long)]
        candidate: String,
        #[arg(long, default_value_t = 42)]
        seed: u64,
        #[command(flatten)]
        gate: GateArgs,
    },
    /// Print normalized resource and operation observations.
    Ledger {
        #[arg(long)]
        run: PathBuf,
    },
    /// Fail on missing evidence, budget violations, or a regression comparison.
    /// Requires declared budgets or a --baseline: nothing to enforce is not a pass.
    Check {
        #[arg(long)]
        run: PathBuf,
        #[arg(long)]
        baseline: Option<PathBuf>,
    },
    /// Render a standalone HTML report from content-validated evidence.
    Report {
        #[arg(long)]
        run: PathBuf,
        #[arg(long)]
        output: Option<PathBuf>,
    },
    /// Export a content-validated Turso run as portable JSON.
    Export {
        #[arg(long)]
        run: PathBuf,
        #[arg(long)]
        output: PathBuf,
    },
    /// Import backend output as unverified diagnostics; never as a fresh native run.
    Ingest {
        #[arg(value_parser=["criterion","coverage","folded"])]
        kind: String,
        #[arg(long)]
        input: PathBuf,
        #[arg(long)]
        output: PathBuf,
    },
}
#[derive(Args)]
struct RunArgs {
    #[arg(default_value = "all")]
    scenario: String,
    #[arg(long, default_value = "default")]
    variant: String,
    #[arg(long)]
    launches: Option<usize>,
    #[arg(long, value_delimiter = ',')]
    sizes: Option<Vec<u64>>,
    #[arg(long)]
    no_probes: bool,
    #[command(flatten)]
    gate: GateArgs,
}
/// When a measurement may start. Defaults come from the config's `[machine]` table.
#[derive(Args)]
struct GateArgs {
    /// Longest wait for another measurement to finish.
    #[arg(long)]
    lock_timeout_ms: Option<u64>,
    /// Longest wait for the machine to become quiet.
    #[arg(long)]
    quiet_timeout_ms: Option<u64>,
    /// Measure even on a busy machine; the archive and history say so.
    #[arg(long)]
    allow_busy: bool,
}
impl GateArgs {
    /// Hold the machine lock for the rest of the command.
    fn lock(&self, config: &Config, purpose: &str) -> Result<Gate> {
        let mut limits = config.machine.clone();
        if let Some(ms) = self.lock_timeout_ms {
            limits.lock_timeout_ms = ms;
        }
        if let Some(ms) = self.quiet_timeout_ms {
            limits.quiet_timeout_ms = ms;
        }
        let mut gate = Gate::new(&limits, self.allow_busy)?;
        gate.lock(&format!("{} {purpose}", config.project_name))?;
        Ok(gate)
    }
}
#[cfg(unix)]
#[derive(Args)]
struct ResidentArgs {
    scenario: String,
    #[arg(long, conflicts_with_all = ["attach_pid", "attach_name"])]
    variant: Option<String>,
    /// Tag the run with the panel it measures.
    #[arg(long)]
    panel: Option<String>,
    /// The commit the target was built from; default: the checkout's.
    #[arg(long)]
    commit: Option<String>,
    #[arg(long, conflicts_with_all = ["attach_pid", "attach_name"])]
    launches: Option<usize>,
    /// Measure this running process and leave it running.
    #[arg(long, conflicts_with = "attach_name")]
    attach_pid: Option<u32>,
    /// The same, for the only process of this user with this name.
    #[arg(long)]
    attach_name: Option<String>,
    /// The running target's own driver socket; needed when the scenario has steps.
    #[arg(long)]
    socket: Option<PathBuf>,
    /// The history store; see `rplens history`.
    #[arg(long)]
    history: Option<PathBuf>,
    #[command(flatten)]
    gate: GateArgs,
}
#[cfg(unix)]
#[derive(Subcommand)]
enum HistoryCommands {
    /// Print matching runs as JSON, newest first.
    List {
        #[arg(long)]
        project: Option<String>,
        #[arg(long)]
        target: Option<String>,
        #[arg(long)]
        scenario: Option<String>,
        #[arg(long)]
        panel: Option<String>,
        #[arg(long, default_value_t = 20)]
        limit: usize,
    },
    /// Describe how two recorded runs differ. This is not a statistical verdict.
    Compare {
        #[arg(long)]
        baseline: String,
        #[arg(long)]
        candidate: String,
    },
    /// Record a run directory: one from `measure`, or one whose recording failed.
    Record {
        #[arg(long)]
        run: PathBuf,
    },
}
pub fn execute(cli: Cli) -> Result<i32> {
    crate::process::install_interrupt_handler()?;
    match cli.command {
        Commands::Init => {
            use std::io::Write;
            let mut f = fs::File::create_new(&cli.config)?;
            f.write_all(include_bytes!("../examples/starter.toml"))?;
            println!(
                "Created {}. Set command and scenario obligations before measuring.",
                cli.config.display()
            );
            Ok(0)
        }
        Commands::Doctor => doctor(&cli.config),
        Commands::Catalog => {
            let c = Config::load(&cli.config)?;
            println!("{}", serde_json::to_string_pretty(&c.scenarios)?);
            Ok(0)
        }
        Commands::Measure(args) => run(&cli.config, args, Mode::Native),
        Commands::Count {
            run: args,
            collector,
        } => {
            ensure!(
                collector == "probe",
                "coverage counting is not qualified for automatic loop attribution; use `ingest coverage --input LLVM_EXPORT --output artifact.json` for explicit region diagnostics"
            );
            run(&cli.config, args, Mode::Probe)
        }
        #[cfg(unix)]
        Commands::Resident(args) => measure_resident(&cli.config, args),
        #[cfg(unix)]
        Commands::History { history, command } => inspect_history(&cli.config, history, command),
        Commands::Profile {
            scenario,
            variant,
            collector,
            gate,
        } => {
            ensure!(collector == "cpu", "only the CPU profiler is implemented");
            let c = Config::load(&cli.config)?;
            let _gate = gate.lock(&c, &scenario)?;
            let (dir, status) = runner::profile(&c, &scenario, &variant)?;
            println!("{}", dir.display());
            Ok(if status == ProfileStatus::Completed {
                0
            } else {
                2
            })
        }
        Commands::Compare {
            baseline,
            candidate,
            output,
        } => {
            let a = evidence::read_run(&baseline)?;
            let b = evidence::read_run(&candidate)?;
            let c = analysis::compare(&a, &b)?;
            if let Some(path) = output {
                ensure!(!path.exists(), "comparison output already exists");
                evidence::write_json(&path, &c)?;
                report::write_comparison(&c, &path.with_extension("html"))?;
            }
            println!("{}", serde_json::to_string_pretty(&c)?);
            Ok(comparison_exit(c.status))
        }
        Commands::Experiment {
            scenario,
            baseline,
            candidate,
            seed,
            gate,
        } => {
            let config = Config::load(&cli.config)?;
            let mut gate = gate.lock(&config, &scenario)?;
            let (a, b, c) = runner::experiment_gated(
                &config,
                &scenario,
                &baseline,
                &candidate,
                seed,
                Some(&mut gate),
            )?;
            println!(
                "baseline: {}\ncandidate: {}\ncomparison: {}\nstatus: {}",
                a.display(),
                b.display(),
                b.join("comparison.html").display(),
                c.status
            );
            Ok(comparison_exit(c.status))
        }
        Commands::Ledger { run } => {
            let r = evidence::read_run(&run)?;
            println!("{}", serde_json::to_string_pretty(&r.analysis.ledger)?);
            Ok(0)
        }
        Commands::Check { run, baseline } => {
            let mut r = evidence::read_run(&run)?;
            ensure!(
                !r.scenario.budgets.is_empty() || baseline.is_some(),
                "nothing to enforce: scenario {} declares no budgets and no --baseline was given; an undeclared budget is not a pass",
                r.scenario_id
            );
            r.analysis = analysis::analyze(&r);
            println!("{}", serde_json::to_string_pretty(&r.analysis.budgets)?);
            let mut code = if analysis::gate(&r) { 0 } else { 2 };
            if let Some(baseline) = baseline {
                let b = evidence::read_run(&baseline)?;
                let c = analysis::compare(&b, &r)?;
                println!("comparison: {}", c.status);
                code = code.max(comparison_exit(c.status));
            }
            Ok(code)
        }
        Commands::Report { run, output } => {
            let mut r = evidence::read_run(&run)?;
            r.analysis = analysis::analyze(&r);
            let p = output.unwrap_or_else(|| {
                if run.is_dir() {
                    run.join("report.html")
                } else {
                    run.with_file_name("report.html")
                }
            });
            report::write_run(&r, &p)?;
            println!("{}", p.display());
            Ok(0)
        }
        Commands::Ingest {
            kind,
            input,
            output,
        } => {
            ensure!(!output.exists(), "import output exists");
            let value = imports::ingest(&kind, &input)?;
            evidence::write_json(&output, &value)?;
            println!("{} (imported_unverified)", output.display());
            Ok(0)
        }
        Commands::Export { run, output } => {
            ensure!(!output.exists(), "export output exists");
            evidence::write_json(&output, &evidence::read_run(&run)?)?;
            println!("{}", output.display());
            Ok(0)
        }
    }
}
fn comparison_exit(status: Verdict) -> i32 {
    match status {
        Verdict::Improved | Verdict::NoMaterialChange => 0,
        Verdict::Inconclusive => 3,
        Verdict::Regressed | Verdict::Incomparable => 2,
    }
}
fn run(path: &std::path::Path, args: RunArgs, mode: Mode) -> Result<i32> {
    let mut c = Config::load(path)?;
    let ids: Vec<_> = if args.scenario == "all" {
        let exiting = c.scenarios.iter().filter(|(_, s)| s.resident.is_none());
        let ids: Vec<_> = exiting.map(|(id, _)| id.clone()).collect();
        ensure!(
            !ids.is_empty(),
            "every scenario is resident; measure one with `rplens resident SCENARIO`"
        );
        ids
    } else {
        c.scenario(&args.scenario)?;
        vec![args.scenario]
    };
    for id in &ids {
        let s = c
            .scenarios
            .get_mut(id)
            .context("selected scenario disappeared")?;
        s.variant(&args.variant)?;
        if args.no_probes {
            s.collect_probes = false;
        }
        if let Some(n) = args.launches {
            s.launches = n;
        }
        if let Some(sizes) = &args.sizes {
            s.sizes = sizes.clone();
        }
        s.validate(id)?;
    }
    let mut gate = args.gate.lock(&c, &ids.join(" "))?;
    let mut code = 0;
    for id in ids {
        if crate::process::interrupted() {
            return Ok(130);
        }
        // Probe counts do not depend on how busy the machine is.
        let quiet = (mode == Mode::Native).then_some(&mut gate);
        match runner::measure_gated(&c, &id, &args.variant, mode, quiet) {
            Ok(dir) => {
                let run = evidence::read_run(&dir)?;
                println!("{}", dir.display());
                if run.status != RunStatus::Completed {
                    code = 2;
                }
            }
            Err(e) if e.is::<machine::Refused>() => return Err(e),
            Err(e) => {
                eprintln!("{id}: {e:#}");
                code = 2;
            }
        }
    }
    Ok(code)
}
#[cfg(unix)]
fn history_path(flag: Option<PathBuf>, config: Option<&Config>) -> Result<PathBuf> {
    flag.or_else(|| config?.history.clone())
        .map_or_else(history::default_path, Ok)
}
#[cfg(unix)]
fn measure_resident(path: &std::path::Path, args: ResidentArgs) -> Result<i32> {
    let mut config = Config::load(path)?;
    let id = &args.scenario;
    config.scenario(id)?;
    if let Some(n) = args.launches
        && let Some(s) = config.scenarios.get_mut(id)
    {
        s.launches = n;
        s.validate(id)?;
    }
    let process = match (args.attach_pid, &args.attach_name) {
        (Some(pid), _) => Some(procfs::identify(pid)?),
        (None, Some(name)) => Some(procfs::find(name)?),
        (None, None) => None,
    };
    ensure!(
        process.is_some() || args.socket.is_none(),
        "--socket names a running target's socket; add --attach-pid or --attach-name"
    );
    let request = runner::ResidentRequest {
        variant: args.variant,
        panel: args.panel,
        commit: args.commit,
        attach: process.map(|process| resident::Attachment {
            process,
            socket: args.socket,
        }),
    };
    // Opened first, so that an unusable history costs no measurement.
    let store = History::open(&history_path(args.history, Some(&config))?)?;
    let mut gate = args.gate.lock(&config, id)?;
    let dir = runner::resident(&config, id, &request, Some(&mut gate))?;
    drop(gate);
    println!("{}", dir.display());
    let run = evidence::read_run(&dir)?;
    for issue in run
        .issues
        .iter()
        .chain(run.trials.iter().flat_map(|t| &t.issues))
    {
        eprintln!("rplens: {issue}");
    }
    print!("{}", report::summarize(&run));
    store.record(&run, &dir).with_context(|| {
        format!(
            "measured, but not recorded; retry with `rplens history record --run {}`",
            dir.display()
        )
    })?;
    if let Some(previous) = store.previous(&run.run_id)? {
        let difference = history::difference(&previous, &store.get(&run.run_id)?)?;
        println!("{}", serde_json::to_string_pretty(&difference)?);
    }
    Ok(if analysis::gate(&run) { 0 } else { 2 })
}
#[cfg(unix)]
fn inspect_history(
    config: &std::path::Path,
    flag: Option<PathBuf>,
    command: HistoryCommands,
) -> Result<i32> {
    let config = config.exists().then(|| Config::load(config)).transpose()?;
    let path = history_path(flag, config.as_ref())?;
    match command {
        HistoryCommands::List {
            project,
            target,
            scenario,
            panel,
            limit,
        } => {
            let runs = History::open_existing(&path)?.list(&history::Filter {
                project,
                target,
                scenario,
                panel,
                limit,
            })?;
            println!("{}", serde_json::to_string_pretty(&runs)?);
        }
        HistoryCommands::Compare {
            baseline,
            candidate,
        } => {
            let store = History::open_existing(&path)?;
            let difference = history::difference(&store.get(&baseline)?, &store.get(&candidate)?)?;
            println!("{}", serde_json::to_string_pretty(&difference)?);
        }
        HistoryCommands::Record { run } => {
            let archive = evidence::read_run(&run)?;
            let directory = std::path::absolute(&run)?;
            let added = History::open(&path)?.record(&archive, &directory)?;
            println!(
                "{} {} in {}",
                archive.run_id,
                if added {
                    "recorded"
                } else {
                    "already recorded"
                },
                path.display()
            );
        }
    }
    Ok(0)
}
fn doctor(path: &std::path::Path) -> Result<i32> {
    let cwd = std::env::current_dir()?;
    let mut tools = BTreeMap::new();
    for p in [
        "cargo",
        "rustc",
        "perf",
        "llvm-profdata",
        "llvm-cov",
        "cargo-flamegraph",
        "valgrind",
    ] {
        let found = runner::resolve_executable(p, &cwd, None).ok();
        tools.insert(p,serde_json::json!({"path":found,"available":found.is_some(),"execution_permission_or_backend_qualification":"not_established"}));
    }
    let mut project = serde_json::Value::Null;
    if path.exists() {
        let c = Config::load(path)?;
        project = serde_json::json!({"name":c.project_name,"root":c.project_root,"scenarios":c.scenarios.keys().collect::<Vec<_>>(),"source_fingerprint":evidence::source(&c)?});
        if c.project_root.join("Cargo.toml").exists() {
            let result = std::process::Command::new("cargo")
                .args(["metadata", "--format-version", "1", "--no-deps", "--locked"])
                .current_dir(&c.project_root)
                .output();
            match result {
                Ok(o) if o.status.success() => {
                    project["cargo_metadata"] = serde_json::from_slice(&o.stdout)?
                }
                Ok(o) => {
                    project["cargo_metadata_error"] =
                        String::from_utf8_lossy(&o.stderr).into_owned().into()
                }
                Err(e) => project["cargo_metadata_error"] = e.to_string().into(),
            };
        }
    }
    let value = serde_json::json!({"schema_version":1,"environment":evidence::environment(),"tools":tools,"project":project,"machine_readings":machine::readings(std::path::Path::new("/")),"implemented_collectors":["native_process","probe","perf_record","resident_driver","resident_procfs"],"importers":["criterion","coverage","folded"],"limitations":["Linux perf permissions are tested only during profile collection.","Automatic coverage counting/loop mapping is not qualified.","Detailed allocation/syscall stacks, runtime adapters, reduction and bisection are not implemented.","Native timing with probes includes observer overhead; no automatic overhead correction is applied."]});
    println!("{}", serde_json::to_string_pretty(&value)?);
    if !cfg!(unix) {
        bail!("native resource collection is limited on this platform; see doctor output");
    }
    Ok(0)
}
