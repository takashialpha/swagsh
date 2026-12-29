use rustix::process::{Pid, WaitStatus};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ExitStatus(pub i32);

impl ExitStatus {
    pub const SUCCESS: Self = Self(0);
    pub const FAILURE: Self = Self(1);

    #[inline]
    #[must_use]
    pub const fn is_success(self) -> bool {
        self.0 == 0
    }

    /// The status a `!`-negated pipeline reports: POSIX only distinguishes
    /// success (0) from failure, so any nonzero status negates to `SUCCESS`.
    #[inline]
    #[must_use]
    pub const fn negated(self) -> Self {
        if self.is_success() {
            Self::FAILURE
        } else {
            Self::SUCCESS
        }
    }
}

/// Decodes a `waitpid` status that ends a wait: an exit, or death by a
/// signal as `128 + signum`. `None` for a stop, which callers handle
/// differently.
#[must_use]
pub fn decode_wait_status(status: WaitStatus) -> Option<ExitStatus> {
    status
        .exit_status()
        .map(ExitStatus)
        .or_else(|| status.terminating_signal().map(|sig| ExitStatus(128 + sig)))
}

/// The signal `^Z` sends, which a stopped job's status counts from.
pub const SIGTSTP: i32 = 20;

/// How one wait for a child ended.
#[derive(Debug, Clone, Copy)]
pub enum Waited {
    Exited(Pid, ExitStatus),
    Stopped(Pid),
    /// A trapped signal arrived first; its trap is still pending.
    Trapped(i32),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum JobState {
    Running,
    Stopped,
    Done(ExitStatus),
}

#[derive(Debug)]
pub struct Job {
    pub id: usize,
    pub pgid: Pid,
    pub pids: Vec<Pid>,
    /// The exit status of each of `pids` that has finished.
    pub statuses: Vec<Option<ExitStatus>>,
    pub state: JobState,
    /// The signal that killed the job's last process, if one did.
    pub signal: Option<i32>,
    /// Its completion was already announced while the shell sat at the
    /// prompt (`set -b`).
    pub notified: bool,
    /// It was announced as stopped since it last stopped.
    pub stop_announced: bool,
    /// Counts up with each stop of any job; 0 for one that never stopped.
    stopped_at: u64,
    pub command: String,
}

impl Job {
    /// The job's state as `jobs` and completion notices word it.
    #[must_use]
    pub fn state_text(&self) -> String {
        match self.state {
            JobState::Running => "Running".to_owned(),
            JobState::Stopped => "Stopped".to_owned(),
            JobState::Done(status) => done_text(status, self.signal),
        }
    }
}

/// How a finished job's state reads: `Done`, `Exit 3`, or the description
/// of the signal that killed it (`Terminated`).
#[must_use]
pub fn done_text(status: ExitStatus, signal: Option<i32>) -> String {
    match signal {
        Some(sig) => crate::sys::signal_description(sig),
        None if status.is_success() => "Done".to_owned(),
        None => format!("Exit {}", status.0),
    }
}

/// A job line laid out as bash does: `[1]+  Running                    cmd`;
/// with `color`, its state colored by what it is.
#[must_use]
pub fn job_line(id: usize, mark: char, state: &str, command: &str, color: bool) -> String {
    format!("[{id}]{mark}  {}{command}", state_column(state, color))
}

/// `state` padded to its column, colored: running green, stopped yellow,
/// done dim, and failed or killed red.
fn state_column(state: &str, color: bool) -> String {
    use crate::paint::{DIM, ERROR, GOOD, WARN, paint};
    let sgr = match state {
        "Running" => GOOD,
        "Stopped" => WARN,
        "Done" => DIM,
        _ => ERROR,
    };
    let pad = 27usize.saturating_sub(state.chars().count());
    format!("{}{:pad$}", paint(state, sgr, color), "")
}

#[derive(Debug, Default)]
pub struct JobTable {
    jobs: Vec<Job>,
    /// Exit statuses of processes whose jobs were reported finished and
    /// removed, newest last, so `wait PID` can still return them.
    forgotten: Vec<(Pid, ExitStatus)>,
    /// How many times a job has stopped.
    stops: u64,
}

/// How many statuses of reported jobs `JobTable` keeps for `wait`.
const FORGOTTEN_MAX: usize = 64;

impl JobTable {
    pub fn add(&mut self, pgid: Pid, pids: Vec<Pid>, command: String) -> usize {
        let id = self.jobs.iter().map(|j| j.id).max().unwrap_or(0) + 1;
        self.jobs.push(Job {
            id,
            pgid,
            statuses: vec![None; pids.len()],
            pids,
            state: JobState::Running,
            signal: None,
            notified: false,
            stop_announced: false,
            stopped_at: 0,
            command,
        });
        id
    }

