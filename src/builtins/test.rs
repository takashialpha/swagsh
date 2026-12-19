//! `test` and `[`: an expression grammar, not flags, so hand-parsed;
//! `test --help` is a non-empty string, true.

use std::os::unix::fs::{FileTypeExt, MetadataExt};

use anyhow::Result;
use rustix::fd::RawFd;
use rustix::fs::Access;

use crate::errfmt::emit;
use crate::eval::Shell;
use crate::jobs::ExitStatus;
use crate::sys::fd_is_tty;

use super::help::{Example, HandParsed, Help, HelpPage};

/// The operators of `test`, for its help page.
const OPERATORS: &[(&str, &str)] = &[
    ("-e FILE", "FILE exists"),
    ("-f FILE", "FILE is a regular file"),
    ("-d FILE", "FILE is a directory"),
    ("-L FILE", "FILE is a symbolic link (also -h)"),
    ("-r/-w/-x FILE", "FILE is readable/writable/executable"),
    ("-s FILE", "FILE is not empty"),
    (
        "-b/-c/-p/-S FILE",
        "FILE is a block or character device, a FIFO, a socket",
    ),
    (
        "-g/-u/-k FILE",
        "FILE has its set-group-ID, set-user-ID, sticky bit",
    ),
    ("-O/-G FILE", "FILE is owned by you, by your group"),
    ("-N FILE", "FILE was modified since it was last read"),
    ("A -nt/-ot B", "File A is newer/older than B"),
    ("A -ef B", "A and B are the same file"),
    ("-t FD", "Descriptor FD is a terminal"),
    ("-z STRING", "STRING is empty"),
    ("-n STRING", "STRING is not empty (also: STRING alone)"),
    ("A = B", "The strings are equal (also ==)"),
    ("A != B", "The strings differ"),
    ("A < B", "A sorts before B (quote the <)"),
    (
        "A -eq B",
        "The numbers are equal; also -ne, -lt, -le, -gt, -ge",
    ),
    ("-v NAME", "Variable NAME is set"),
    ("! EXPR", "EXPR is false"),
    ("A -a B", "Both are true"),
    ("A -o B", "Either is true"),
    ("( EXPR )", "Grouping (quote the parentheses)"),
];

const TEST_EXAMPLES: &[Example] = &[
    Example {
        command: "test -f ~/.swagshrc && echo found",
        meaning: "Print found if the file exists",
    },
    Example {
        command: "[ \"$n\" -gt 0 ]",
        meaning: "Succeed if n is a positive number",
    },
];

const TEST_NOTES: &[&str] = &[
    "Quote expansions in tests: an empty unquoted $x vanishes.",
    "`[[ ]]` is the shell's own form, without word splitting.",
];

fn test_page(usage: &str) -> HelpPage {
    let mut page = HelpPage::manual(
        "Evaluate a conditional expression",
        usage,
        &[],
        TEST_EXAMPLES,
        TEST_NOTES,
    );
    page.body = super::help::section("Expressions", OPERATORS);
    page
}

pub struct Test;

impl Help for Test {
    fn help() -> HelpPage {
        test_page("test EXPRESSION")
    }
}

impl HandParsed for Test {
    const HELP_FLAG: bool = false;

    fn run(shell: &mut Shell, args: &[&str]) -> Result<ExitStatus> {
        Ok(eval_test(shell, "test", args))
    }
}

pub struct Bracket;

impl Help for Bracket {
    fn help() -> HelpPage {
        test_page("[ EXPRESSION ]")
    }
}

impl HandParsed for Bracket {
    const HELP_FLAG: bool = false;

    fn run(shell: &mut Shell, args: &[&str]) -> Result<ExitStatus> {
        if args.last() != Some(&"]") {
            emit("[: missing `]'");
            return Ok(ExitStatus(2));
        }
        Ok(eval_test(shell, "[", &args[..args.len() - 1]))
    }
}

/// Evaluates `args` as bash does: by the POSIX rules for up to four
/// arguments, as an expression past that. A syntax error, or a number that
/// is not one, is status 2.
fn eval_test(shell: &mut Shell, name: &str, args: &[&str]) -> ExitStatus {
    let mut test = TestParser {
        shell,
        args,
        pos: 0,
    };
    match test.posix() {
        Ok(true) => ExitStatus::SUCCESS,
        Ok(false) => ExitStatus::FAILURE,
        Err(msg) => {
            emit(format!("{name}: {msg}"));
            ExitStatus(2)
        }
    }
}

