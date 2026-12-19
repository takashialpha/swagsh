use anyhow::{Result, anyhow, bail};
use clap::Parser;
use rustix::process::Signal;

use crate::errfmt::emit;
use crate::eval::Shell;
use crate::jobs::ExitStatus;
use crate::sys::{kill, rt_signals};

use super::Builtin;
use super::jobs::find_job;

/// `(name, signal)` in `kill -l` order, with the `signal(7)` names (rustix
/// spells some differently: `ABORT`, `CHILD`, ...).
const SIGNAL_TABLE: &[(&str, Signal)] = &[
    ("HUP", Signal::HUP),
    ("INT", Signal::INT),
    ("QUIT", Signal::QUIT),
    ("ILL", Signal::ILL),
    ("TRAP", Signal::TRAP),
    ("ABRT", Signal::ABORT),
    ("BUS", Signal::BUS),
    ("FPE", Signal::FPE),
    ("KILL", Signal::KILL),
    ("USR1", Signal::USR1),
    ("SEGV", Signal::SEGV),
    ("USR2", Signal::USR2),
    ("PIPE", Signal::PIPE),
    ("ALRM", Signal::ALARM),
    ("TERM", Signal::TERM),
    ("STKFLT", Signal::STKFLT),
    ("CHLD", Signal::CHILD),
    ("CONT", Signal::CONT),
    ("STOP", Signal::STOP),
    ("TSTP", Signal::TSTP),
    ("TTIN", Signal::TTIN),
    ("TTOU", Signal::TTOU),
    ("URG", Signal::URG),
    ("XCPU", Signal::XCPU),
    ("XFSZ", Signal::XFSZ),
    ("VTALRM", Signal::VTALARM),
    ("PROF", Signal::PROF),
    ("WINCH", Signal::WINCH),
    ("IO", Signal::IO),
    ("PWR", Signal::POWER),
    ("SYS", Signal::SYS),
];

/// `SIGRTMIN+N` or `SIGRTMAX-N`, whichever is nearer (ties to `RTMIN+`).
fn rt_signal_name(n: i32) -> Option<String> {
    let rt = rt_signals();
    if !rt.contains(&n) {
        return None;
    }
    let below = n - rt.start();
    let above = rt.end() - n;
    Some(if below <= above {
        if below == 0 {
            "RTMIN".to_owned()
        } else {
            format!("RTMIN+{below}")
        }
    } else if above == 0 {
        "RTMAX".to_owned()
    } else {
        format!("RTMAX-{above}")
    })
}

/// The inverse of `rt_signal_name`: parses `RTMIN`, `RTMIN+N`, `RTMAX-N`,
/// or `RTMAX` (already `SIG`-stripped and upper-cased by the caller) back
/// to a raw signal number.
fn parse_rt_name(bare: &str) -> Option<i32> {
    let rt = rt_signals();
    let n = if bare == "RTMIN" {
        *rt.start()
    } else if bare == "RTMAX" {
        *rt.end()
    } else if let Some(n) = bare.strip_prefix("RTMIN+") {
        rt.start().checked_add(n.parse().ok()?)?
    } else {
        rt.end()
            .checked_sub(bare.strip_prefix("RTMAX-")?.parse().ok()?)?
    };
    rt.contains(&n).then_some(n)
}

/// The name of signal `n` without `SIG`, covering both the fixed table and
/// the real-time range.
pub(super) fn signal_name_by_raw(n: i32) -> Option<String> {
    if let Some((name, _)) = SIGNAL_TABLE.iter().find(|(_, s)| s.as_raw() == n) {
        return Some((*name).to_owned());
    }
    rt_signal_name(n)
}

/// The number of the signal named `spec`, in any case and with or without
/// `SIG`, real-time names included.
pub(super) fn signal_number_by_name(spec: &str) -> Option<i32> {
    let upper = spec.to_uppercase();
    let bare = upper.strip_prefix("SIG").unwrap_or(upper.as_str());
    if let Some((_, sig)) = SIGNAL_TABLE.iter().find(|(name, _)| *name == bare) {
        return Some(sig.as_raw());
    }
    parse_rt_name(bare)
}

/// Every signal number there is: the fixed table, then the real-time ones.
pub(super) fn all_signals() -> impl Iterator<Item = i32> {
    SIGNAL_TABLE
        .iter()
        .map(|(_, s)| s.as_raw())
        .chain(rt_signals())
}

/// A signal by name or number; `0` is the null signal, which only checks
/// that the target exists.
fn parse_signal(spec: &str) -> Result<i32> {
    let n = match spec.parse::<i32>() {
        Ok(n) => n,
        Err(_) => {
            signal_number_by_name(spec).ok_or_else(|| anyhow!("kill: invalid signal: {spec}"))?
        }
    };
    if n != 0 && signal_name_by_raw(n).is_none() {
        bail!("kill: invalid signal: {spec}");
    }
    Ok(n)
}

fn builtin_kill_list(shell: &mut Shell, args: &[&str]) -> Result<ExitStatus> {
    if args.is_empty() {
        for n in all_signals() {
            if let Some(name) = signal_name_by_raw(n) {
                shell.outln(&format!("{n:2}) SIG{name}"))?;
            }
        }
        return Ok(ExitStatus::SUCCESS);
    }
    for spec in args {
        if let Ok(n) = spec.parse::<i32>() {
            // An exit status of a process killed by a signal names it too.
            let name = signal_name_by_raw(if n > 128 { n - 128 } else { n })
                .ok_or_else(|| anyhow!("kill: {spec}: invalid signal number"))?;
            shell.outln(&name)?;
        } else {
            let n = signal_number_by_name(spec)
                .ok_or_else(|| anyhow!("kill: invalid signal: {spec}"))?;
            shell.outln(&n.to_string())?;
        }
    }
    Ok(ExitStatus::SUCCESS)
}

