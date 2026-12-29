use std::ffi::{CStr, CString};
use std::os::unix::ffi::OsStrExt as _;
use std::path::PathBuf;

use anyhow::{Result, anyhow, bail};
use rustix::fd::RawFd;
use rustix::io::Errno;
use rustix::process::{Pid, Signal, WaitOptions, getpid, setpgid, wait, waitpid};

use rustix::termios::tcsetpgrp;

use crate::ast::{
    AndOrList, AndOrOp, Command, GroupCmd, Pipeline, Redirect, RedirectKind, SimpleCmd, TimeFormat,
    Word,
};
use crate::builtins::limits::minutes_seconds;
use crate::errfmt::{emit, strerror};
use crate::jobs::{ExitStatus, JobState, SIGTSTP, Waited, decode_wait_status};
use crate::signal::first_pending_trap;
use crate::sys::{
    Fork, SigHandler, close_if_open, close_raw, cpu_times, dup2_raw, execve, fork, open_read,
    open_read_write, open_write, open_write_noclobber, raw_pipe, restore_child_signals,
    set_cloexec, sigaction, write_raw,
};

use super::{Resolved, Shell};

impl Shell {
    /// # Errors
    ///
    /// Returns an error if forking or waiting for any stage fails.
    pub fn run_pipeline(&mut self, pipeline: &Pipeline) -> Result<ExitStatus> {
        let Some(format) = pipeline.timed else {
            return self.run_pipeline_untimed(pipeline);
        };
        let start = std::time::Instant::now();
        let (own, children) = (cpu_times(false), cpu_times(true));
        let result = self.run_pipeline_untimed(pipeline);
        let real = start.elapsed();
        let (own_after, children_after) = (cpu_times(false), cpu_times(true));
        let user = own_after.user.saturating_sub(own.user)
            + children_after.user.saturating_sub(children.user);
        let system = own_after.system.saturating_sub(own.system)
            + children_after.system.saturating_sub(children.system);
        match format {
            TimeFormat::Default => eprintln!(
                "\nreal\t{}\nuser\t{}\nsys\t{}",
                minutes_seconds(real),
                minutes_seconds(user),
                minutes_seconds(system)
            ),
            TimeFormat::Posix => eprintln!(
                "real {:.2}\nuser {:.2}\nsys {:.2}",
                real.as_secs_f64(),
                user.as_secs_f64(),
                system.as_secs_f64()
            ),
        }
        result
    }

    fn run_pipeline_untimed(&mut self, pipeline: &Pipeline) -> Result<ExitStatus> {
        let n = pipeline.commands.len();

        if n == 1 {
            let mut status = self.run_command(&pipeline.commands[0])?;
            self.pipestatus.clear();
            self.pipestatus.push(status.0);
            if pipeline.negated {
                status = status.negated();
            }
            return Ok(status);
        }

        if self.shopt.lastpipe && !self.monitor {
            return self.run_pipeline_lastpipe(pipeline);
        }
        let (pgid, pids) = self.spawn_pipeline(pipeline)?;
        if self.monitor {
            let _ = tcsetpgrp(self.tty(), pgid);
        }

        let job_id = if self.monitor {
            Some(
                self.jobs
                    .add(pgid, pids.clone(), describe_pipeline(pipeline)),
            )
        } else {
            None
        };

        let statuses: Vec<i32> = self.wait_foreground(&pids)?.iter().map(|s| s.0).collect();
        let last_status = statuses
            .last()
            .map_or(ExitStatus::SUCCESS, |&s| ExitStatus(s));
        let mut last_status = self.pipeline_status(&statuses, last_status);
        self.pipestatus = statuses;

        if self.monitor {
            let _ = tcsetpgrp(self.tty(), self.pgid);
            self.restore_terminal();
            if let Some(id) = job_id {
                self.jobs.remove_unless_stopped(id);
            }
        }

        if pipeline.negated {
            last_status = last_status.negated();
        }
        Ok(last_status)
    }

    /// # Errors
    ///
    /// Returns an error if forking any stage fails.
    pub fn run_pipeline_async(&mut self, pipeline: &Pipeline) -> Result<ExitStatus> {
        self.start_job(pipeline, describe_pipeline(pipeline))
    }

    fn start_job(&mut self, pipeline: &Pipeline, label: String) -> Result<ExitStatus> {
        let (pgid, pids, _) = self.spawn_stages(pipeline, pipeline.commands.len(), true)?;
        self.last_bg_pid = pids.last().copied();
        let job_id = self.jobs.add(pgid, pids, label);
        // `[N] PID` is announced only under job control, as in other shells.
        if self.monitor {
            eprintln!("[{job_id}] {pgid}");
        }
        Ok(ExitStatus::SUCCESS)
    }

    /// Runs a whole and-or list in the background, in a subshell: `a && b &`
    /// does not wait for `a`, and `! a &` has the negated status.
    pub(super) fn run_and_or_async(&mut self, aol: &AndOrList) -> Result<ExitStatus> {
        let mut list = aol.clone();
        list.is_async = false;
        let label = describe_and_or(&list);
        let subshell = Pipeline {
            commands: vec![Command::Group(GroupCmd {
                body: vec![list],
                subshell: true,
            })],
            negated: false,
            timed: None,
        };
        self.start_job(&subshell, label)
    }

    /// What a here-document or here-string redirect `r` reads: its text,
    /// expanded unless the delimiter was quoted, ending in a newline.
    fn here_text(&mut self, r: &Redirect) -> Result<String> {
        let mut text = match &r.kind {
            RedirectKind::HereDoc {
                raw_body,
                quoted: true,
            } => raw_body.clone(),
            RedirectKind::HereDoc { raw_body, .. } => self.expand_heredoc_body(raw_body)?,
            _ => self.expand_word_to_string(&r.target)?,
        };
        if !text.ends_with('\n') {
            text.push('\n');
        }
        Ok(text)
    }

