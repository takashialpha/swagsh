use std::fmt;
use std::rc::Rc;

use anyhow::{Error, Result};
use rustix::fd::{AsFd, BorrowedFd, OwnedFd};
use rustix::io::fcntl_dupfd_cloexec;
use rustix::process::{Pid, Signal, getpgrp, getpid, kill_current_process_group, setpgid};
use rustix::termios::{OptionalActions, Termios, tcgetattr, tcgetpgrp, tcsetattr, tcsetpgrp};

use crate::ast::{Command, Program, Redirect, RedirectKind, SimpleCmd, Word};
use crate::builtins::flow::ExitRequest;
use crate::builtins::{self, BuiltinFailed, BuiltinFn};
use crate::env::Env;
use crate::errfmt::emit;
use crate::jobs::{ExitStatus, JobTable};
use crate::parser::{ParseError, Parser};
use crate::signal::{sig_interrupt_action, take_interrupted, take_pending_traps};
use crate::sys::{SigHandler, restore_fds, save_fds, sigaction, sigaction_raw, write_raw};

pub use assign::{ExpandedAssign, ExpandedValue};
pub(crate) use prompt::current_dir_display;

mod assign;
mod compound;
mod cond;
mod exec;
mod expand;
mod param;
mod prompt;

/// How many enclosing loops are left to unwind: each loop it passes takes
/// one, and the loop that takes the last absorbs it.
#[derive(Debug)]
pub enum LoopSignal {
    Break(u32),
    Continue(u32),
}

impl fmt::Display for LoopSignal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Break(_) => f.write_str("break outside loop"),
            Self::Continue(_) => f.write_str("continue outside loop"),
        }
    }
}

impl std::error::Error for LoopSignal {}

#[derive(Debug)]
pub struct ReturnSignal(pub i32);

impl fmt::Display for ReturnSignal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "return {}", self.0)
    }
}

impl std::error::Error for ReturnSignal {}

/// `^C` arrived while running in-process (builtins, functions, loops), where
/// no child takes the default `SIGINT`: unwinds to the top-level command.
#[derive(Debug)]
pub struct Interrupted;

impl fmt::Display for Interrupted {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("interrupted")
    }
}

impl std::error::Error for Interrupted {}

#[must_use]
pub fn is_interrupted(e: &Error) -> bool {
    e.downcast_ref::<Interrupted>().is_some()
}

#[must_use]
pub fn is_break(e: &Error) -> bool {
    matches!(e.downcast_ref::<LoopSignal>(), Some(LoopSignal::Break(_)))
}

#[must_use]
pub fn is_continue(e: &Error) -> bool {
    matches!(
        e.downcast_ref::<LoopSignal>(),
        Some(LoopSignal::Continue(_))
    )
}

/// Levels left to unwind for a caught `break`/`continue`.
#[must_use]
pub fn loop_signal_level(e: &Error) -> u32 {
    match e.downcast_ref::<LoopSignal>() {
        Some(LoopSignal::Break(n) | LoopSignal::Continue(n)) => *n,
        None => 1,
    }
}

#[must_use]
pub fn is_return(e: &Error) -> bool {
    e.downcast_ref::<ReturnSignal>().is_some()
}

/// Turns a `return` unwinding out of a function into its exit status.
///
/// # Errors
///
/// Passes on any other error in `result`.
pub fn catch_return(result: Result<ExitStatus>) -> Result<ExitStatus> {
    match result {
        Err(e) if is_return(&e) => match e.downcast::<ReturnSignal>() {
            Ok(sig) => Ok(ExitStatus(sig.0)),
            Err(e) => Err(e),
        },
        other => other,
    }
}

/// The status a forked child exits with when `e` ended what it ran:
/// `(return 3)` exits 3, as in bash; `break` and `continue` end it quietly.
fn status_of_unwinding(e: Error) -> ExitStatus {
    if !is_break(&e) && !is_continue(&e) {
        return match catch_return(Err(e)) {
            Ok(status) => status,
            Err(e) => {
                emit(e);
                ExitStatus::FAILURE
            }
        };
    }
    ExitStatus::FAILURE
}

