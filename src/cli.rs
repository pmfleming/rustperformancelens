use crate::{
    analysis,
    artifacts::{Mode, ProfileStatus, RunStatus, Verdict},
    config::Config,
    evidence, imports, report, runner,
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
        Commands::Profile {
            scenario,
            variant,
            collector,
        } => {
            ensure!(collector == "cpu", "only the CPU profiler is implemented");
            let c = Config::load(&cli.config)?;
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
        } => {
            let config = Config::load(&cli.config)?;
            let (a, b, c) = runner::experiment(&config, &scenario, &baseline, &candidate, seed)?;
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
        c.scenarios.keys().cloned().collect()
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
    let mut code = 0;
    for id in ids {
        if crate::process::interrupted() {
            return Ok(130);
        }
        match runner::measure(&c, &id, &args.variant, mode) {
            Ok(dir) => {
                let run = evidence::read_run(&dir)?;
                println!("{}", dir.display());
                if run.status != RunStatus::Completed {
                    code = 2;
                }
            }
            Err(e) => {
                eprintln!("{id}: {e:#}");
                code = 2;
            }
        }
    }
    Ok(code)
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
    let value = serde_json::json!({"schema_version":1,"environment":evidence::environment(),"tools":tools,"project":project,"implemented_collectors":["native_process","probe","perf_record"],"importers":["criterion","coverage","folded"],"limitations":["Linux perf permissions are tested only during profile collection.","Automatic coverage counting/loop mapping is not qualified.","Detailed allocation/syscall stacks, runtime adapters, reduction and bisection are not implemented.","Native timing with probes includes observer overhead; no automatic overhead correction is applied."]});
    println!("{}", serde_json::to_string_pretty(&value)?);
    if !cfg!(unix) {
        bail!("native resource collection is limited on this platform; see doctor output");
    }
    Ok(0)
}
