//! `trap`: run a command when the shell receives a signal or exits.

use anyhow::{Result, anyhow, bail};
use rustix::process::Signal;

use super::help::{Example, HandParsed, Help, HelpPage};
use super::kill::{all_signals, signal_name_by_raw, signal_number_by_name};
use crate::errfmt::emit;
use crate::eval::Shell;
use crate::expand::shell_quote_always;
use crate::jobs::ExitStatus;
use crate::signal::{sig_interrupt_action, trap_action};
use crate::sys::{SigHandler, sigaction_raw};

/// `trap [-p] [-l] [ACTION CONDITION...]`.
///
/// Hand-parsed rather than through clap: POSIX gives the first operand two
/// meanings (an action, or with an unsigned integer first, a condition to
/// reset), and `-` as an action is an operand, not a flag.
///
pub struct Trap;

impl Help for Trap {
    fn help() -> HelpPage {
        HelpPage::manual(
            "Run a command when the shell gets a signal or exits",
            "trap [-lp] [[ACTION] CONDITION...]",
            &[
                ("-l", "List the signal names and numbers"),
                ("-p", "Print the traps set, as commands"),
            ],
            &[
                Example {
                    command: "trap 'rm -f \"$tmp\"' EXIT",
                    meaning: "Remove a temporary file however the script ends",
                },
                Example {
                    command: "trap '' INT",
                    meaning: "Ignore Ctrl-C",
                },
                Example {
                    command: "trap - INT",
                    meaning: "Handle Ctrl-C as usual again",
                },
            ],
            &[
                "A CONDITION is a signal (INT, SIGINT, 2), EXIT, ERR, DEBUG or RETURN.",
                "ERR runs after a failed command, DEBUG before each command.",
            ],
        )
    }
}

impl HandParsed for Trap {
    fn run(shell: &mut Shell, args: &[&str]) -> Result<ExitStatus> {
        builtin_trap(shell, args)
    }
}

fn builtin_trap(shell: &mut Shell, args: &[&str]) -> Result<ExitStatus> {
    let args = match args.first() {
        Some(&"--") => &args[1..],
        _ => args,
    };
    match args {
        [] | ["-p"] => return print_traps(shell, None),
        ["-p", conditions @ ..] => return print_traps(shell, Some(conditions)),
        ["-l"] => {
            for n in all_signals() {
                if let Some(name) = signal_name_by_raw(n) {
                    shell.outln(&format!("{n:2}) SIG{name}"))?;
                }
            }
            return Ok(ExitStatus::SUCCESS);
        }
        _ => {}
    }
    // A first operand that is an unsigned integer is itself a condition,
    // and every operand is reset.
    let (action, conditions) = if args[0].parse::<u32>().is_ok() {
        ("-", args)
    } else {
        (args[0], &args[1..])
    };
    if conditions.is_empty() {
        bail!("trap: usage: trap [-lp] [[ACTION] CONDITION ...]");
    }
    let mut status = ExitStatus::SUCCESS;
    for &condition in conditions {
        if let Err(e) = set_trap(shell, action, condition) {
            emit(e);
            status = ExitStatus::FAILURE;
        }
    }
    Ok(status)
}

fn set_trap(shell: &mut Shell, action: &str, condition: &str) -> Result<()> {
    let sig = parse_condition(condition)?;
    shell.parent_traps.clear();
    if sig <= 0 {
        if action == "-" {
            shell.traps.remove(&sig);
        } else {
            shell.traps.insert(sig, action.to_owned());
        }
        if sig == 0 {
            catch_fatal_signals(shell);
        }
        return Ok(());
    }
    if signal_name_by_raw(sig).is_none() {
        bail!("trap: {condition}: invalid signal specification");
    }
    if sig == Signal::KILL.as_raw() || sig == Signal::STOP.as_raw() {
        bail!("trap: {condition}: cannot be trapped");
    }
    if !shell.interactive && shell.was_ignored_on_entry(sig) {
        return Ok(());
    }
    let handler = match action {
        "-" => {
            shell.traps.remove(&sig);
            default_disposition(shell, sig)
        }
        "" => {
            shell.traps.insert(sig, String::new());
            SigHandler::Ignore
        }
        _ => {
            shell.traps.insert(sig, action.to_owned());
            trap_action()
        }
    };
    if sig == Signal::CHILD.as_raw() {
        crate::signal::set_chld_trapped(!action.is_empty() && action != "-");
    }
    // SAFETY: the shell is single-threaded, and every handler installed here
    // only stores to an atomic.
    unsafe { sigaction_raw(sig, handler) }.map_err(|e| anyhow!("trap: {condition}: {e}"))?;
    Ok(())
}