    /// `{name}>file` and the like: opens the target on a new descriptor of
    /// 10 or more and sets `name` to its number; `{name}>&-` closes the one
    /// `name` holds.
    fn apply_var_redirect(&mut self, r: &Redirect, var: &str) -> Result<()> {
        let opened = match &r.kind {
            RedirectKind::Dup => {
                let target = self.expand_word_to_string(&r.target)?;
                if target == "-" {
                    let value = self.expand_var_in(var, false)?;
                    let fd = value
                        .parse::<RawFd>()
                        .ok()
                        .filter(|&fd| fd >= 0)
                        .ok_or_else(|| anyhow!("{var}: ambiguous redirect"))?;
                    close_if_open(fd);
                    return Ok(());
                }
                let fd: RawFd = target
                    .parse()
                    .map_err(|_| anyhow!("invalid fd: {target}"))?;
                let new = crate::sys::dup_at_least(fd, 10)
                    .map_err(|e| anyhow!("{target}: {}", strerror(e)))?;
                self.assign_target(var, new.to_string())?;
                return Ok(());
            }
            RedirectKind::Out | RedirectKind::Clobber => {
                self.open_target(&r.target, |p| open_write(p, false))?
            }
            RedirectKind::Append => self.open_target(&r.target, |p| open_write(p, true))?,
            RedirectKind::In => self.open_target(&r.target, open_read)?,
            RedirectKind::ReadWrite => self.open_target(&r.target, open_read_write)?,
            RedirectKind::HereDoc { .. } | RedirectKind::HereString => {
                let text = self.here_text(r)?;
                here_pipe(&text)?
            }
            RedirectKind::Both { .. } => {
                bail!("{var}: this redirection cannot pick its own descriptor")
            }
        };
        let new = crate::sys::dup_at_least(opened, 10);
        close_raw(opened);
        let new = new.map_err(|e| anyhow!("{var}: {}", strerror(e)))?;
        self.assign_target(var, new.to_string())?;
        Ok(())
    }

    /// `coproc name command`: starts `command` in the background, its input
    /// and output pipes from and to the shell, and sets `name` to the
    /// array of the shell's ends, `[0]` to read from and `[1]` to write to,
    /// and `name_PID` to its pid.
    pub(super) fn run_coproc(&mut self, name: &str, body: &Command) -> Result<ExitStatus> {
        let (to_read, to_write) = raw_pipe()?;
        let (from_read, from_write) = raw_pipe()?;
        let stage = Stage {
            stdin: Some(to_read),
            stdout: Some(from_write),
            unused_pipe_end: Some(to_write),
            pgid: None,
            background: true,
            alone: false,
        };
        let pid = self.fork_command(body, &stage)?;
        close_raw(to_read);
        close_raw(from_write);
        // Kept for the shell's own redirections, and from no one else.
        set_cloexec(to_write);
        set_cloexec(from_read);
        let mut array = crate::env::Array::new(false);
        array.set(crate::env::Key::Index(0), from_read.to_string());
        array.set(crate::env::Key::Index(1), to_write.to_string());
        self.env.set_array(name, array)?;
        self.env
            .assign(&format!("{name}_PID"), pid.as_raw_nonzero().to_string())?;
        self.last_bg_pid = Some(pid);
        let job_id = self.jobs.add(pid, vec![pid], format!("coproc {name}"));
        if self.monitor {
            eprintln!("[{job_id}] {pid}");
        }
        Ok(ExitStatus::SUCCESS)
    }

    /// Forks every stage of `pipeline`, piped together and, under job control,
    /// in one process group. Returns the first pid (the group's id) and all of
    /// them, in order.
    fn spawn_pipeline(&mut self, pipeline: &Pipeline) -> Result<(Pid, Vec<Pid>)> {
        let (pgid, pids, _) = self.spawn_stages(pipeline, pipeline.commands.len(), false)?;
        Ok((pgid, pids))
    }

    /// Forks the first `count` stages of `pipeline`. With fewer than all of
    /// them, also returns the read end of the pipe the last one forked
    /// writes to, for the caller to run the rest with.
    fn spawn_stages(
        &mut self,
        pipeline: &Pipeline,
        count: usize,
        background: bool,
    ) -> Result<(Pid, Vec<Pid>, Option<RawFd>)> {
        let n = pipeline.commands.len();
        self.reap_exited();
        let mut pgid: Option<Pid> = None;
        let mut pids = Vec::with_capacity(count);
        let mut prev_read: Option<RawFd> = None;

        for (idx, cmd) in pipeline.commands.iter().enumerate().take(count) {
            let is_last = idx == n - 1;
            // Here rather than in the child, which has lost the trap.
            if let Command::Simple(sc) = cmd {
                self.before_simple(sc);
            }
            let (pipe_read, pipe_write) = if is_last {
                (None, None)
            } else {
                let (r, w) = raw_pipe()?;
                (Some(r), Some(w))
            };

            let stage = Stage {
                stdin: prev_read,
                stdout: pipe_write,
                unused_pipe_end: pipe_read,
                pgid,
                background,
                alone: n == 1,
            };
            let child = self.fork_command(cmd, &stage)?;

            let group = *pgid.get_or_insert(child);
            if self.monitor {
                let _ = setpgid(Some(child), Some(group));
            }

            pids.push(child);
            if let Some(fd) = pipe_write {
                close_raw(fd);
            }
            if let Some(fd) = prev_read {
                close_raw(fd);
            }
            prev_read = pipe_read;
        }

        let Some(pgid) = pgid else {
            bail!("internal error: spawn_pipeline called with an empty pipeline");
        };
        Ok((pgid, pids, prev_read))
    }

    /// A pipeline's status from its commands': the last one's, or under
    /// `set -o pipefail`, the last failure's.
    fn pipeline_status(&self, statuses: &[i32], last: ExitStatus) -> ExitStatus {
        if !self.pipefail {
            return last;
        }
        statuses
            .iter()
            .rev()
            .find(|&&s| s != 0)
            .map_or(ExitStatus::SUCCESS, |&s| ExitStatus(s))
    }

    /// `shopt lastpipe`: the pipeline's last command runs in this shell, its
    /// input the pipe from the stages before it, so it can set variables.
    fn run_pipeline_lastpipe(&mut self, pipeline: &Pipeline) -> Result<ExitStatus> {
        let n = pipeline.commands.len();
        let (_, pids, read) = self.spawn_stages(pipeline, n - 1, false)?;
        let saved = crate::sys::save_fds(&[0])?;
        if let Some(read) = read {
            let _ = dup2_raw(read, 0);
            close_raw(read);
        }
        let result = self.run_command(&pipeline.commands[n - 1]);
        crate::sys::restore_fds(saved)?;
        let mut statuses: Vec<i32> = self.wait_foreground(&pids)?.iter().map(|s| s.0).collect();
        let mut status = result?;
        statuses.push(status.0);
        status = self.pipeline_status(&statuses, status);
        self.pipestatus = statuses;
        if pipeline.negated {
            status = status.negated();
        }
        Ok(status)
    }

