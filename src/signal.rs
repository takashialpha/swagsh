use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU64, Ordering};

use rustix::fd::RawFd;

use rustix::process::Signal;

use crate::sys::{SigHandler, sigaction, unblock_all_signals};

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

/// The disposition for a signal that has a `trap` action: note its arrival
/// for the shell to act on between commands.
#[must_use]
pub const fn trap_action() -> SigHandler {
    SigHandler::Handler(handle_trapped)
}

/// The lowest-numbered trapped signal that has arrived and not yet been
/// drained, leaving it pending.
pub fn first_pending_trap() -> Option<i32> {
    match PENDING_TRAPS.load(Ordering::SeqCst) {
        0 => None,
        bits => i32::try_from(bits.trailing_zeros() + 1).ok(),
    }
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

extern "C" fn handle_sigchld(_signum: core::ffi::c_int) {
    let fd = SIGCHLD_PIPE.load(Ordering::SeqCst);
    if fd >= 0 {
        // A write to a non-blocking pipe is async-signal-safe; a full pipe
        // already says there is something to look at.
        let _ = crate::sys::write_raw(fd, b"c");
    }
}

/// Makes every `SIGCHLD` write a byte to `fd`, a non-blocking pipe, or with
/// `None`, restores the default disposition. For waiting on children
/// alongside other descriptors.
pub fn notify_sigchld(fd: Option<RawFd>) {
    SIGCHLD_PIPE.store(fd.unwrap_or(-1), Ordering::SeqCst);
    let handler = if fd.is_some() {
        SigHandler::Handler(handle_sigchld)
    } else {
        SigHandler::Default
    };
    // SAFETY: the handler only stores to an atomic and writes to a pipe.
    let _ = unsafe { sigaction(Signal::CHILD, handler) };
}

/// Reports and clears whether `SIGINT` has arrived since the last call.
pub fn take_interrupted() -> bool {
    INTERRUPTED.swap(false, Ordering::SeqCst)
}

/// Restores default signal dispositions and unblocks all signals in a forked
/// child.
///
/// The job-control signals and `INT` are reset only when `interactive`, as
/// only then were they changed: each is a syscall per fork.
///
/// # Safety
/// Call only in the child right after `fork`, before any async-signal-unsafe
/// code.
#[inline]
pub unsafe fn restore_child_signals(interactive: bool) {
    let conditional: &[Signal] = if interactive {
        &[Signal::TTOU, Signal::TTIN, Signal::TSTP, Signal::INT]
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

/// Puts `SIGPIPE` back to terminating the process, as for every other program.
///
/// Rust ignores it at startup, which would turn
/// `yes | head -1` into an endless loop of `EPIPE`s. Call first thing in
/// `main`; forked children get it from `restore_child_signals`.
pub fn reset_sigpipe() {
    // SAFETY: installs the default disposition (not a custom handler),
    // before any other threads exist.
    let _ = unsafe { sigaction(Signal::PIPE, SigHandler::Default) };
}
