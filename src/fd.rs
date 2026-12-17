use std::os::fd::{FromRawFd, IntoRawFd};
use std::sync::{Mutex, MutexGuard, Once, PoisonError};

use anyhow::Result;
use rustix::fd::{BorrowedFd, OwnedFd, RawFd};
use rustix::fs::{self, Mode, OFlags};
use rustix::io::{dup2, fcntl_dupfd_cloexec, read, write};
use rustix::pipe::pipe;

/// Duplicates `oldfd` onto `newfd` (`dup2` semantics).
#[inline]
pub fn dup2_raw(oldfd: RawFd, newfd: RawFd) -> rustix::io::Result<()> {
    give_back_read_ahead_of(&[oldfd, newfd]);
    // SAFETY: both fds are valid at every call site.
    let src = unsafe { BorrowedFd::borrow_raw(oldfd) };
    // SAFETY: the caller owns `newfd`; `ManuallyDrop` keeps it from closing here.
    let dst = unsafe { OwnedFd::from_raw_fd(newfd) };
    let mut dst = std::mem::ManuallyDrop::new(dst);
    dup2(src, &mut dst)
}

#[inline]
pub fn close_raw(fd: RawFd) {
    give_back_read_ahead_of(&[fd]);
    // SAFETY: transferring ownership to OwnedFd so it closes on drop.
    let _ = unsafe { OwnedFd::from_raw_fd(fd) };
}

/// Whether `fd` is a terminal.
#[must_use]
pub fn fd_is_tty(fd: RawFd) -> bool {
    // SAFETY: the descriptor is only borrowed for the `isatty` query; nothing
    // here takes ownership of it or closes it.
    rustix::termios::isatty(unsafe { BorrowedFd::borrow_raw(fd) })
}

/// Closes `fd` if it is open. [`close_raw`] aborts the process on a
/// descriptor that is not (`exec 3>&-` with no fd 3).
pub fn close_if_open(fd: RawFd) {
    // SAFETY: borrowed only for the fcntl probe; ownership is not taken
    // here, and `close_raw` below re-derives its own owned handle.
    let borrowed = unsafe { BorrowedFd::borrow_raw(fd) };
    if rustix::io::fcntl_getfd(borrowed).is_ok() {
        close_raw(fd);
    }
}

/// Creates a new pipe, returning the raw `(read, write)` file descriptors.
pub fn raw_pipe() -> rustix::io::Result<(RawFd, RawFd)> {
    let (r, w) = pipe()?;
    Ok((r.into_raw_fd(), w.into_raw_fd()))
}

/// Reads from `fd` into `buf`.
pub fn read_raw(fd: RawFd, buf: &mut [u8]) -> rustix::io::Result<usize> {
    // SAFETY: the descriptor is only borrowed for the one `read` call, and
    // nothing closes it meanwhile; one that is not open just fails.
    let borrowed = unsafe { BorrowedFd::borrow_raw(fd) };
    read(borrowed, buf)
}

/// A copy of `fd` on the lowest free descriptor from `min` up, which
/// programs the shell runs inherit.
pub fn dup_at_least(fd: RawFd, min: RawFd) -> rustix::io::Result<RawFd> {
    // SAFETY: as in `read_raw`.
    let borrowed = unsafe { BorrowedFd::borrow_raw(fd) };
    let fd = fcntl_dupfd_cloexec(borrowed, min)?;
    rustix::io::fcntl_setfd(&fd, rustix::io::FdFlags::empty())?;
    Ok(fd.into_raw_fd())
}

/// Marks `fd` close-on-exec, so programs the shell runs do not inherit it.
pub fn set_cloexec(fd: RawFd) {
    // SAFETY: as in `read_raw`.
    let borrowed = unsafe { BorrowedFd::borrow_raw(fd) };
    let _ = rustix::io::fcntl_setfd(borrowed, rustix::io::FdFlags::CLOEXEC);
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
            AT_EXIT.call_once(crate::sys::give_back_read_ahead_at_exit);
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
                    Err(rustix::io::Errno::INTR) => {}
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
    // SAFETY: as in `read_raw`.
    let borrowed = unsafe { BorrowedFd::borrow_raw(fd) };
    let Ok(n) = i64::try_from(n) else {
        return false;
    };
    fs::seek(borrowed, fs::SeekFrom::Current(-n)).is_ok()
}

/// Writes `buf` to `fd`.
pub fn write_raw(fd: RawFd, buf: &[u8]) -> rustix::io::Result<usize> {
    // SAFETY: fd is a valid open pipe write-end at every call site.
    let borrowed = unsafe { BorrowedFd::borrow_raw(fd) };
    write(borrowed, buf)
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
        Err(rustix::io::Errno::EXIST) if !path.is_file() => {
            Ok(fs::open(path, OFlags::WRONLY, Mode::empty())?.into_raw_fd())
        }
        Err(rustix::io::Errno::EXIST) => anyhow::bail!("cannot overwrite existing file"),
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

/// Duplicates `fd` onto a fresh, close-on-exec descriptor.
pub fn dup_save(fd: RawFd) -> rustix::io::Result<RawFd> {
    // SAFETY: borrowed only for the `fcntl` call, which reports `BADF`
    // rather than misbehaving if `fd` is not open.
    let borrowed = unsafe { BorrowedFd::borrow_raw(fd) };
    let duped = fcntl_dupfd_cloexec(borrowed, 10)?;
    Ok(duped.into_raw_fd())
}

/// Saves a copy of each fd in `fds`, returning `(original, saved)` pairs. A
/// descriptor that is not open is recorded as `None`, so restoring closes
/// whatever a redirect opened there.
pub fn save_fds(fds: &[RawFd]) -> Result<Vec<(RawFd, Option<RawFd>)>> {
    let mut saved = Vec::with_capacity(fds.len());
    for &fd in fds {
        match dup_save(fd) {
            Ok(saved_fd) => saved.push((fd, Some(saved_fd))),
            Err(rustix::io::Errno::BADF) => saved.push((fd, None)),
            Err(e) => {
                for (_, s) in saved {
                    if let Some(s) = s {
                        close_raw(s);
                    }
                }
                return Err(e.into());
            }
        }
    }
    Ok(saved)
}

/// Restores each `(original, saved)` fd pair produced by [`save_fds`],
/// closing the saved copy afterwards, or closing `original` if it was not
/// open when saved.
pub fn restore_fds(saved: Vec<(RawFd, Option<RawFd>)>) -> Result<()> {
    for (original, saved_fd) in saved {
        match saved_fd {
            Some(saved_fd) => {
                dup2_raw(saved_fd, original)?;
                close_raw(saved_fd);
            }
            None => close_if_open(original),
        }
    }
    Ok(())
}