// Each bool is a separately named shell option, never built positionally.
#[allow(clippy::struct_excessive_bools)]
pub struct Shell {
    pub env: Env,
    pub jobs: JobTable,
    pub pgid: Pid,
    /// The process group `set -m` took the terminal from, outside an
    /// interactive shell: given it back on exit, as bash does, or the job
    /// that ran this shell would be left in the background.
    terminal_owner: Option<Pid>,
    pub last_status: ExitStatus,
    pub interactive: bool,
    /// `$0`: the shell's name, the script's path, or the name given after a
    /// `-c` command string.
    pub arg0: String,
    /// Commands are read from standard input (`$-` has `s`).
    pub stdin_input: bool,
    /// When the shell started, in seconds since the epoch (`printf
    /// '%(fmt)T' -2`).
    pub started_at: i64,
    sane_termios: Option<Termios>,
    /// The terminal jobs run on: a loop may have its standard input
    /// redirected around the job (`while ...; done <file`).
    tty: Option<OwnedFd>,
    /// Whether the last builtin output ended in `\n`. rustyline clears the line
    /// before drawing a prompt, so the REPL adds a newline when this is false.
    pub at_line_start: bool,
    /// `$!`: the last process of the most recent background pipeline.
    pub last_bg_pid: Option<Pid>,
    /// How many loops enclose execution, per function call. `break N` and
    /// `continue N` clamp to it, and 0 means not in a loop.
    pub loop_depth: u32,
    /// How far `getopts` has got within the current `$OPTIND` word.
    pub getopts_state: GetoptsState,
    /// `set -e`/`+e`: exit the shell when a command that isn't otherwise
    /// exempt (see `Shell::check_errexit`) fails.
    pub errexit: bool,
    /// `set -x`/`+x`: print each simple command to stderr, expanded, before
    /// running it.
    pub xtrace: bool,
    /// `set -u`/`+u`: expanding an unset (not just empty) variable is an
    /// error instead of silently becoming `""`.
    pub nounset: bool,
    /// Under it, an arithmetic expression just read an unset variable, which
    /// ends the shell even where a failed expression alone would not.
    arith_unbound: bool,
    /// `set -C`: `>` refuses to overwrite an existing regular file.
    pub noclobber: bool,
    /// `set -f`: no pathname expansion.
    pub noglob: bool,
    /// `set -n`: read commands without running them (ignored when
    /// interactive, where it would make the shell unusable).
    pub noexec: bool,
    /// `set -v`: echo each command's source to stderr as it is read.
    pub verbose: bool,
    /// The `shopt` options.
    pub shopt: Shopt,
    /// A login shell (`shopt login_shell`).
    pub login: bool,
    /// Commands read at the prompt so far, for the prompt's `\#`.
    pub command_number: usize,
    /// `set -o pipefail`: a pipeline's status is that of its last command
    /// to fail, rather than of its last command.
    pub pipefail: bool,
    /// `set -E`: functions inherit the `ERR` trap.
    pub errtrace: bool,
    /// `set -T`: functions inherit the `DEBUG` and `RETURN` traps.
    pub functrace: bool,
    /// `set -o posix`: POSIX's rules where the default is bash's; the
    /// README lists them.
    pub posix: bool,
    /// Whether extended patterns were on when `set -o posix` turned them off.
    extglob_outside_posix: bool,
    /// `set -H`: history expansion (`!!`) at the prompt. On by default in an
    /// interactive shell.
    pub histexpand: bool,
    /// `set -o ignoreeof`: `^D` at the prompt does not exit.
    pub ignoreeof: bool,
    /// The command running is the newest entry of `history`, which `fc` does
    /// not count.
    pub in_history: bool,
    /// `$_`: the last word of the command before.
    pub last_arg: String,
    /// `set -o vi` (`Some(true)`) or `set -o emacs`: the prompt's key
    /// bindings. `None` until set, for the config file to choose.
    pub vi: Option<bool>,
    /// The `editor.command` of the config file, when it names one.
    pub editor: Option<String>,
    /// `set -b`: announce a background job's completion or stop as soon as
    /// it happens, not before the next prompt.
    pub notify: bool,
    /// `set -h`: remember where commands were found.
    pub hashall: bool,
    /// `set -B`: brace expansion.
    pub braceexpand: bool,
    /// `set -m`: job control. On by default only for interactive shells.
    /// Pipelines get their own process group and the terminal, and `fg`/`bg`
    /// work.
    pub monitor: bool,
    /// Commands entered interactively, oldest first, for `history` and `fc`.
    /// The REPL appends to it, and rebuilds the line editor's own copy when
    /// a builtin sets `history_changed`.
    pub history: Vec<String>,
    pub history_changed: bool,
    /// `pushd`'s saved directories, most recent first; `dirs` shows `$PWD`
    /// in front of them.
    pub dir_stack: Vec<String>,
    /// `trap` actions by signal number, with `0` for `EXIT`. An empty action
    /// means the signal is ignored.
    pub traps: std::collections::BTreeMap<i32, String>,
    /// In a subshell, the traps of the shell it was forked from, which
    /// `trap` lists until one is set here: so `saved=$(trap)` works.
    pub parent_traps: std::collections::BTreeMap<i32, String>,
    /// A here-document body is being expanded.
    in_heredoc_body: bool,
    /// The assignment arguments of the declaration command about to run
    /// (`declare a=(x y)`), which reach it as markers; see
    /// [`Shell::declaration`].
    decl_assigns: Vec<ExpandedAssign>,
    /// The shell's ends of the pipes of process substitutions (`<(cmd)`),
    /// kept open until the command they were expanded for finishes.
    proc_subs: Vec<rustix::fd::RawFd>,
    /// `${PIPESTATUS[@]}`: the exit status of each command of the last
    /// pipeline.
    pipestatus: Vec<i32>,
    /// The functions running, innermost last, for `FUNCNAME`,
    /// `BASH_SOURCE` and `BASH_LINENO`.
    frames: Vec<Frame>,
    /// The files being read, the script first and then whatever it
    /// sourced, innermost last.
    pub sources: Vec<Rc<str>>,
    /// How many `source`s are running, for `return` to end the innermost.
    pub sourcing: usize,
    /// Standard input was redirected or is a pipe, here or in a parent this
    /// subshell was forked from: a background command keeps it rather than
    /// getting `/dev/null`.
    pub stdin_redirected: bool,
    /// Running a script file, rather than `-c` or at a prompt; `FUNCNAME`
    /// then ends in `main`.
    pub script: bool,
    /// `-c`'s command string, for `BASH_EXECUTION_STRING`.
    pub command_string: Option<String>,
    /// `$BASH_SUBSHELL`: how many subshells deep this one is.
    subshell: u32,
    /// The last redirected compound command never ran: its redirection
    /// failed.
    redirect_failed: bool,
    /// `$BASH_COMMAND`: the command running, kept while `ERR` or `DEBUG`
    /// traps are set, for them to show.
    bash_command: String,
    /// Children reaped while waiting for another (see `wait_for_pid`), whose
    /// statuses wait here for whoever waits for them.
    reaped: Vec<crate::jobs::Waited>,
    /// The status of the last command substitution, which an assignment
    /// with no command takes as its own.
    pub(crate) cmdsub_status: Option<ExitStatus>,
    /// `$$`: the pid of the shell itself, which subshells keep.
    pub shell_pid: u32,
    /// A trap action is running, so pending traps wait until it finishes.
    in_trap: bool,
    /// Signals whose disposition at startup has been looked up, and those
    /// of them that were ignored, both with bit `n - 1` for signal `n`. A
    /// non-interactive shell may not trap a signal ignored on entry. Looked
    /// up only when `trap` first touches a signal, so startup pays nothing.
    signals_checked: u64,
    ignored_on_entry: u64,
    /// How many `if`/`while`/`until` conditions enclose execution: `errexit`
    /// does not apply in one. A count, as conditions can nest.
    pub condition_depth: u32,
    /// A script's `^C` waits for the foreground command (see
    /// `wait_foreground`).
    holding_interrupt: bool,
}

/// The keys in `Shell::traps` of bash's conditions that are not signals:
/// `ERR`, after a command fails; `DEBUG`, before each command; `RETURN`,
/// after a function or a sourced file returns.
pub const TRAP_ERR: i32 = -1;
pub const TRAP_DEBUG: i32 = -2;
pub const TRAP_RETURN: i32 = -3;

/// A running function, for `FUNCNAME`, `BASH_SOURCE` and `BASH_LINENO`.
#[derive(Debug)]
struct Frame {
    name: String,
    /// The file it was defined in.
    file: Rc<str>,
    /// The line it was called from.
    line: usize,
    /// The options as `local -` found them (`$-`, and `pipefail`), put
    /// back when the function returns.
    options: Option<(String, bool)>,
}

/// The options `shopt` sets. Those not here are not supported, and
/// `shopt` rejects them by name.
#[derive(Debug, Clone, Copy)]
#[allow(clippy::struct_excessive_bools)] // one per independent option
pub struct Shopt {
    /// Typing a directory's name at the prompt changes to it.
    pub autocd: bool,
    /// Pathname expansion matches names starting with `.` too.
    pub dotglob: bool,
    /// A pattern that matches no file is an error.
    pub failglob: bool,
    /// `**` in a pattern matches any depth of directories.
    pub globstar: bool,
    /// History is appended to `$HISTFILE` on exit rather than replacing it.
    pub histappend: bool,
    /// Command substitutions keep `set -e` on.
    pub inherit_errexit: bool,
    /// The last command of a pipeline runs in the shell itself when job
    /// control is off, so `... | read x` sets `x`.
    pub lastpipe: bool,
    /// Pathname expansion ignores case.
    pub nocaseglob: bool,
    /// `case` and `[[ == ]]`, `[[ =~ ]]` ignore case.
    pub nocasematch: bool,
    /// A pattern that matches no file expands to nothing.
    pub nullglob: bool,
    /// An unquoted `&` in the replacement of `${x/pat/rep}` is the match.
    pub patsub_replacement: bool,
    /// `.` and `source` look for a name without a `/` on `$PATH`.
    pub sourcepath: bool,
    /// `echo` interprets backslash escapes without `-e`.
    pub xpg_echo: bool,
}

