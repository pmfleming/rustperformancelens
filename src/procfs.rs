//! Linux process facts: identity, CPU time, memory and process trees.
use anyhow::{Context, Result, bail, ensure};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::{Path, PathBuf},
};

/// The fields of `/proc/PID/stat` the lens uses.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Stat {
    pub zombie: bool,
    pub parent: u32,
    pub group: u32,
    /// User and system time of this process, in clock ticks.
    pub own_ticks: u64,
    /// The same for children it has waited for.
    pub reaped_ticks: u64,
    pub start_ticks: u64,
}
pub fn parse_stat(text: &str) -> Result<Stat> {
    // The command name may itself contain spaces and parentheses.
    let (_, rest) = text.rsplit_once(')').context("malformed process stat")?;
    let fields: Vec<_> = rest.split_whitespace().collect();
    // Field numbers as in proc_pid_stat(5); field 3 is the first after the name.
    let field = |n: usize| fields.get(n - 3).copied().context("short process stat");
    let number = |n: usize| -> Result<u64> { field(n)?.parse().context("invalid process stat") };
    Ok(Stat {
        zombie: matches!(field(3)?, "Z" | "X"),
        parent: number(4)?.try_into()?,
        group: number(5)?.try_into()?,
        own_ticks: number(14)? + number(15)?,
        reaped_ticks: number(16)? + number(17)?,
        start_ticks: number(22)?,
    })
}
pub fn stat(pid: u32) -> Result<Stat> {
    parse_stat(
        &fs::read_to_string(format!("/proc/{pid}/stat"))
            .with_context(|| format!("process {pid} is not running"))?,
    )
}
pub fn ticks_per_second() -> Result<f64> {
    // SAFETY: sysconf takes no pointers.
    let ticks = unsafe { libc::sysconf(libc::_SC_CLK_TCK) };
    ensure!(ticks > 0, "cannot determine the clock tick");
    Ok(ticks as f64)
}

/// A process that cannot be confused with a later one reusing its PID.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Identity {
    pub pid: u32,
    pub start_ticks: u64,
    pub executable: PathBuf,
}
/// Identify a running process of the current user.
pub fn identify(pid: u32) -> Result<Identity> {
    use std::os::unix::fs::MetadataExt;
    let owner = fs::metadata(format!("/proc/{pid}"))
        .with_context(|| format!("process {pid} is not running"))?
        .uid();
    // SAFETY: geteuid has no preconditions.
    ensure!(
        owner == unsafe { libc::geteuid() },
        "process {pid} belongs to another user"
    );
    Ok(Identity {
        pid,
        start_ticks: stat(pid)?.start_ticks,
        executable: fs::read_link(format!("/proc/{pid}/exe"))
            .with_context(|| format!("read the executable of process {pid}"))?,
    })
}
impl Identity {
    pub fn verify(&self) -> Result<()> {
        let now = stat(self.pid)?;
        ensure!(
            now.start_ticks == self.start_ticks && !now.zombie,
            "process {} exited",
            self.pid
        );
        Ok(())
    }
}

fn processes() -> Result<BTreeMap<u32, Stat>> {
    let mut found = BTreeMap::new();
    for entry in fs::read_dir("/proc")? {
        // Processes may exit while the directory is read.
        if let Some(pid) = entry?.file_name().to_str().and_then(|n| n.parse().ok())
            && let Ok(stat) = stat(pid)
        {
            found.insert(pid, stat);
        }
    }
    Ok(found)
}
/// `root`, everything descended from it, and everything in process group `group`.
pub fn tree(root: u32, group: Option<u32>) -> Result<BTreeMap<u32, Stat>> {
    let all = processes()?;
    let mut members: BTreeSet<u32> = all
        .iter()
        .filter(|(pid, s)| **pid == root || Some(s.group) == group)
        .map(|(pid, _)| *pid)
        .collect();
    loop {
        let more: Vec<_> = all
            .iter()
            .filter(|(pid, s)| members.contains(&s.parent) && !members.contains(pid))
            .map(|(pid, _)| *pid)
            .collect();
        if more.is_empty() {
            break;
        }
        members.extend(more);
    }
    Ok(all
        .into_iter()
        .filter(|(pid, _)| members.contains(pid))
        .collect())
}
/// This process's ancestors, parent first.
pub fn ancestors() -> Vec<u32> {
    let mut chain = Vec::new();
    let mut pid = std::process::id();
    while let Ok(s) = stat(pid)
        && s.parent > 0
        && !chain.contains(&s.parent)
    {
        pid = s.parent;
        chain.push(pid);
    }
    chain
}