    /// Forks one pipeline stage. Reaps nothing: a stage before it that has
    /// already exited is no job's yet, nor waited for, so its status would
    /// be lost.
    fn fork_command(&mut self, cmd: &Command, stage: &Stage) -> Result<Pid> {
        // SAFETY: no other thread runs (`fork` joins one left running).
        match unsafe { fork()? } {
            Fork::Child => {
                if self.monitor && !stage.background {
                    // As for a simple command: the parent does this too, and
                    // `SIGTTOU` is still ignored.
                    let group = stage.pgid.unwrap_or_else(getpid);
                    let _ = setpgid(None, Some(group));
                    let _ = tcsetpgrp(self.tty(), group);
                }
                self.restore_signals_in_child(true);
                if self.monitor {
                    let my_pid = getpid();
                    let _ = setpgid(Some(my_pid), Some(stage.pgid.unwrap_or(my_pid)));
                } else if stage.background && stage.alone && !self.stdin_redirected {
                    // The terminal is not a background command's to read.
                    crate::sys::stdin_to_dev_null();
                }
                let ignores_interrupts = stage.background && !self.monitor;
                // Before the `dup2`s below, so a descriptor number being
                // reused as 0/1 cannot close the wrong thing.
                if let Some(fd) = stage.unused_pipe_end {
                    close_raw(fd);
                }
                if let Some(fd) = stage.stdin {
                    let _ = dup2_raw(fd, 0);
                    close_raw(fd);
                    self.stdin_redirected = true;
                }
                if let Some(fd) = stage.stdout {
                    let _ = dup2_raw(fd, 1);
                    close_raw(fd);
                }
                self.reset_traps_for_subshell();
                if ignores_interrupts {
                    // POSIX: with no job control, background commands ignore
                    // `^C` and `^\`. After the reset above, which would undo it.
                    // SAFETY: in the child, single-threaded.
                    unsafe {
                        let _ = sigaction(Signal::INT, SigHandler::Ignore);
                        let _ = sigaction(Signal::QUIT, SigHandler::Ignore);
                    }
                }
                let status = self.exec_in_child(cmd);
                self.exit(status);
            }
            Fork::ParentOf(child) => {
                self.forked(child);
                Ok(child)
            }
        }
    }

    fn exec_in_child(&mut self, cmd: &Command) -> i32 {
        match cmd {
            Command::Simple(sc) => self.exec_simple_in_child(sc),
            // Already a process of its own: forking again would leave `$!`
            // naming a parent that a signal does not stop the body with.
            Command::Group(gc) if gc.subshell => match self.run_list(&gc.body) {
                Ok(s) => s.0,
                Err(e) => child_error_status(e),
            },
            other => match self.run_command(other) {
                Ok(s) => s.0,
                Err(e) => child_error_status(e),
            },
        }
    }

    /// Runs a `SimpleCmd` to completion in a forked pipeline stage. Resolved as
    /// in `run_simple`; a child that is about to exit exports its assignments
    /// rather than restoring them, and execs programs without forking again.
    fn exec_simple_in_child(&mut self, sc: &SimpleCmd) -> i32 {
        // Words first, as in bash: `echo $(cat f) > f` reads f before
        // the redirect empties it.
        let (assignments, resolved) = match self.resolve_simple(sc) {
            Ok(r) => r,
            Err(e) => {
                emit(e);
                return 1;
            }
        };
        let substituted = self.cmdsub_status.take().unwrap_or(ExitStatus::SUCCESS);
        if let Err(e) = self.apply_redirects(&sc.redirects) {
            emit(e);
            return 1;
        }
        if self.xtrace {
            self.print_xtrace(&assignments, &resolved);
        }
        if !matches!(resolved, Resolved::Function(..)) {
            for a in &assignments {
                let (k, v) = super::split_assignment(a);
                self.env.export(k, v);
            }
        }

        match resolved {
            Resolved::AssignOnly => substituted.0,
            Resolved::Builtin(f, _, args) => {
                let arg_refs: Vec<&str> = args.iter().map(String::as_str).collect();
                match f(self, &arg_refs) {
                    Ok(s) => s.0,
                    Err(e) => child_error_status(e),
                }
            }
            Resolved::Function(name, body, args) => {
                match self.run_function(sc.line, &[], name, &body, &args, &assignments) {
                    Ok(s) => s.0,
                    Err(e) => child_error_status(e),
                }
            }
            Resolved::External(words) => match Self::do_exec(&words, None) {
                Ok(never) => match never {},
                Err(e) => {
                    emit(&e);
                    exec_failure_status(&e)
                }
            },
        }
    }

    /// `pub` for the `command` builtin, which skips functions but runs programs
    /// the same way.
    ///
    /// # Errors
    ///
    /// Returns an error if forking or waiting for the child fails.
    pub fn run_external(
        &mut self,
        sc: &SimpleCmd,
        words: &[String],
        assignments: &[String],
    ) -> Result<ExitStatus> {
        // `PATH=dir cmd` looks `cmd` up in `dir`, not through the hash table.
        let path_prefix = assignments
            .iter()
            .rev()
            .find_map(|a| a.strip_prefix("PATH="));
        let resolved = match (words.first(), path_prefix) {
            (Some(name), Some(path)) => search_path(name, path),
            (Some(name), None) => self.find_command(name),
            (None, _) => None,
        };
        self.reap_exited();
        // SAFETY: no other thread runs (`fork` joins one left running).
        match unsafe { fork()? } {
            Fork::Child => {
                self.become_foreground_job();
                self.restore_signals_in_child(true);
                for a in assignments {
                    let (k, v) = super::split_assignment(a);
                    self.env.export(k, v);
                }
                if let Err(e) = self.apply_redirects(&sc.redirects) {
                    emit(e);
                    std::process::exit(1);
                }
                match Self::do_exec(words, resolved.as_deref()) {
                    Ok(never) => match never {},
                    Err(e) => {
                        emit(&e);
                        std::process::exit(exec_failure_status(&e));
                    }
                }
            }
            Fork::ParentOf(child) => {
                self.forked(child);
                self.wait_foreground_job(child, || words.join(" "))
            }
        }
    }

