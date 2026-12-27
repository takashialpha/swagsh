//! `jobs`, `fg` and `bg`.

use anyhow::{Result, anyhow};
use clap::Parser;
use rustix::process::{Pid, Signal, kill_process_group};
use rustix::termios::tcsetpgrp;

use crate::eval::Shell;
use crate::jobs::{ExitStatus, Job, JobState};

use super::Builtin;

/// The job `%N`, `N`, `%%`/`%+` or none (the current job), or `%-` names.
pub(super) fn parse_job_id(shell: &Shell, job: Option<&str>) -> usize {
    let mut ids: Vec<usize> = shell.jobs.iter().map(|j| j.id).collect();
    ids.sort_unstable();
    match job.map(|s| s.strip_prefix('%').unwrap_or(s)) {
        None | Some("%" | "+" | "") => ids.last().copied().unwrap_or(0),
        Some("-") => ids.iter().rev().nth(1).copied().unwrap_or(0),
        Some(n) => n.parse().unwrap_or(0),
    }
}

pub(super) fn find_job(shell: &Shell, id: usize) -> Option<&Job> {
    shell.jobs.iter().find(|j| j.id == id)
}

#[derive(Parser)]
#[command(name = "jobs", about = "List active jobs")]
// Each bool is a separate clap flag, never built positionally.
#[allow(clippy::struct_excessive_bools)]
pub struct JobsBuiltin {
    /// Also list each job's process group id
    #[arg(short = 'l')]
    long: bool,
    /// List only process ids
    #[arg(short = 'p')]
    pids_only: bool,
    /// List only running jobs
    #[arg(short = 'r')]
    running_only: bool,
    /// List only stopped jobs
    #[arg(short = 's')]
    stopped_only: bool,
}

impl Builtin for JobsBuiltin {
    fn run(self, shell: &mut Shell) -> Result<ExitStatus> {
        shell.reap_exited();
        let color = crate::paint::stdout(&shell.env);
        let lines: Vec<String> = shell
            .jobs
            .iter()
            .filter(|j| {
                (!self.running_only || matches!(j.state, JobState::Running))
                    && (!self.stopped_only || matches!(j.state, JobState::Stopped))
                    && !(j.notified && matches!(j.state, JobState::Done(_)))
            })
            .map(|j| {
                if self.pids_only {
                    j.pgid.to_string()
                } else {
                    shell.jobs.describe(j, self.long, color)
                }
            })
            .collect();
        for line in lines {
            shell.outln(&line)?;
        }
        // POSIX: a finished job is reported once, then forgotten.
        let _ = shell.jobs.take_finished();
        Ok(ExitStatus::SUCCESS)
    }
}

/// Lets a stopped job go on. Marked first: it may be done, or stop again, as
/// soon as it is let.
fn continue_job(shell: &mut Shell, pgid: Pid) -> Result<()> {
    if let Some(job) = shell.jobs.by_pgid_mut(pgid)
        && job.state == JobState::Stopped
    {
        job.state = JobState::Running;
        job.stop_announced = false;
    }
    Ok(kill_process_group(pgid, Signal::CONT)?)
}

#[derive(Parser)]
#[command(name = "fg", about = "Move a job to the foreground")]
pub struct FgBuiltin {
    /// The job, as %N, %name or a pid; the current one when left out
    job: Option<String>,
}

impl Builtin for FgBuiltin {
    fn run(self, shell: &mut Shell) -> Result<ExitStatus> {
        if !shell.monitor {
            return Err(anyhow!("fg: no job control"));
        }
        let id = parse_job_id(shell, self.job.as_deref());
        let job = find_job(shell, id).ok_or_else(|| anyhow!("fg: no such job: {id}"))?;
        let pgid = job.pgid;
        let left: Vec<Pid> = job
            .pids
            .iter()
            .zip(&job.statuses)
            .filter_map(|(&pid, status)| status.is_none().then_some(pid))
            .collect();
        eprintln!("{}", job.command);
        // Before it goes on, or it may use the terminal too early and be
        // stopped again.
        let _ = tcsetpgrp(std::io::stdin(), pgid);
        let waited = continue_job(shell, pgid).and_then(|()| shell.wait_foreground(&left));
        let _ = tcsetpgrp(std::io::stdin(), shell.pgid);
        shell.restore_terminal();
        let waited = waited?;
        let status = match find_job(shell, id).map(|j| &j.state) {
            Some(JobState::Done(status)) => *status,
            _ => waited.last().copied().unwrap_or(ExitStatus::SUCCESS),
        };
        shell.jobs.remove_unless_stopped(id);
        Ok(status)
    }
}

#[derive(Parser)]
#[command(name = "bg", about = "Move a job to the background")]
pub struct BgBuiltin {
    /// The job, as %N, %name or a pid; the current one when left out
    job: Option<String>,
}

impl Builtin for BgBuiltin {
    fn run(self, shell: &mut Shell) -> Result<ExitStatus> {
        if !shell.monitor {
            return Err(anyhow!("bg: no job control"));
        }
        let id = parse_job_id(shell, self.job.as_deref());
        let pgid = find_job(shell, id)
            .map(|j| j.pgid)
            .ok_or_else(|| anyhow!("bg: no such job: {id}"))?;
        continue_job(shell, pgid)?;
        eprintln!("[{id}]+ {pgid} &");
        Ok(ExitStatus::SUCCESS)
    }
}

#[derive(Parser)]
#[command(name = "disown", about = "Remove jobs from the job table")]
pub struct DisownBuiltin {
    /// Remove every job
    #[arg(short = 'a')]
    all: bool,
    /// The jobs to forget; the current one when none
    jobs: Vec<String>,
}

impl Builtin for DisownBuiltin {
    fn run(self, shell: &mut Shell) -> Result<ExitStatus> {
        let ids: Vec<usize> = if self.all {
            shell.jobs.iter().map(|j| j.id).collect()
        } else if self.jobs.is_empty() {
            vec![parse_job_id(shell, None)]
        } else {
            self.jobs
                .iter()
                .map(|j| parse_job_id(shell, Some(j)))
                .collect()
        };
        for id in ids {
            if find_job(shell, id).is_none() {
                return Err(anyhow!("disown: no such job: {id}"));
            }
            shell.jobs.remove(id);
        }
        Ok(ExitStatus::SUCCESS)
    }
}