/// Bytes from `/proc/PID/smaps_rollup`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Memory {
    pub pss: u64,
    pub rss: u64,
}
pub fn parse_memory(text: &str) -> Result<Memory> {
    let field = |name: &str| -> Result<u64> {
        let value = text
            .lines()
            .find_map(|l| l.strip_prefix(name)?.strip_prefix(':'))
            .with_context(|| format!("smaps_rollup has no {name}"))?;
        let kib: u64 = value
            .trim()
            .strip_suffix("kB")
            .context("unexpected smaps_rollup unit")?
            .trim()
            .parse()?;
        kib.checked_mul(1024).context("memory overflow")
    };
    Ok(Memory {
        pss: field("Pss")?,
        rss: field("Rss")?,
    })
}
pub fn memory(pid: u32) -> Result<Memory> {
    parse_memory(
        &fs::read_to_string(format!("/proc/{pid}/smaps_rollup"))
            .with_context(|| format!("read the memory of process {pid}"))?,
    )
}
/// The kernel's short name of a process.
pub fn name(pid: u32) -> Option<String> {
    Some(
        fs::read_to_string(format!("/proc/{pid}/comm"))
            .ok()?
            .trim_end()
            .into(),
    )
}

/// The single process of this user called `wanted`: its command name, executable file
/// name, or the file name it was invoked as. The lens and its ancestors never match.
pub fn find(wanted: &str) -> Result<Identity> {
    ensure!(!wanted.is_empty(), "empty process name");
    let mut skip = ancestors();
    skip.push(std::process::id());
    let file_name = |p: &Path| p.file_name().map(|n| n.to_string_lossy().into_owned());
    let mut matches = Vec::new();
    for (pid, stat) in processes()? {
        if stat.zombie || skip.contains(&pid) {
            continue;
        }
        let Ok(identity) = identify(pid) else {
            continue;
        };
        let invoked = fs::read(format!("/proc/{pid}/cmdline")).ok().and_then(|b| {
            let first = b.split(|c| *c == 0).next()?;
            file_name(Path::new(std::str::from_utf8(first).ok()?))
        });
        if [name(pid), file_name(&identity.executable), invoked]
            .iter()
            .flatten()
            .any(|n| n == wanted)
        {
            matches.push(identity);
        }
    }
    match matches.len() {
        0 => bail!("no process of this user is called {wanted}"),
        1 => Ok(matches.remove(0)),
        n => bail!(
            "{n} processes are called {wanted} ({}); choose one with --attach-pid",
            matches
                .iter()
                .map(|i| i.pid.to_string())
                .collect::<Vec<_>>()
                .join(", ")
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn stat_and_memory_are_read_by_field() {
        let s = parse_stat("7 (a ) odd (name) S 3 5 5 0 -1 0 1 2 3 4 10 20 30 40 20 0 1 0 900 1 1")
            .unwrap();
        assert_eq!(
            s,
            Stat {
                zombie: false,
                parent: 3,
                group: 5,
                own_ticks: 30,
                reaped_ticks: 70,
                start_ticks: 900
            }
        );
        assert!(parse_stat("7 (short) S 1").is_err());
        let m = parse_memory("55-7f ---p 00 [rollup]\nRss:  12 kB\nPss:   8 kB\nPss_Anon: 1 kB\n");
        assert_eq!(
            m.unwrap(),
            Memory {
                pss: 8192,
                rss: 12288
            }
        );
        assert!(parse_memory("Rss: 12 kB\n").is_err());
        assert!(parse_memory("Rss: 12 MB\nPss: 1 kB\n").is_err());
    }
    #[cfg(target_os = "linux")]
    #[test]
    fn identities_detect_a_reused_pid() {
        let mut id = identify(std::process::id()).unwrap();
        id.verify().unwrap();
        id.start_ticks += 1;
        assert!(id.verify().is_err());
        assert!(tree(id.pid, None).unwrap().contains_key(&id.pid));
        assert!(!ancestors().contains(&id.pid));
    }
}
