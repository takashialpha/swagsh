use anyhow::Result;
use clap::Parser;
use rustix::process::Pid;

use crate::errfmt::emit;
use crate::eval::Shell;
use crate::jobs::{ExitStatus, JobState, SIGTSTP, Waited};

use super::Builtin;

/// A `wait` operand, a job (`%N`) or the pid of any process of one, as a
/// job id.
fn find_job_by_pid_or_spec(shell: &Shell, spec: &str) -> Option<usize> {
    if spec.starts_with('%') {
        return shell.jobs.resolve(spec).ok();
    }
    let raw: i32 = spec.parse().ok().filter(|&raw| raw > 0)?;
    let pid = Pid::from_raw(raw)?;
    shell
        .jobs
        .iter()
        .find(|j| j.pgid == pid || j.pids.contains(&pid))
        .map(|j| j.id)
}

/// How waiting for one job ended.
enum Outcome {
    Done(ExitStatus),
    /// Under job control, it stopped, and may never end.
    Stopped,
    /// A trapped signal arrived first.
    Trapped(i32),
    /// There was nothing left to wait for.
    Gone,
    /// It is no child of this shell: a subshell lists its parent's jobs.
    NotOurs,
}

/// Blocks until job `id` terminates, removing it from the job table, or
/// unless `to_the_end`, until it is stopped.
fn wait_one(shell: &mut Shell, id: usize, to_the_end: bool) -> Outcome {
    loop {
        let Some(job) = shell.jobs.iter().find(|j| j.id == id) else {
            return Outcome::Gone;
        };
        let pending = match job.state {
            JobState::Done(status) => {
                shell.jobs.remove(id);
                return Outcome::Done(status);
            }
            JobState::Stopped if shell.monitor && !to_the_end => return Outcome::Stopped,
            JobState::Stopped | JobState::Running => job
                .pids
                .iter()
                .zip(&job.statuses)
                .find(|(_, s)| s.is_none())
                .map(|(&p, _)| p),
        };
        let Some(pid) = pending else {
            return Outcome::Gone;
        };
        match shell.wait_or_trap(Some(pid)) {
            Ok(Waited::Exited(pid, status)) => shell.jobs.mark_pid_done(pid, status),
            Ok(Waited::Trapped(sig)) => return Outcome::Trapped(sig),
            Ok(Waited::Stopped(_)) => {}
            Err(_) => return Outcome::NotOurs,
        }
    }
}

/// `wait -n`: blocks until any job in `targets` terminates.
fn wait_next(shell: &mut Shell, targets: &[usize], pid_var: Option<&str>) -> ExitStatus {
    loop {
        shell.reap_exited();
        let mut any = false;
        let mut done = None;
        for job in shell.jobs.iter().filter(|j| targets.contains(&j.id)) {
            any = true;
            if let JobState::Done(status) = job.state {
                done = Some((job.id, job.pgid, status));
                break;
            }
        }
        if let Some((id, pgid, status)) = done {
            shell.jobs.remove(id);
            if let Some(var) = pid_var {
                shell.env.set(var, pgid.as_raw_nonzero().to_string());
            }
            return status;
        }
        if !any {
            return ExitStatus(127);
        }
        match shell.wait_or_trap(None) {
            Ok(Waited::Exited(pid, status)) => shell.jobs.mark_pid_done(pid, status),
            Ok(Waited::Trapped(sig)) => return ExitStatus(128 + sig),
            Ok(Waited::Stopped(_)) => {}
            Err(_) => return ExitStatus(127),
        }
    }
}

#[derive(Parser)]
#[command(
    name = "wait",
    about = "Wait for job completion and return exit status"
)]
pub struct WaitBuiltin {
    /// Wait for a single job (the first of IDS to finish, or the next job
    /// to finish if no IDS are given) instead of every one of them
    #[arg(short = 'n')]
    next: bool,
    /// Under job control, wait for a stopped job to end too, rather than
    /// return 148 for it
    #[arg(short = 'f')]
    force: bool,
    /// Assign the pid/job whose status is returned to VAR (only meaningful
    /// together with -n)
    #[arg(short = 'p')]
    pid_var: Option<String>,
    /// The pids or jobs to wait for; every child when none
    ids: Vec<String>,
}

impl Builtin for WaitBuiltin {
    fn run(self, shell: &mut Shell) -> Result<ExitStatus> {
        if let Some(var) = self.pid_var.as_deref()
            && shell.env.is_readonly(var)
        {
            emit(format!("wait: {var}: cannot unset: readonly variable"));
            return Ok(ExitStatus::FAILURE);
        }
        shell.reap_exited();

        let mut targets: Vec<usize> = Vec::new();
        // The status of the last operand when its job was already reported.
        let mut last_forgotten = None;
        if self.ids.is_empty() {
            targets.extend(shell.jobs.iter().map(|j| j.id));
        } else {
            for spec in &self.ids {
                if let Some(id) = find_job_by_pid_or_spec(shell, spec) {
                    targets.push(id);
                    continue;
                }
                // A reported job's, or a child that is no job (`<(...)`).
                if spec.starts_with('%') {
                    emit(format!("wait: {spec}: no such job"));
                    return Ok(ExitStatus(127));
                }
                let Ok(raw) = spec.parse::<i32>() else {
                    emit(format!("wait: `{spec}': not a pid or valid job spec"));
                    return Ok(ExitStatus::FAILURE);
                };
                if raw < 0 {
                    emit(format!("wait: `{spec}': not a pid or valid job spec"));
                    return Ok(ExitStatus::FAILURE);
                }
                let pid = Pid::from_raw(raw);
                let status = pid.and_then(|pid| {
                    shell
                        .jobs
                        .forgotten(pid)
                        .or_else(|| shell.wait_for_pid(pid).ok())
                });
                let Some(status) = status else {
                    emit(format!("wait: pid {spec} is not a child of this shell"));
                    return Ok(ExitStatus(127));
                };
                if Some(spec) == self.ids.last() {
                    last_forgotten = Some(status);
                }
            }
        }

        if self.next {
            if targets.is_empty() {
                return Ok(ExitStatus(127));
            }
            return Ok(wait_next(shell, &targets, self.pid_var.as_deref()));
        }

        // A plain `wait` returns 0 whatever the jobs exited with; with
        // operands it returns the last one's status.
        let mut status = ExitStatus::SUCCESS;
        for id in targets {
            match wait_one(shell, id, self.force) {
                Outcome::NotOurs if !self.ids.is_empty() => {
                    emit("wait: not a child of this shell");
                    status = ExitStatus(127);
                }
                Outcome::Done(s) if !self.ids.is_empty() => status = s,
                Outcome::Stopped if !self.ids.is_empty() => {
                    emit(format!("wait: warning: job {id} is stopped"));
                    status = ExitStatus(128 + SIGTSTP);
                }
                Outcome::Trapped(sig) => return Ok(ExitStatus(128 + sig)),
                Outcome::Done(_) | Outcome::Stopped | Outcome::Gone | Outcome::NotOurs => {}
            }
        }
        Ok(last_forgotten.unwrap_or(status))
    }
}