impl Default for Shopt {
    fn default() -> Self {
        Self {
            autocd: false,
            dotglob: false,
            failglob: false,
            globstar: false,
            histappend: false,
            inherit_errexit: true,
            lastpipe: false,
            nocaseglob: false,
            nocasematch: false,
            nullglob: false,
            patsub_replacement: true,
            sourcepath: true,
            xpg_echo: false,
        }
    }
}

/// A command that does not parse, found by [`Shell::run_source`].
#[derive(Debug)]
pub struct SyntaxError {
    pub context: String,
    pub error: ParseError,
}

impl fmt::Display for SyntaxError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}{}", self.context, self.error)
    }
}

impl std::error::Error for SyntaxError {}

/// A builtin's write to standard output failed.
#[derive(Debug)]
pub struct WriteError(pub rustix::io::Errno);

impl fmt::Display for WriteError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "write error: {}", crate::errfmt::strerror(self.0))
    }
}

impl std::error::Error for WriteError {}

#[derive(Default)]
pub struct GetoptsState {
    pub optind: i64,
    pub offset: usize,
    /// `Env::optind_writes` when `getopts` last set `OPTIND`.
    pub optind_writes: u64,
}

/// Stops until the terminal is this process group's, as a shell started with
/// `&` has to: taking it would be taking it from whoever is typing. Whoever
/// started it gives it the terminal with `fg`.
fn wait_for_the_terminal() {
    // Nobody can continue a group whose parents are gone, so stopping it does
    // nothing, and asking for ever would be a loop.
    for _ in 0..16 {
        match tcgetpgrp(std::io::stdin()) {
            Ok(owner) if owner != getpgrp() => {
                let _ = kill_current_process_group(Signal::TTIN);
            }
            _ => break,
        }
    }
}

/// The controlling terminal, on a descriptor no script is likely to name.
/// `None` when the shell is not run from it: a script in the background with
/// other input has no business with the terminal, and is stopped for trying.
fn open_terminal() -> Option<OwnedFd> {
    tcgetpgrp(std::io::stdin()).ok()?;
    let tty = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open("/dev/tty")
        .ok()?;
    fcntl_dupfd_cloexec(&tty, 255)
        .or_else(|_| fcntl_dupfd_cloexec(&tty, 10))
        .ok()
}

impl Shell {
    #[must_use]
    pub fn new(env: Env, interactive: bool) -> Self {
        let pgid = getpid();
        let mut sane_termios = None;
        if interactive {
            wait_for_the_terminal();
            sane_termios = tcgetattr(std::io::stdin()).ok();
            // SAFETY: main shell process, single-threaded at startup.
            unsafe {
                let _ = sigaction(Signal::TTOU, SigHandler::Ignore);
                let _ = sigaction(Signal::TTIN, SigHandler::Ignore);
                let _ = sigaction(Signal::TSTP, SigHandler::Ignore);
                let _ = sigaction(Signal::INT, sig_interrupt_action());
                // As in bash: `kill` with no signal, or `^\`, does not end
                // an interactive shell.
                let _ = sigaction(Signal::TERM, SigHandler::Ignore);
                let _ = sigaction(Signal::QUIT, SigHandler::Ignore);
                let _ = sigaction(Signal::HUP, crate::signal::hangup_action());
            }
            // After `SIGTTOU` is ignored: a group of our own is in the
            // background until it has the terminal, and asking for it from
            // there stops us. It is one when a script starts the shell.
            let _ = setpgid(Some(pgid), Some(pgid));
            let _ = tcsetpgrp(std::io::stdin(), pgid);
        }
        Self {
            tty: interactive.then(open_terminal).flatten(),
            env,
            jobs: JobTable::default(),
            pgid,
            terminal_owner: None,
            last_status: ExitStatus::SUCCESS,
            interactive,
            arg0: std::env::args_os()
                .next()
                .map_or_else(String::new, crate::bytes::from_os_owned),
            stdin_input: false,
            started_at: crate::sys::epoch_seconds(),
            sane_termios,
            at_line_start: true,
            last_bg_pid: None,
            loop_depth: 0,
            getopts_state: GetoptsState::default(),
            errexit: false,
            xtrace: false,
            nounset: false,
            arith_unbound: false,
            noclobber: false,
            hashall: true,
            braceexpand: true,
            noglob: false,
            noexec: false,
            verbose: false,
            shopt: Shopt::default(),
            login: false,
            command_number: 1,
            notify: false,
            histexpand: interactive,
            ignoreeof: false,
            in_history: false,
            last_arg: std::env::args_os()
                .next()
                .map_or_else(String::new, crate::bytes::from_os_owned),
            vi: None,
            editor: None,
            pipefail: false,
            errtrace: false,
            functrace: false,
            posix: false,
            extglob_outside_posix: true,
            monitor: interactive,
            history: Vec::new(),
            history_changed: false,
            dir_stack: Vec::new(),
            traps: std::collections::BTreeMap::new(),
            parent_traps: std::collections::BTreeMap::new(),
            in_heredoc_body: false,
            in_trap: false,
            shell_pid: std::process::id(),
            decl_assigns: Vec::new(),
            pipestatus: Vec::new(),
            frames: Vec::new(),
            sources: Vec::new(),
            sourcing: 0,
            stdin_redirected: false,
            script: false,
            command_string: None,
            subshell: 0,
            bash_command: String::new(),
            proc_subs: Vec::new(),
            reaped: Vec::new(),
            cmdsub_status: None,
            redirect_failed: false,
            signals_checked: if interactive { u64::MAX } else { 0 },
            ignored_on_entry: 0,
            condition_depth: 0,
            holding_interrupt: false,
        }
    }

