use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU64, Ordering};

use rustix::fd::RawFd;

use rustix::process::Signal;

use crate::sys::{SigHandler, sigaction};

/// Set by [`handle_sigint`], taken by [`take_interrupted`].
static INTERRUPTED: AtomicBool = AtomicBool::new(false);

extern "C" fn handle_sigint(_signum: core::ffi::c_int) {
    INTERRUPTED.store(true, Ordering::SeqCst);
}

/// The interactive shell's `SIGINT` handler.
///
/// `^C` during a builtin, loop or function sets a flag instead of killing
/// the shell. Installed before the first `readline()`, which puts back
/// whatever handler it found.
#[must_use]
pub const fn sig_interrupt_action() -> SigHandler {
    SigHandler::Handler(handle_sigint)
}

/// A signal that would have killed the shell outright, caught only so that
/// an `EXIT` trap runs first; see [`fatal_action`].
static FATAL: AtomicI32 = AtomicI32::new(0);

extern "C" fn handle_fatal(signum: core::ffi::c_int) {
    FATAL.store(signum, Ordering::SeqCst);
}

/// What a script with an `EXIT` trap does on `HUP`, `INT` or `TERM` it has
/// no trap for: note it, for the shell to run the trap and then die of it,
/// as bash does.
#[must_use]
pub const fn fatal_action() -> SigHandler {
    SigHandler::Handler(handle_fatal)
}

/// Has the shell die of `signal` at the next check, as if caught.
pub fn note_fatal(signal: Signal) {
    handle_fatal(signal.as_raw());
}

/// The signal [`fatal_action`] caught, if one has.
pub fn fatal_signal() -> Option<i32> {
    match FATAL.load(Ordering::SeqCst) {
        0 => None,
        sig => Some(sig),
    }
}

/// [`fatal_signal`], cleared: the trap that runs next must not find it.
pub fn take_fatal_signal() -> Option<i32> {
    match FATAL.swap(0, Ordering::SeqCst) {
        0 => None,
        sig => Some(sig),
    }
}

/// Set by [`handle_sighup`]: the terminal hung up.
static HUNG_UP: AtomicBool = AtomicBool::new(false);

extern "C" fn handle_sighup(_signum: core::ffi::c_int) {
    HUNG_UP.store(true, Ordering::SeqCst);
    // The line editor retries a read a signal interrupts; this one ends it.
    crate::sys::stdin_to_dev_null();
}

/// The interactive shell's `SIGHUP` handler: the shell saves its history,
/// passes the hangup on to its jobs and exits, rather than dying at once.
#[must_use]
pub const fn hangup_action() -> SigHandler {
    SigHandler::Handler(handle_sighup)
}

/// Whether a `SIGHUP` has arrived.
pub fn hung_up() -> bool {
    HUNG_UP.load(Ordering::SeqCst)
}

/// Forgets a `SIGHUP`, once the shell is exiting for it: the `EXIT` trap's
/// commands would stop at it.
pub fn take_hung_up() -> bool {
    HUNG_UP.swap(false, Ordering::SeqCst)
}

/// The trapped signals that have arrived since [`take_pending_traps`] last
/// drained them, set by [`handle_trapped`]: bit `n - 1` for signal `n`, so
/// all 64 Linux signals fit.
static PENDING_TRAPS: AtomicU64 = AtomicU64::new(0);

extern "C" fn handle_trapped(signum: core::ffi::c_int) {
    if let Ok(n) = u32::try_from(signum)
        && (1..=64).contains(&n)
    {
        PENDING_TRAPS.fetch_or(1 << (n - 1), Ordering::SeqCst);
    }
}

/// Marks `signal` as arrived, for its `trap` action, if any, to run.
pub fn note_trapped(signal: Signal) {
    handle_trapped(signal.as_raw());
}

/// Forgets that `signal` arrived, if its trap has not run yet.
pub fn forget_trapped(signal: Signal) {
    PENDING_TRAPS.fetch_and(!(1 << (signal.as_raw() - 1)), Ordering::SeqCst);
}

