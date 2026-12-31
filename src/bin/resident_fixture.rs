//! A tiny program that keeps running, with planted defects, for testing the driver.
#[cfg(not(unix))]
fn main() {
    eprintln!("the resident fixture needs Unix sockets");
    std::process::exit(1);
}
#[cfg(unix)]
fn main() -> anyhow::Result<()> {
    fixture::run()
}
#[cfg(unix)]
mod fixture {
    use anyhow::{Context, Result, bail};
    use rust_performance_lens::driver::{READY_FILE_ENV, Target};
    use std::{hint::black_box, os::unix::net::UnixListener, thread, time::Duration};

    #[derive(Default)]
    struct Options {
        listen: Option<String>,
        burn: bool,
        burning_child: bool,
        allocate_mib: usize,
        ignore_term: bool,
        never_ready: bool,
        exit_early: bool,
    }
    fn options() -> Result<Options> {
        let mut o = Options::default();
        let mut args = std::env::args().skip(1);
        while let Some(arg) = args.next() {
            let mut value = || args.next().context("missing value");
            match arg.as_str() {
                "--listen" => o.listen = Some(value()?),
                "--allocate-mib" => o.allocate_mib = value()?.parse()?,
                "--burn" => o.burn = true,
                "--burning-child" => o.burning_child = true,
                "--ignore-term" => o.ignore_term = true,
                "--never-ready" => o.never_ready = true,
                "--exit-early" => o.exit_early = true,
                _ => bail!("unknown option {arg}"),
            }
        }
        Ok(o)
    }
    pub fn run() -> Result<()> {
        let o = options()?;
        if o.exit_early {
            std::process::exit(3);
        }
        if o.ignore_term {
            // SAFETY: ignoring a signal installs no handler.
            unsafe {
                libc::signal(libc::SIGTERM, libc::SIG_IGN);
            }
        }
        // Written, so that the pages are resident.
        let memory = black_box(vec![1u8; o.allocate_mib * 1024 * 1024]);
        if o.burn {
            thread::spawn(|| {
                loop {
                    black_box(0);
                }
            });
        }
        if o.burning_child {
            std::process::Command::new(std::env::current_exe()?)
                .arg("--burn")
                .env_remove(READY_FILE_ENV)
                .env_remove(rust_performance_lens::driver::SOCKET_ENV)
                .spawn()?;
        }
        if o.never_ready {
            sleep_forever();
        }
        if let Some(path) = o.listen {
            for stream in UnixListener::bind(path)?.incoming() {
                serve(Target::new(stream?)?)?;
            }
        }
        if let Some(path) = std::env::var_os(READY_FILE_ENV) {
            std::fs::write(path, "")?;
        }
        if let Some(target) = Target::from_env()? {
            serve(target)?;
        }
        black_box(&memory);
        sleep_forever()
    }
    fn sleep_forever() -> ! {
        loop {
            thread::sleep(Duration::from_secs(3600));
        }
    }
    fn serve(mut target: Target) -> Result<()> {
        target.ready()?;
        let reporter = target.reporter();
        while let Some(step) = target.next_step()? {
            let (verb, _) = step.command.split_once(' ').unwrap_or((&step.command, ""));
            match verb {
                "open" | "open-slowly" => {
                    let slow = if verb == "open" { 1 } else { 150 };
                    thread::sleep(Duration::from_millis(slow));
                    reporter.mark(step.id, "first_frame")?;
                    thread::sleep(Duration::from_millis(20));
                }
                "close" => {}
                "hang" => sleep_forever(),
                "crash" => std::process::exit(3),
                "refuse" => {
                    reporter.fail(step.id, "no such panel")?;
                    continue;
                }
                _ => bail!("unknown step {}", step.command),
            }
            reporter.done(step.id)?;
        }
        Ok(())
    }
}
