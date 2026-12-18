//! `getopts optstring name [arg ...]`: one option per call, POSIX-style.

use anyhow::Result;
use clap::Parser;

use crate::errfmt::emit;
use crate::eval::Shell;
use crate::jobs::ExitStatus;

use super::Builtin;
use super::cli::{operand_first, owned};

#[derive(Parser)]
#[command(
    name = "getopts",
    about = "Parse option arguments",
    trailing_var_arg = true
)]
pub struct GetoptsBuiltin {
    /// The option letters, each followed by `:` if it takes an argument
    #[arg(allow_hyphen_values = true)]
    optstring: String,
    /// The variable to put the option found in
    #[arg(allow_hyphen_values = true)]
    name: String,
    /// Parse these instead of the positional parameters, if given
    #[arg(allow_hyphen_values = true)]
    arg: Vec<String>,
}

/// Ends the options: `$OPTIND` to `next_optind`, `name` to `?`, and `OPTARG`
/// unset.
fn end_of_options(shell: &mut Shell, name: &str, next_optind: i64) -> ExitStatus {
    shell.env.set("OPTIND", next_optind.to_string());
    shell.getopts_state.optind = next_optind;
    shell.getopts_state.offset = 0;
    shell.env.set(name, "?");
    shell.env.unset_var("OPTARG");
    ExitStatus::FAILURE
}

impl Builtin for GetoptsBuiltin {
    fn quick(args: &[&str]) -> Option<Self> {
        let [optstring, name, arg @ ..] = args else {
            return None;
        };
        operand_first(args).then(|| Self {
            optstring: (*optstring).to_owned(),
            name: (*name).to_owned(),
            arg: owned(arg),
        })
    }

    fn run(self, shell: &mut Shell) -> Result<ExitStatus> {
        let status = self.step(shell);
        shell.getopts_state.optind_writes = shell.env.optind_writes();
        Ok(status)
    }
}

impl GetoptsBuiltin {
    /// One call's work; `run` then notes that `OPTIND` is as it left it.
    fn step(self, shell: &mut Shell) -> ExitStatus {
        let name = self.name.as_str();
        if !crate::expand::is_name(name) {
            emit(format!("getopts: `{name}': not a valid identifier"));
            return ExitStatus::FAILURE;
        }
        if shell.env.is_readonly(name) {
            emit(format!("{name}: readonly variable"));
            return ExitStatus(2);
        }
        let silent = self.optstring.starts_with(':');
        let spec = self.optstring.trim_start_matches(':');
        let report_errors = shell.env.get("OPTERR").as_deref() != Some("0");

        let arglist: Vec<String> = if self.arg.is_empty() {
            shell.env.positional_args().to_vec()
        } else {
            self.arg
        };

        let optind = shell
            .env
            .get("OPTIND")
            .and_then(|s| s.parse::<i64>().ok())
            .unwrap_or(1)
            .max(1);
        if shell.getopts_state.optind != optind
            || shell.getopts_state.optind_writes != shell.env.optind_writes()
        {
            shell.getopts_state.offset = 0;
        }
        let idx = usize::try_from(optind - 1).unwrap_or(0);
        let pos = shell.getopts_state.offset;

        let Some(word) = arglist.get(idx) else {
            return end_of_options(shell, name, optind);
        };

        if pos == 0 {
            if word == "--" {
                return end_of_options(shell, name, optind + 1);
            }
            if !word.starts_with('-') || word == "-" {
                return end_of_options(shell, name, optind);
            }
        }

        let chars: Vec<char> = word.chars().skip(1).collect();
        let Some(&opt) = chars.get(pos) else {
            return end_of_options(shell, name, optind);
        };
        let is_last_char = pos + 1 >= chars.len();
        let next_optind_same_word = if is_last_char { optind + 1 } else { optind };

        let Some(spec_idx) = spec.find(opt).filter(|_| opt != ':') else {
            shell.env.set("OPTIND", next_optind_same_word.to_string());
            shell.getopts_state.optind = next_optind_same_word;
            shell.getopts_state.offset = if is_last_char { 0 } else { pos + 1 };
            let message = format!("illegal option -- {opt}");
            return bad_option(
                shell,
                name,
                opt,
                silent.then_some('?'),
                report_errors.then_some(message),
            );
        };

        let takes_arg = spec.as_bytes().get(spec_idx + 1) == Some(&b':');
        if !takes_arg {
            shell.env.set("OPTIND", next_optind_same_word.to_string());
            shell.getopts_state.optind = next_optind_same_word;
            shell.getopts_state.offset = if is_last_char { 0 } else { pos + 1 };
            shell.env.set(name, opt.to_string());
            shell.env.unset_var("OPTARG");
            return ExitStatus::SUCCESS;
        }

        if !is_last_char {
            // `-oARG`: the rest of this word is the argument.
            let optarg: String = chars[pos + 1..].iter().collect();
            shell.env.set("OPTARG", optarg);
            shell.env.set("OPTIND", (optind + 1).to_string());
            shell.getopts_state.optind = optind + 1;
            shell.getopts_state.offset = 0;
            shell.env.set(name, opt.to_string());
            return ExitStatus::SUCCESS;
        }

        if let Some(argval) = arglist.get(idx + 1) {
            // `-o ARG`: the next word is the argument.
            shell.env.set("OPTARG", argval.clone());
            shell.env.set("OPTIND", (optind + 2).to_string());
            shell.getopts_state.optind = optind + 2;
            shell.getopts_state.offset = 0;
            shell.env.set(name, opt.to_string());
            return ExitStatus::SUCCESS;
        }

        // Required argument missing.
        shell.env.set("OPTIND", (optind + 1).to_string());
        shell.getopts_state.optind = optind + 1;
        shell.getopts_state.offset = 0;
        let message = format!("option requires an argument -- {opt}");
        bad_option(
            shell,
            name,
            opt,
            silent.then_some(':'),
            report_errors.then_some(message),
        )
    }
}

/// An option `getopts` cannot take. Silently (`:` leading the option
/// string), `name` is `silent_value` and `OPTARG` the option; otherwise
/// `name` is `?`, after `message` unless `OPTERR=0`.
fn bad_option(
    shell: &mut Shell,
    name: &str,
    opt: char,
    silent_value: Option<char>,
    message: Option<String>,
) -> ExitStatus {
    if let Some(value) = silent_value {
        shell.env.set(name, value.to_string());
        shell.env.set("OPTARG", opt.to_string());
    } else {
        if let Some(message) = message {
            emit(message);
        }
        shell.env.set(name, "?");
        shell.env.unset_var("OPTARG");
    }
    ExitStatus::SUCCESS
}
