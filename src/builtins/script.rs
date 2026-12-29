//! `eval`, `exec` and `source`/`.`: the builtins that run new code.

use anyhow::{Result, bail};
use clap::Parser;

use crate::errfmt::strerror;
use crate::eval::Shell;
use crate::jobs::ExitStatus;

use super::Builtin;
use super::cli::{no_flags, operand_first, owned};
use super::help::{Example, Help, HelpPage};

/// `eval` takes no flags; clap is for `--help` and errors.
/// `trailing_var_arg` keeps a word like `-n` its own.
#[derive(Parser)]
#[command(
    name = "eval",
    about = "Execute arguments as a shell command",
    long_about = None,
    trailing_var_arg = true
)]
pub struct EvalBuiltin {
    /// Words joined with spaces and run as commands
    #[arg(allow_hyphen_values = true)]
    words: Vec<String>,
}

impl Builtin for EvalBuiltin {
    fn quick(args: &[&str]) -> Option<Self> {
        operand_first(args).then(|| Self { words: owned(args) })
    }

    fn run(self, shell: &mut Shell) -> Result<ExitStatus> {
        if self.words.is_empty() {
            return Ok(ExitStatus::SUCCESS);
        }
        let src = self.words.join(" ");
        shell.run_source(&src, "eval: ")
    }
}

/// `exec` is parsed by `Shell::run_exec_builtin` itself: without COMMAND its
/// redirects stay applied, which `dispatch` would undo.
#[derive(Parser)]
#[command(
    name = "exec",
    about = "Replace the shell with the given command",
    long_about = None,
    trailing_var_arg = true
)]
pub struct ExecBuiltin {
    /// Pass NAME as the zeroth argument to COMMAND
    #[arg(short = 'a')]
    pub name: Option<String>,
    /// Execute COMMAND with an empty environment
    #[arg(short = 'c')]
    pub clear_env: bool,
    /// Place a dash in the zeroth argument to COMMAND
    #[arg(short = 'l')]
    pub login: bool,
    // COMMAND and its arguments in one field: split in two, clap took the `-c`
    // of `exec -a x sh -c ...` for exec's own.
    /// The command to replace the shell with, and its arguments
    #[arg(allow_hyphen_values = true, value_name = "COMMAND")]
    pub command_and_args: Vec<String>,
}

/// `exec`'s help page, taken from [`ExecBuiltin`].
pub struct Exec;

impl Help for Exec {
    fn help() -> HelpPage {
        super::help::clap_page::<ExecBuiltin>(
            &[
                Example {
                    command: "exec >log.txt 2>&1",
                    meaning: "Send the rest of the script's output to log.txt",
                },
                Example {
                    command: "exec zsh",
                    meaning: "Replace this shell with zsh",
                },
            ],
            &["With only redirections, they apply to the shell from then on."],
        )
    }
}

/// In the table for lookup only: `run_builtin` handles `exec` itself.
pub fn builtin_exec_unreachable(_: &mut Shell, _: &[&str]) -> Result<ExitStatus> {
    bail!("internal error: exec builtin reached without being special-cased")
}

#[derive(Parser)]
#[command(
    name = "source",
    about = "Execute commands from a file in the current shell",
    trailing_var_arg = true
)]
pub struct SourceBuiltin {
    /// Search PATH (colon-separated) for FILENAME instead of $PATH
    #[arg(short = 'p')]
    path: Option<String>,
    /// The file to read commands from
    filename: String,
    /// Positional parameters for the file, while it runs
    #[arg(allow_hyphen_values = true)]
    arguments: Vec<String>,
}

/// Finds `filename` as `source` does: as it is with a `/`, else on
/// `search_path` (`-p`), or on `$PATH` and then, unless `set -o posix`, here.
fn resolve_source_path(filename: &str, search_path: Option<&str>, shell: &Shell) -> Option<String> {
    let here = search_path.is_none() && !shell.posix;
    if filename.contains('/') || (search_path.is_none() && !shell.shopt.sourcepath) {
        return Some(filename.to_owned());
    }
    let search_path = search_path
        .map(str::to_owned)
        .or_else(|| shell.env.get("PATH"))
        .unwrap_or_default();
    for dir in search_path.split(':') {
        // An empty entry is the current directory.
        let dir = if dir.is_empty() { "." } else { dir };
        let candidate = format!("{dir}/{filename}");
        if std::fs::metadata(crate::bytes::path(&candidate)).is_ok_and(|m| !m.is_dir()) {
            return Some(candidate);
        }
    }
    here.then(|| filename.to_owned())
}

impl Builtin for SourceBuiltin {
    fn quick(args: &[&str]) -> Option<Self> {
        let (filename, arguments) = args.split_first()?;
        no_flags(args).then(|| Self {
            path: None,
            filename: (*filename).to_owned(),
            arguments: owned(arguments),
        })
    }

    fn run(self, shell: &mut Shell) -> Result<ExitStatus> {
        let resolved = resolve_source_path(&self.filename, self.path.as_deref(), shell)
            .ok_or_else(|| anyhow::anyhow!("source: {}: file not found", self.filename))?;
        let src = std::fs::read(crate::bytes::path(&resolved))
            .map(crate::bytes::decode_owned)
            .map_err(|e| anyhow::anyhow!("source: {resolved}: {}", strerror(e)))?;

        // Arguments replace `$@` for this run only; with none, the caller's stay.
        let old_args = (!self.arguments.is_empty())
            .then(|| shell.env.replace_positional_args(self.arguments.clone()));
        shell.sources.push(std::rc::Rc::from(resolved.as_str()));
        shell.sourcing += 1;
        let result = shell.run_source(&src, &format!("source: {resolved}: "));
        shell.sourcing -= 1;
        shell.sources.pop();
        let result = crate::eval::catch_return(result);
        shell.run_trap(crate::eval::TRAP_RETURN);
        if let Some(old) = old_args {
            shell.env.set_positional_args(old);
        }
        result
    }
}
