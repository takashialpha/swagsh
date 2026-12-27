//! Everything unsafe in the shell. The C library services rustix does not
//! expose: `fork`, `execve`, `sigaction` and `sigprocmask` (only in rustix's
//! unstable `runtime` module), real-time signals, `getpwnam_r`, CPU times,
//! collation, regular expressions and float formatting. And every conversion
//! from a raw file descriptor, which the rest of the shell reaches only
//! through the safe wrappers here, along with the read-ahead buffer `read`
//! uses.
//!
//! The only module allowed to name `libc::` or convert raw descriptors
//! (`just boundaries` checks).

use core::ffi::c_int;
use std::ffi::CStr;
use std::os::fd::{AsRawFd, FromRawFd, IntoRawFd};
use std::sync::{Mutex, MutexGuard, Once, PoisonError};

use anyhow::Result;
use rustix::fd::{BorrowedFd, OwnedFd, RawFd};
use rustix::fs::{self, Mode, OFlags};

use rustix::io::{Errno, dup2, fcntl_dupfd_cloexec, read, write};
use rustix::pipe::pipe;
use rustix::process::{Pid, Signal};

/// Which side of a [`fork`] the caller came out on.
pub enum Fork {
    /// The parent, carrying the new child's pid.
    ParentOf(Pid),
    /// The freshly created child.
    Child,
}

/// Forks through libc, so `pthread_atfork` handlers run, as in other shells.
/// A thread left by [`leave_running`] is joined first.
///
/// # Safety
///
/// No other thread may be running: the child, which goes on to run the
/// interpreter (allocating, locking stdio), must not inherit a lock that a
/// thread it no longer has was holding. Every call site starts the child
/// with [`restore_child_signals`].
pub unsafe fn fork() -> Result<Fork, Errno> {
    give_back_read_ahead();
    join_left_running();
    // Output still buffered would be written again by the child when it
    // flushes; held locked so nothing is buffered between flush and fork.
    let mut stdout = std::io::stdout().lock();
    let _ = std::io::Write::flush(&mut stdout);
    // SAFETY: `fork` takes no arguments, and the caller upholds the
    // single-thread rule documented above.
    let forked = unsafe { libc::fork() };
    drop(stdout);
    match forked {
        -1 => Err(last_errno()),
        0 => Ok(Fork::Child),
        // `fork` hands the parent a strictly positive pid, and `from_raw`
        // rejects only zero and negatives, so this branch always succeeds.
        pid => Pid::from_raw(pid).map(Fork::ParentOf).ok_or(Errno::SRCH),
    }
}

/// A thread that outlived the wait for it, joined before the next [`fork`].
static LEFT_RUNNING: Mutex<Option<std::thread::JoinHandle<()>>> = Mutex::new(None);