    pub fn remove(&mut self, id: usize) {
        if let Some(i) = self.jobs.iter().position(|j| j.id == id) {
            let job = self.jobs.remove(i);
            self.remember(&job);
        }
    }

    /// Keeps the statuses of `job`'s finished processes for `wait PID`.
    fn remember(&mut self, job: &Job) {
        let statuses = job.pids.iter().zip(&job.statuses);
        self.forgotten
            .extend(statuses.filter_map(|(&p, s)| s.map(|s| (p, s))));
        let excess = self.forgotten.len().saturating_sub(FORGOTTEN_MAX);
        self.forgotten.drain(..excess);
    }

    /// Drops a foreground job once it has been waited for, unless it was
    /// stopped and so became a background job.
    pub fn remove_unless_stopped(&mut self, id: usize) {
        self.jobs
            .retain(|j| j.id != id || j.state == JobState::Stopped);
    }

    /// The ids of the current job, the previous one and so on: those
    /// stopped, the last to stop first (POSIX), then the rest, newest first.
    fn by_recency(&self) -> Vec<usize> {
        let mut jobs: Vec<(u64, usize)> = self
            .jobs
            .iter()
            .map(|j| match j.state {
                JobState::Stopped => (j.stopped_at, j.id),
                _ => (0, j.id),
            })
            .collect();
        jobs.sort_unstable_by(|a, b| b.cmp(a));
        jobs.into_iter().map(|(_, id)| id).collect()
    }

    /// `+` for the current job, `-` for the previous one, and a space for
    /// the rest, as `jobs` marks them.
    #[must_use]
    pub fn mark(&self, id: usize) -> char {
        match self.by_recency().iter().position(|&i| i == id) {
            Some(0) => '+',
            Some(1) => '-',
            _ => ' ',
        }
    }

    /// The id of the job that `spec` names: `%N`, `%%`, `%+` or `%` (the
    /// current job), `%-` (the previous one), `%NAME` (whose command starts
    /// so) or `%?TEXT` (whose command contains it). The `%` may be left out,
    /// as `fg` and `bg` allow.
    ///
    /// # Errors
    ///
    /// Returns a message if it names no job, or more than one.
    pub fn resolve(&self, spec: &str) -> Result<usize, String> {
        let none = || format!("{spec}: no such job");
        let name = spec.strip_prefix('%').unwrap_or(spec);
        let nth = |n: usize| self.by_recency().get(n).copied().ok_or_else(none);
        match name {
            "" | "%" | "+" => return nth(0),
            "-" => return nth(1),
            _ => {}
        }
        if name.bytes().all(|b| b.is_ascii_digit()) {
            let id = name.parse().map_err(|_| none())?;
            return self
                .jobs
                .iter()
                .any(|j| j.id == id)
                .then_some(id)
                .ok_or_else(none);
        }
        let mut matches = self.jobs.iter().filter(|j| {
            name.strip_prefix('?').map_or_else(
                || j.command.starts_with(name),
                |text| j.command.contains(text),
            )
        });
        let job = matches.next().ok_or_else(none)?;
        if matches.next().is_some() {
            return Err(format!("{spec}: ambiguous job spec"));
        }
        Ok(job.id)
    }

    #[must_use]
    pub fn get(&self, id: usize) -> Option<&Job> {
        self.jobs.iter().find(|j| j.id == id)
    }

    /// One `jobs` line for `job`, laid out as bash does:
    /// `[1]+  Running                    sleep 9 &`, and with `pid`, the
    /// process group id after the mark. With `color`, the state is colored.
    #[must_use]
    pub fn describe(&self, job: &Job, pid: bool, color: bool) -> String {
        let suffix = if job.state == JobState::Running {
            " &"
        } else {
            ""
        };
        let mark = self.mark(job.id);
        let state = job.state_text();
        let id = job.id;
        if pid {
            format!(
                "[{id}]{mark} {} {}{}{suffix}",
                job.pgid,
                state_column(&state, color),
                job.command
            )
        } else {
            job_line(id, mark, &state, &format!("{}{suffix}", job.command), color)
        }
    }