struct TestParser<'s, 'a> {
    shell: &'s mut Shell,
    args: &'a [&'a str],
    pos: usize,
}

type Tested = Result<bool, String>;

impl<'a> TestParser<'_, 'a> {
    fn arg(&self, i: usize) -> &'a str {
        self.args.get(self.pos + i).copied().unwrap_or("")
    }

    const fn left(&self) -> usize {
        self.args.len() - self.pos
    }

    fn posix(&mut self) -> Tested {
        let value = match self.left() {
            0 => false,
            1 => self.one(),
            2 => self.two()?,
            3 => self.three()?,
            4 if self.arg(0) == "!" => {
                self.pos += 1;
                !self.three()?
            }
            4 if self.arg(0) == "(" && self.arg(3) == ")" => {
                self.pos += 1;
                let value = self.two()?;
                self.pos += 1;
                value
            }
            _ => self.or()?,
        };
        if self.pos < self.args.len() {
            return Err("too many arguments".to_owned());
        }
        Ok(value)
    }

    fn one(&mut self) -> bool {
        let value = !self.arg(0).is_empty();
        self.pos += 1;
        value
    }

    fn two(&mut self) -> Tested {
        let (first, second) = (self.arg(0), self.arg(1));
        self.pos += 2;
        if first == "!" {
            return Ok(second.is_empty());
        }
        unary_test(self.shell, first, second)
            .ok_or_else(|| format!("{first}: unary operator expected"))
    }

    fn three(&mut self) -> Tested {
        let (a, op, b) = (self.arg(0), self.arg(1), self.arg(2));
        if is_binary(op) {
            self.pos += 3;
            return binary(a, op, b);
        }
        match (a, op, b) {
            (_, "-a", _) => {
                self.pos += 3;
                Ok(!a.is_empty() && !b.is_empty())
            }
            (_, "-o", _) => {
                self.pos += 3;
                Ok(!a.is_empty() || !b.is_empty())
            }
            ("!", ..) => {
                self.pos += 1;
                Ok(!self.two()?)
            }
            ("(", _, ")") => {
                self.pos += 3;
                Ok(!op.is_empty())
            }
            _ => Err(format!("{op}: binary operator expected")),
        }
    }

    fn or(&mut self) -> Tested {
        let mut value = self.and()?;
        while self.arg(0) == "-o" && self.left() > 0 {
            self.pos += 1;
            value = self.and()? || value;
        }
        Ok(value)
    }

    fn and(&mut self) -> Tested {
        let mut value = self.term()?;
        while self.arg(0) == "-a" && self.left() > 0 {
            self.pos += 1;
            value = self.term()? && value;
        }
        Ok(value)
    }

    fn term(&mut self) -> Tested {
        if self.left() == 0 {
            return Err("argument expected".to_owned());
        }
        let first = self.arg(0);
        if first == "!" {
            self.pos += 1;
            return Ok(!self.term()?);
        }
        if first == "(" {
            self.pos += 1;
            let value = self.or()?;
            return match self.args.get(self.pos) {
                Some(&")") => {
                    self.pos += 1;
                    Ok(value)
                }
                Some(other) => Err(format!("`)' expected, found {other}")),
                None => Err("`)' expected".to_owned()),
            };
        }
        if self.left() >= 3 && is_binary(self.arg(1)) {
            let (op, b) = (self.arg(1), self.arg(2));
            self.pos += 3;
            return binary(first, op, b);
        }
        if self.left() >= 2
            && let Some(value) = unary_test(self.shell, first, self.arg(1))
        {
            self.pos += 2;
            return Ok(value);
        }
        self.pos += 1;
        Ok(!first.is_empty())
    }
}

fn is_binary(op: &str) -> bool {
    matches!(op, "=" | "==" | "!=" | "<" | ">" | "-nt" | "-ot" | "-ef")
        || integer_operator(op).is_some()
}

fn binary(a: &str, op: &str, b: &str) -> Tested {
    Ok(match op {
        "=" | "==" => a == b,
        "!=" => a != b,
        "<" => a < b,
        ">" => a > b,
        _ if let Some(cmp) = integer_operator(op) => cmp(test_integer(a)?, test_integer(b)?),
        _ => file_compare(a, op, b).unwrap_or(false),
    })
}