    /// In a child just forked: under job control, a process group of its
    /// own with the terminal. The parent does this too, and either may run
    /// first: a command that touches the terminal before it is handed over
    /// is stopped. Call while `SIGTTOU` is still ignored.
    pub(super) fn become_foreground_job(&self) {
        if self.monitor {
            let pid = getpid();
            let _ = setpgid(Some(pid), Some(pid));
            let _ = tcsetpgrp(self.tty(), pid);
        }
    }

    /// Waits for `child`, which [`Shell::become_foreground_job`] ran in:
    /// under job control as a job called `label`, kept if it stops.
    pub(super) fn wait_foreground_job(
        &mut self,
        child: Pid,
        label: impl FnOnce() -> String,
    ) -> Result<ExitStatus> {
        if !self.monitor {
            return Ok(self.wait_foreground(&[child])?[0]);
        }
        let _ = setpgid(Some(child), Some(child));
        let _ = tcsetpgrp(self.tty(), child);
        let id = self.jobs.add(child, vec![child], label());
        let status = self.wait_foreground(&[child])?[0];
        let _ = tcsetpgrp(self.tty(), self.pgid);
        self.restore_terminal();
        self.jobs.remove_unless_stopped(id);
        Ok(status)
    }

    /// # Errors
    ///
    /// Returns an error (never returns `Ok`) if `words` is empty or `execvp`
    /// fails to replace the process image.
    pub fn do_exec(words: &[String], resolved: Option<&str>) -> Result<std::convert::Infallible> {
        if words.is_empty() {
            bail!("exec: no command");
        }
        let argv: Vec<CString> = words
            .iter()
            .map(|w| c_string(w))
            .collect::<Result<_, _>>()?;
        let resolved = resolved.map(c_string).transpose()?;
        let errno = execvp_path(&argv, None, false, resolved.as_ref());
        Err(ExecFailure::new(&words[0], errno).into())
    }

    /// Where `$PATH` finds the external command `name`, through the `hash`
    /// table: a hit is used while it still exists, and a fresh search is
    /// remembered there. `None` for a name containing `/`, or one not found.
    pub fn find_command(&mut self, name: &str) -> Option<String> {
        if name.contains('/') {
            return None;
        }
        if self.hashall
            && let Some(path) = self.env.hashed_command(name)
            && is_executable(path)
        {
            return Some(path.to_owned());
        }
        let found = search_path(name, &self.env.get("PATH").unwrap_or_default())?;
        if self.hashall {
            self.env.hash_command(name, found.clone());
        }
        Some(found)
    }

    /// Reports a failed redirect of `exec`, which under `set -o posix` ends a
    /// non-interactive shell, as any special builtin's does.
    fn exec_redirect_failed(&mut self, e: anyhow::Error) -> ExitStatus {
        emit(e);
        if self.posix && !self.interactive {
            self.exit(1);
        }
        ExitStatus::FAILURE
    }

    /// `exec` without COMMAND: its redirects stay applied to the shell, which
    /// `with_redirects` would undo.
    pub(super) fn run_exec_builtin(
        &mut self,
        args: &[&str],
        redirects: &[Redirect],
    ) -> Result<ExitStatus> {
        use crate::builtins::cli::{ParsedArgs, parse_args};
        use crate::builtins::script::ExecBuiltin;

        let parsed = match parse_args::<ExecBuiltin>(args)? {
            ParsedArgs::Ok(a) => a,
            ParsedArgs::Help => {
                use crate::builtins::help::Help as _;
                let color = crate::builtins::help::color(self);
                let page = crate::builtins::script::Exec::help().render(color);
                self.out(&page)?;
                return Ok(ExitStatus::SUCCESS);
            }
            ParsedArgs::UsageError => return Ok(ExitStatus(2)),
        };

        if parsed.command_and_args.is_empty() {
            return match self.apply_redirects(redirects) {
                Ok(()) => Ok(ExitStatus::SUCCESS),
                Err(e) => Ok(self.exec_redirect_failed(e)),
            };
        }
        if let Err(e) = self.apply_redirects(redirects) {
            return Ok(self.exec_redirect_failed(e));
        }

        let words = parsed.command_and_args;

        let display_name = match (&parsed.name, parsed.login) {
            (Some(name), true) => Some(format!("-{name}")),
            (Some(name), false) => Some(name.clone()),
            (None, true) => Some(format!("-{}", words[0])),
            (None, false) => None,
        };

        let exec_argv: Vec<CString> = words
            .iter()
            .map(|w| c_string(w))
            .collect::<Result<_, _>>()?;
        let display_cstring = display_name.map(|n| c_string(&n)).transpose()?;
        // What the shell ignores for itself is not the program's to inherit;
        // it is ignored again if the exec fails.
        let ignored = self.ignored_for_job_control();
        for &sig in ignored.iter().filter(|&&sig| !self.keeps_ignored(sig)) {
            // SAFETY: the shell is single-threaded.
            let _ = unsafe { sigaction(sig, SigHandler::Default) };
        }
        // A shell that takes this one's place is no level deeper.
        let level = self.env.get("SHLVL");
        if let Some(n) = level.as_ref().and_then(|v| v.parse::<i32>().ok())
            && self.env.is_exported("SHLVL")
        {
            self.env.set("SHLVL", (n - 1).to_string());
        }
        let errno = execvp_path(&exec_argv, display_cstring.as_ref(), parsed.clear_env, None);
        if let Some(level) = level {
            self.env.set("SHLVL", level);
        }
        for &sig in ignored {
            // SAFETY: the shell is single-threaded.
            let _ = unsafe { sigaction(sig, SigHandler::Ignore) };
        }
        let failure = ExecFailure::new(&words[0], errno);
        emit(format!("exec: {failure}"));
        // A non-interactive shell exits outright when `exec`'s COMMAND
        // can't be run (no `execfail` option here to opt out of that).
        if !self.interactive {
            self.exit(failure.status);
        }
        Ok(ExitStatus(failure.status))
    }

    /// In a child just forked: puts back the signals the shell handles or
    /// ignores for itself. What `trap ''` ignores stays ignored, as POSIX
    /// has it. One that is no job of its own (`!job`, a substitution) goes on
    /// ignoring the terminal's stop signals: stopped, it would leave the
    /// shell waiting for it with nobody to continue it.
    pub(super) fn restore_signals_in_child(&self, job: bool) {
        let own: &[Signal] = if self.interactive {
            &[Signal::INT, Signal::TERM, Signal::HUP, Signal::QUIT]
        } else {
            &[]
        };
        let stops: &[Signal] = if job && (self.interactive || self.monitor) {
            &[Signal::TTOU, Signal::TTIN, Signal::TSTP]
        } else {
            &[]
        };
        let signals = own
            .iter()
            .chain(stops)
            .copied()
            .filter(|&sig| !self.keeps_ignored(sig));
        // SAFETY: called only in the child, first thing after `fork`.
        unsafe { restore_child_signals(signals) };
    }