    /// `set -m`/`+m`. Turning job control on outside an interactive shell
    /// also does what `Shell::new` does for one: take a process group of
    /// our own and the terminal, and ignore the job-control stop signals.
    pub fn set_monitor(&mut self, enable: bool) {
        if enable && !self.monitor && !self.interactive {
            for sig in [Signal::TTOU, Signal::TTIN, Signal::TSTP] {
                self.was_ignored_on_entry(sig.as_raw());
            }
            // Ignored first: a group of our own is in the background until
            // it has the terminal, and asking for it from there stops us.
            // SAFETY: the shell is single-threaded.
            unsafe {
                let _ = sigaction(Signal::TTOU, SigHandler::Ignore);
                let _ = sigaction(Signal::TTIN, SigHandler::Ignore);
                let _ = sigaction(Signal::TSTP, SigHandler::Ignore);
            }
            // A subshell is not the process its `pgid` came from.
            self.pgid = getpid();
            let _ = setpgid(None, None);
            if self.tty.is_none() {
                self.tty = open_terminal();
            }
            if let Ok(owner) = tcgetpgrp(self.tty())
                && owner != self.pgid
                && tcsetpgrp(self.tty(), self.pgid).is_ok()
            {
                self.terminal_owner = Some(owner);
            }
        }
        self.monitor = enable;
    }

    /// Gives the terminal back to the process group `set -m` took it from.
    fn give_back_terminal(&mut self) {
        if let Some(owner) = self.terminal_owner.take() {
            let _ = tcsetpgrp(self.tty(), owner);
        }
    }

    /// Whether signal `sig` was ignored when the shell started, in a shell
    /// for which that matters: POSIX does not let a non-interactive shell
    /// trap or reset such a signal.
    pub fn was_ignored_on_entry(&mut self, sig: i32) -> bool {
        let Some(bit) = u32::try_from(sig)
            .ok()
            .filter(|n| (1..=64).contains(n))
            .map(|n| 1u64 << (n - 1))
        else {
            return false;
        };
        if self.signals_checked & bit == 0 {
            self.signals_checked |= bit;
            if crate::sys::is_ignored(sig) {
                self.ignored_on_entry |= bit;
            }
        }
        self.ignored_on_entry & bit != 0
    }

    /// Whether programs are to find `sig` ignored: `trap ''` ignores it, or
    /// whoever started the shell did.
    pub(crate) fn keeps_ignored(&self, sig: Signal) -> bool {
        let sig = sig.as_raw();
        self.traps.get(&sig).is_some_and(String::is_empty)
            || (1..=64).contains(&sig) && self.ignored_on_entry & (1 << (sig - 1)) != 0
    }

    /// `set -o posix` and `set +o posix`. POSIX has no extended patterns, so
    /// they go off with the first, and come back with the second.
    pub(crate) fn set_posix(&mut self, enable: bool) {
        if enable && !self.posix {
            self.extglob_outside_posix = crate::pattern::enabled();
            crate::pattern::set_enabled(false);
        } else if !enable && self.posix && self.extglob_outside_posix {
            crate::pattern::set_enabled(true);
        }
        self.posix = enable;
    }

    /// What `set -x` puts before each command: `$PS4`, parameter-expanded,
    /// `+ ` by default.
    pub(crate) fn xtrace_prefix(&mut self) -> String {
        let ps4 = self.env.get("PS4").unwrap_or_else(|| "+ ".to_owned());
        if !ps4.contains(['$', '`']) {
            return ps4;
        }
        // Tracing a substitution in `$PS4` would expand `$PS4` again, forever.
        let traced = std::mem::replace(&mut self.xtrace, false);
        let expanded = self.expand_raw_text(&ps4).unwrap_or(ps4);
        self.xtrace = traced;
        expanded
    }

    /// An argument of a declaration command (`declare`, `export`, ...) as
    /// an assignment, if it is one: an assignment word, which arrives as a
    /// marker, or `NAME=VALUE` text.
    #[must_use]
    pub fn declaration(&self, arg: &str) -> Option<ExpandedAssign> {
        arg.strip_prefix('\0').map_or_else(
            || ExpandedAssign::parse(arg),
            |index| {
                index
                    .parse::<usize>()
                    .ok()
                    .and_then(|i| self.decl_assigns.get(i))
                    .cloned()
            },
        )
    }

    /// Records an expanded assignment argument of a declaration command,
    /// returning the marker that stands for it among the arguments.
    fn mark_declaration(&mut self, assign: ExpandedAssign) -> String {
        self.decl_assigns.push(assign);
        format!("\0{}", self.decl_assigns.len() - 1)
    }

    /// Turns markers back into `NAME=VALUE` text, for a declaration command
    /// that turned out to be a function or an external program.
    fn unmark_declarations(&self, args: Vec<String>) -> Vec<String> {
        if !args.iter().any(|a| a.starts_with('\0')) {
            return args;
        }
        args.into_iter()
            .map(|a| {
                self.declaration(&a)
                    .filter(|_| a.starts_with('\0'))
                    .map_or(a, |d| d.display())
            })
            .collect()
    }

    /// Runs the `EXIT` trap and dies of the signal [`fatal_action`] caught,
    /// if it caught one.
    ///
    /// [`fatal_action`]: crate::signal::fatal_action
    pub fn die_if_signalled(&mut self) {
        let Some(sig) = crate::signal::take_fatal_signal() else {
            return;
        };
        if let Some(action) = self.traps.remove(&0)
            && !action.is_empty()
        {
            self.last_status = ExitStatus(128 + sig);
            if let Err(e) = self.run_source(&action, "trap: ") {
                emit(e);
            }
        }
        let _ = std::io::Write::flush(&mut std::io::stdout());
        crate::sys::give_back_read_ahead();
        self.give_back_terminal();
        // SAFETY: the shell is single-threaded; the default disposition
        // installs no handler.
        let _ = unsafe { sigaction_raw(sig, SigHandler::Default) };
        if let Some(signal) = Signal::from_named_raw(sig) {
            let _ = rustix::process::kill_process(getpid(), signal);
        }
        std::process::exit(128 + sig);
    }

    /// Exits the shell with `code`, running the `EXIT` trap first if one is
    /// set. The exit status stays `code` unless the trap itself calls
    /// `exit`.
    pub fn exit(&mut self, mut code: i32) -> ! {
        let _ = self.run_pending_traps();
        if let Some(action) = self.traps.remove(&0)
            && !action.is_empty()
        {
            self.last_status = ExitStatus(code);
            if let Err(e) = self.run_source(&action, "trap: ") {
                match e.downcast_ref() {
                    Some(ExitRequest(chosen)) => code = *chosen,
                    None if is_break(&e) || is_continue(&e) || is_return(&e) => {}
                    None => emit(e),
                }
            }
        }
        self.give_back_terminal();
        std::process::exit(code);
    }

