use std::io::Write;

use anyhow::{Result, anyhow};
use clap::Parser;
use rustix::termios::{LocalModes, OptionalActions, Termios, tcgetattr, tcsetattr};

use crate::errfmt::strerror;
use crate::eval::{ExpandedAssign, ExpandedValue, Shell};
use crate::jobs::ExitStatus;
use crate::sys::{fd_is_open, fd_is_tty, read_buffered, read_raw, wait_readable};
use rustix::fd::RawFd;
use std::time::{Duration, Instant};

use super::Builtin;

/// The trapped signals that end a `read`, as in `signal::pending_traps`:
/// all of them as POSIX has it, and by default only a `^C` at the prompt.
const fn signals_ending_read(shell: &Shell) -> u64 {
    if shell.posix {
        u64::MAX
    } else if shell.interactive {
        1 << (rustix::process::Signal::INT.as_raw() - 1)
    } else {
        0
    }
}

/// How a `read` a signal ended goes on: with the status of a trapped one,
/// or unwinding for `^C`.
fn cut_short() -> Result<Option<ExitStatus>> {
    if crate::signal::take_interrupted() {
        return Err(crate::eval::Interrupted.into());
    }
    Ok(crate::signal::first_pending_trap().map(|sig| ExitStatus(128 + sig)))
}

/// Turns terminal echo off for `read -s`, back on when dropped; a no-op
/// when stdin is not a terminal.
struct EchoGuard(Option<Termios>);

impl EchoGuard {
    fn disable() -> Self {
        let Ok(saved) = tcgetattr(std::io::stdin()) else {
            return Self(None);
        };
        let mut raw = saved.clone();
        raw.local_modes.remove(LocalModes::ECHO);
        let _ = tcsetattr(std::io::stdin(), OptionalActions::Now, &raw);
        Self(Some(saved))
    }

    /// Whether echo was turned off, so the user's newline was not shown.
    const fn is_active(&self) -> bool {
        self.0.is_some()
    }
}

impl Drop for EchoGuard {
    fn drop(&mut self) {
        if let Some(saved) = &self.0 {
            let _ = tcsetattr(std::io::stdin(), OptionalActions::Now, saved);
        }
    }
}

/// Reads `fd` up to `delim`, never past it, which would take input a later
/// reader needs. Unless `raw`, a backslash before `delim` escapes it, and
/// both are dropped. Also returns whether `delim` was seen, rather than the
/// end of input. Invalid UTF-8 becomes U+FFFD.
/// What follows a NUL byte in the line is dropped, as in bash's `mapfile`.
pub(super) fn read_until_delim(fd: RawFd, delim: u8, raw: bool) -> std::io::Result<(String, bool)> {
    let mut reader = LineReader::new(Some(delim), raw, None);
    reader.nul = Nul::Ends;
    let end = reader.read(fd, None)?;
    Ok((reader.text(), end == End::Done))
}

/// `mapfile`'s reading: [`read_until_delim`], raw, for each line up to the
/// end of input, passing `keep` the line and whether the delimiter ends
/// what is kept of it, until `keep` has kept `limit` of them. A file is
/// split a block at a time rather than read a line at a time.
pub(super) fn read_lines<T>(
    fd: RawFd,
    delim: u8,
    limit: Option<usize>,
    mut keep: impl FnMut(String, bool) -> Option<T>,
) -> std::io::Result<Vec<T>> {
    let mut lines = Vec::new();
    let full = |lines: &Vec<_>| limit.is_some_and(|n| lines.len() >= n);
    let mut line = Vec::new();
    let read = read_buffered(fd, |block| {
        let mut start = 0;
        while let Some(len) = block[start..].iter().position(|&b| b == delim) {
            line.extend_from_slice(&block[start..start + len]);
            let (text, delimited) = finished(&mut line, true);
            lines.extend(keep(text, delimited));
            start += len + 1;
            if full(&lines) {
                return Some(start);
            }
        }
        line.extend_from_slice(&block[start..]);
        None
    });
    if let Some(read) = read {
        read?;
        if !line.is_empty() {
            let (text, delimited) = finished(&mut line, false);
            lines.extend(keep(text, delimited));
        }
        return Ok(lines);
    }
    while !full(&lines) {
        let mut reader = LineReader::new(Some(delim), true, None);
        reader.nul = Nul::Ends;
        let found = reader.read(fd, None)? == End::Done;
        if !found && reader.out.is_empty() {
            break;
        }
        lines.extend(keep(reader.text(), found && reader.nul != Nul::Ended));
        if !found {
            break;
        }
    }
    Ok(lines)
}

