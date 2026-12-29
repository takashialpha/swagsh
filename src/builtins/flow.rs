//! `:`, `true`, `false`, and `break`/`continue`/`return`/`exit`, which
//! unwind through `run_command`'s error channel.

use anyhow::{Error, Result};
use clap::Parser;

use crate::errfmt::emit;
use crate::eval::{LoopSignal, ReturnSignal, Shell};
use crate::jobs::ExitStatus;

use super::Builtin;
use super::cli::lone_number;
use super::help::{Example, HandParsed, Help, HelpPage};

// `:`/`true`/`false` ignore every argument, `--help` included (`false
// --help` must still fail), so they are not clap builtins.

pub struct Colon;

impl Help for Colon {
    fn help() -> HelpPage {
        HelpPage::manual(
            "Do nothing, successfully",
            ": [ARG...]",
            &[],
            &[Example {
                command: ": \"${dir:=/tmp}\"",
                meaning: "Set dir to /tmp unless it is set already",
            }],
            &["Its arguments are still expanded, which is what makes it useful."],
        )
    }
}

impl HandParsed for Colon {
    const HELP_FLAG: bool = false;

    fn run(_: &mut Shell, _: &[&str]) -> Result<ExitStatus> {
        Ok(ExitStatus::SUCCESS)
    }
}

pub struct True;

impl Help for True {
    fn help() -> HelpPage {
        HelpPage::manual("Do nothing, successfully", "true", &[], &[], &[])
    }
}

impl HandParsed for True {
    const HELP_FLAG: bool = false;

    fn run(_: &mut Shell, _: &[&str]) -> Result<ExitStatus> {
        Ok(ExitStatus::SUCCESS)
    }
}

pub struct False;

impl Help for False {
    fn help() -> HelpPage {
        HelpPage::manual("Do nothing, unsuccessfully", "false", &[], &[], &[])
    }
}

impl HandParsed for False {
    const HELP_FLAG: bool = false;

    fn run(_: &mut Shell, _: &[&str]) -> Result<ExitStatus> {
        Ok(ExitStatus::FAILURE)
    }
}

/// Outside a loop, `break`/`continue` only warn, with status 0.
fn not_in_loop(name: &str) -> ExitStatus {
    emit(format!(
        "{name}: only meaningful in a 'for', 'while', or 'until' loop"
    ));
    ExitStatus::SUCCESS
}

/// `N` must be a positive integer; a bad one is a usage error (bash still
/// unwinds one level).
#[derive(Parser)]
#[command(
    name = "break",
    about = "Exit from an enclosing for, while, or until loop",
    long_about = None,
    allow_negative_numbers = true
)]
pub struct BreakBuiltin {
    /// How many enclosing loops to leave (1 when left out)
    #[arg(value_parser = clap::value_parser!(u32).range(1..))]
    level: Option<u32>,
}

impl Builtin for BreakBuiltin {
    fn run(self, shell: &mut Shell) -> Result<ExitStatus> {
        if shell.loop_depth == 0 {
            return Ok(not_in_loop("break"));
        }
        let n = self.level.unwrap_or(1).min(shell.loop_depth);
        Err(Error::new(LoopSignal::Break(n)))
    }

    fn quick(args: &[&str]) -> Option<Self> {
        lone_number(args, |level: Option<u32>| {
            (level != Some(0)).then_some(Self { level })
        })
    }
}

#[derive(Parser)]
#[command(
    name = "continue",
    about = "Resume the next iteration of an enclosing for, while, or until loop",
    allow_negative_numbers = true
)]
pub struct ContinueBuiltin {
    /// Which enclosing loop to continue (1, the innermost, when left out)
    #[arg(value_parser = clap::value_parser!(u32).range(1..))]
    level: Option<u32>,
}

impl Builtin for ContinueBuiltin {
    fn run(self, shell: &mut Shell) -> Result<ExitStatus> {
        if shell.loop_depth == 0 {
            return Ok(not_in_loop("continue"));
        }
        let n = self.level.unwrap_or(1).min(shell.loop_depth);
        Err(Error::new(LoopSignal::Continue(n)))
    }

    fn quick(args: &[&str]) -> Option<Self> {
        lone_number(args, |level: Option<u32>| {
            (level != Some(0)).then_some(Self { level })
        })
    }
}

#[derive(Parser)]
#[command(
    name = "return",
    about = "Return from a shell function or sourced script",
    allow_negative_numbers = true
)]
pub struct ReturnBuiltin {
    /// The exit status ($? when left out)
    code: Option<i32>,
}