    /// Runs the action of every trapped signal that arrived since the last
    /// check. `$?` is the same afterwards as before.
    ///
    /// # Errors
    ///
    /// Returns the `break`, `continue` or `return` of an action, which acts
    /// on the loop or function the signal arrived in.
    pub fn run_pending_traps(&mut self) -> Result<()> {
        self.die_if_signalled();
        if self.in_trap {
            return Ok(());
        }
        let pending = take_pending_traps();
        if pending == 0 {
            return Ok(());
        }
        let mut leave = Ok(());
        self.in_trap = true;
        let status = self.last_status;
        for sig in 1..=64 {
            if pending & (1 << (sig - 1)) == 0 {
                continue;
            }
            if let Some(action) = self.traps.get(&sig).filter(|a| !a.is_empty()).cloned() {
                match self.run_source(&action, "trap: ") {
                    Ok(_) => {}
                    Err(e) if is_break(&e) || is_continue(&e) || is_return(&e) => leave = Err(e),
                    Err(e) => match e.downcast_ref() {
                        Some(ExitRequest(code)) => self.exit(*code),
                        None => emit(e),
                    },
                }
            }
        }
        self.last_status = status;
        self.in_trap = false;
        leave
    }

    /// Runs the action of pseudo-signal trap `key` (`ERR`, `DEBUG`,
    /// `RETURN`), if one is set and no trap is already running. `$?` is the
    /// same afterwards.
    pub(crate) fn run_trap(&mut self, key: i32) {
        if self.in_trap || self.traps.is_empty() {
            return;
        }
        let Some(action) = self.traps.get(&key).filter(|a| !a.is_empty()).cloned() else {
            return;
        };
        self.in_trap = true;
        let status = self.last_status;
        match self.run_source(&action, "trap: ") {
            Ok(_) => {}
            Err(e) if is_break(&e) || is_continue(&e) || is_return(&e) => {}
            Err(e) => match e.downcast_ref() {
                Some(ExitRequest(code)) => self.exit(*code),
                None => emit(e),
            },
        }
        self.last_status = status;
        self.in_trap = false;
    }

    /// In a forked subshell: POSIX resets every trap that is not ignoring
    /// its signal back to the default.
    pub fn reset_traps_for_subshell(&mut self) {
        // A subshell of a subshell that set no trap still lists the first
        // parent's.
        if !self.traps.is_empty() {
            self.parent_traps.clone_from(&self.traps);
        }
        let (errtrace, functrace) = (self.errtrace, self.functrace);
        self.traps.retain(|&sig, action| {
            // Inherited as they are into functions, under `set -E`/`-T`.
            let kept = (sig == TRAP_ERR && errtrace)
                || ((sig == TRAP_DEBUG || sig == TRAP_RETURN) && functrace);
            if action.is_empty() || kept {
                return true;
            }
            // SAFETY: the subshell is single-threaded.
            let _ = unsafe { sigaction_raw(sig, SigHandler::Default) };
            false
        });
        crate::signal::set_chld_trapped(false);
        // Caught only for the parent's `EXIT` trap, which this has not.
        let parent_exit_trap = self.parent_traps.get(&0).is_some_and(|a| !a.is_empty());
        for sig in [Signal::HUP, Signal::INT, Signal::TERM] {
            let sig = sig.as_raw();
            if parent_exit_trap
                && !self.interactive
                && !self.traps.contains_key(&sig)
                && !self.was_ignored_on_entry(sig)
            {
                // SAFETY: the subshell is single-threaded.
                let _ = unsafe { sigaction_raw(sig, SigHandler::Default) };
            }
        }
        self.interactive = false;
        self.monitor = false;
        self.terminal_owner = None;
        self.subshell += 1;
    }

    /// `local -`: the running function's changes to the shell options are
    /// undone when it returns.
    pub fn localize_options(&mut self) {
        let saved = (self.option_flags(), self.pipefail);
        if let Some(frame) = self.frames.last_mut() {
            frame.options.get_or_insert(saved);
        }
    }

    /// `$-`: the letters of the options currently on.
    #[must_use]
    pub fn option_flags(&self) -> String {
        // In bash's order: `himBHs`, `hxBc`.
        [
            ('a', self.env.allexport),
            ('b', self.notify),
            ('e', self.errexit),
            ('f', self.noglob),
            ('h', self.hashall),
            ('i', self.interactive),
            ('m', self.monitor),
            ('n', self.noexec),
            ('u', self.nounset),
            ('v', self.verbose),
            ('x', self.xtrace),
            ('B', self.braceexpand),
            ('C', self.noclobber),
            ('E', self.errtrace),
            ('H', self.histexpand),
            ('T', self.functrace),
            ('s', self.stdin_input),
            ('c', self.command_string.is_some()),
        ]
        .iter()
        .filter(|(_, on)| *on)
        .map(|(c, _)| c)
        .collect()
    }

    /// Writes `text` to standard output for a builtin, tracking whether it ended
    /// a line. Writes fd 1 directly: `print!` panics on a full disk and drops
    /// output to a closed fd, where this returns a [`WriteError`].
    ///
    /// # Errors
    ///
    /// Returns a [`WriteError`] if the write fails.
    pub fn out(&mut self, text: &str) -> Result<()> {
        self.out_bytes(&crate::bytes::encode(text))
    }

    /// [`Shell::out`] for bytes that need not be text (`printf '\xff'`).
    ///
    /// # Errors
    ///
    /// Returns a [`WriteError`] if standard output cannot be written.
    pub fn out_bytes(&mut self, bytes: &[u8]) -> Result<()> {
        use std::io::Write as _;
        // Anything still buffered by `print!` elsewhere goes first.
        let _ = std::io::stdout().flush();
        let mut rest = bytes;
        while !rest.is_empty() {
            match write_raw(1, rest) {
                Ok(0) => return Err(WriteError(rustix::io::Errno::IO).into()),
                Ok(n) => rest = &rest[n..],
                Err(rustix::io::Errno::INTR) => {}
                Err(e) => return Err(WriteError(e).into()),
            }
        }
        if let Some(&last) = bytes.last() {
            self.at_line_start = last == b'\n';
        }
        Ok(())
    }

    /// [`Shell::out`] followed by a newline.
    ///
    /// # Errors
    ///
    /// Returns a [`WriteError`] if the write fails.
    pub fn outln(&mut self, text: &str) -> Result<()> {
        let mut line = String::with_capacity(text.len() + 1);
        line.push_str(text);
        line.push('\n');
        self.out(&line)
    }

    /// Records whether `printed`, just written to stdout, ended in a newline.
    pub fn note_stdout(&mut self, printed: &str) {
        if !printed.is_empty() {
            self.at_line_start = printed.ends_with('\n');
        }
    }

    /// `set -e`: exits the shell if `status` is a failure that is not tested.
    /// It is tested inside an `if`/`while`/`until` condition, or when `negated`
    /// by `!` (even `! true`, status 1, does not exit). Called once per `&&`/`||`
    /// list, on its last command run: the operators test the ones before.
    pub fn check_errexit(&mut self, status: ExitStatus, negated: bool) {
        if self.condition_depth != 0 || negated || status.is_success() {
            return;
        }
        self.run_trap(TRAP_ERR);
        if self.errexit {
            self.exit(status.0);
        }
    }

