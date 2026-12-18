use anyhow::Result;
use clap::Parser;

use crate::errfmt::emit;
use crate::eval::Shell;
use crate::expand::shell_quote_always;
use crate::jobs::ExitStatus;

use super::Builtin;

#[derive(Parser)]
#[command(name = "alias", about = "Define or print aliases")]
pub struct AliasBuiltin {
    /// Print every alias, before handling any NAME
    #[arg(short = 'p')]
    print: bool,
    /// NAME=VALUE to define, or a bare NAME to print its current definition
    names: Vec<String>,
}

impl Builtin for AliasBuiltin {
    fn run(self, shell: &mut Shell) -> Result<ExitStatus> {
        if self.names.is_empty() || self.print {
            let mut pairs: Vec<(String, String)> = shell
                .env
                .all_aliases()
                .map(|(k, v)| (k.to_owned(), v.to_owned()))
                .collect();
            pairs.sort();
            for (k, v) in pairs {
                shell.outln(&format!("alias {k}={}", shell_quote_always(&v)))?;
            }
        }
        // Every NAME is tried, so each missing one is reported.
        let mut status = ExitStatus::SUCCESS;
        for arg in &self.names {
            if let Some((k, v)) = arg.split_once('=').filter(|(k, _)| !k.is_empty()) {
                if k.contains(|c: char| c.is_whitespace() || "/$`\\'\";|&()<>=".contains(c)) {
                    emit(format!("alias: `{k}': invalid alias name"));
                    status = ExitStatus::FAILURE;
                } else {
                    shell.env.set_alias(k.to_owned(), v.to_owned());
                }
            } else if let Some(v) = shell.env.get_alias(arg) {
                shell.outln(&format!("alias {arg}={}", shell_quote_always(&v)))?;
            } else {
                emit(format!("alias: {arg}: not found"));
                status = ExitStatus::FAILURE;
            }
        }
        Ok(status)
    }
}

#[derive(Parser)]
#[command(name = "unalias", about = "Remove aliases")]
pub struct UnaliasBuiltin {
    /// Remove every alias
    #[arg(short = 'a')]
    all: bool,
    /// The aliases to remove
    names: Vec<String>,
}

impl Builtin for UnaliasBuiltin {
    fn run(self, shell: &mut Shell) -> Result<ExitStatus> {
        if self.all {
            shell.env.clear_aliases();
            return Ok(ExitStatus::SUCCESS);
        }
        let mut status = ExitStatus::SUCCESS;
        for name in &self.names {
            if !shell.env.remove_alias(name) {
                emit(format!("unalias: {name}: not found"));
                status = ExitStatus::FAILURE;
            }
        }
        Ok(status)
    }
}