/// The text of `line`, emptying it, and whether `found`, its delimiter,
/// ends what is kept of it: what follows a NUL is dropped, delimiter and
/// all, as in bash.
fn finished(line: &mut Vec<u8>, found: bool) -> (String, bool) {
    let nul = line.iter().position(|&b| b == 0);
    if let Some(nul) = nul {
        line.truncate(nul);
    }
    let text = crate::bytes::decode(line).into_owned();
    line.clear();
    (text, found && nul.is_none())
}

/// Why reading stopped.
#[derive(Clone, Copy, PartialEq, Eq)]
enum End {
    /// The delimiter, or the count of characters asked for.
    Done,
    Eof,
    TimedOut,
}

/// What `read` has taken so far, and when it stops: at `delim`, after
/// `max_chars` characters, or at the end of input.
struct LineReader {
    delim: Option<u8>,
    raw: bool,
    max_chars: Option<usize>,
    out: Vec<u8>,
    chars: usize,
    /// Continuation bytes the character being read still needs.
    pending: usize,
    /// The last byte was an escaping backslash, which `-n` does not count.
    escaped: bool,
    nul: Nul,
    /// The trapped signals that end the reading, as in
    /// `pending_traps`; the others' traps run after it.
    ended_by: u64,
}

/// What a NUL byte that is not the delimiter does: no value can hold one.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Nul {
    /// It is left out (`read`).
    Dropped,
    /// It ends what is kept of the line (`mapfile`).
    Ends,
    /// One has ended it.
    Ended,
}

impl LineReader {
    const fn new(delim: Option<u8>, raw: bool, max_chars: Option<usize>) -> Self {
        Self {
            delim,
            raw,
            max_chars,
            out: Vec::new(),
            chars: 0,
            pending: 0,
            escaped: false,
            nul: Nul::Dropped,
            ended_by: 0,
        }
    }

    /// Takes bytes from `block`: how many it used, once it is done.
    fn take(&mut self, block: &[u8]) -> Option<usize> {
        for (i, &b) in block.iter().enumerate() {
            if self.escaped && b == b'\n' && self.delim != Some(b'\n') {
                // A line continuation, even where newline ends nothing.
                self.out.pop();
                self.escaped = false;
                continue;
            }
            if Some(b) == self.delim {
                if !self.escaped {
                    return Some(i + 1);
                }
                self.out.pop();
                self.escaped = false;
                continue;
            }
            if b == 0 && self.nul == Nul::Ends {
                self.nul = Nul::Ended;
            }
            if b == 0 || self.nul == Nul::Ended {
                continue;
            }
            self.out.push(b);
            if !self.raw && !self.escaped && b == b'\\' {
                self.escaped = true;
                continue;
            }
            self.escaped = false;
            // Counted as the C library decodes: a lead byte waits for its
            // continuation bytes, and the first byte that is not one ends
            // the character with it; a byte that cannot start one is one.
            if self.pending > 0 {
                if (0x80..=0xbf).contains(&b) {
                    self.pending -= 1;
                } else {
                    self.pending = 0;
                }
            } else {
                self.pending = match b {
                    0xc2..=0xdf => 1,
                    0xe0..=0xef => 2,
                    0xf0..=0xf7 => 3,
                    0xf8..=0xfb => 4,
                    0xfc..=0xfd => 5,
                    _ => 0,
                };
            }
            if self.pending == 0 {
                self.chars += 1;
                if self.max_chars.is_some_and(|n| self.chars >= n) {
                    return Some(i + 1);
                }
            }
        }
        None
    }

