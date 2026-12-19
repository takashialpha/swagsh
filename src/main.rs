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
    let mut process_args = std::env::args_os().map(swagsh::bytes::from_os_owned);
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
    env.import_functions();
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
        env.export("SHELL", swagsh::bytes::from_os(exe.as_os_str()));
    }

    let is_login = cli.login || Cli::is_login_shell(&argv0);
    if let Some(cmd) = &cli.command {
        let mut shell = Shell::new(env, false);
        shell.arg0 = dollar_zero.unwrap_or(shell.arg0);
        shell.command_string = Some(cmd.clone());
        shell.login = is_login;
        apply_set_options(&mut shell, &set_options);
        if is_login && !cli.no_rc {
            repl::source_profile(&mut shell);
        }
        return run_and_exit(&mut shell, cmd, &cli);
    }

    if let Some(path) = &script {
        let mut shell = Shell::new(env, false);
        shell.arg0 = dollar_zero.unwrap_or(shell.arg0);
        shell.script = true;
        shell.login = is_login;
        shell
            .sources
            .push(swagsh::bytes::from_os(path.as_os_str()).into());
        let src = match std::fs::read(path) {
            Ok(bytes) => swagsh::bytes::decode_owned(bytes),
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
        if is_login && !cli.no_rc {
            repl::source_profile(&mut shell);
        }
        return run_and_exit(&mut shell, &src, &cli);
    }

    // POSIX: interactive when standard input and error are terminals.
    let interactive =
        cli.interactive || (std::io::stdin().is_terminal() && std::io::stderr().is_terminal());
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

/// Turns on and off the `set` and `shopt` (`-O name`) options given on the
/// command line, exiting with 2 on a bad one, as bash does.
fn apply_set_options(shell: &mut Shell, options: &[String]) {
    let mut set = Vec::new();
    let mut shopt = Vec::new();
    let mut options = options.iter();
    while let Some(option) = options.next() {
        match option.as_str() {
            sign @ ("-O" | "+O") => {
                let name = options
                    .next()
                    .map_or_else(String::new, |n| shell_quote_always(n));
                let flag = if sign == "-O" { "-s" } else { "-u" };
                shopt.push(format!("shopt {flag} {name}"));
            }
            _ => set.push(shell_quote_always(option)),
        }
    }
    let mut src = shopt.join("\n");
    if !set.is_empty() {
        src = format!("set {}\n{src}", set.join(" "));
    }
    if src.is_empty() {
        return;
    }
    match shell.run_source(&src, "") {
        Ok(status) if status.is_success() => {}
        Ok(_) => std::process::exit(2),
        Err(e) => {
            emit(e);
            std::process::exit(2);
        }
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