    /// The signals an interactive or job-control shell ignores for itself.
    const fn ignored_for_job_control(&self) -> &'static [Signal] {
        if self.interactive {
            &[
                Signal::TTOU,
                Signal::TTIN,
                Signal::TSTP,
                Signal::TERM,
                Signal::QUIT,
            ]
        } else if self.monitor {
            &[Signal::TTOU, Signal::TTIN, Signal::TSTP]
        } else {
            &[]
        }
    }

    /// Waits for the processes of a command run in the foreground.
    ///
    /// A script that gets `^C` meanwhile dies of it only once they are done,
    /// and not if one of them caught it, as in bash: a program that handles
    /// `^C` (an editor, a REPL) and goes on leaves the script running.
    ///
    /// # Errors
    ///
    /// Returns an error if the underlying `waitpid` syscall fails.
    pub fn wait_foreground(&mut self, pids: &[Pid]) -> Result<Vec<ExitStatus>> {
        let holds = !self.interactive
            && !self.traps.contains_key(&SIGINT)
            && !self.was_ignored_on_entry(SIGINT);
        // Already caught to run the `EXIT` trap first.
        let catches = holds && self.traps.get(&0).is_none_or(String::is_empty);
        if catches {
            // SAFETY: the shell is single-threaded; the handler only stores
            // to an atomic.
            let _ = unsafe { sigaction(Signal::INT, crate::signal::fatal_action()) };
        }
        self.holding_interrupt = holds;
        let mut caught = false;
        let waited = pids
            .iter()
            .map(|&pid| {
                let (status, signal) = self.wait_for_child(pid)?;
                caught |= signal != Some(SIGINT) && crate::signal::fatal_signal() == Some(SIGINT);
                Ok(status)
            })
            .collect();
        self.holding_interrupt = false;
        if catches {
            // SAFETY: as above; the default disposition installs no handler.
            let _ = unsafe { sigaction(Signal::INT, SigHandler::Default) };
        }
        if holds && caught {
            crate::signal::take_fatal_signal();
        }
        self.die_if_signalled();
        waited
    }

    /// # Errors
    ///
    /// Returns an error if the underlying `waitpid` syscall fails.
    pub fn wait_for_pid(&mut self, pid: Pid) -> Result<ExitStatus> {
        Ok(self.wait_for_child(pid)?.0)
    }

    /// [`Shell::wait_for_pid`], with the signal that killed the child.
    fn wait_for_child(&mut self, pid: Pid) -> Result<(ExitStatus, Option<i32>)> {
        if let Some(i) = self.reaped.iter().position(|w| waited_pid(*w) == Some(pid)) {
            return Ok((
                match self.reaped.remove(i) {
                    Waited::Exited(_, status) => status,
                    Waited::Stopped(_) => ExitStatus(128 + SIGTSTP),
                    Waited::Trapped(_) => ExitStatus(130),
                },
                None,
            ));
        }
        // `set -b`: wait for any child, to announce background jobs the
        // moment they finish rather than after this command.
        let any = self.notify
            && self.monitor
            && self
                .jobs
                .iter()
                .any(|j| j.state == JobState::Running && !j.pids.contains(&pid));
        let mut hangup_passed_on = false;
        loop {
            match self.wait_once(if any { None } else { Some(pid) })? {
                Some((w, _)) if waited_pid(w).is_some_and(|p| p != pid) => self.background_event(w),
                Some((Waited::Exited(_, status), signal)) => {
                    // A stage of a job: the job is done once all of them are,
                    // even if it stopped in between.
                    self.jobs.mark_pid_done(pid, status);
                    // The terminal sent `^C` to the child's group alone: the
                    // shell takes it as its own, to stop the loop or list
                    // the child ran in, as bash does.
                    if self.interactive && signal == Some(SIGINT) {
                        if self.traps.contains_key(&SIGINT) {
                            crate::signal::note_trapped(Signal::INT);
                        } else {
                            crate::signal::note_interrupt();
                        }
                    }
                    return Ok((status, signal));
                }
                // As in bash, 128 plus the signal that stopped it: 148 for `^Z`.
                Some((Waited::Stopped(_), signal)) => {
                    return Ok((ExitStatus(128 + signal.unwrap_or(SIGTSTP)), None));
                }
                Some((Waited::Trapped(_), _)) | None => {}
            }
            // The shell is going: so is what it waits for, as in bash.
            if self.interactive && !hangup_passed_on && crate::signal::hung_up() {
                let _ = rustix::process::kill_process(pid, Signal::HUP);
                hangup_passed_on = true;
            }
        }
    }

    /// Whether a child that stops ends a wait. Only under job control: the
    /// `^Z` that stops a script's command stops the script too, and once
    /// both go on, the command is still to be waited for.
    const fn waits_for(&self) -> WaitOptions {
        if self.monitor {
            WaitOptions::UNTRACED
        } else {
            WaitOptions::empty()
        }
    }

    /// Collects, without waiting, every child that has exited or stopped,
    /// so finished background jobs, process substitutions and here-document
    /// writers do not stay zombies until a `wait`. Called before each fork,
    /// and wherever job states are read.
    pub fn reap_exited(&mut self) {
        while let Ok(Some((pid, status))) = wait(WaitOptions::NOHANG | WaitOptions::UNTRACED) {
            let waited = if let Some(exit) = decode_wait_status(status) {
                if let Some(sig) = status.terminating_signal()
                    && let Some(job) = self.jobs.by_last_pid_mut(pid)
                {
                    job.signal = Some(sig);
                }
                Waited::Exited(pid, exit)
            } else if status.stopped() {
                Waited::Stopped(pid)
            } else {
                continue;
            };
            self.record_child(waited);
        }
    }

    /// Files a state change of a child nobody is waiting for yet: under its
    /// job, or else kept for whoever waits for its pid. The job's id.
    fn record_child(&mut self, waited: Waited) -> Option<usize> {
        let pid = waited_pid(waited)?;
        let Some(id) = self
            .jobs
            .iter()
            .find(|j| j.pids.contains(&pid))
            .map(|j| j.id)
        else {
            // Bounded: a process substitution's child, say, is rarely
            // waited for by pid. A pipeline's stages are reaped no sooner
            // than it ends, so this many would never be lost from one.
            if self.reaped.len() >= 4096 {
                self.reaped.remove(0);
            }
            self.reaped.push(waited);
            return None;
        };
        match waited {
            Waited::Exited(_, status) => self.jobs.mark_pid_done(pid, status),
            Waited::Stopped(_) => {
                self.jobs.mark_pid_stopped(pid);
            }
            Waited::Trapped(_) => {}
        }
        Some(id)
    }

    /// Forgets what was reaped of an earlier child with `child`'s pid, the
    /// system having reused it: the new one's status is not that.
    pub(super) fn forked(&mut self, child: Pid) {
        self.reaped.retain(|w| waited_pid(*w) != Some(child));
    }

    /// A child other than the one being waited for changed state: announce
    /// it if it is a background job's, or keep it for whoever waits for it.
    fn background_event(&mut self, waited: Waited) {
        let Some(id) = self.record_child(waited) else {
            return;
        };
        let Some(job) = self.jobs.iter().find(|j| j.id == id) else {
            return;
        };
        match job.state {
            JobState::Done(_) => {
                eprintln!(
                    "\n{}",
                    self.jobs.describe(job, false, crate::paint::stderr())
                );
                self.jobs.mark_notified(id);
            }
            JobState::Stopped if !job.stop_announced => {
                eprintln!(
                    "\n{}",
                    self.jobs.describe(job, false, crate::paint::stderr())
                );
                self.jobs.mark_stop_announced(id);
            }
            _ => {}
        }
    }

    /// Waits for `pid`, or with `None` for any child, the way the `wait`
    /// builtin does: a trapped signal ends the wait early with
    /// `Waited::Trapped`, leaving the trap pending for the caller to run.
    ///
    /// # Errors
    ///
    /// Returns an error if the underlying `waitpid` syscall fails, `ECHILD`
    /// included.
    pub fn wait_or_trap(&mut self, pid: Option<Pid>) -> Result<Waited> {
        loop {
            if let Some(sig) = first_pending_trap() {
                return Ok(Waited::Trapped(sig));
            }
            // `^C` at the prompt ends the wait, not the jobs.
            if self.interactive && crate::signal::interrupted() {
                return Ok(Waited::Trapped(SIGINT));
            }
            if let Some((waited, _)) = self.wait_once(pid)? {
                return Ok(waited);
            }
        }
    }

    /// One `waitpid` call, with the signal that ended or stopped the child
    /// if one did.
    /// `None` means it was interrupted by a signal or reported nothing, and
    /// should be retried.
    fn wait_once(&mut self, pid: Option<Pid>) -> Result<Option<(Waited, Option<i32>)>> {
        // `waitpid(None)` would mean only this shell's own process group;
        // `wait` is any child, background jobs' groups included.
        let waited = pid.map_or_else(
            || wait(self.waits_for()),
            |pid| waitpid(Some(pid), self.waits_for()),
        );
        match waited {
            Ok(Some((pid, status))) => {
                if let Some(exit) = decode_wait_status(status) {
                    if let Some(sig) = status.terminating_signal()
                        && let Some(job) = self.jobs.by_last_pid_mut(pid)
                    {
                        job.signal = Some(sig);
                    }
                    return Ok(Some((
                        Waited::Exited(pid, exit),
                        status.terminating_signal(),
                    )));
                }
                if status.stopped() {
                    // Any process of the job: its leader may have exited.
                    // Announced once, not for each process that stops.
                    let first = self.jobs.mark_pid_stopped(pid);
                    if let Some(job) = self.jobs.by_pid_mut(pid) {
                        job.stop_announced = true;
                    }
                    if first && let Some(job) = self.jobs.iter().find(|j| j.pids.contains(&pid)) {
                        eprintln!(
                            "\n{}",
                            self.jobs.describe(job, false, crate::paint::stderr())
                        );
                    }
                    return Ok(Some((Waited::Stopped(pid), status.stopping_signal())));
                }
                Ok(None)
            }
            Ok(None) => Ok(None),
            Err(e) if e == Errno::INTR => {
                if !(self.holding_interrupt && crate::signal::fatal_signal() == Some(SIGINT)) {
                    self.die_if_signalled();
                }
                Ok(None)
            }
            Err(e) => Err(e.into()),
        }
    }

    pub(super) fn apply_redirects(&mut self, redirects: &[Redirect]) -> Result<()> {
        for r in redirects {
            if let Some(var) = &r.fd_var {
                self.apply_var_redirect(r, var)?;
                continue;
            }
            match &r.kind {
                RedirectKind::Out if self.noclobber => {
                    let fd = self.open_target(&r.target, open_write_noclobber)?;
                    move_fd(fd, r.fd)?;
                }
                RedirectKind::Out | RedirectKind::Clobber => {
                    let fd = self.open_target(&r.target, |p| open_write(p, false))?;
                    move_fd(fd, r.fd)?;
                }
                RedirectKind::ReadWrite => {
                    let fd = self.open_target(&r.target, open_read_write)?;
                    move_fd(fd, r.fd)?;
                }
                RedirectKind::Append => {
                    let fd = self.open_target(&r.target, |p| open_write(p, true))?;
                    move_fd(fd, r.fd)?;
                }
                RedirectKind::In => {
                    let fd = self.open_target(&r.target, open_read)?;
                    move_fd(fd, r.fd)?;
                }
                RedirectKind::Dup => {
                    // Expanded, so `>&$fd` works.
                    let target = self.expand_word_to_string(&r.target)?;
                    if target == "-" {
                        // `>&-`: close it; not an error when it was not open.
                        close_if_open(r.fd);
                    } else {
                        let target_fd: RawFd = target
                            .parse()
                            .map_err(|_| anyhow!("invalid fd: {target}"))?;
                        dup2_raw(target_fd, r.fd)
                            .map_err(|e| anyhow!("{target}: {}", strerror(e)))?;
                    }
                }
                RedirectKind::Both { append } => {
                    let fd = if *append {
                        self.open_target(&r.target, |p| open_write(p, true))?
                    } else if self.noclobber {
                        self.open_target(&r.target, open_write_noclobber)?
                    } else {
                        self.open_target(&r.target, |p| open_write(p, false))?
                    };
                    dup2_raw(fd, 1)?;
                    dup2_raw(fd, 2)?;
                    if fd != 1 && fd != 2 {
                        close_raw(fd);
                    }
                }
                RedirectKind::HereDoc { .. } | RedirectKind::HereString => {
                    let content = self.here_text(r)?;
                    move_fd(here_pipe(&content)?, r.fd)?;
                }
            }
        }
        Ok(())
    }

    /// Opens a redirect's target file, naming it in any error.
    fn open_target(
        &mut self,
        word: &Word,
        open: impl FnOnce(&std::path::Path) -> Result<RawFd>,
    ) -> Result<RawFd> {
        let path = self.word_to_path(word)?;
        open(&path).map_err(|e| {
            let name = crate::bytes::from_os(path.as_os_str());
            anyhow!("{name}: {}", strerror(e))
        })
    }

    fn word_to_path(&mut self, word: &Word) -> Result<PathBuf> {
        // POSIX: the target is neither split nor a pattern.
        if self.posix {
            let path = self.expand_word_to_string(word)?;
            return Ok(crate::bytes::path(&path).into_owned());
        }
        match <[String; 1]>::try_from(self.expand_words(std::slice::from_ref(word))?) {
            Ok([path]) => Ok(crate::bytes::path(&path).into_owned()),
            Err(_) => Err(anyhow!(
                "{}: ambiguous redirect",
                crate::unparse::word(word)
            )),
        }
    }
}