/// Gives `HUP`, `INT` and `TERM`, where no trap or inherited ignoring
/// decides them, the disposition [`default_disposition`] says, now that
/// the `EXIT` trap changed.
fn catch_fatal_signals(shell: &mut Shell) {
    for sig in [Signal::HUP, Signal::INT, Signal::TERM] {
        let sig = sig.as_raw();
        if shell.traps.contains_key(&sig) || shell.was_ignored_on_entry(sig) {
            continue;
        }
        let handler = default_disposition(shell, sig);
        // SAFETY: the shell is single-threaded, and the handler only stores
        // to an atomic.
        let _ = unsafe { sigaction_raw(sig, handler) };
    }
}

/// What the shell itself uses for `signal` when no trap is set: an
/// interactive shell catches `INT` and, like any job-control shell, ignores
/// the terminal stop signals. A script with an `EXIT` trap catches the
/// signals that would kill it, to run the trap first.
fn default_disposition(shell: &Shell, sig: i32) -> SigHandler {
    match Signal::from_named_raw(sig) {
        Some(Signal::INT) if shell.interactive => sig_interrupt_action(),
        Some(Signal::HUP) if shell.interactive => crate::signal::hangup_action(),
        Some(Signal::TERM | Signal::QUIT) if shell.interactive => SigHandler::Ignore,
        Some(Signal::HUP | Signal::INT | Signal::TERM)
            if !shell.interactive && shell.traps.get(&0).is_some_and(|a| !a.is_empty()) =>
        {
            crate::signal::fatal_action()
        }
        Some(Signal::TTOU | Signal::TTIN | Signal::TSTP) if shell.interactive || shell.monitor => {
            SigHandler::Ignore
        }
        _ => SigHandler::Default,
    }
}

/// `EXIT`/`0`, a signal name with or without `SIG`, or a signal number.
fn parse_condition(condition: &str) -> Result<i32> {
    if condition.eq_ignore_ascii_case("EXIT") {
        return Ok(0);
    }
    for (name, key) in PSEUDO {
        if condition.eq_ignore_ascii_case(name) {
            return Ok(*key);
        }
    }
    // Only a signal's own number: the pseudo-signals' keys are negative.
    if condition.bytes().all(|b| b.is_ascii_digit())
        && let Ok(n) = condition.parse::<i32>()
        && n <= 64
    {
        return Ok(n);
    }
    signal_number_by_name(condition)
        .ok_or_else(|| anyhow!("trap: {condition}: invalid signal specification"))
}

/// bash's conditions that are not signals, with the keys their actions are
/// kept under in `Shell::traps`.
const PSEUDO: &[(&str, i32)] = &[
    ("ERR", crate::eval::TRAP_ERR),
    ("DEBUG", crate::eval::TRAP_DEBUG),
    ("RETURN", crate::eval::TRAP_RETURN),
];

/// Prints traps as `trap` commands that would set them again: all of them,
/// or just `conditions`.
fn print_traps(shell: &mut Shell, conditions: Option<&[&str]>) -> Result<ExitStatus> {
    let wanted = conditions
        .map(|c| {
            c.iter()
                .map(|c| parse_condition(c))
                .collect::<Result<Vec<_>>>()
        })
        .transpose()?;
    let listed = if shell.parent_traps.is_empty() {
        &shell.traps
    } else {
        &shell.parent_traps
    };
    let traps: Vec<(i32, String)> = listed
        .iter()
        .filter(|(sig, _)| wanted.as_ref().is_none_or(|w| w.contains(sig)))
        .map(|(&sig, action)| (sig, action.clone()))
        .collect();
    for (sig, action) in traps {
        let name = if sig == 0 {
            "EXIT".to_owned()
        } else if let Some((name, _)) = PSEUDO.iter().find(|(_, key)| *key == sig) {
            (*name).to_owned()
        } else {
            // POSIX names signals without the `SIG`.
            let prefix = if shell.posix { "" } else { "SIG" };
            signal_name_by_raw(sig)
                .map_or_else(|| sig.to_string(), |name| format!("{prefix}{name}"))
        };
        shell.outln(&format!("trap -- {} {name}", shell_quote_always(&action)))?;
    }
    Ok(ExitStatus::SUCCESS)
}
