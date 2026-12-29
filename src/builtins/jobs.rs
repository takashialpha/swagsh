//! `jobs`, `fg` and `bg`.

use anyhow::{Result, anyhow};
use clap::Parser;
use rustix::process::{Pid, Signal, kill_process_group};
use rustix::termios::tcsetpgrp;

use crate::errfmt::emit;
use crate::eval::Shell;
use crate::jobs::{ExitStatus, JobState};

use super::Builtin;

/// The job `spec` names for the builtin `who`, or the current one.
fn job_named(shell: &Shell, who: &str, spec: Option<&str>) -> Result<usize> {
    spec.map_or_else(
        || {
            let current = shell.jobs.resolve("%%");
            current.map_err(|_| anyhow!("{who}: no current job"))
        },
        |spec| shell.jobs.resolve(spec).map_err(|e| anyhow!("{who}: {e}")),
    )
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
    /// The jobs to list, as %N, %name, %?text, %+ or %-; every one when none
    jobs: Vec<String>,
}

impl Builtin for JobsBuiltin {
    fn run(self, shell: &mut Shell) -> Result<ExitStatus> {
        shell.reap_exited();
        let mut status = ExitStatus::SUCCESS;
        let mut wanted = Vec::new();
        for spec in &self.jobs {
            match job_named(shell, "jobs", Some(spec)) {
                Ok(id) => wanted.push(id),
                Err(e) => {
                    emit(e);
                    status = ExitStatus::FAILURE;
                }
            }
        }
        let listed = |id| self.jobs.is_empty() || wanted.contains(&id);
        let color = crate::paint::stdout(&shell.env);
        let lines: Vec<String> = shell
            .jobs
            .iter()
            .filter(|j| {
                listed(j.id)
                    && (!self.running_only || matches!(j.state, JobState::Running))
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
        if self.jobs.is_empty() {
            let _ = shell.jobs.take_finished();
        }
        for id in wanted {
            if matches!(
                shell.jobs.get(id).map(|j| &j.state),
                Some(JobState::Done(_))
            ) {
                shell.jobs.remove(id);
            }
        }
        Ok(status)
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
    /// The job, as %N, %name, %?text or %-; the current one when left out
    job: Option<String>,
}

impl Builtin for FgBuiltin {
    fn run(self, shell: &mut Shell) -> Result<ExitStatus> {
        if !shell.monitor {
            return Err(anyhow!("fg: no job control"));
        }
        let id = job_named(shell, "fg", self.job.as_deref())?;
        let job = shell
            .jobs
            .get(id)
            .ok_or_else(|| anyhow!("fg: no such job"))?;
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
        let _ = tcsetpgrp(shell.tty(), pgid);
        let waited = continue_job(shell, pgid).and_then(|()| shell.wait_foreground(&left));
        let _ = tcsetpgrp(shell.tty(), shell.pgid);
        shell.restore_terminal();
        let waited = waited?;
        let status = match shell.jobs.get(id).map(|j| &j.state) {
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
    /// The job, as %N, %name, %?text or %-; the current one when left out
    job: Option<String>,
}

impl Builtin for BgBuiltin {
    fn run(self, shell: &mut Shell) -> Result<ExitStatus> {
        if !shell.monitor {
            return Err(anyhow!("bg: no job control"));
        }
        let id = job_named(shell, "bg", self.job.as_deref())?;
        let pgid = shell
            .jobs
            .get(id)
            .map(|j| j.pgid)
            .ok_or_else(|| anyhow!("bg: no such job"))?;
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
            vec![job_named(shell, "disown", None)?]
        } else {
            self.jobs
                .iter()
                .map(|j| job_named(shell, "disown", Some(j)))
                .collect::<Result<_>>()?
        };
        for id in ids {
            shell.jobs.remove(id);
        }
        Ok(ExitStatus::SUCCESS)
    }
}
