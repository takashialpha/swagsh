//! clap parsing for [`super::Builtin`]s, cut down to builtin shape: no
//! `--version` or `argv[0]`, one-line errors on the builtin's name, and a
//! leading `--help` showing its `help` page.
use anyhow::Result;
use clap::{Command, Parser, error::ErrorKind};

use super::Builtin;
use crate::errfmt::emit;
use crate::eval::Shell;
use crate::jobs::ExitStatus;

/// The parsed builtin, a request for its help page, or a usage error,
/// already printed, which gets status 2 rather than a failure's 1.
pub enum ParsedArgs<T> {
    Ok(T),
    Help,
    UsageError,
}

/// Runs any [`Builtin`] as a `BuiltinFn`, for the builtins table.
pub fn dispatch<B: Builtin>(shell: &mut Shell, args: &[&str]) -> Result<ExitStatus> {
    if let Some(b) = B::quick(args) {
        return b.run(shell);
    }
    match parse_args::<B>(args)? {
        ParsedArgs::Ok(b) => b.run(shell),
        ParsedArgs::Help => {
            let color = super::help::color(shell);
            shell.out(&<B as super::help::Help>::help().render(color))?;
            // bash's status for `--help`, which is no command run.
            Ok(ExitStatus(2))
        }
        ParsedArgs::UsageError => Err(super::BuiltinFailed(ExitStatus(2)).into()),
    }
}

/// Whether no argument could be a flag, so clap would take them all as
/// operands.
pub(super) fn no_flags(args: &[&str]) -> bool {
    !args.iter().any(|a| a.starts_with('-'))
}

/// Whether the first argument, if any, is an operand: for a builtin whose
/// operands run to the end (`trailing_var_arg`), clap looks for no flags
/// after it.
pub(super) fn operand_first(args: &[&str]) -> bool {
    args.first().is_none_or(|a| !a.starts_with('-'))
}

/// Builds a builtin that takes one optional number (`return 3`, `shift`)
/// with `make`, when that is all `args` holds.
pub(super) fn lone_number<N: std::str::FromStr, T>(
    args: &[&str],
    make: impl FnOnce(Option<N>) -> Option<T>,
) -> Option<T> {
    match args {
        [] => make(None),
        [n] => make(Some(n.parse().ok()?)),
        _ => None,
    }
}

/// `args` as owned strings, for a builtin's operand list.
pub(super) fn owned(args: &[&str]) -> Vec<String> {
    args.iter().map(|&a| a.to_owned()).collect()
}

pub(super) fn command_for<T: Parser>() -> Command {
    T::command()
        .no_binary_name(true)
        .disable_version_flag(true)
        .disable_help_flag(true)
        .styles(super::help::STYLES)
}

/// Whether `args` ask for the help page: `--help` first, as in bash. Not
/// later, where it is an operand (`getopts h opt --help`), and not `-h`.
fn asks_for_help(args: &[&str]) -> bool {
    args.first() == Some(&"--help")
}

/// Parses `args` as `T`, naming `T` in errors.
pub fn parse_args<T: Parser>(args: &[&str]) -> Result<ParsedArgs<T>> {
    if asks_for_help(args) {
        return Ok(ParsedArgs::Help);
    }
    let cmd = command_for::<T>();
    let name = cmd.get_name().to_owned();
    match cmd.try_get_matches_from(args) {
        Ok(matches) => Ok(ParsedArgs::Ok(T::from_arg_matches(&matches)?)),
        Err(e)
            if matches!(
                e.kind(),
                ErrorKind::DisplayHelp | ErrorKind::DisplayHelpOnMissingArgumentOrSubcommand
            ) =>
        {
            Ok(ParsedArgs::Help)
        }
        Err(e) => {
            let rendered = e.render().to_string();
            let first_line = rendered
                .lines()
                .next()
                .unwrap_or(&rendered)
                .trim_start_matches("error: ");
            emit(format!("{name}: {first_line}"));
            Ok(ParsedArgs::UsageError)
        }
    }
}