    /// Puts back the shell's terminal modes on taking the terminal back from a
    /// job, which may have died with echo off (`^C` at a password prompt).
    pub fn restore_terminal(&self) {
        if let Some(t) = &self.sane_termios {
            let _ = tcsetattr(self.tty(), OptionalActions::Drain, t);
        }
    }

    pub(crate) fn tty(&self) -> BorrowedFd<'_> {
        self.tty
            .as_ref()
            .map_or_else(|| rustix::stdio::stdin(), AsFd::as_fd)
    }

    /// Parses and runs `src` one command at a time, the way a script is read:
    /// an alias defined by one command applies from the next, and a syntax error
    /// stops the run only once reached. `context` prefixes a syntax error.
    ///
    /// # Errors
    ///
    /// Returns a [`SyntaxError`] for the first malformed command, or what
    /// running a command returns.
    pub fn run_source(&mut self, src: &str, context: &str) -> Result<ExitStatus> {
        check_stack()?;
        let mut parser = Parser::new(src);
        let mut status = ExitStatus::SUCCESS;
        let mut echoed = 0;
        loop {
            let next = parser.next_command(Some(self.env.aliases()));
            // What was read before `set -v` is not echoed once it is on.
            let end = parser.consumed_offset().max(echoed);
            if self.verbose {
                crate::errfmt::echo_source(&src[echoed..end]);
            }
            echoed = end;
            match next {
                Ok(Some(program)) => status = self.run_discarding(&program)?,
                Ok(None) => return Ok(status),
                Err(error) => {
                    return Err(SyntaxError {
                        context: context.to_owned(),
                        error,
                    }
                    .into());
                }
            }
        }
    }

    /// [`Shell::run_program`] for a command just read: as in bash, an
    /// expansion or assignment error drops the rest of it, with status 1,
    /// and reading goes on with the next.
    ///
    /// # Errors
    ///
    /// Returns what unwinds further: `break`, `continue`, `return`, an
    /// interrupt or an interactive `exit`.
    pub fn run_discarding(&mut self, program: &Program) -> Result<ExitStatus> {
        match self.run_program(program) {
            Err(e)
                if !is_break(&e)
                    && !is_continue(&e)
                    && !is_return(&e)
                    && !is_interrupted(&e)
                    && !e.is::<ExitRequest>() =>
            {
                emit(&e);
                self.last_status = ExitStatus::FAILURE;
                Ok(ExitStatus::FAILURE)
            }
            other => other,
        }
    }

    /// # Errors
    ///
    /// Returns an error if running any statement in `program` fails.
    pub fn run_program(&mut self, program: &Program) -> Result<ExitStatus> {
        let mut status = ExitStatus::SUCCESS;
        for aol in &program.body {
            status = self.run_and_or(aol)?;
        }
        Ok(status)
    }

    /// # Errors
    ///
    /// Returns an error if running `cmd` fails, and to unwind `break`,
    /// `continue`, `return` and interrupts.
    pub fn run_command(&mut self, cmd: &Command) -> Result<ExitStatus> {
        // A hangup unwinds to the prompt loop too, which saves the history
        // and exits: a loop of builtins would otherwise never notice it.
        if self.interactive && (take_interrupted() || crate::signal::hung_up()) {
            return Err(Error::new(Interrupted));
        }
        self.run_pending_traps()?;
        if self.noexec && !self.interactive {
            return Ok(ExitStatus::SUCCESS);
        }
        let proc_subs = self.proc_subs.len();
        let result = self.run_command_inner(cmd);
        if std::mem::take(&mut self.arith_unbound) && !self.interactive {
            if let Err(e) = result {
                emit(e);
            }
            self.exit(self.expansion_failure_status());
        }
        if self.proc_subs.len() > proc_subs {
            for fd in self.proc_subs.drain(proc_subs..) {
                crate::sys::close_raw(fd);
            }
        }
        result
    }

    fn run_command_inner(&mut self, cmd: &Command) -> Result<ExitStatus> {
        match cmd {
            Command::Simple(sc) => self.run_simple(sc),
            Command::Pipeline(p) => self.run_pipeline(p),
            Command::If(ic) => self.run_if(ic),
            Command::For(fc) => self.run_for(fc),
            Command::ArithFor(fc) => self.run_arith_for(fc),
            Command::Select(fc) => self.run_select(fc),
            Command::Coproc(name, body) => self.run_coproc(name, body),
            Command::Arith(expr) => Ok(self.run_arith(expr)),
            Command::Cond(expr) => self.run_cond(expr),
            Command::While(wc) => self.run_while(wc),
            Command::Case(cc) => self.run_case(cc),
            Command::Group(gc) => self.run_group(gc),
            Command::FunctionDef(fd) => {
                if self.posix && is_special_builtin(&fd.name) {
                    emit(format!("{}: is a special builtin", fd.name));
                    if !self.interactive {
                        self.exit(2);
                    }
                    return Ok(ExitStatus(2));
                }
                let source = self.sources.last().cloned().unwrap_or_else(|| Rc::from(""));
                self.env
                    .define_function(fd.name.clone(), Rc::clone(&fd.body), source);
                Ok(ExitStatus::SUCCESS)
            }
            Command::Redirected(inner, redirects) => {
                let mut ran = false;
                let result = self.with_redirects(redirects, false, |shell| {
                    ran = true;
                    shell.run_command(inner)
                });
                self.redirect_failed = !ran;
                result
            }
        }
    }

    /// Notes the simple command about to run, for `$LINENO` and the traps
    /// that show it, and runs the `DEBUG` trap.
    fn before_simple(&mut self, sc: &SimpleCmd) {
        self.env.lineno = sc.line;
        if !self.traps.is_empty()
            && !self.in_trap
            && (self.traps.contains_key(&TRAP_DEBUG) || self.traps.contains_key(&TRAP_ERR))
        {
            self.bash_command = exec::describe_simple(sc);
            self.run_trap(TRAP_DEBUG);
        }
    }

    fn run_simple(&mut self, sc: &SimpleCmd) -> Result<ExitStatus> {
        self.before_simple(sc);
        let (assignments, resolved) = self.resolve_simple(sc)?;
        if self.xtrace {
            self.print_xtrace(&assignments, &resolved);
        }
        match &resolved {
            Resolved::AssignOnly => self.last_arg.clear(),
            Resolved::Builtin(_, name, args) => {
                args.last().unwrap_or(name).clone_into(&mut self.last_arg);
            }
            Resolved::External(words) => {
                words
                    .last()
                    .map_or("", String::as_str)
                    .clone_into(&mut self.last_arg);
            }
            Resolved::Function(..) => {}
        }
        match resolved {
            Resolved::AssignOnly => {
                // Nothing to run: the redirects still happen (`> file` truncates). POSIX:
                // the status is that of the last command substitution, if any.
                let status = self.cmdsub_status.take().unwrap_or(ExitStatus::SUCCESS);
                self.with_redirects(&sc.redirects, false, |_| Ok(status))
            }
            Resolved::Builtin(f, name, args) => {
                let special = is_special_builtin(&name);
                self.run_builtin(sc, f, &name, &args, &assignments, special)
            }
            Resolved::Function(name, body, args) => {
                let last_arg = args.last().unwrap_or(&name).clone();
                let result =
                    self.run_function(sc.line, &sc.redirects, name, &body, &args, &assignments);
                self.last_arg = last_arg;
                result
            }
            Resolved::External(words)
                if self.interactive
                    && self.shopt.autocd
                    && words.len() == 1
                    && crate::bytes::path(&words[0]).is_dir() =>
            {
                eprintln!("cd -- {}", words[0]);
                builtins::lookup_builtin("cd").map_or(Ok(ExitStatus::FAILURE), |cd| {
                    self.run_builtin(sc, cd, "cd", &words, &assignments, false)
                })
            }
            Resolved::External(words) => self.run_external(sc, &words, &assignments),
        }
    }

    /// `set -x`: prints the expanded command after `$PS4`, words space-joined
    /// without quoting, as other shells do.
    fn print_xtrace(&mut self, assignments: &[String], resolved: &Resolved) {
        let mut trace: Vec<&str> = assignments.iter().map(String::as_str).collect();
        match resolved {
            Resolved::AssignOnly => {}
            Resolved::Builtin(_, name, args) | Resolved::Function(name, _, args) => {
                trace.push(name);
                trace.extend(args.iter().map(String::as_str));
            }
            Resolved::External(words) => trace.extend(words.iter().map(String::as_str)),
        }
        if !trace.is_empty() {
            let line = trace.join(" ");
            let ps4 = self.xtrace_prefix();
            crate::errfmt::eprint_bytes(&format!("{ps4}{line}\n"));
        }
    }

    /// Splits off the leading `VAR=val` words (as written, before expansion),
    /// expands the rest, and finds what the name runs. Shared by `run_simple`
    /// and `exec_simple_in_child`, so both agree on what is a builtin, a
    /// function or a program.
    fn resolve_simple(&mut self, sc: &SimpleCmd) -> Result<(Vec<String>, Resolved)> {
        self.cmdsub_status = None;
        let assign_count = sc
            .words
            .iter()
            .take_while(|w| is_assignment_word(w))
            .count();
        let (assign_words, cmd_words) = sc.words.split_at(assign_count);
        let mut cmd_words = self.expand_command_words(cmd_words)?.into_iter();
        let assigns = assign_words.iter().filter_map(|w| match w {
            Word::Assign(a) => Some(a.as_ref()),
            _ => None,
        });

        let Some(name) = cmd_words.next() else {
            // Performed in order, so `a=1 b=$a` sees the new `a`.
            let mut assignments = Vec::with_capacity(assign_words.len());
            for assign in assigns {
                assignments.extend(self.perform_assign(assign)?);
            }
            return Ok((assignments, Resolved::AssignOnly));
        };
        // Each prefix assignment is visible while the next one expands, as
        // in `HOME=/h dir=~ cmd`, then undone until the command applies them.
        let mut assignments = Vec::with_capacity(assign_words.len());
        let mut saved = Vec::new();
        let mut result = Ok(());
        for (i, assign) in assigns.enumerate() {
            let text = self.expand_assign(assign).and_then(|e| {
                if self.env.is_readonly(&e.name) {
                    // bash's default goes on without the assignment.
                    if !self.posix {
                        emit(crate::env::ReadonlyError(e.name));
                        return Ok(None);
                    }
                    return Err(crate::env::ReadonlyError(e.name).into());
                }
                e.environment_text(self.env.get_ref(&e.name)).map(Some)
            });
            match text {
                Ok(None) => {}
                Ok(Some(assign)) => {
                    if i + 1 < assign_words.len() {
                        let (name, value) = split_assignment(&assign);
                        saved.push((name.to_owned(), self.env.get(name)));
                        self.env.set(name, value);
                    }
                    assignments.push(assign);
                }
                Err(e) => {
                    result = Err(e);
                    break;
                }
            }
        }
        saved.reverse();
        self.env.restore_vars(saved);
        result?;

        let args: Vec<String> = cmd_words.collect();

        // Functions come before builtins, so that one can wrap `cd`, but in
        // POSIX after the special ones.
        let builtin = builtins::lookup_builtin(name.as_str());
        if let Some(f) = builtin.filter(|_| self.posix && is_special_builtin(&name)) {
            return Ok((assignments, Resolved::Builtin(f, name, args)));
        }
        if let Some(body) = self.env.get_function(&name) {
            let args = self.unmark_declarations(args);
            return Ok((assignments, Resolved::Function(name, body, args)));
        }
        if let Some(f) = builtin {
            return Ok((assignments, Resolved::Builtin(f, name, args)));
        }

        let mut full_words = vec![name];
        full_words.extend(self.unmark_declarations(args));
        Ok((assignments, Resolved::External(full_words)))
    }

    fn run_builtin(
        &mut self,
        sc: &SimpleCmd,
        f: BuiltinFn,
        name: &str,
        args: &[String],
        assignments: &[String],
        special: bool,
    ) -> Result<ExitStatus> {
        // alias/unalias receive verbatim (non-IFS-split) expanded args.
        let verbatim: Option<Vec<String>> = if matches!(name, "alias" | "unalias") {
            let assign_count = sc
                .words
                .iter()
                .take_while(|w| is_assignment_word(w))
                .count();
            Some(
                sc.words[assign_count + 1..]
                    .iter()
                    .map(|w| self.expand_word(w).map(|mut v| v.remove(0)))
                    .collect::<Result<Vec<_>>>()?,
            )
        } else {
            None
        };

        let arg_refs: Vec<&str> = verbatim.as_ref().map_or_else(
            || args.iter().map(String::as_str).collect(),
            |v| v.iter().map(String::as_str).collect(),
        );

        // Only POSIX makes a special builtin's prefix assignments outlive it.
        let saved_vars = if special && self.posix {
            for a in assignments {
                let (k, v) = split_assignment(a);
                self.env.assign(k, v)?;
            }
            vec![]
        } else {
            self.apply_temp_assignments(assignments)
        };

        // A bare `exec` keeps its redirects, so it cannot use `with_redirects`.
        if name == "exec" {
            let result = self.run_exec_builtin(&arg_refs, &sc.redirects);
            self.env.restore_temporary(saved_vars);
            return result;
        }

        // A builtin's failure sets `$?` and the script goes on, as with a program;
        // only `break`/`continue`/`return`/`^C` keep unwinding. Caught inside the
        // closure so the message still goes to this command's `2>`.
        let result = self.with_redirects(&sc.redirects, special && self.posix, |shell| {
            match f(shell, &arg_refs) {
                Err(e) if e.is::<WriteError>() => {
                    emit(format!("{name}: {e}"));
                    Ok(ExitStatus::FAILURE)
                }
                Err(e)
                    if !is_break(&e)
                        && !is_continue(&e)
                        && !is_return(&e)
                        && !is_interrupted(&e)
                        && !e.is::<ExitRequest>() =>
                {
                    let status = e.downcast_ref::<BuiltinFailed>().map_or_else(
                        || {
                            emit(&e);
                            // From `eval` and `source`.
                            ExitStatus(if e.is::<SyntaxError>() { 2 } else { 1 })
                        },
                        |failed| failed.0,
                    );
                    // POSIX (unlike bash's default): a special builtin's error
                    // ends a non-interactive shell.
                    if special && shell.posix && !shell.interactive {
                        shell.exit(status.0);
                    }
                    Ok(status)
                }
                other => other,
            }
        });
        self.env.restore_temporary(saved_vars);
        result
    }

    fn run_function(
        &mut self,
        line: usize,
        redirects: &[Redirect],
        name: String,
        body: &Command,
        args: &[String],
        assignments: &[String],
    ) -> Result<ExitStatus> {
        check_stack()?;
        let saved_vars = self.apply_temp_assignments(assignments);

        let old_args = self.env.replace_positional_args(args.to_vec());
        // A function has its own loop nesting: `break` does not reach the caller's loops.
        let outer_loop_depth = std::mem::take(&mut self.loop_depth);
        self.env.push_scope();
        let file = self
            .env
            .function_source(&name)
            .unwrap_or_else(|| Rc::from(""));
        self.frames.push(Frame {
            name,
            file,
            line,
            options: None,
        });
        let inherited = self.hide_traps_from_function();
        let result = self.with_redirects(redirects, false, |shell| {
            let status = shell.run_command(body)?;
            // For a signal during its last command: a `return` is from here.
            shell.run_pending_traps()?;
            Ok(status)
        });
        if let Some(Frame {
            options: Some((flags, pipefail)),
            ..
        }) = self.frames.pop()
        {
            builtins::restore_options(self, &flags);
            self.pipefail = pipefail;
        }
        self.run_trap(TRAP_RETURN);
        for (key, action) in inherited {
            self.traps.entry(key).or_insert(action);
        }
        self.env.pop_scope();
        self.loop_depth = outer_loop_depth;
        self.env.set_positional_args(old_args);
        self.env.restore_temporary(saved_vars);

        catch_return(result)
    }

    /// Takes away the traps a function does not inherit, as bash does:
    /// `DEBUG` and `RETURN` without `set -T`, `ERR` without `set -E`. They
    /// come back when it returns, unless it set its own.
    fn hide_traps_from_function(&mut self) -> Vec<(i32, String)> {
        if self.traps.is_empty() {
            return Vec::new();
        }
        let mut hidden = Vec::new();
        for (key, inherit) in [
            (TRAP_DEBUG, self.functrace),
            (TRAP_RETURN, self.functrace),
            (TRAP_ERR, self.errtrace),
        ] {
            if !inherit && let Some(action) = self.traps.remove(&key) {
                hidden.push((key, action));
            }
        }
        hidden
    }

    /// Sets and exports each `VAR=val` word, returning the old state for
    /// `Env::restore_temporary`: a prefix assignment lasts only for its
    /// command, and reaches the programs that command runs.
    fn apply_temp_assignments(&mut self, assignments: &[String]) -> Vec<crate::env::TempVar> {
        assignments
            .iter()
            .map(|a| {
                let (k, v) = split_assignment(a);
                self.env.assign_temporarily(k, v)
            })
            .collect()
    }

    /// Applies `redirects` around `f`, saving and restoring only the fds they
    /// replace (each save is a syscall in and two out). A failed redirect
    /// gives status 1 without running `f`, or an error when `fatal` (a
    /// special builtin under POSIX).
    fn with_redirects(
        &mut self,
        redirects: &[Redirect],
        fatal: bool,
        f: impl FnOnce(&mut Self) -> Result<ExitStatus>,
    ) -> Result<ExitStatus> {
        if redirects.is_empty() {
            return f(self);
        }
        // `{var}>` opens a new fd that outlives the command: nothing to save.
        let mut fds: Vec<i32> = redirects
            .iter()
            .filter(|r| r.fd_var.is_none())
            .flat_map(|r| match r.kind {
                RedirectKind::Both { .. } => [1, 2].as_slice(),
                _ => std::slice::from_ref(&r.fd),
            })
            .copied()
            .collect();
        fds.sort_unstable();
        fds.dedup();
        let saved_fds = save_fds(&fds)?;
        let outer_stdin = self.stdin_redirected;
        self.stdin_redirected |= fds.first() == Some(&0);
        let result = match self.apply_redirects(redirects) {
            Ok(()) => f(self),
            Err(e) if fatal => Err(e),
            Err(e) => {
                self.stdin_redirected = outer_stdin;
                let _ = restore_fds(saved_fds);
                emit(e);
                return Ok(ExitStatus::FAILURE);
            }
        };
        self.stdin_redirected = outer_stdin;
        let _ = restore_fds(saved_fds);
        result
    }
}