/// A pipe holding `content`, its read end returned.
fn here_pipe(content: &str) -> Result<RawFd> {
    let (read_fd, write_fd) = raw_pipe()?;
    let bytes = &*crate::bytes::encode(content);
    // Written ahead only when the pipe takes it all: nothing reads it yet.
    if bytes.len() <= crate::sys::pipe_capacity(write_fd, bytes.len()) {
        write_all(write_fd, bytes);
    // SAFETY: no other thread runs (`fork` joins one left running); the
    // child only writes and exits.
    } else if matches!(unsafe { fork() }, Ok(Fork::Child)) {
        close_raw(read_fd);
        write_all(write_fd, bytes);
        close_raw(write_fd);
        std::process::exit(0);
    }
    close_raw(write_fd);
    Ok(read_fd)
}

/// Writes all of `bytes` to `fd`, up to the first error other than an
/// interruption.
fn write_all(fd: RawFd, mut bytes: &[u8]) {
    while !bytes.is_empty() {
        match write_raw(fd, bytes) {
            Ok(n) => bytes = &bytes[n..],
            Err(Errno::INTR) => {}
            Err(_) => break,
        }
    }
}

/// Rebuilds a pipeline's text for job listings (`[1]+  Running  sleep 5`):
/// the AST keeps no source span.
fn describe_pipeline(pipeline: &Pipeline) -> String {
    let body = pipeline
        .commands
        .iter()
        .map(describe_command)
        .collect::<Vec<_>>()
        .join(" | ");
    if pipeline.negated {
        format!("! {body}")
    } else {
        body
    }
}