/// `s` as `test` reads a number: decimal, with an optional sign and blanks
/// around it, and in range.
fn test_integer(s: &str) -> Result<i64, String> {
    let t = s.trim_matches([' ', '\t', '\n']);
    let digits = t.strip_prefix(['+', '-']).unwrap_or(t);
    if !digits.is_empty()
        && digits.bytes().all(|b| b.is_ascii_digit())
        && let Ok(n) = t.parse()
    {
        return Ok(n);
    }
    Err(format!("{s}: integer expression expected"))
}

/// The comparison `-eq`, `-ne`, `-lt`, `-le`, `-gt` or `-ge` stands for.
pub fn integer_operator(op: &str) -> Option<fn(i64, i64) -> bool> {
    Some(match op {
        "-eq" => |a, b| a == b,
        "-ne" => |a, b| a != b,
        "-lt" => |a, b| a < b,
        "-le" => |a, b| a <= b,
        "-gt" => |a, b| a > b,
        "-ge" => |a, b| a >= b,
        _ => return None,
    })
}

/// A unary test, `-f path` and the like, if `op` names one.
pub fn unary_test(shell: &mut Shell, op: &str, operand: &str) -> Option<bool> {
    Some(match op {
        "-z" => operand.is_empty(),
        "-n" => !operand.is_empty(),
        "-t" => operand.parse::<RawFd>().is_ok_and(fd_is_tty),
        "-v" => shell.is_variable_set(operand),
        "-o" => super::env::option_is_on(shell, operand),
        _ => file_test(op, operand)?,
    })
}

/// A test on the file at `path`, if `op` names one.
fn file_test(op: &str, path: &str) -> Option<bool> {
    let p = &*crate::bytes::path(path);
    let meta = || std::fs::metadata(p);
    Some(match op {
        "-e" | "-a" => p.exists(),
        "-f" => p.is_file(),
        "-d" => p.is_dir(),
        "-L" | "-h" => p
            .symlink_metadata()
            .is_ok_and(|m| m.file_type().is_symlink()),
        "-r" => rustix::fs::access(p, Access::READ_OK).is_ok(),
        "-w" => rustix::fs::access(p, Access::WRITE_OK).is_ok(),
        "-x" => rustix::fs::access(p, Access::EXEC_OK).is_ok(),
        "-s" => meta().is_ok_and(|m| m.size() > 0),
        "-b" => meta().is_ok_and(|m| m.file_type().is_block_device()),
        "-c" => meta().is_ok_and(|m| m.file_type().is_char_device()),
        "-p" => meta().is_ok_and(|m| m.file_type().is_fifo()),
        "-S" => meta().is_ok_and(|m| m.file_type().is_socket()),
        "-u" => meta().is_ok_and(|m| m.mode() & 0o4000 != 0),
        "-g" => meta().is_ok_and(|m| m.mode() & 0o2000 != 0),
        "-k" => meta().is_ok_and(|m| m.mode() & 0o1000 != 0),
        "-O" => meta().is_ok_and(|m| m.uid() == rustix::process::geteuid().as_raw()),
        "-G" => meta().is_ok_and(|m| m.gid() == rustix::process::getegid().as_raw()),
        "-N" => meta().is_ok_and(|m| (m.mtime(), m.mtime_nsec()) > (m.atime(), m.atime_nsec())),
        _ => return None,
    })
}

/// `a -nt b`, `a -ot b` or `a -ef b`, if `op` is one of those.
pub fn file_compare(a: &str, op: &str, b: &str) -> Option<bool> {
    let modified = |p: &str| {
        std::fs::metadata(crate::bytes::path(p))
            .and_then(|m| m.modified())
            .ok()
    };
    Some(match op {
        // A file that exists is newer than one that does not.
        "-nt" => match (modified(a), modified(b)) {
            (Some(x), Some(y)) => x > y,
            (x, y) => x.is_some() && y.is_none(),
        },
        "-ot" => match (modified(a), modified(b)) {
            (Some(x), Some(y)) => x < y,
            (x, y) => x.is_none() && y.is_some(),
        },
        "-ef" => match (
            std::fs::metadata(crate::bytes::path(a)),
            std::fs::metadata(crate::bytes::path(b)),
        ) {
            (Ok(x), Ok(y)) => x.dev() == y.dev() && x.ino() == y.ino(),
            _ => false,
        },
        _ => return None,
    })
}