/// Holds this process still for a moment after every `fork`, so that the child
/// is always ahead. Which of the two is, is otherwise up to the kernel, and the
/// parent nearly always wins.
#[cfg(test)]
pub fn let_children_run_first() {
    extern "C" fn wait() {
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    // SAFETY: `wait` only sleeps, and runs in the parent alone.
    unsafe {
        libc::pthread_atfork(None, Some(wait), None);
    }
}

/// Lets `thread` finish on its own, as long as it is done before the shell
/// next forks.
pub fn leave_running(thread: std::thread::JoinHandle<()>) {
    let older = LEFT_RUNNING
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .replace(thread);
    if let Some(older) = older {
        let _ = older.join();
    }
}

fn join_left_running() {
    let thread = LEFT_RUNNING
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .take();
    if let Some(thread) = thread {
        let _ = thread.join();
    }
}

/// Has `exit` hand back input `read` read ahead, so whatever runs after the
/// shell finds the offset where its last `read` stopped.
pub fn give_back_read_ahead_at_exit() {
    extern "C" fn give_back() {
        give_back_read_ahead();
    }
    // SAFETY: `give_back` takes no arguments and never unwinds.
    unsafe { libc::atexit(give_back) };
}

/// Replaces the process image; returns only on failure, with the errno.
///
/// # Safety
///
/// `argv` and `envp` must be null-terminated arrays of pointers to
/// NUL-terminated strings, live for the call.
pub unsafe fn execve(path: &CStr, argv: *const *const u8, envp: *const *const u8) -> Errno {
    give_back_read_ahead();
    // SAFETY: `path` is a `&CStr` and so already NUL-terminated; the caller
    // guarantees `argv`/`envp` are null-terminated arrays of valid C strings.
    unsafe { libc::execve(path.as_ptr(), argv.cast(), envp.cast()) };
    last_errno()
}

/// A signal disposition, narrowed to the three this shell ever installs.
#[derive(Clone, Copy)]
pub enum SigHandler {
    /// `SIG_DFL`: whatever the kernel does by default for the signal.
    Default,
    /// `SIG_IGN`: discard the signal.
    Ignore,
    /// A handler function, which must itself be async-signal-safe.
    Handler(extern "C" fn(c_int)),
}

/// Installs `handler` for `sig`, with no flags and an empty mask.
///
/// # Safety
///
/// A [`SigHandler::Handler`] must be async-signal-safe. In a forked child,
/// call this before any async-signal-unsafe code.
pub unsafe fn sigaction(sig: Signal, handler: SigHandler) -> Result<(), Errno> {
    // SAFETY: the caller upholds the same contract.
    unsafe { sigaction_raw(sig.as_raw(), handler) }
}

/// [`sigaction`] by number, for the real-time signals rustix has no
/// `Signal` for.
///
/// # Safety
///
/// As for [`sigaction`].
pub unsafe fn sigaction_raw(signum: c_int, handler: SigHandler) -> Result<(), Errno> {
    // SAFETY: a C struct of integers and pointers, valid all-zero.
    let mut act: libc::sigaction = unsafe { core::mem::zeroed() };
    act.sa_sigaction = match handler {
        SigHandler::Default => libc::SIG_DFL,
        SigHandler::Ignore => libc::SIG_IGN,
        // `sighandler_t` is a pointer-sized integer holding the function
        // address, which is exactly what C's `sigaction` expects.
        SigHandler::Handler(f) => f as libc::sighandler_t,
    };
    act.sa_flags = 0;
    // SAFETY: `act.sa_mask` is a valid, zeroed `sigset_t`.
    unsafe { libc::sigemptyset(&raw mut act.sa_mask) };
    // SAFETY: `act` is fully initialised above, and a null `oldact` simply
    // declines to be told the previous disposition.
    let rc = unsafe { libc::sigaction(signum, &raw const act, core::ptr::null_mut()) };
    if rc < 0 {
        return Err(last_errno());
    }
    Ok(())
}

/// Whether signal `signum` is currently ignored (`SIG_IGN`).
#[must_use]
pub fn is_ignored(signum: c_int) -> bool {
    // SAFETY: as in `sigaction_raw`, all-zero is a valid `sigaction`.
    let mut old: libc::sigaction = unsafe { core::mem::zeroed() };
    // SAFETY: a null `act` only queries; `old` is valid for writes.
    let rc = unsafe { libc::sigaction(signum, core::ptr::null(), &raw mut old) };
    rc == 0 && old.sa_sigaction == libc::SIG_IGN
}

/// The real-time signal numbers, `SIGRTMIN` to `SIGRTMAX`. The C library
/// reserves the first few for itself, so the bounds are its to say.
#[must_use]
pub fn rt_signals() -> core::ops::RangeInclusive<c_int> {
    libc::SIGRTMIN()..=libc::SIGRTMAX()
}

/// `kill(2)`: to process group `-pid` when `pid` is negative. rustix cannot
/// send the real-time signals.
pub fn kill(pid: c_int, signum: c_int) -> Result<(), Errno> {
    // SAFETY: `kill` takes two integers and touches no memory.
    if unsafe { libc::kill(pid, signum) } < 0 {
        return Err(last_errno());
    }
    Ok(())
}

/// The `PATH` that finds the standard utilities (`confstr(_CS_PATH)`), as
/// `command -p` uses; `/bin:/usr/bin` if the C library has none.
#[must_use]
pub fn standard_path() -> String {
    let mut buf = [0u8; 256];
    // SAFETY: `buf` is writable for its whole length, which is passed; the
    // result is NUL-terminated within it, or truncated when longer.
    let len = unsafe { libc::confstr(libc::_CS_PATH, buf.as_mut_ptr().cast(), buf.len()) };
    match CStr::from_bytes_until_nul(&buf) {
        Ok(path) if len > 0 && len <= buf.len() && !path.is_empty() => {
            crate::bytes::decode(path.to_bytes()).into_owned()
        }
        _ => "/bin:/usr/bin".to_owned(),
    }
}

/// The C library's description of signal `signum` (`strsignal(3)`), such
/// as `Terminated`.
#[must_use]
pub fn signal_description(signum: c_int) -> String {
    // SAFETY: `strsignal` returns a pointer to a NUL-terminated string that
    // stays valid until the next call; it is copied out at once.
    let ptr = unsafe { libc::strsignal(signum) };
    if ptr.is_null() {
        return format!("Signal {signum}");
    }
    // SAFETY: checked non-null above; see the previous comment.
    unsafe { CStr::from_ptr(ptr) }
        .to_string_lossy()
        .into_owned()
}

/// Restores default signal dispositions and unblocks all signals in a forked
/// child.
///
/// The job-control signals and `INT` are reset only when `interactive`, as
/// only then were they changed: each is a syscall per fork.
///
/// # Safety
/// Call only in the child right after [`fork`], before it runs anything
/// that a signal could interrupt.
#[inline]
pub unsafe fn restore_child_signals(interactive: bool) {
    let conditional: &[Signal] = if interactive {
        &[
            Signal::TTOU,
            Signal::TTIN,
            Signal::TSTP,
            Signal::INT,
            Signal::TERM,
            Signal::HUP,
        ]
    } else {
        &[]
    };
    for sig in conditional
        .iter()
        .copied()
        .chain([Signal::QUIT, Signal::PIPE])
    {
        // SAFETY: see this function's own `# Safety` doc: called only just
        // after `fork`, in the child, before any async-signal-unsafe code.
        let _ = unsafe { sigaction(sig, SigHandler::Default) };
    }
    // SAFETY: see this function's own `# Safety` doc.
    let _ = unsafe { unblock_all_signals() };
}

/// Unblocks every signal.
///
/// # Safety
///
/// For a forked child before it execs; see [`fork`].
pub unsafe fn unblock_all_signals() -> Result<(), Errno> {
    // SAFETY: `sigset_t` is a plain bitset, for which all-zero is valid; the
    // `sigemptyset` below is the portable way to put it in a defined state.
    let mut set: libc::sigset_t = unsafe { core::mem::zeroed() };
    // SAFETY: `set` is a valid `sigset_t`.
    unsafe { libc::sigemptyset(&raw mut set) };
    // SAFETY: `set` is initialised above, and a null `oldset` declines to be
    // told the previous mask.
    let rc = unsafe { libc::sigprocmask(libc::SIG_SETMASK, &raw const set, core::ptr::null_mut()) };
    if rc < 0 {
        return Err(last_errno());
    }
    Ok(())
}

/// The errno left behind by the most recent failing libc call.
fn last_errno() -> Errno {
    Errno::from_raw_os_error(std::io::Error::last_os_error().raw_os_error().unwrap_or(0))
}

/// The home directory of `user` from the password database (`getpwnam_r`,
/// so NSS sources count), for `~user`.
#[must_use]
pub fn home_dir_of(user: &str) -> Option<String> {
    let name = std::ffi::CString::new(user).ok()?;
    let mut buf = vec![0u8; 1024];
    loop {
        // SAFETY: `passwd` is a plain C struct of integers and pointers, for
        // which an all-zero bit pattern is a valid starting state.
        let mut pwd: libc::passwd = unsafe { core::mem::zeroed() };
        let mut result: *mut libc::passwd = core::ptr::null_mut();
        // SAFETY: every pointer is valid for the duration of the call, and
        // `buf.len()` is the true size of `buf`.
        let rc = unsafe {
            libc::getpwnam_r(
                name.as_ptr(),
                &raw mut pwd,
                buf.as_mut_ptr().cast(),
                buf.len(),
                &raw mut result,
            )
        };
        if rc == libc::ERANGE && buf.len() < 1 << 20 {
            buf.resize(buf.len() * 2, 0);
            continue;
        }
        if rc != 0 || result.is_null() || pwd.pw_dir.is_null() {
            return None;
        }
        // SAFETY: on success `pw_dir` points at a NUL-terminated string
        // inside `buf`, which is still alive here.
        let dir = unsafe { CStr::from_ptr(pwd.pw_dir) };
        return Some(crate::bytes::decode(dir.to_bytes()).into_owned());
    }
}

/// User and system CPU time, from `getrusage(2)`.
#[derive(Clone, Copy, Default)]
pub struct CpuTimes {
    pub user: std::time::Duration,
    pub system: std::time::Duration,
}

/// CPU time used by this process, or with `children`, by every child it
/// has waited for. Used by `times` and `time`; rustix has no `getrusage`.
#[must_use]
pub fn cpu_times(children: bool) -> CpuTimes {
    let who = if children {
        libc::RUSAGE_CHILDREN
    } else {
        libc::RUSAGE_SELF
    };
    // SAFETY: `rusage` is a plain C struct of integers, for which an
    // all-zero bit pattern is a valid starting state.
    let mut usage: libc::rusage = unsafe { core::mem::zeroed() };
    // SAFETY: `usage` is valid for writes for the duration of the call.
    if unsafe { libc::getrusage(who, &raw mut usage) } != 0 {
        return CpuTimes::default();
    }
    let duration = |tv: libc::timeval| {
        std::time::Duration::new(
            u64::try_from(tv.tv_sec).unwrap_or(0),
            u32::try_from(tv.tv_usec).unwrap_or(0) * 1000,
        )
    };
    CpuTimes {
        user: duration(usage.ru_utime),
        system: duration(usage.ru_stime),
    }
}

/// Switches the C library's collation (`LC_COLLATE`) to `locale`. False if
/// the locale is not installed, leaving the collation as it was.
#[must_use]
pub fn set_collation(locale: &str) -> bool {
    let Ok(name) = std::ffi::CString::new(locale) else {
        return false;
    };
    // SAFETY: `name` is a valid C string for the duration of the call; the
    // shell is single-threaded whenever it sorts.
    !unsafe { libc::setlocale(libc::LC_COLLATE, name.as_ptr()) }.is_null()
}

/// Compares two strings in the collation set by [`set_collation`]
/// (`strcoll(3)`).
#[must_use]
pub fn strcoll(a: &CStr, b: &CStr) -> core::cmp::Ordering {
    // SAFETY: both are valid NUL-terminated strings.
    unsafe { libc::strcoll(a.as_ptr(), b.as_ptr()) }.cmp(&0)
}

/// The byte range of a regular expression's whole match, then of each of its
/// groups, `None` for one that took no part.
pub type RegexGroups = Vec<Option<(usize, usize)>>;

/// Matches `text` against POSIX extended regular expression `pattern`, for
/// `[[ =~ ]]`. On a match, the byte range of the match and of each group
/// (`None` for a group that took no part).
pub fn regex_match(pattern: &str, text: &str, nocase: bool) -> Result<Option<RegexGroups>, String> {
    let groups = 1 + regex_groups(pattern);
    let pattern = std::ffi::CString::new(pattern).map_err(|e| e.to_string())?;
    let text = std::ffi::CString::new(text).map_err(|e| e.to_string())?;
    // SAFETY: `regex_t` is a plain C struct, for which all-zero is a valid
    // state before `regcomp` fills it in.
    let mut re: libc::regex_t = unsafe { core::mem::zeroed() };
    let flags = libc::REG_EXTENDED | if nocase { libc::REG_ICASE } else { 0 };
    // SAFETY: `re` is valid for writes and `pattern` is a C string.
    let rc = unsafe { libc::regcomp(&raw mut re, pattern.as_ptr(), flags) };
    if rc != 0 {
        let mut buf = [0u8; 256];
        // SAFETY: `re` was passed to `regcomp`, and `buf` is writable for
        // its length.
        unsafe { libc::regerror(rc, &raw const re, buf.as_mut_ptr().cast(), buf.len()) };
        // SAFETY: as above; `regfree` is fine after a failed `regcomp`.
        unsafe { libc::regfree(&raw mut re) };
        let msg = CStr::from_bytes_until_nul(&buf).map_or_else(
            |_| "invalid regular expression".to_owned(),
            |m| m.to_string_lossy().into_owned(),
        );
        return Err(msg);
    }
    let mut matches = vec![
        libc::regmatch_t {
            rm_so: -1,
            rm_eo: -1
        };
        groups
    ];
    // SAFETY: `re` is compiled, `text` is a C string, and `matches` has room
    // for `groups` entries.
    let rc = unsafe {
        libc::regexec(
            &raw const re,
            text.as_ptr(),
            groups,
            matches.as_mut_ptr(),
            0,
        )
    };
    // SAFETY: `re` was compiled by `regcomp` and is not used again.
    unsafe { libc::regfree(&raw mut re) };
    if rc != 0 {
        return Ok(None);
    }
    Ok(Some(
        matches
            .iter()
            .map(|m| {
                Some((
                    usize::try_from(m.rm_so).ok()?,
                    usize::try_from(m.rm_eo).ok()?,
                ))
            })
            .collect(),
    ))
}

/// The number of groups in extended regular expression `pattern`: its
/// `(`s outside bracket expressions and not escaped. `regex_t` keeps its
/// own count private.
fn regex_groups(pattern: &str) -> usize {
    let mut groups = 0;
    let mut chars = pattern.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\\' => {
                chars.next();
            }
            '(' => groups += 1,
            '[' => {
                // A `]` right after `[` or `[^` is part of the expression.
                chars.next_if_eq(&'^');
                chars.next_if_eq(&']');
                for c in chars.by_ref() {
                    if c == ']' {
                        break;
                    }
                }
            }
            _ => {}
        }
    }
    groups
}