fn describe_and_or(aol: &AndOrList) -> String {
    let mut text = String::new();
    for item in &aol.items {
        text.push_str(&describe_pipeline(&item.command));
        text.push_str(match item.op {
            Some(AndOrOp::And) => " && ",
            Some(AndOrOp::Or) => " || ",
            None => "",
        });
    }
    text
}

/// A simple command as `BASH_COMMAND` shows it.
pub(super) fn describe_simple(sc: &SimpleCmd) -> String {
    sc.words
        .iter()
        .map(describe_word)
        .collect::<Vec<_>>()
        .join(" ")
}

fn describe_command(cmd: &Command) -> String {
    match cmd {
        Command::Simple(sc) => sc
            .words
            .iter()
            .map(describe_word)
            .collect::<Vec<_>>()
            .join(" "),
        Command::Pipeline(p) => describe_pipeline(p),
        Command::If(_) => "if ...".to_owned(),
        Command::For(_) | Command::ArithFor(_) => "for ...".to_owned(),
        Command::Select(_) => "select ...".to_owned(),
        Command::Coproc(name, _) => format!("coproc {name}"),
        Command::Arith(expr) => format!("(({expr}))"),
        Command::Cond(_) => "[[ ... ]]".to_owned(),
        Command::While(_) => "while ...".to_owned(),
        Command::Case(_) => "case ...".to_owned(),
        Command::Group(gc) if gc.subshell => "(...)".to_owned(),
        Command::Group(_) => "{ ... }".to_owned(),
        Command::FunctionDef(fd) => format!("{}()", fd.name),
        Command::Redirected(inner, _) => describe_command(inner),
    }
}

fn describe_word(word: &Word) -> String {
    match word {
        Word::Literal(s) => s.clone(),
        Word::Var(name) => format!("${name}"),
        Word::Arith(expr) => format!("$(({expr}))"),
        Word::CmdSub(_) => "$(...)".to_owned(),
        Word::ProcSub { output, .. } => if *output { ">(...)" } else { "<(...)" }.to_owned(),
        Word::Compound(parts) => parts.iter().map(describe_word).collect(),
        Word::Quoted(inner) => describe_word(inner),
        Word::Assign(assign) => format!("{}=...", assign.name),
        Word::Braced(braced) => describe_word(&braced.plain),
    }
}

/// `word` as an argument to a program: the bytes it stands for.
fn c_string(word: &str) -> Result<CString, std::ffi::NulError> {
    CString::new(crate::bytes::encode(word).into_owned())
}