/// What a `SimpleCmd` resolves to, per `Shell::resolve_simple`.
enum Resolved {
    /// No command words after expansion (e.g. a bare `FOO=bar`).
    AssignOnly,
    Builtin(BuiltinFn, String, Vec<String>),
    /// The name is kept for `set -x`.
    Function(String, Rc<Command>, Vec<String>),
    /// `name` followed by its arguments.
    External(Vec<String>),
}

/// Whether `word`, as written, is a `NAME=value` assignment. Decided before
/// expansion, so `$v` holding `a=b` is an ordinary word.
pub(crate) const fn is_assignment_word(word: &Word) -> bool {
    matches!(word, Word::Assign(_))
}

/// Splits expanded `NAME=VALUE` text. Text without `=` is all name.
fn split_assignment(word: &str) -> (&str, &str) {
    word.split_once('=').unwrap_or((word, ""))
}

/// The POSIX special builtins, which are found before functions and whose
/// errors end a non-interactive shell.
#[must_use]
pub fn is_special_builtin(name: &str) -> bool {
    matches!(
        name,
        "." | ":"
            | "break"
            | "continue"
            | "eval"
            | "exec"
            | "exit"
            | "export"
            | "readonly"
            | "return"
            | "set"
            | "shift"
            | "times"
            | "trap"
            | "unset"
    )
}

/// Fails when the stack is nearly used up. Only functions, `eval` and
/// `source` recurse without a bound at run time: the parser bounds how
/// deeply a script nests.
fn check_stack() -> Result<()> {
    if crate::sys::stack_exhausted() {
        anyhow::bail!("too deeply nested (a function or `eval` calling itself?)");
    }
    Ok(())
}