/// The local time now, formatted by `strftime(3)` with `format`, for the
/// prompt's `\d`, `\t` and `\D{...}`.
#[must_use]
pub fn strftime_now(format: &str) -> String {
    strftime_at(format, epoch_seconds())
}

/// The time now, in seconds since the epoch. Not `time(2)`, whose result is
/// only as wide as the target's `time_t`.
#[must_use]
pub fn epoch_seconds() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .ok()
        .and_then(|since| i64::try_from(since.as_secs()).ok())
        .unwrap_or_default()
}

/// Fills in `tm` with local time `time`. False if it does not fit.
#[cfg(not(all(target_env = "musl", target_arch = "x86")))]
fn local_time(time: i64, tm: &mut libc::tm) -> bool {
    /// `time_t`, whose name is deprecated on some targets: the caller infers it.
    fn as_time_t<T: TryFrom<i64>>(time: i64) -> Option<T> {
        T::try_from(time).ok()
    }
    as_time_t(time).is_some_and(|time| {
        // SAFETY: both pointers are valid for the call.
        !unsafe { libc::localtime_r(&raw const time, tm) }.is_null()
    })
}

/// As above. There the `libc` crate has musl's old functions, whose 32-bit
/// `time_t` ends in 2038.
#[cfg(all(target_env = "musl", target_arch = "x86"))]
fn local_time(time: i64, tm: &mut libc::tm) -> bool {
    unsafe extern "C" {
        fn __localtime64_r(time: *const i64, tm: *mut libc::tm) -> *mut libc::tm;
    }
    // SAFETY: both pointers are valid for the call.
    !unsafe { __localtime64_r(&raw const time, tm) }.is_null()
}

