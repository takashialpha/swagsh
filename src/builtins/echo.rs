// `echo` is not clap: a `-` word that is not an `n`/`e`/`E` cluster is
// output (`echo -x`), and `--` is not special (`echo -- a`).

use anyhow::Result;

use crate::eval::Shell;
use crate::expand::unescape;
use crate::jobs::ExitStatus;

use super::help::{Example, HandParsed, Help, HelpPage};

/// Whether `arg` is an option cluster: `-` and then only `n`, `e` and `E`
/// (`-nne`, not `-x` or `-en3`). The first word that is not ends the options.
fn is_echo_option(arg: &str) -> bool {
    arg.len() > 1 && arg.starts_with('-') && arg[1..].chars().all(|c| matches!(c, 'n' | 'e' | 'E'))
}

pub struct Echo;

impl Help for Echo {
    fn help() -> HelpPage {
        HelpPage::manual(
            "Write the arguments to standard output",
            "echo [-neE] [ARG...]",
            &[
                ("-n", "Don't end with a newline"),
                (
                    "-e",
                    "Expand backslash escapes (\\n, \\t, \\\\, \\0NNN, \\xHH, ...)",
                ),
                ("-E", "Don't expand them (the default)"),
            ],
            &[Example {
                command: "echo -e 'a\\tb'",
                meaning: "Print a and b with a tab between",
            }],
            &[
                "With -e, `\\c` ends the output there, without the newline.",
                "For anything portable, or starting with `-`, use printf.",
            ],
        )
    }
}

impl HandParsed for Echo {
    const HELP_FLAG: bool = false;

    fn run(shell: &mut Shell, args: &[&str]) -> Result<ExitStatus> {
        echo(shell, args)
    }
}

fn echo(shell: &mut Shell, args: &[&str]) -> Result<ExitStatus> {
    let mut interpret_escapes = shell.shopt.xpg_echo;
    let mut no_newline = false;
    let mut start = 0;
    for arg in args {
        if !is_echo_option(arg) {
            break;
        }
        // `is_echo_option` above only admits `n`/`e`/`E` characters here, so
        // anything that isn't `n`/`e` is `E`.
        for c in arg[1..].chars() {
            if c == 'n' {
                no_newline = true;
            } else {
                interpret_escapes = c == 'e';
            }
        }
        start += 1;
    }
    let output = args[start..].join(" ");
    let (mut output, stopped_early) = if interpret_escapes {
        unescape(&output)
    } else {
        (crate::bytes::encode(&output).into_owned(), false)
    };
    if !no_newline && !stopped_early {
        output.push(b'\n');
    }
    shell.out_bytes(&output)?;
    Ok(ExitStatus::SUCCESS)
}