    /// Reads `fd` until done, never past it, which would take input a later
    /// reader needs: a file a block at a time with the rest kept for later
    /// (see [`read_buffered`]), anything else a byte at a time, each within
    /// `deadline`.
    fn read(&mut self, fd: RawFd, deadline: Option<Instant>) -> std::io::Result<End> {
        if self.max_chars == Some(0) {
            return Ok(End::Done);
        }
        if let Some(found) = read_buffered(fd, |block| self.take(block)) {
            return Ok(if found? { End::Done } else { End::Eof });
        }
        let mut byte = [0u8];
        loop {
            if let Some(deadline) = deadline {
                let left = deadline.saturating_duration_since(Instant::now());
                if !wait_readable(fd, Some(left)) {
                    return Ok(End::TimedOut);
                }
            }
            match read_raw(fd, &mut byte) {
                Ok(0) => return Ok(End::Eof),
                Ok(_) if self.take(&byte).is_some() => return Ok(End::Done),
                Err(rustix::io::Errno::INTR)
                    if crate::signal::fatal_signal().is_some()
                        || crate::signal::interrupted()
                        || crate::signal::pending_traps() & self.ended_by != 0 =>
                {
                    return Err(rustix::io::Errno::INTR.into());
                }
                Ok(_) | Err(rustix::io::Errno::INTR) => {}
                Err(e) => return Err(e.into()),
            }
        }
    }

    fn text(&self) -> String {
        crate::bytes::decode(&self.out).into_owned()
    }
}

/// `line` with each backslash dropped and the character after it kept, as
/// `read` without `-r` leaves it when it does not split.
fn unescape(line: &str) -> String {
    let mut out = String::with_capacity(line.len());
    let mut chars = line.chars();
    while let Some(c) = chars.next() {
        if c == '\\' {
            out.extend(chars.next());
        } else {
            out.push(c);
        }
    }
    out
}

/// Splits `line` into exactly `n_vars` fields on `ifs`, as `read` does:
/// a run of IFS whitespace, or one other IFS character with whitespace
/// around it, ends a field, and the last variable takes the rest of the
/// line (less trailing IFS whitespace, and less a lone trailing delimiter
/// when the rest is a single field). With `None`, into as many fields as
/// there are (`read -a`). In non-raw mode a backslash makes the next
/// character literal: kept, without the backslash, and never a delimiter.
fn split_fields(line: &str, ifs: &str, n_vars: Option<usize>, raw: bool) -> Vec<String> {
    // Each character, and whether a backslash made it literal.
    let mut chars: Vec<(char, bool)> = Vec::with_capacity(line.len());
    let mut it = line.chars();
    while let Some(c) = it.next() {
        match (raw, c) {
            (false, '\\') => {
                if let Some(next) = it.next() {
                    chars.push((next, true));
                }
            }
            _ => chars.push((c, false)),
        }
    }
    let is_ws = |&(c, literal): &(char, bool)| {
        !literal && matches!(c, ' ' | '\t' | '\n') && ifs.contains(c)
    };
    let is_delim = |&(c, literal): &(char, bool)| {
        !literal && !matches!(c, ' ' | '\t' | '\n') && ifs.contains(c)
    };
    let text = |part: &[(char, bool)]| part.iter().map(|&(c, _)| c).collect::<String>();
    let limit = n_vars.unwrap_or(usize::MAX);
    let mut fields = Vec::new();
    let mut i = chars.iter().take_while(|c| is_ws(c)).count();
    while i < chars.len() && limit > 0 {
        if fields.len() + 1 == limit {
            let mut rest = &chars[i..];
            while rest.last().is_some_and(is_ws) {
                rest = &rest[..rest.len() - 1];
            }
            if let Some((last, body)) = rest.split_last()
                && is_delim(last)
                && !body.iter().any(|c| is_ws(c) || is_delim(c))
            {
                rest = body;
            }
            fields.push(text(rest));
            break;
        }
        let start = i;
        while i < chars.len() && !is_ws(&chars[i]) && !is_delim(&chars[i]) {
            i += 1;
        }
        fields.push(text(&chars[start..i]));
        while i < chars.len() && is_ws(&chars[i]) {
            i += 1;
        }
        if i < chars.len() && is_delim(&chars[i]) {
            i += 1;
            while i < chars.len() && is_ws(&chars[i]) {
                i += 1;
            }
        }
    }
    if let Some(n) = n_vars {
        fields.resize(n, String::new());
    }
    fields
}