/// Sends `sig` to one `kill` target: a pid, `-PGID`, or `%N`.
fn signal_target(shell: &mut Shell, target: &str, sig: i32) -> Result<()> {
    if let Some(id_str) = target.strip_prefix('%') {
        let id: usize = id_str
            .parse()
            .map_err(|_| anyhow!("kill: invalid job: {target}"))?;
        let job = find_job(shell, id).ok_or_else(|| anyhow!("kill: no such job: {id}"))?;
        // Without job control the job has no process group of its own, so
        // signal each of its processes instead.
        let send = |sig| {
            if shell.monitor {
                kill(-job.pgid.as_raw_nonzero().get(), sig)
            } else {
                job.pids
                    .iter()
                    .try_for_each(|&pid| kill(pid.as_raw_nonzero().get(), sig))
            }
        };
        let mut result = send(sig);
        // A stopped job acts on `TERM` or `HUP` only once continued, as bash sees to.
        let ends = [Signal::TERM, Signal::HUP]
            .iter()
            .any(|s| s.as_raw() == sig);
        let stopped = job.state == crate::jobs::JobState::Stopped;
        if result.is_ok() && ends && stopped {
            result = send(Signal::CONT.as_raw());
            let pgid = job.pgid;
            if let Some(job) = shell.jobs.by_pgid_mut(pgid) {
                job.state = crate::jobs::JobState::Running;
            }
        }
        return result.map_err(|e| anyhow!("kill: ({target}) - {}", crate::errfmt::strerror(e)));
    }
    let pid: i32 = target
        .parse()
        .map_err(|_| anyhow!("kill: invalid pid: {target}"))?;
    kill(pid, sig).map_err(|e| anyhow!("kill: ({target}) - {}", crate::errfmt::strerror(e)))
}

const KILL_USAGE: &str =
    "kill: usage: kill [-s sigspec | -n signum | -sigspec] pid | jobspec ... or kill -l [sigspec]";

/// `-SIGNAL` and `-9` cannot be clap flags: `run` reads them from the first
/// target.
#[derive(Parser)]
#[command(
    name = "kill",
    about = "Send a signal to a process or job",
    trailing_var_arg = true
)]
pub struct KillBuiltin {
    /// Signal to send, by name or number
    #[arg(short = 's', conflicts_with = "signal_num")]
    signal_spec: Option<String>,
    /// Signal to send, by number
    #[arg(short = 'n', conflicts_with = "signal_spec")]
    signal_num: Option<String>,
    /// List signal names (or the name/number for each given spec)
    #[arg(short = 'l')]
    list: bool,
    /// Same as -l
    #[arg(short = 'L')]
    list_alt: bool,
    /// The pids or jobs (%N) to signal
    #[arg(allow_hyphen_values = true)]
    targets: Vec<String>,
    /// The targets followed `--`: `-PGID` is a process group, not a signal.
    #[arg(skip)]
    after_dashes: bool,
}

impl Builtin for KillBuiltin {
    // Here for `--`, which clap would drop, leaving `-PGID` to read as a
    // signal.
    fn quick(args: &[&str]) -> Option<Self> {
        let dashes = args.iter().position(|&a| a == "--")?;
        let signal_spec = match &args[..dashes] {
            [] => None,
            ["-s" | "-n", sig] => Some((*sig).to_owned()),
            [sig] if sig.len() > 1 && sig.starts_with('-') && !matches!(*sig, "-l" | "-L") => {
                Some(sig[1..].to_owned())
            }
            _ => return None,
        };
        Some(Self {
            signal_spec,
            signal_num: None,
            list: false,
            list_alt: false,
            targets: args[dashes + 1..].iter().map(|&a| a.to_owned()).collect(),
            after_dashes: true,
        })
    }

    fn run(self, shell: &mut Shell) -> Result<ExitStatus> {
        if self.list || self.list_alt {
            let specs: Vec<&str> = self.targets.iter().map(String::as_str).collect();
            return builtin_kill_list(shell, &specs);
        }

        let (sig, targets) = if let Some(spec) = self.signal_spec.or(self.signal_num) {
            (parse_signal(&spec)?, self.targets)
        } else if !self.after_dashes
            && let Some(first) = self.targets.first()
            && first.starts_with('-')
            && first.len() > 1
        {
            (parse_signal(&first[1..])?, self.targets[1..].to_vec())
        } else {
            (Signal::TERM.as_raw(), self.targets)
        };

        if targets.is_empty() {
            emit(KILL_USAGE);
            return Ok(ExitStatus(2));
        }

        // Job states as they are now: a stopped job needs a `CONT` too.
        shell.reap_exited();
        // The shell may be signalling itself to death: input `read` took
        // ahead goes back to the file first, for whoever reads it next.
        crate::sys::give_back_read_ahead();
        // A target that fails is reported, and the rest are still
        // signalled; as in bash, one success is enough.
        let mut any_sent = false;
        for target in &targets {
            match signal_target(shell, target, sig) {
                Ok(()) => any_sent = true,
                Err(e) => emit(e),
            }
        }
        Ok(if any_sent {
            ExitStatus::SUCCESS
        } else {
            ExitStatus::FAILURE
        })
    }
}