/// Seconds-since-the-epoch `time` in local time, formatted by
/// `strftime(3)` with `format` (`printf '%(fmt)T'`).
#[must_use]
pub fn strftime_at(format: &str, time: i64) -> String {
    let Ok(format) = std::ffi::CString::new(format) else {
        return String::new();
    };
    // SAFETY: `tm` is a plain C struct, for which all-zero is valid.
    let mut tm: libc::tm = unsafe { core::mem::zeroed() };
    // `localtime_r` need not look at `TZ` again, which a script may have set.
    // SAFETY: the shell is single-threaded, so the environment holds still.
    unsafe { libc::tzset() };
    // Out of range of `tm`: the epoch instead, as bash shows it.
    if !local_time(time, &mut tm) && !local_time(0, &mut tm) {
        return String::new();
    }
    let mut buf = [0u8; 256];
    // SAFETY: `buf` is writable for its length, `format` is a C string and
    // `tm` was filled in above.
    let len = unsafe {
        libc::strftime(
            buf.as_mut_ptr().cast(),
            buf.len(),
            format.as_ptr(),
            &raw const tm,
        )
    };
    String::from_utf8_lossy(&buf[..len]).into_owned()
}

/// `value` formatted by C's `snprintf(3)` with `spec`, a single floating
/// point conversion such as `%-10.3e` (`printf`'s `%e`, `%g`, `%a` and
/// `%f`). `None` if `spec` is not one.
#[must_use]
pub fn format_float(spec: &str, value: f64) -> Option<String> {
    let conv = spec.chars().last()?;
    let valid = spec.starts_with('%')
        && "eEfFgGaA".contains(conv)
        && spec[1..spec.len() - 1]
            .chars()
            .all(|c| c.is_ascii_digit() || "-+ #0.".contains(c));
    if !valid {
        return None;
    }
    let spec = std::ffi::CString::new(spec).ok()?;
    let mut buf = vec![0u8; 512];
    loop {
        // SAFETY: `buf` is writable for its length, and `spec` is one
        // floating point conversion, checked above, taking the one double.
        let n = unsafe { libc::snprintf(buf.as_mut_ptr().cast(), buf.len(), spec.as_ptr(), value) };
        let n = usize::try_from(n).ok()?;
        if n < buf.len() {
            return Some(String::from_utf8_lossy(&buf[..n]).into_owned());
        }
        buf.resize(n + 1, 0);
    }
}

