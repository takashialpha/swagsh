use std::io::Write;

use anyhow::{Result, anyhow};
use clap::Parser;
use rustix::termios::{LocalModes, OptionalActions, Termios, tcgetattr, tcsetattr};

use crate::errfmt::strerror;
use crate::eval::{ExpandedAssign, ExpandedValue, Shell};
use crate::jobs::ExitStatus;
use crate::sys::{read_buffered, read_raw};
use rustix::fd::RawFd;

use super::Builtin;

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
/// reader needs: a file a block at a time with the rest kept for later (see
/// [`read_buffered`]), anything else a byte at a time. Unless `raw`, a
/// backslash before `delim` escapes it, and both are dropped. Also returns
/// whether `delim` was seen, rather than the end of input. Invalid UTF-8
/// becomes U+FFFD.
pub(super) fn read_until_delim(fd: RawFd, delim: u8, raw: bool) -> std::io::Result<(String, bool)> {
    let (bytes, found) = read_bytes_until(fd, delim, raw)?;
    let line = String::from_utf8(bytes)
        .unwrap_or_else(|e| String::from_utf8_lossy(e.as_bytes()).into_owned());
    Ok((line, found))
}

fn read_bytes_until(fd: RawFd, delim: u8, raw: bool) -> std::io::Result<(Vec<u8>, bool)> {
    let mut out = Vec::new();
    let mut take = |block: &[u8]| {
        let mut start = 0;
        while let Some(p) = block[start..].iter().position(|&b| b == delim) {
            out.extend_from_slice(&block[start..start + p]);
            start += p + 1;
            if raw || out.last() != Some(&b'\\') {
                return Some(start);
            }
            out.pop();
        }
        out.extend_from_slice(&block[start..]);
        None
    };
    if let Some(found) = read_buffered(fd, &mut take) {
        return Ok((out, found?));
    }
    let mut byte = [0u8];
    loop {
        match read_raw(fd, &mut byte) {
            Ok(0) => return Ok((out, false)),
            Ok(_) if take(&byte).is_some() => return Ok((out, true)),
            Ok(_) | Err(rustix::io::Errno::INTR) => {}
            Err(e) => return Err(e.into()),
        }
    }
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
        let delim = self
            .delim
            .as_deref()
            .and_then(|d| d.bytes().next())
            .unwrap_or(b'\n');

        if let Some(prompt) = &self.prompt {
            eprint!("{prompt}");
            let _ = std::io::stderr().flush();
        }

        let echo_guard = self.silent.then(EchoGuard::disable);
        let (line, hit_delim) =
            read_until_delim(0, delim, self.raw).map_err(|e| anyhow!("read: {}", strerror(e)))?;
        if echo_guard.is_some_and(|g| g.is_active()) {
            shell.outln("")?;
        } else if hit_delim && delim == b'\n' {
            // Without `-s`, the terminal echoed the user's newline.
            shell.note_stdout("\n");
        }

        let ifs = shell.env.get("IFS").unwrap_or_else(|| " \t\n".to_owned());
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
            return Ok(if hit_delim {
                ExitStatus::SUCCESS
            } else {
                ExitStatus::FAILURE
            });
        }
        let names: Vec<&str> = if self.names.is_empty() {
            vec!["REPLY"]
        } else {
            self.names.iter().map(String::as_str).collect()
        };
        let fields = split_fields(&line, &ifs, Some(names.len()), self.raw);
        for (name, value) in names.iter().zip(fields) {
            shell
                .assign_target(name, value)
                .map_err(|e| anyhow!("read: {e}"))?;
        }

        Ok(if hit_delim {
            ExitStatus::SUCCESS
        } else {
            ExitStatus::FAILURE
        })
    }
}
