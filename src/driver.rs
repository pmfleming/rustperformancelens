//! The line protocol between the lens and a resident target, and the target's side of it.
//!
//! Both sides write UTF-8 lines over one Unix stream socket. A launched target connects
//! to `RPLENS_DRIVER_SOCKET`; a target the lens attaches to listens on a socket of its
//! own and the lens connects. The conversation is the same either way:
//!
//! ```text
//! target → lens   ready 1                  started and usable; 1 is the protocol version
//! lens → target   step 7 open bluetooth    do this; 7 identifies the step
//! target → lens   mark 7 first_frame       optional named moment within the step
//! target → lens   done 7                   finished; the next step may be sent
//! target → lens   fail 7 no such panel     the step could not be carried out
//! ```
//!
//! End of stream means the lens has finished. An attached target keeps running.
use crate::config::is_name;
use anyhow::{Context, Result, bail, ensure};
use std::{
    fmt,
    io::{BufRead, BufReader, Read, Write},
    os::unix::net::UnixStream,
    sync::Arc,
};

pub const PROTOCOL: u32 = 1;
/// Names the socket a launched target connects to.
pub const SOCKET_ENV: &str = "RPLENS_DRIVER_SOCKET";
/// Names the file a launched target creates when it only signals readiness.
pub const READY_FILE_ENV: &str = "RPLENS_READY_FILE";
/// Longest accepted line, so a confused peer cannot exhaust memory.
pub const MAX_LINE: usize = 64 * 1024;

/// A line from the target.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Signal {
    Ready,
    Mark { id: u64, name: String },
    Done { id: u64 },
    Fail { id: u64, reason: String },
}
impl fmt::Display for Signal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Ready => write!(f, "ready {PROTOCOL}"),
            Self::Mark { id, name } => write!(f, "mark {id} {name}"),
            Self::Done { id } => write!(f, "done {id}"),
            Self::Fail { id, reason } => write!(f, "fail {id} {reason}"),
        }
    }
}
impl Signal {
    pub fn parse(line: &str) -> Result<Self> {
        let (verb, rest) = line.split_once(' ').unwrap_or((line, ""));
        let (id, text) = rest.split_once(' ').unwrap_or((rest, ""));
        let id = |what: &str| -> Result<u64> {
            id.parse()
                .with_context(|| format!("{what} without a step number: {line:?}"))
        };
        Ok(match verb {
            "ready" => {
                ensure!(
                    rest == PROTOCOL.to_string(),
                    "target speaks driver protocol {rest:?}; this lens speaks {PROTOCOL}"
                );
                Self::Ready
            }
            "mark" => {
                ensure!(is_name(text), "invalid mark name: {line:?}");
                Self::Mark {
                    id: id("mark")?,
                    name: text.into(),
                }
            }
            "done" => {
                ensure!(text.is_empty(), "unexpected text after done: {line:?}");
                Self::Done { id: id("done")? }
            }
            "fail" => Self::Fail {
                id: id("fail")?,
                reason: text.into(),
            },
            _ => bail!("unknown driver signal {line:?}"),
        })
    }
}

/// One request from the lens. `command` is the scenario's `send` text, verbatim.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Step {
    pub id: u64,
    pub command: String,
}

/// The target's end of the conversation.
pub struct Target {
    lines: BufReader<UnixStream>,
    reporter: Reporter,
}
impl Target {
    /// Connect when the lens launched this process; `None` in an ordinary run.
    pub fn from_env() -> Result<Option<Self>> {
        std::env::var_os(SOCKET_ENV)
            .map(|path| {
                let stream = UnixStream::connect(&path)
                    .with_context(|| format!("connect to the lens at {}", path.display()))?;
                Self::new(stream)
            })
            .transpose()
    }
    /// Serve a connection accepted on the target's own socket (attach mode).
    pub fn new(stream: UnixStream) -> Result<Self> {
        let reporter = Reporter(Arc::new(stream.try_clone()?));
        Ok(Self {
            lines: BufReader::new(stream),
            reporter,
        })
    }
    /// A handle for reporting from another thread, such as the one that draws frames.
    pub fn reporter(&self) -> Reporter {
        self.reporter.clone()
    }
    /// Say that startup is complete. Send it once, before the first `next_step`.
    pub fn ready(&self) -> Result<()> {
        self.reporter.send(&Signal::Ready)
    }
    /// Block until the next step; `None` once the lens has finished.
    pub fn next_step(&mut self) -> Result<Option<Step>> {
        let mut line = String::new();
        let limit = MAX_LINE as u64 + 1;
        if self.lines.by_ref().take(limit).read_line(&mut line)? == 0 {
            return Ok(None);
        }
        let text = line.strip_suffix('\n').context("incomplete driver line")?;
        let (id, command) = text
            .strip_prefix("step ")
            .and_then(|rest| rest.split_once(' '))
            .with_context(|| format!("unknown driver request {text:?}"))?;
        Ok(Some(Step {
            id: id.parse().context("invalid step number")?,
            command: command.into(),
        }))
    }
}

/// Reports step progress. Clones share the connection and may be sent between threads.
#[derive(Clone)]
pub struct Reporter(Arc<UnixStream>);
impl Reporter {
    pub fn mark(&self, id: u64, name: &str) -> Result<()> {
        ensure!(is_name(name), "invalid mark name {name:?}");
        self.send(&Signal::Mark {
            id,
            name: name.into(),
        })
    }
    pub fn done(&self, id: u64) -> Result<()> {
        self.send(&Signal::Done { id })
    }
    pub fn fail(&self, id: u64, reason: &str) -> Result<()> {
        self.send(&Signal::Fail {
            id,
            reason: reason.replace(char::is_control, " "),
        })
    }
    fn send(&self, signal: &Signal) -> Result<()> {
        // One write per line keeps lines from different threads whole.
        (&*self.0).write_all(format!("{signal}\n").as_bytes())?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn signals_round_trip_and_malformed_lines_are_rejected() {
        for signal in [
            Signal::Ready,
            Signal::Mark {
                id: 7,
                name: "first_frame".into(),
            },
            Signal::Done { id: 7 },
            Signal::Fail {
                id: 7,
                reason: "no such panel".into(),
            },
        ] {
            assert_eq!(Signal::parse(&signal.to_string()).unwrap(), signal);
        }
        for line in [
            "",
            "ready",
            "ready 2",
            "ready 1 x",
            "mark 7",
            "mark x first",
            "mark 7 two words",
            "done",
            "done x",
            "done 7 x",
            "fail",
            "hello 1",
        ] {
            assert!(Signal::parse(line).is_err(), "{line:?}");
        }
    }
    #[test]
    fn a_target_reads_steps_until_the_lens_leaves() -> Result<()> {
        let (lens, target) = UnixStream::pair()?;
        let mut target = Target::new(target)?;
        target.ready()?;
        (&lens).write_all(b"step 1 open bluetooth now\n")?;
        let step = target.next_step()?.context("step")?;
        assert_eq!((step.id, step.command.as_str()), (1, "open bluetooth now"));
        let reporter = target.reporter();
        std::thread::spawn(move || reporter.mark(1, "first_frame"))
            .join()
            .unwrap()?;
        target.reporter().fail(1, "two\nlines")?;
        lens.shutdown(std::net::Shutdown::Write)?;
        assert!(target.next_step()?.is_none());
        drop(target);
        let mut heard = String::new();
        (&lens).read_to_string(&mut heard)?;
        assert_eq!(heard, "ready 1\nmark 1 first_frame\nfail 1 two lines\n");
        Ok(())
    }
}