/// `fd` borrowed for one call; `BADF` for a negative number, which a
/// `BorrowedFd` cannot hold. A descriptor that is not open makes the call
/// it is lent to fail.
const fn borrow(fd: RawFd) -> Result<BorrowedFd<'static>, Errno> {
    if fd < 0 {
        return Err(Errno::BADF);
    }
    // SAFETY: lent only to the one call at hand, which reports `BADF` for a
    // descriptor that is not open; nothing here takes ownership or closes it.
    Ok(unsafe { BorrowedFd::borrow_raw(fd) })
}

/// Duplicates `oldfd` onto `newfd` (`dup2` semantics).
#[inline]
pub fn dup2_raw(oldfd: RawFd, newfd: RawFd) -> rustix::io::Result<()> {
    give_back_read_ahead_of(&[oldfd, newfd]);
    let src = borrow(oldfd)?;
    if newfd < 0 {
        return Err(Errno::BADF);
    }
    move_saved_copy_from(newfd);
    // SAFETY: the caller owns `newfd`; `ManuallyDrop` keeps it from closing here.
    let dst = unsafe { OwnedFd::from_raw_fd(newfd) };
    let mut dst = std::mem::ManuallyDrop::new(dst);
    dup2(src, &mut dst)
}

#[inline]
pub fn close_raw(fd: RawFd) {
    if fd < 0 {
        return;
    }
    give_back_read_ahead_of(&[fd]);
    move_saved_copy_from(fd);
    // SAFETY: transferring ownership to OwnedFd so it closes on drop.
    let _ = unsafe { OwnedFd::from_raw_fd(fd) };
}

/// Whether `fd` is a terminal.
#[must_use]
pub fn fd_is_tty(fd: RawFd) -> bool {
    borrow(fd).is_ok_and(rustix::termios::isatty)
}

/// Closes `fd` if it is open. [`close_raw`] aborts the process on a
/// descriptor that is not (`exec 3>&-` with no fd 3).
pub fn close_if_open(fd: RawFd) {
    if borrow(fd).is_ok_and(|b| rustix::io::fcntl_getfd(b).is_ok()) {
        close_raw(fd);
    }
}