impl Builtin for ReturnBuiltin {
    fn run(self, shell: &mut Shell) -> Result<ExitStatus> {
        if !shell.env.in_function() && shell.sourcing == 0 {
            emit("return: can only `return' from a function or sourced script".to_owned());
            return Ok(ExitStatus(2));
        }
        let code = self.code.map_or(shell.last_status.0, |c| c.rem_euclid(256));
        Err(Error::new(ReturnSignal(code)))
    }

    fn quick(args: &[&str]) -> Option<Self> {
        lone_number(args, |code| Some(Self { code }))
    }
}

#[derive(Parser)]
#[command(name = "exit", about = "Exit the shell", allow_negative_numbers = true)]
pub struct ExitBuiltin {
    /// The exit status ($? when left out)
    code: Option<i32>,
}

impl Builtin for ExitBuiltin {
    fn run(self, shell: &mut Shell) -> Result<ExitStatus> {
        let code = self.code.unwrap_or(shell.last_status.0);
        // The REPL catches this to save history before exiting.
        if shell.interactive {
            return Err(Error::new(ExitRequest(code)));
        }
        shell.exit(code);
    }

    fn quick(args: &[&str]) -> Option<Self> {
        lone_number(args, |code| Some(Self { code }))
    }
}

/// `exit` in an interactive shell, unwinding to the REPL.
#[derive(Debug)]
pub struct ExitRequest(pub i32);

impl std::fmt::Display for ExitRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "exit {}", self.0)
    }
}

impl std::error::Error for ExitRequest {}

#[derive(Parser)]
#[command(name = "caller", about = "Print where the running function was called")]
pub struct CallerBuiltin {
    /// How many calls further up to look (0 for this one), naming the
    /// calling function too
    up: Option<usize>,
}

impl Builtin for CallerBuiltin {
    fn run(self, shell: &mut Shell) -> Result<ExitStatus> {
        let Some(call) = shell.call_site(self.up) else {
            return Ok(ExitStatus::FAILURE);
        };
        shell.outln(&call)?;
        Ok(ExitStatus::SUCCESS)
    }
}

/// `builtin NAME [ARG...]`: runs the builtin NAME even when a function of
/// the same name would otherwise be found first.
pub struct BuiltinCmd;

impl Help for BuiltinCmd {
    fn help() -> HelpPage {
        HelpPage::manual(
            "Run a builtin, even where a function has its name",
            "builtin NAME [ARG...]",
            &[],
            &[Example {
                command: "cd() { builtin cd \"$@\" && ls; }",
                meaning: "A cd that lists the new directory",
            }],
            &[],
        )
    }
}

impl HandParsed for BuiltinCmd {
    fn run(shell: &mut Shell, args: &[&str]) -> Result<ExitStatus> {
        builtin_builtin(shell, args)
    }
}

fn builtin_builtin(shell: &mut Shell, args: &[&str]) -> Result<ExitStatus> {
    let Some((&name, rest)) = args.split_first() else {
        return Ok(ExitStatus::SUCCESS);
    };
    match crate::builtins::lookup_builtin(name) {
        Some(f) if name != "exec" => f(shell, rest),
        Some(_) => Err(anyhow::anyhow!("builtin: exec: run it directly")),
        None => Err(anyhow::anyhow!("builtin: {name}: not a shell builtin")),
    }
}

/// `let EXPR...`: evaluates each argument as `$(( ))` would, succeeding when
/// the last one is non-zero.
pub struct Let;

impl Help for Let {
    fn help() -> HelpPage {
        HelpPage::manual(
            "Evaluate arithmetic expressions",
            "let EXPRESSION...",
            &[],
            &[Example {
                command: "let 'n = n * 2' i++",
                meaning: "Double n, and add one to i",
            }],
            &[
                "Succeeds when the last expression is not zero.",
                "Each argument is one expression; quote one that has spaces.",
            ],
        )
    }
}

impl HandParsed for Let {
    fn run(shell: &mut Shell, args: &[&str]) -> Result<ExitStatus> {
        builtin_let(shell, args)
    }
}

fn builtin_let(shell: &mut Shell, args: &[&str]) -> Result<ExitStatus> {
    if args.is_empty() {
        anyhow::bail!("let: expression expected");
    }
    let mut last = 0;
    for expr in args {
        last =
            crate::expand::eval_arith_with(expr, shell).map_err(|e| anyhow::anyhow!("let: {e}"))?;
    }
    Ok(if last == 0 {
        ExitStatus::FAILURE
    } else {
        ExitStatus::SUCCESS
    })
}