/// The disposition for a signal that has a `trap` action: note its arrival
/// for the shell to act on between commands.
#[must_use]
pub const fn trap_action() -> SigHandler {
    SigHandler::Handler(handle_trapped)
}

/// The lowest-numbered trapped signal that has arrived and not yet been
/// drained, leaving it pending.
#[must_use]
pub fn first_pending_trap() -> Option<i32> {
    match pending_traps() {
        0 => None,
        bits => i32::try_from(bits.trailing_zeros() + 1).ok(),
    }
}

/// The trapped signals not yet drained: bit `n - 1` for signal `n`.
#[must_use]
pub fn pending_traps() -> u64 {
    PENDING_TRAPS.load(Ordering::SeqCst)
}

/// Drains the set of trapped signals that arrived since the last call, as a
/// bitmask with bit `n - 1` for signal `n`.
pub fn take_pending_traps() -> u64 {
    // Checked first so the common case, nothing pending, is a plain load:
    // this runs before every command.
    if PENDING_TRAPS.load(Ordering::Relaxed) == 0 {
        return 0;
    }
    PENDING_TRAPS.swap(0, Ordering::SeqCst)
}

/// Where [`handle_sigchld`] writes a byte for each `SIGCHLD`, or -1 for
/// nowhere.
static SIGCHLD_PIPE: AtomicI32 = AtomicI32::new(-1);

/// Whether `SIGCHLD` has a `trap` action, which [`handle_sigchld`] must
/// run too, and which [`notify_sigchld`] puts back.
static CHLD_TRAPPED: AtomicBool = AtomicBool::new(false);

/// Records whether `SIGCHLD` has a `trap` action.
pub fn set_chld_trapped(trapped: bool) {
    CHLD_TRAPPED.store(trapped, Ordering::SeqCst);
}

extern "C" fn handle_sigchld(signum: core::ffi::c_int) {
    if CHLD_TRAPPED.load(Ordering::SeqCst) {
        handle_trapped(signum);
    }
    let fd = SIGCHLD_PIPE.load(Ordering::SeqCst);
    if fd >= 0 {
        // A write to a non-blocking pipe is async-signal-safe; a full pipe
        // already says there is something to look at.
        let _ = crate::sys::write_raw(fd, b"c");
    }
}

/// Makes every `SIGCHLD` write a byte to `fd`, a non-blocking pipe, or with
/// `None`, restores the disposition `trap` gave it. For waiting on children
/// alongside other descriptors.
pub fn notify_sigchld(fd: Option<RawFd>) {
    SIGCHLD_PIPE.store(fd.unwrap_or(-1), Ordering::SeqCst);
    let handler = if fd.is_some() {
        SigHandler::Handler(handle_sigchld)
    } else if CHLD_TRAPPED.load(Ordering::SeqCst) {
        trap_action()
    } else {
        SigHandler::Default
    };
    // SAFETY: the handler only stores to an atomic and writes to a pipe.
    let _ = unsafe { sigaction(Signal::CHILD, handler) };
}

/// Acts as if `SIGINT` had arrived: a foreground child died of the `^C`
/// that only its process group received.
pub fn note_interrupt() {
    INTERRUPTED.store(true, Ordering::SeqCst);
}

/// Whether `SIGINT` has arrived, for [`take_interrupted`] to still find.
pub fn interrupted() -> bool {
    INTERRUPTED.load(Ordering::SeqCst)
}

/// Reports and clears whether `SIGINT` has arrived since the last call.
pub fn take_interrupted() -> bool {
    INTERRUPTED.swap(false, Ordering::SeqCst)
}

/// Puts `SIGPIPE` back to terminating the process, as for every other program.
///
/// Rust ignores it at startup, which would turn
/// `yes | head -1` into an endless loop of `EPIPE`s. Call first thing in
/// `main`; forked children inherit it.
pub fn reset_sigpipe() {
    // SAFETY: installs the default disposition (not a custom handler),
    // before any other threads exist.
    let _ = unsafe { sigaction(Signal::PIPE, SigHandler::Default) };
}
