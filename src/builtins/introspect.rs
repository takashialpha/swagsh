//! `type` and `command`, which share the lookup of what a name runs.

use anyhow::Result;
use clap::Parser;

use crate::env::Env;
use crate::errfmt::emit;
use crate::eval::Shell;
use crate::expand::shell_quote_always;
use crate::jobs::ExitStatus;

use super::Builtin;
use super::cli::{operand_first, owned};

enum Kind {
    Alias(String),
    Keyword,
    Builtin,
    Function,
    File(String),
}

fn classify(name: &str, shell: &Shell) -> Vec<Kind> {
    let env = &shell.env;
    let mut kinds = Vec::new();
    if let Some(value) = env.get_alias(name) {
        kinds.push(Kind::Alias(value));
    }
    if crate::unparse::RESERVED.contains(&name) {
        kinds.push(Kind::Keyword);
    }
    let builtin = crate::builtins::lookup_builtin(name).is_some();
    let special = builtin && shell.posix && crate::eval::is_special_builtin(name);
    if special {
        kinds.push(Kind::Builtin);
    }
    if env.get_function(name).is_some() {
        kinds.push(Kind::Function);
    }
    if builtin && !special {
        kinds.push(Kind::Builtin);
    }
    if let Some(path) = find_in_path(name, env) {
        kinds.push(Kind::File(path));
    }
    kinds
}

#[derive(Parser)]
#[command(name = "type", about = "Describe how each NAME would be resolved")]
pub struct TypeBuiltin {
    /// Print only the type: "alias", "keyword", "builtin", "function",
    /// "file" or nothing
    #[arg(short = 't')]
    type_only: bool,
    #[command(flatten)]
    paths: PathFlags,
    /// List every match for NAME, not just the first
    #[arg(short = 'a')]
    all: bool,
    /// The names to look up
    names: Vec<String>,
}

/// `type`'s flags that print only paths.
#[derive(clap::Args)]
struct PathFlags {
    /// Print only the file path a NAME would exec to (silent otherwise)
    #[arg(short = 'p')]
    path_only: bool,
    /// Search `$PATH` for each NAME, even one that is a builtin or function
    #[arg(short = 'P')]
    force_path: bool,
}

impl Builtin for TypeBuiltin {
    fn run(self, shell: &mut Shell) -> Result<ExitStatus> {
        let mut status = ExitStatus::SUCCESS;
        for name in &self.names {
            let mut kinds = classify(name, shell);
            if self.paths.force_path {
                kinds.retain(|kind| matches!(kind, Kind::File(_)));
            }
            if kinds.is_empty() {
                if !self.paths.path_only && !self.paths.force_path && !self.type_only {
                    emit(format!("type: {name}: not found"));
                }
                status = ExitStatus::FAILURE;
                continue;
            }
            if !self.all {
                kinds.truncate(1);
            }
            for kind in kinds {
                match kind {
                    Kind::Alias(_) | Kind::Keyword | Kind::Builtin | Kind::Function
                        if self.paths.path_only => {}
                    Kind::Alias(_) if self.type_only => shell.outln("alias")?,
                    Kind::Alias(value) => shell.outln(&aliased(name, &value))?,
                    Kind::Keyword if self.type_only => shell.outln("keyword")?,
                    Kind::Keyword => shell.outln(&format!("{name} is a shell keyword"))?,
                    Kind::Builtin if self.type_only => {
                        shell.outln("builtin")?;
                    }
                    Kind::Builtin => {
                        shell.outln(&format!("{name} is a shell builtin"))?;
                    }
                    Kind::Function if self.type_only => {
                        shell.outln("function")?;
                    }
                    Kind::Function => {
                        shell.outln(&format!("{name} is a function"))?;
                    }
                    Kind::File(_) if self.type_only => shell.outln("file")?,
                    Kind::File(path) if self.paths.path_only || self.paths.force_path => {
                        shell.outln(&path)?;
                    }
                    Kind::File(path) => {
                        shell.outln(&format!("{name} is {path}"))?;
                    }
                }
            }
        }
        Ok(status)
    }
}

#[derive(Parser)]
#[command(
    name = "command",
    about = "Run COMMAND, bypassing shell function lookup",
    trailing_var_arg = true
)]
pub struct CommandBuiltin {
    /// Search a default PATH guaranteed to find the standard utilities
    #[arg(short = 'p')]
    default_path: bool,
    /// Print the word that would invoke COMMAND, instead of running it
    #[arg(short = 'v')]
    print_word: bool,
    /// Print a fuller description of what would invoke COMMAND
    #[arg(short = 'V')]
    print_verbose: bool,
    // One field, as for `exec`: `command grep -v x` passes `-v` to grep.
    /// The command to run or describe, and its arguments
    #[arg(allow_hyphen_values = true, value_name = "COMMAND")]
    command_and_args: Vec<String>,
}