#[derive(Parser)]
#[command(
    name = "read",
    about = "Read a line from standard input into variables"
)]
pub struct ReadBuiltin {
    /// Don't treat backslash as an escape character
    #[arg(short = 'r')]
    raw: bool,
    /// Print PROMPT to stderr before reading
    #[arg(short = 'p')]
    prompt: Option<String>,
    /// Disable terminal echo while reading (e.g. for a password)
    #[arg(short = 's')]
    silent: bool,
    /// Read until the first character of DELIM instead of newline
    #[arg(short = 'd')]
    delim: Option<String>,
    /// Assign the words read to the indexed array ARRAY, one per element
    #[arg(short = 'a', value_name = "ARRAY")]
    array: Option<String>,
    /// Stop after NCHARS characters, or at the delimiter if sooner
    #[arg(short = 'n', value_name = "NCHARS")]
    nchars: Option<String>,
    /// Read exactly NCHARS characters, delimiters included, unsplit
    #[arg(short = 'N', value_name = "NCHARS")]
    exact_chars: Option<String>,
    /// Give up after TIMEOUT seconds (status above 128); with 0, only
    /// report whether input is waiting
    #[arg(short = 't', value_name = "TIMEOUT", allow_hyphen_values = true)]
    timeout: Option<String>,
    /// Read from file descriptor FD instead of standard input
    #[arg(short = 'u', value_name = "FD")]
    fd: Option<String>,
    /// The variables to assign the fields to; REPLY when none
    names: Vec<String>,
}

impl Builtin for ReadBuiltin {
    /// `read NAME...` and `read -r NAME...`, the usual forms.
    fn quick(args: &[&str]) -> Option<Self> {
        let mut quick = Self {
            raw: false,
            prompt: None,
            silent: false,
            delim: None,
            array: None,
            nchars: None,
            exact_chars: None,
            timeout: None,
            fd: None,
            names: Vec::new(),
        };
        for &arg in args {
            match arg.strip_prefix('-') {
                None => quick.names.push(arg.to_owned()),
                Some(flags) if !flags.is_empty() => {
                    for flag in flags.chars() {
                        match flag {
                            'r' => quick.raw = true,
                            's' => quick.silent = true,
                            _ => return None,
                        }
                    }
                }
                Some(_) => return None,
            }
        }
        Some(quick)
    }