/// Points standard input at `/dev/null`, so that the line editor, blocked
/// reading the terminal, reads end of file. Only system calls, no
/// allocation: for a signal handler.
pub fn stdin_to_dev_null() {
    if let Ok(null) = fs::open(
        c"/dev/null",
        OFlags::RDONLY | OFlags::CLOEXEC,
        Mode::empty(),
    ) {
        // SAFETY: fd 0 is the shell's own; `ManuallyDrop` keeps it open here.
        let mut stdin = std::mem::ManuallyDrop::new(unsafe { OwnedFd::from_raw_fd(0) });
        let _ = dup2(&null, &mut stdin);
    }
}

/// Whether `fd` has input to read (or its end, or an error) within
/// `timeout`; `None` waits as long as it takes.
pub fn wait_readable(fd: RawFd, timeout: Option<std::time::Duration>) -> bool {
    use rustix::event::{PollFd, PollFlags, Timespec, poll};
    // One that is not open is reported as ready, and the read after it fails.
    let Ok(borrowed) = borrow(fd) else {
        return true;
    };
    let mut fds = [PollFd::new(&borrowed, PollFlags::IN)];
    let timeout = timeout.and_then(|t| Timespec::try_from(t).ok());
    loop {
        match poll(&mut fds, timeout.as_ref()) {
            Ok(n) => return n > 0,
            Err(Errno::INTR) => {}
            Err(_) => return true,
        }
    }
}

/// Whether `fd` is an open descriptor.
pub fn fd_is_open(fd: RawFd) -> bool {
    borrow(fd).is_ok_and(|b| rustix::io::fcntl_getfd(b).is_ok())
}

/// How many bytes pipe `fd` holds unread, raised toward `want` (up to
/// 1 MiB) where the system allows: limits on pipe memory can leave a new
/// pipe a single page.
pub fn pipe_capacity(fd: RawFd, want: usize) -> usize {
    let Ok(borrowed) = borrow(fd) else {
        return 0;
    };
    let have = rustix::pipe::fcntl_getpipe_size(borrowed).unwrap_or(4096);
    if want <= have {
        return have;
    }
    rustix::pipe::fcntl_setpipe_size(borrowed, want.min(1 << 20)).unwrap_or(have)
}

/// Creates a new pipe, returning the raw `(read, write)` file descriptors.
pub fn raw_pipe() -> rustix::io::Result<(RawFd, RawFd)> {
    let (r, w) = pipe()?;
    Ok((above_standard(r)?, above_standard(w)?))
}

/// `fd`, moved past 0, 1 and 2 if it is one of them. With standard input
/// closed, `pipe` hands out 0, and the `dup2(end, 0); close(end)` that puts
/// a pipe end in place would then close it.
fn above_standard(fd: OwnedFd) -> rustix::io::Result<RawFd> {
    if fd.as_raw_fd() > 2 {
        return Ok(fd.into_raw_fd());
    }
    let moved = fcntl_dupfd_cloexec(&fd, 3)?;
    rustix::io::fcntl_setfd(&moved, rustix::io::FdFlags::empty())?;
    Ok(moved.into_raw_fd())
}

/// Reads from `fd` into `buf`.
pub fn read_raw(fd: RawFd, buf: &mut [u8]) -> rustix::io::Result<usize> {
    read(borrow(fd)?, buf)
}

/// A copy of `fd` on the lowest free descriptor from `min` up, which
/// programs the shell runs inherit.
pub fn dup_at_least(fd: RawFd, min: RawFd) -> rustix::io::Result<RawFd> {
    let fd = fcntl_dupfd_cloexec(borrow(fd)?, min)?;
    rustix::io::fcntl_setfd(&fd, rustix::io::FdFlags::empty())?;
    Ok(fd.into_raw_fd())
}

/// Marks `fd` close-on-exec, so programs the shell runs do not inherit it.
pub fn set_cloexec(fd: RawFd) {
    if let Ok(borrowed) = borrow(fd) {
        let _ = rustix::io::fcntl_setfd(borrowed, rustix::io::FdFlags::CLOEXEC);
    }
}

/// Input `read` took from a file past the end of the line it wanted.
///
/// Seeking back after every line costs a syscall per line, so the rest of a
/// block is kept here instead, and handed back to the file by
/// [`give_back_read_ahead`] before anything else can see the fd's offset:
/// a fork or exec, a change to that fd, another reader, or exit.
struct ReadAhead {
    fd: RawFd,
    buf: Vec<u8>,
    pos: usize,
}

/// A static, not a thread local: `exit` destroys thread locals before it
/// runs the handler that gives this back.
static READ_AHEAD: Mutex<Option<ReadAhead>> = Mutex::new(None);
static AT_EXIT: Once = Once::new();

fn read_ahead() -> MutexGuard<'static, Option<ReadAhead>> {
    READ_AHEAD.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Seeks back over whatever [`read_buffered`] read ahead and has not used.
pub fn give_back_read_ahead() {
    let held = read_ahead().take();
    if let Some(ahead) = held {
        seek_back(ahead.fd, ahead.buf.len() - ahead.pos);
    }
}