    /// Removes every finished job, returning the lines that announce the
    /// ones not announced yet.
    pub fn take_finished(&mut self) -> Vec<String> {
        let lines = self
            .jobs
            .iter()
            .filter(|j| matches!(j.state, JobState::Done(_)) && !j.notified)
            .map(|j| self.describe(j, false, crate::paint::stderr()))
            .collect();
        let (done, live) = std::mem::take(&mut self.jobs)
            .into_iter()
            .partition(|j| matches!(j.state, JobState::Done(_)));
        self.jobs = live;
        for job in &done {
            self.remember(job);
        }
        lines
    }

    /// The lines announcing the jobs that stopped since they were last
    /// announced, which marks them announced.
    pub fn take_stopped(&mut self) -> Vec<String> {
        let ids: Vec<usize> = self
            .jobs
            .iter()
            .filter(|j| j.state == JobState::Stopped && !j.stop_announced)
            .map(|j| j.id)
            .collect();
        let lines = ids
            .iter()
            .filter_map(|id| self.jobs.iter().find(|j| j.id == *id))
            .map(|j| self.describe(j, false, crate::paint::stderr()))
            .collect();
        for job in &mut self.jobs {
            if ids.contains(&job.id) {
                job.stop_announced = true;
            }
        }
        lines
    }

    /// Records that job `id` was announced as stopped already.
    pub fn mark_stop_announced(&mut self, id: usize) {
        if let Some(job) = self.jobs.iter_mut().find(|j| j.id == id) {
            job.stop_announced = true;
        }
    }

    /// Records that job `id`'s completion has been announced already.
    pub fn mark_notified(&mut self, id: usize) {
        if let Some(job) = self.jobs.iter_mut().find(|j| j.id == id) {
            job.notified = true;
        }
    }

    /// The status of `pid` if its job was already reported and removed,
    /// as often as asked, as in bash.
    #[must_use]
    pub fn forgotten(&self, pid: Pid) -> Option<ExitStatus> {
        self.forgotten
            .iter()
            .rev()
            .find(|&&(p, _)| p == pid)
            .map(|&(_, s)| s)
    }

    pub fn by_pgid_mut(&mut self, pgid: Pid) -> Option<&mut Job> {
        self.jobs.iter_mut().find(|j| j.pgid == pgid)
    }

    /// The job `pid` is one of the processes of.
    pub fn by_pid_mut(&mut self, pid: Pid) -> Option<&mut Job> {
        self.jobs.iter_mut().find(|j| j.pids.contains(&pid))
    }

    pub fn iter(&self) -> impl Iterator<Item = &Job> {
        self.jobs.iter()
    }

    /// Records that `pid` exited. Its job is done once every process in it
    /// has, with the status of the last one (a pipeline's last stage).
    pub fn mark_pid_done(&mut self, pid: Pid, status: ExitStatus) {
        for job in &mut self.jobs {
            if let Some(i) = job.pids.iter().position(|&p| p == pid) {
                job.statuses[i] = Some(status);
                if let Some(Some(last)) = job.statuses.last()
                    && job.statuses.iter().all(Option::is_some)
                {
                    job.state = JobState::Done(*last);
                }
            }
        }
    }

    /// The job whose last process is `pid`.
    pub fn by_last_pid_mut(&mut self, pid: Pid) -> Option<&mut Job> {
        self.jobs.iter_mut().find(|j| j.pids.last() == Some(&pid))
    }

    /// Records that `pid` stopped, and so its job.
    ///
    /// Returns whether the job was not stopped already.
    pub fn mark_pid_stopped(&mut self, pid: Pid) -> bool {
        let Some(job) = self
            .jobs
            .iter_mut()
            .find(|j| j.pids.contains(&pid) && j.state != JobState::Stopped)
        else {
            return false;
        };
        self.stops += 1;
        job.stopped_at = self.stops;
        job.state = JobState::Stopped;
        true
    }
}