    fn run(self, shell: &mut Shell) -> Result<ExitStatus> {
        // `-d ''` is NUL, as in bash.
        let delim = self.delim.as_deref().map_or(b'\n', |d| {
            crate::bytes::encode(d).first().copied().unwrap_or(0)
        });
        let count = |n: &Option<String>| {
            n.as_deref()
                .map(|n| {
                    n.parse::<usize>()
                        .map_err(|_| anyhow!("read: {n}: invalid number"))
                })
                .transpose()
        };
        let (max_chars, exact) = match (count(&self.nchars)?, count(&self.exact_chars)?) {
            (_, Some(n)) => (Some(n), true),
            (n, None) => (n, false),
        };
        let fd = match self.fd.as_deref() {
            None => 0,
            Some(fd) => match fd.parse::<RawFd>() {
                Ok(n) if n >= 0 && fd_is_open(n) => n,
                _ => anyhow::bail!("read: {fd}: invalid file descriptor specification"),
            },
        };
        let timeout = self
            .timeout
            .as_deref()
            .map(|t| {
                parse_timeout(t).ok_or_else(|| anyhow!("read: {t}: invalid timeout specification"))
            })
            .transpose()?;
        if timeout == Some(Duration::ZERO) {
            let ready = wait_readable(fd, Some(Duration::ZERO));
            return Ok(ExitStatus(i32::from(!ready)));
        }

        if let Some(prompt) = self.prompt.as_ref().filter(|_| fd_is_tty(fd)) {
            crate::errfmt::eprint_bytes(prompt);
            let _ = std::io::stderr().flush();
        }

        let echo_guard = self.silent.then(EchoGuard::disable);
        let mut reader = LineReader::new((!exact).then_some(delim), self.raw, max_chars);
        reader.ended_by = signals_ending_read(shell);
        let end = reader.read(fd, timeout.and_then(|t| Instant::now().checked_add(t)));
        shell.die_if_signalled();
        if end.is_err()
            && let Some(status) = cut_short()?
        {
            return Ok(status);
        }
        let end = end.map_err(|e| anyhow!("read: {}", strerror(e)))?;
        let line = reader.text();
        if echo_guard.is_some_and(|g| g.is_active()) {
            shell.outln("")?;
        } else if fd == 0 && end == End::Done && delim == b'\n' && line.len() == reader.out.len() {
            // Without `-s`, the terminal echoed the user's newline.
            shell.note_stdout("\n");
        }
        let status = match end {
            End::Done => ExitStatus::SUCCESS,
            End::Eof => ExitStatus::FAILURE,
            End::TimedOut => ExitStatus(128 + rustix::process::Signal::ALARM.as_raw()),
        };

        let ifs = shell.env.ifs();
        if let Some(array) = self.array {
            let items = split_fields(&line, &ifs, None, self.raw)
                .into_iter()
                .map(|v| (None, false, v))
                .collect();
            let assign = ExpandedAssign {
                name: array,
                index: None,
                append: false,
                value: ExpandedValue::Array(items),
            };
            shell
                .apply_assign(assign)
                .map_err(|e| anyhow!("read: {e}"))?;
            return Ok(status);
        }
        // With no names, or with `-N`, the line is kept whole: no splitting,
        // and its blanks stay.
        let whole = |line: &str| {
            if self.raw {
                line.to_owned()
            } else {
                unescape(line)
            }
        };
        let fields = match self.names.as_slice() {
            [] => vec![("REPLY", whole(&line))],
            [first, rest @ ..] if exact => std::iter::once((first.as_str(), whole(&line)))
                .chain(rest.iter().map(|name| (name.as_str(), String::new())))
                .collect(),
            names => names
                .iter()
                .map(String::as_str)
                .zip(split_fields(&line, &ifs, Some(names.len()), self.raw))
                .collect(),
        };
        for (name, value) in fields {
            shell
                .assign_target(name, value)
                .map_err(|e| anyhow!("read: {e}"))?;
        }
        Ok(status)
    }
}

/// `read -t`'s seconds, which bash takes only as plain decimals (`2`,
/// `0.5`); one too long to wait out is waited for without end.
fn parse_timeout(text: &str) -> Option<Duration> {
    let (whole, fraction) = text.split_once('.').unwrap_or((text, ""));
    let digits = |s: &str| s.bytes().all(|b| b.is_ascii_digit());
    if whole.len() + fraction.len() == 0 || !digits(whole) || !digits(fraction) {
        return None;
    }
    let seconds: f64 = text.parse().ok()?;
    Some(Duration::try_from_secs_f64(seconds).unwrap_or(Duration::MAX))
}