impl Builtin for CommandBuiltin {
    fn quick(args: &[&str]) -> Option<Self> {
        (!args.is_empty() && operand_first(args)).then(|| Self {
            default_path: false,
            print_word: false,
            print_verbose: false,
            command_and_args: owned(args),
        })
    }

    fn run(self, shell: &mut Shell) -> Result<ExitStatus> {
        let Some((name, rest)) = self.command_and_args.split_first() else {
            return Ok(ExitStatus::SUCCESS);
        };

        let describe = self.print_word || self.print_verbose;
        // `command` skips functions, not builtins.
        if !describe && let Some(f) = crate::builtins::lookup_builtin(name) {
            let arg_refs: Vec<&str> = rest.iter().map(String::as_str).collect();
            return f(shell, &arg_refs);
        }

        let old_path = self.default_path.then(|| {
            let old = shell.env.get("PATH");
            shell.env.set("PATH", crate::sys::standard_path());
            old
        });
        let result = if describe {
            // As in bash, found if any is.
            let mut found = false;
            let mut result = Ok(());
            for name in &self.command_and_args {
                match describe_command(shell, name, self.print_verbose) {
                    Ok(one) => found |= one,
                    Err(e) => {
                        result = Err(e);
                        break;
                    }
                }
            }
            result.map(|()| {
                if found {
                    ExitStatus::SUCCESS
                } else {
                    ExitStatus::FAILURE
                }
            })
        } else {
            let empty_sc = crate::ast::SimpleCmd {
                words: Vec::new(),
                redirects: Vec::new(),
                line: 0,
            };
            shell.run_external(&empty_sc, &self.command_and_args, &[])
        };
        if let Some(old) = old_path {
            match old {
                Some(p) => shell.env.set("PATH", p),
                None => shell.env.unset_var("PATH"),
            }
        }
        result
    }
}

/// `command -v`/`-V` of one name: its first match only; `-v` prints a bare
/// word. Whether there was one.
fn describe_command(shell: &mut Shell, name: &str, verbose: bool) -> Result<bool> {
    let Some(kind) = classify(name, shell).into_iter().next() else {
        if verbose {
            emit(format!("command: {name}: not found"));
        }
        return Ok(false);
    };
    if verbose {
        match kind {
            Kind::Alias(value) => shell.outln(&aliased(name, &value))?,
            Kind::Keyword => shell.outln(&format!("{name} is a shell keyword"))?,
            Kind::Builtin => shell.outln(&format!("{name} is a shell builtin"))?,
            Kind::Function => shell.outln(&format!("{name} is a function"))?,
            Kind::File(path) => shell.outln(&format!("{name} is {path}"))?,
        }
    } else {
        match kind {
            Kind::Alias(value) => {
                shell.outln(&format!("alias {name}={}", shell_quote_always(&value)))?;
            }
            Kind::Keyword | Kind::Builtin | Kind::Function => shell.outln(name)?,
            Kind::File(path) => shell.outln(&path)?,
        }
    }
    Ok(true)
}

fn aliased(name: &str, value: &str) -> String {
    format!("{name} is aliased to `{value}'")
}

/// The program `name` runs: itself if it has a `/`, else the first on
/// `$PATH`, where an empty entry is the current directory. Only an
/// executable regular file counts, as for running it.
fn find_in_path(name: &str, env: &Env) -> Option<String> {
    if name.contains('/') {
        return is_executable_file(name).then(|| name.to_owned());
    }
    env.get("PATH")
        .unwrap_or_default()
        .split(':')
        .map(|dir| {
            if dir.is_empty() {
                format!("./{name}")
            } else {
                format!("{dir}/{name}")
            }
        })
        .find(|full| is_executable_file(full))
}

fn is_executable_file(path: &str) -> bool {
    use std::os::unix::fs::PermissionsExt as _;
    std::fs::metadata(crate::bytes::path(path))
        .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}

#[derive(Parser)]
#[command(name = "hash", about = "Remember or report where commands are found")]
pub struct HashBuiltin {
    /// Forget every remembered location
    #[arg(short = 'r')]
    reset: bool,
    /// The commands to look up and remember
    names: Vec<String>,
}

impl Builtin for HashBuiltin {
    fn run(self, shell: &mut Shell) -> Result<ExitStatus> {
        if self.reset {
            shell.env.clear_command_hash();
        }
        if self.names.is_empty() {
            if !self.reset {
                for (_, path) in shell.env.hashed_commands() {
                    shell.outln(&path)?;
                }
            }
            return Ok(ExitStatus::SUCCESS);
        }
        let mut status = ExitStatus::SUCCESS;
        for name in &self.names {
            if crate::builtins::lookup_builtin(name).is_some()
                || shell.env.get_function(name).is_some()
            {
                continue;
            }
            if shell.find_command(name).is_none() {
                emit(format!("hash: {name}: not found"));
                status = ExitStatus::FAILURE;
            }
        }
        Ok(status)
    }
}