/// [`give_back_read_ahead`], if it is one of `fds` that has input read ahead.
fn give_back_read_ahead_of(fds: &[RawFd]) {
    let held = read_ahead().take_if(|a| fds.contains(&a.fd));
    if let Some(ahead) = held {
        seek_back(ahead.fd, ahead.buf.len() - ahead.pos);
    }
}

/// Reads `fd` a block at a time if it is a file, passing what has not been
/// used yet to `take` until it returns how many bytes it used. Returns
/// whether that happened before the end of the file, or `None` if `fd`
/// cannot seek, so cannot be read ahead.
pub fn read_buffered(
    fd: RawFd,
    mut take: impl FnMut(&[u8]) -> Option<usize>,
) -> Option<rustix::io::Result<bool>> {
    let held = read_ahead().take();
    let mut ahead = match held {
        Some(ahead) if ahead.fd == fd => ahead,
        other => {
            if let Some(other) = other {
                seek_back(other.fd, other.buf.len() - other.pos);
            }
            // Probed with an empty seek: only a file can take input back.
            if !seek_back(fd, 0) {
                return None;
            }
            AT_EXIT.call_once(give_back_read_ahead_at_exit);
            ReadAhead {
                fd,
                buf: Vec::new(),
                pos: 0,
            }
        }
    };
    loop {
        if ahead.pos == ahead.buf.len() {
            ahead.buf.resize(8192, 0);
            ahead.pos = 0;
            let n = loop {
                match read_raw(fd, &mut ahead.buf) {
                    Err(Errno::INTR) => {}
                    n => break n,
                }
            };
            ahead.buf.truncate(*n.as_ref().unwrap_or(&0));
            if ahead.buf.is_empty() {
                return Some(n.map(|_| false));
            }
        }
        if let Some(used) = take(&ahead.buf[ahead.pos..]) {
            ahead.pos += used;
            *read_ahead() = Some(ahead);
            return Some(Ok(true));
        }
        ahead.pos = ahead.buf.len();
    }
}

/// Moves `fd`'s file offset back by `n` bytes. False if it cannot seek (a
/// pipe or terminal).
pub fn seek_back(fd: RawFd, n: usize) -> bool {
    let Ok(borrowed) = borrow(fd) else {
        return false;
    };
    let Ok(n) = i64::try_from(n) else {
        return false;
    };
    fs::seek(borrowed, fs::SeekFrom::Current(-n)).is_ok()
}

/// Writes `buf` to `fd`.
pub fn write_raw(fd: RawFd, buf: &[u8]) -> rustix::io::Result<usize> {
    write(borrow(fd)?, buf)
}

/// Opens `path` for writing, truncating unless `append` is set.
pub fn open_write(path: &std::path::Path, append: bool) -> Result<RawFd> {
    let mut opts = OFlags::WRONLY | OFlags::CREATE;
    opts |= if append {
        OFlags::APPEND
    } else {
        OFlags::TRUNC
    };
    let fd = fs::open(
        path,
        opts,
        Mode::RUSR | Mode::WUSR | Mode::RGRP | Mode::WGRP | Mode::ROTH | Mode::WOTH,
    )?;
    Ok(fd.into_raw_fd())
}

/// Opens `path` for `>` under `set -C`: an existing regular file is an
/// error rather than being truncated, while anything else that already
/// exists (`/dev/null`, a FIFO, ...) is opened as usual.
pub fn open_write_noclobber(path: &std::path::Path) -> Result<RawFd> {
    let mode = Mode::RUSR | Mode::WUSR | Mode::RGRP | Mode::WGRP | Mode::ROTH | Mode::WOTH;
    match fs::open(path, OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL, mode) {
        Ok(fd) => Ok(fd.into_raw_fd()),
        Err(Errno::EXIST) if !path.is_file() => {
            Ok(fs::open(path, OFlags::WRONLY, Mode::empty())?.into_raw_fd())
        }
        Err(Errno::EXIST) => anyhow::bail!("cannot overwrite existing file"),
        Err(e) => Err(e.into()),
    }
}

/// Opens `path` for reading and writing, creating it if it does not exist.
pub fn open_read_write(path: &std::path::Path) -> Result<RawFd> {
    let fd = fs::open(
        path,
        OFlags::RDWR | OFlags::CREATE,
        Mode::RUSR | Mode::WUSR | Mode::RGRP | Mode::WGRP | Mode::ROTH | Mode::WOTH,
    )?;
    Ok(fd.into_raw_fd())
}

/// Opens `path` for reading.
pub fn open_read(path: &std::path::Path) -> Result<RawFd> {
    let fd = fs::open(path, OFlags::RDONLY, Mode::empty())?;
    Ok(fd.into_raw_fd())
}