/// `display_argv0` is what the program sees as `argv[0]` (`exec -a`/`-l`);
/// `empty_env` is `exec -c`.
fn execvp_path(
    argv: &[CString],
    display_argv0: Option<&CString>,
    empty_env: bool,
    resolved: Option<&CString>,
) -> Errno {
    let mut argv_ptrs: Vec<*const u8> = argv.iter().map(|s| s.as_ptr().cast::<u8>()).collect();
    argv_ptrs.push(std::ptr::null());
    if let Some(d) = display_argv0 {
        argv_ptrs[0] = d.as_ptr().cast::<u8>();
    }

    let env_cstrings: Vec<CString> = if empty_env {
        Vec::new()
    } else {
        std::env::vars_os()
            .filter_map(|(k, v)| {
                let mut kv = k.into_encoded_bytes();
                kv.push(b'=');
                kv.extend(v.into_encoded_bytes());
                CString::new(kv).ok()
            })
            .collect()
    };
    let mut envp_ptrs: Vec<*const u8> = env_cstrings
        .iter()
        .map(|s| s.as_ptr().cast::<u8>())
        .collect();
    envp_ptrs.push(std::ptr::null());

    // A file the kernel cannot run, with no `#!`, is a script for this
    // shell, as in every shell: run by the shell itself, as `sh file args`.
    let run = |path: &CStr, argv_ptrs: &[*const u8]| {
        // SAFETY: null-terminated arrays of valid CString data.
        let err = unsafe { execve(path, argv_ptrs.as_ptr(), envp_ptrs.as_ptr()) };
        if err != Errno::NOEXEC || looks_binary(path) {
            return err;
        }
        let mut script_argv = vec![c"swagsh".as_ptr().cast::<u8>(), path.as_ptr().cast::<u8>()];
        script_argv.extend_from_slice(&argv_ptrs[1..]);
        // SAFETY: as above; `argv_ptrs` ends in its null.
        unsafe { execve(SHELL_FOR_SCRIPTS, script_argv.as_ptr(), envp_ptrs.as_ptr()) }
    };

    if let Some(path) = resolved {
        return run(path, &argv_ptrs);
    }

    let name = &argv[0];
    let name_bytes = name.to_bytes();

    if name_bytes.contains(&b'/') {
        return run(name, &argv_ptrs);
    }

    let path_var =
        std::env::var_os("PATH").unwrap_or_else(|| "/usr/local/bin:/usr/bin:/bin".into());
    let mut last_err = Errno::NOENT;
    for dir in std::env::split_paths(&path_var) {
        let mut full = dir;
        full.push(<std::ffi::OsStr as std::os::unix::ffi::OsStrExt>::from_bytes(name_bytes));
        if let Ok(candidate) = CString::new(full.as_os_str().as_encoded_bytes()) {
            if display_argv0.is_none() {
                argv_ptrs[0] = candidate.as_ptr().cast::<u8>();
            }
            let err = run(&candidate, &argv_ptrs);
            if err != Errno::NOENT && err != Errno::NOTDIR {
                return err;
            }
            last_err = err;
        }
    }
    last_err
}

/// The first executable `name` in the directories of `path`, an empty one
/// being the current directory. `None` for a name containing `/`.
fn search_path(name: &str, path: &str) -> Option<String> {
    if name.contains('/') {
        return None;
    }
    path.split(':')
        .map(|dir| {
            if dir.is_empty() {
                format!("./{name}")
            } else {
                format!("{dir}/{name}")
            }
        })
        .find(|candidate| is_executable(candidate))
}

const SIGINT: i32 = 2;

/// What runs a script with no `#!`: this shell, or, in the tests, where
/// this executable is the test runner, `sh`.
const SHELL_FOR_SCRIPTS: &CStr = if cfg!(test) {
    c"/bin/sh"
} else {
    c"/proc/self/exe"
};

/// Whether the file at `path` holds a NUL in its first line (of the first
/// 80 bytes), bash's test for a binary that is no script.
fn looks_binary(path: &CStr) -> bool {
    use std::io::Read as _;
    let path = std::path::Path::new(std::ffi::OsStr::from_bytes(path.to_bytes()));
    let mut head = [0u8; 80];
    let Ok(n) = std::fs::File::open(path).and_then(|mut f| f.read(&mut head)) else {
        return true;
    };
    let first_line = head[..n].split(|&b| b == b'\n').next().unwrap_or_default();
    first_line.contains(&0)
}

/// A regular file with an execute bit set.
fn is_executable(path: &str) -> bool {
    use std::os::unix::fs::PermissionsExt as _;
    std::fs::metadata(crate::bytes::path(path))
        .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}

/// A command that could not be executed, with the status POSIX gives it:
/// 127 when it was not found, 126 when it was found but cannot be run.
#[derive(Debug)]
struct ExecFailure {
    message: String,
    status: i32,
}

impl ExecFailure {
    fn new(name: &str, errno: Errno) -> Self {
        // The empty name found a directory of `$PATH`, not a program.
        let (message, status) = if errno == Errno::NOENT || name.is_empty() {
            let what = if name.contains('/') {
                "No such file or directory"
            } else {
                "command not found"
            };
            (format!("{name}: {what}"), 127)
        } else if errno == Errno::ACCESS && crate::bytes::path(name).is_dir() {
            (format!("{name}: Is a directory"), 126)
        } else if errno == Errno::NOEXEC {
            (
                format!("{name}: cannot execute binary file: Exec format error"),
                126,
            )
        } else {
            (format!("{name}: {}", strerror(errno)), 126)
        };
        Self { message, status }
    }
}

impl std::fmt::Display for ExecFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for ExecFailure {}

fn exec_failure_status(e: &anyhow::Error) -> i32 {
    e.downcast_ref::<ExecFailure>().map_or(127, |f| f.status)
}

/// Moves a newly opened fd onto the one the redirect names. The open may
/// already have returned that fd (`exec 3>f` with 3 free), and closing it
/// then would undo the redirect.
fn move_fd(fd: RawFd, target: RawFd) -> Result<()> {
    if fd == target {
        return Ok(());
    }
    dup2_raw(fd, target)?;
    close_raw(fd);
    Ok(())
}

/// How one forked pipeline stage is wired.
struct Stage {
    /// The read end of the pipe from the stage before.
    stdin: Option<RawFd>,
    /// The write end of the pipe to the stage after.
    stdout: Option<RawFd>,
    /// The read end of that pipe, for the child to close: while it stays
    /// open the pipe has a reader, so `yes | head -1` would block forever
    /// instead of getting `SIGPIPE`.
    unused_pipe_end: Option<RawFd>,
    pgid: Option<Pid>,
    background: bool,
    /// The whole pipeline: a background one gets `/dev/null` for input,
    /// as in bash, only when it is a single command.
    alone: bool,
}

/// The child a [`Waited`] is about, unless it is a trap.
const fn waited_pid(waited: Waited) -> Option<Pid> {
    match waited {
        Waited::Exited(pid, _) | Waited::Stopped(pid) => Some(pid),
        Waited::Trapped(_) => None,
    }
}

/// The status a forked stage exits with after `e`: a builtin's own (a usage
/// error is 2), already reported, a `return`'s, or 1 after reporting it.
fn child_error_status(e: anyhow::Error) -> i32 {
    if let Some(failed) = e.downcast_ref::<crate::builtins::BuiltinFailed>() {
        return failed.0.0;
    }
    super::status_of_unwinding(e).0
}
