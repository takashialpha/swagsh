use std::io::IsTerminal;

use anyhow::Result;
use clap::Parser as _;

use swagsh::cli::{Cli, split_set_options};
use swagsh::env::Env;
use swagsh::errfmt::{emit, strerror};
use swagsh::eval::{Shell, SyntaxError};
use swagsh::expand::shell_quote_always;
use swagsh::{parser, repl, signal, stdin_script};

fn main() -> Result<()> {
    swagsh::mark_stack_start();
    signal::reset_sigpipe();
    let mut process_args = std::env::args_os().map(|a| a.to_string_lossy().into_owned());
    let argv0 = process_args.next().unwrap_or_default();
    let (cli_args, set_options) = split_set_options(process_args);
    let cli = Cli::parse_from(std::iter::once(argv0.clone()).chain(cli_args));

    let (script, mut args) = cli.split_positionals();
    let dollar_zero = match (&cli.command, &script) {
        (Some(_), _) if !args.is_empty() => Some(args.remove(0)),
        (None, Some(path)) => Some(path.display().to_string()),
        _ => None,
    };

    let mut env = Env::from_process();
    if !args.is_empty() {
        env.set_positional_args(args);
    }

    if env.get("HOSTNAME").is_none_or(|h| h.is_empty())
        && let Ok(name) = std::fs::read_to_string("/etc/hostname")
    {
        let name = name.trim().to_owned();
        if !name.is_empty() {
            env.set("HOSTNAME", name);
        }
    }

    // For scripts to tell they run in swagsh; not exported.
    env.set("SWAGSH_VERSION", env!("CARGO_PKG_VERSION"));

    if env.get("SHELL").is_none_or(|s| s.is_empty())
        && let Ok(exe) = std::env::current_exe()
    {
        env.export("SHELL", exe.to_string_lossy());
    }

    if let Some(cmd) = &cli.command {
        let mut shell = Shell::new(env, false);
        shell.arg0 = dollar_zero.unwrap_or(shell.arg0);
        shell.command_string = Some(cmd.clone());
        apply_set_options(&mut shell, &set_options);
        return run_and_exit(&mut shell, cmd, &cli);
    }

    if let Some(path) = &script {
        let mut shell = Shell::new(env, false);
        shell.arg0 = dollar_zero.unwrap_or(shell.arg0);
        shell.script = true;
        shell.sources.push(path.to_string_lossy().into());
        let src = match std::fs::read(path) {
            Ok(bytes) => String::from_utf8(bytes)
                .unwrap_or_else(|e| String::from_utf8_lossy(e.as_bytes()).into_owned()),
            Err(e) => {
                let status = if e.kind() == std::io::ErrorKind::NotFound {
                    127
                } else {
                    126
                };
                emit(format!("{}: {}", path.display(), strerror(e)));
                std::process::exit(status);
            }
        };
        apply_set_options(&mut shell, &set_options);
        return run_and_exit(&mut shell, &src, &cli);
    }

    // POSIX: interactive when standard input and error are terminals.
    let interactive =
        cli.interactive || (std::io::stdin().is_terminal() && std::io::stderr().is_terminal());
    let is_login = cli.login || Cli::is_login_shell(&argv0);
    let mut shell = Shell::new(env, interactive);
    shell.login = is_login;
    apply_set_options(&mut shell, &set_options);
    if !cli.no_rc {
        repl::source_startup_files(&mut shell, is_login);
    }
    if !interactive {
        stdin_script::run(&mut shell);
    }
    repl::run_interactive(shell, &cli)?;
    Ok(())
}

/// Turns on and off the `set` options given on the command line, exiting
/// as `set` does on a bad one.
fn apply_set_options(shell: &mut Shell, options: &[String]) {
    if options.is_empty() {
        return;
    }
    let args: Vec<String> = options.iter().map(|o| shell_quote_always(o)).collect();
    if let Err(e) = shell.run_source(&format!("set {}", args.join(" ")), "") {
        emit(e);
        std::process::exit(2);
    }
}

/// Parses and runs `src` (unless `--dry-run`) and exits with its status.
/// Errors go through `errfmt::emit`, as at the prompt, not `main`'s `Error:`.
fn run_and_exit(shell: &mut Shell, src: &str, cli: &Cli) -> Result<()> {
    if cli.no_execute {
        if let Err(e) = parser::parse(src) {
            emit(e);
            std::process::exit(2);
        }
        return Ok(());
    }
    match shell.run_source(src, "") {
        Ok(status) => shell.exit(status.0),
        Err(e) => {
            emit(&e);
            shell.exit(if e.is::<SyntaxError>() { 2 } else { 1 });
        }
    }
}