std::thread_local! {
    /// Where each copy [`save_fds`] made is now, by slot: `None` once
    /// restored.
    static SAVED_COPIES: std::cell::RefCell<Vec<Option<RawFd>>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

/// Moves a copy [`save_fds`] made away from `fd`, which a redirect is
/// about to take (`{ exec 10>f; } 2>&-` with stderr saved on 10): it
/// would be lost, and the descriptor it saved with it.
fn move_saved_copy_from(fd: RawFd) {
    if fd < 10 {
        return;
    }
    SAVED_COPIES.with_borrow_mut(|copies| {
        for copy in copies.iter_mut().filter(|c| **c == Some(fd)) {
            if let Ok(moved) = borrow(fd).and_then(|b| fcntl_dupfd_cloexec(b, 10)) {
                *copy = Some(moved.into_raw_fd());
            }
        }
    });
}

/// Descriptors [`save_fds`] saved, for [`restore_fds`] to put back.
#[must_use]
pub struct SavedFds(Vec<(RawFd, Option<usize>)>);

/// Saves a copy of each fd in `fds`, for [`restore_fds`]. A descriptor
/// that is not open is recorded as such, so restoring closes whatever a
/// redirect opened there. The copies go above every fd in `fds`, so that
/// none of them lands where a redirect is about to go.
///
/// # Errors
///
/// Returns an error if a copy cannot be made (too many open files).
pub fn save_fds(fds: &[RawFd]) -> Result<SavedFds> {
    let above = fds.iter().max().map_or(10, |&max| (max + 1).max(10));
    let mut saved = SavedFds(Vec::with_capacity(fds.len()));
    for &fd in fds {
        match borrow(fd).and_then(|b| fcntl_dupfd_cloexec(b, above)) {
            Ok(copy) => {
                let slot = SAVED_COPIES.with_borrow_mut(|copies| {
                    let copy = Some(copy.into_raw_fd());
                    if let Some(free) = copies.iter().position(Option::is_none) {
                        copies[free] = copy;
                        free
                    } else {
                        copies.push(copy);
                        copies.len() - 1
                    }
                });
                saved.0.push((fd, Some(slot)));
            }
            Err(Errno::BADF) => saved.0.push((fd, None)),
            Err(e) => {
                let _ = restore_fds(saved);
                return Err(e.into());
            }
        }
    }
    Ok(saved)
}

/// Puts back each descriptor [`save_fds`] saved, closing its copy, or
/// closes it if it was not open then. Goes on past a failure.
///
/// # Errors
///
/// Returns the first error.
pub fn restore_fds(saved: SavedFds) -> Result<()> {
    let mut result = Ok(());
    for (original, slot) in saved.0 {
        let Some(slot) = slot else {
            close_if_open(original);
            continue;
        };
        let copy =
            SAVED_COPIES.with_borrow_mut(|copies| copies.get_mut(slot).and_then(Option::take));
        let Some(copy) = copy else { continue };
        if let Err(e) = dup2_raw(copy, original)
            && result.is_ok()
        {
            result = Err(e.into());
        }
        close_raw(copy);
    }
    result
}

/// Sets a variable in the process environment, which programs the shell
/// runs inherit. A value is cut at a NUL, which the environment cannot hold;
/// a name it cannot hold is left out.
pub fn set_process_var(name: &str, value: &str) {
    if !env_name_ok(name) {
        return;
    }
    let value = value.split('\0').next().unwrap_or_default();
    // SAFETY: the shell is single-threaded, so nothing reads the
    // environment concurrently; the name and value were checked above, as
    // `set_var` panics on what it cannot store.
    unsafe { std::env::set_var(name, crate::bytes::to_os(value)) }
}

/// Removes a variable from the process environment.
pub fn remove_process_var(name: &str) {
    if env_name_ok(name) {
        // SAFETY: as for `set_process_var`.
        unsafe { std::env::remove_var(name) }
    }
}

fn env_name_ok(name: &str) -> bool {
    !name.is_empty() && !name.contains(['=', '\0'])
}

/// Whether this thread's stack has grown past what recursion driven by
/// input may use: functions calling themselves, `$(` inside `$(`, long
/// `**` chains. Past it, they fail with an error rather than overflow the
/// stack. The first call marks where the stack starts.
pub fn stack_exhausted() -> bool {
    thread_local! {
        /// Where the stack started, and how far from there it may grow.
        static BOUNDS: std::cell::Cell<Option<(usize, usize)>> = const { std::cell::Cell::new(None) };
    }
    let probe = std::hint::black_box(0u8);
    let here = std::ptr::from_ref(&probe).addr();
    let (start, budget) = BOUNDS.get().unwrap_or_else(|| {
        let bounds = (here, stack_budget());
        BOUNDS.set(Some(bounds));
        bounds
    });
    start.saturating_sub(here) > budget
}

/// Half the stack: the main thread's is as large as `RLIMIT_STACK` lets it
/// grow (taken as 8 MiB when unlimited), another thread's is Rust's 2 MiB.
fn stack_budget() -> usize {
    const DEFAULT: usize = 8 << 20;
    let size = if std::thread::current().name() == Some("main") {
        rustix::process::getrlimit(rustix::process::Resource::Stack)
            .current
            .map_or(DEFAULT, |n| usize::try_from(n).unwrap_or(DEFAULT))
    } else {
        2 << 20
    };
    size / 2
}
