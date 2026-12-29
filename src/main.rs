use std::io::IsTerminal;

use anyhow::Result;
use clap::Parser as _;

use swagsh::cli::{Cli, split_set_options};
use swagsh::env::Env;
use swagsh::errfmt::{emit, strerror};
use swagsh::eval::{Shell, SyntaxError};
use swagsh::expand::shell_quote_always;
use swagsh::{repl, signal, startup, stdin_script};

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

    // Programs get it too, even when it was missing or out of date.
    if let Some(pwd) = env.get("PWD") {
        env.export("PWD", pwd);
    }

    if let Some(level) = env.get("SHLVL") {
        env.export("SHLVL", level);
    }

    // The shell does not take these from its environment, nor pass on what
    // it ignored.
    for name in ["IFS", "OPTIND"] {
        if std::env::var_os(name).is_some()
            && let Some(value) = env.get(name)
        {
            env.export(name, value);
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
    // POSIX: a shell reading commands from a terminal is interactive; with
    // `-c` or a script, only when `-i` says so.
    let reads_stdin = cli.command.is_none() && script.is_none();
    let interactive = cli.interactive
        || (reads_stdin && std::io::stdin().is_terminal() && std::io::stderr().is_terminal());
    let mut shell = Shell::new(env, interactive);
    shell.login = is_login;
    shell.arg0 = dollar_zero.unwrap_or(shell.arg0);
    let src = if let Some(cmd) = &cli.command {
        shell.command_string = Some(cmd.clone());
        Some(cmd.clone())
    } else if let Some(path) = &script {
        shell.script = true;
        shell
            .sources
            .push(swagsh::bytes::from_os(path.as_os_str()).into());
        match std::fs::read(path) {
            Ok(bytes) => Some(swagsh::bytes::decode_owned(bytes)),
            Err(e) => {
                let status = if e.kind() == std::io::ErrorKind::NotFound {
                    127
                } else {
                    126
                };
                emit(format!("{}: {}", path.display(), strerror(e)));
                std::process::exit(status);
            }
        }
    } else {
        None
    };
    apply_set_options(&mut shell, &set_options);
    shell.noexec |= cli.no_execute;
    if !cli.no_rc {
        startup::source_files(&mut shell, is_login);
    }
    if let Some(src) = src {
        run_and_exit(&mut shell, &src);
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

/// Runs `src` and exits with its status. Errors go through
/// `errfmt::emit`, as at the prompt, not `main`'s `Error:`.
fn run_and_exit(shell: &mut Shell, src: &str) -> ! {
    match shell.run_source(src, "") {
        Ok(status) => shell.exit(status.0),
        Err(e) => {
            emit(&e);
            shell.exit(if e.is::<SyntaxError>() { 2 } else { 1 });
        }
    }
}
