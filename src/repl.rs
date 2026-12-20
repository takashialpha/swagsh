use std::io::Write;
use std::rc::Rc;

use anyhow::Result;
use rustix::process::{getegid, geteuid, getgid, getuid};
use rustyline::config::Configurer;
use rustyline::error::ReadlineError;
use rustyline::highlight::Highlighter as _;
use rustyline::history::DefaultHistory;
use rustyline::{
    CompletionType, Config, EditMode, Editor, Event, EventHandler, KeyCode, KeyEvent, Modifiers,
};

use crate::ast::Program;
use crate::builtins::flow::ExitRequest;
use crate::builtins::history::{default_editor, edit_in};
use crate::cli::Cli;
use crate::errfmt::emit;
use crate::eval::{Shell, is_interrupted};
use crate::jobs::ExitStatus;
use crate::parser::{Aliases, ParseError};
use crate::prompt::{build_prompt, continuation_prompt, history_file};
use crate::signal::take_interrupted;

pub mod banner;
pub mod config;
pub mod git;
pub mod helper;
pub mod highlight;
pub mod histexpand;
pub mod manpage;
pub mod menu;
mod notify;
pub mod usage;

/// The line editor, with the shell's completion and highlighting.
type LineEditor = Editor<helper::ShellHelper, DefaultHistory>;

/// # Errors
///
/// Returns an error if the line editor fails to initialize.
pub fn run_interactive(mut shell: Shell, cli: &Cli) -> Result<()> {
    let (settings, mut rl) = start(&mut shell)?;

    let history_path = history_file(&shell.env);
    if !cli.private
        && let Some(ref p) = history_path
    {
        let _ = rl.load_history(p);
        shell.history = rl.history().iter().cloned().collect();
    }

    let mut exit_code = None;
    // How long the last command ran, for the prompt.
    let mut took = None;
    loop {
        if crate::signal::hung_up() {
            break;
        }
        announce_jobs(&mut shell);
        rl.set_edit_mode(edit_mode(&shell));
        let prompt = build_prompt(&mut shell, &settings.prompt, took.take());
        let input = read_line(&mut shell, &mut rl, &prompt, true);
        match input {
            Ok(line) => {
                // Leading blanks stay, for `history.ignore_space`.
                let line = line.trim_end().to_owned();
                if line.trim_start().is_empty() {
                    continue;
                }
                let Some(line) = expand_history(&mut shell, &mut rl, line, cli.private) else {
                    continue;
                };
                let line = line.as_str();

                take_interrupted();
                shell.command_number += 1;
                let ps2 = continuation_prompt(&mut shell);
                let Some((full_text, program_result)) =
                    read_program(&mut shell, line, &mut rl, &ps2)
                else {
                    // `^C` at the continuation prompt drops the command.
                    shell.last_status = ExitStatus(130);
                    continue;
                };
                if shell.verbose {
                    crate::errfmt::eprint_bytes(&full_text);
                }
                // One history entry for the whole command, however many lines it took.
                let entry = if settings.history.ignore_space {
                    full_text.trim_end()
                } else {
                    full_text.trim()
                };
                if !cli.private && rl.add_history_entry(entry).unwrap_or(false) {
                    shell.history.push(entry.to_owned());
                }

                match program_result {
                    Err(e) => emit(e),
                    Ok(program) => {
                        let started = std::time::Instant::now();
                        let result = (!cli.no_execute).then(|| shell.run_program(&program));
                        took = Some(started.elapsed());
                        if let Some(Err(e)) = result {
                            if let Some(ExitRequest(code)) = e.downcast_ref() {
                                exit_code = Some(*code);
                                break;
                            } else if is_interrupted(&e) {
                                println!();
                                shell.last_status = ExitStatus(130);
                            } else {
                                emit(e);
                            }
                        }
                    }
                }
                shell.run_pending_traps();
                if std::mem::take(&mut shell.history_changed) {
                    let _ = rl.clear_history();
                    for entry in &shell.history {
                        let _ = rl.add_history_entry(entry.as_str());
                    }
                }
                end_output_line(&mut shell);
            }
            Err(ReadlineError::Interrupted) if !crate::signal::hung_up() => {
                shell.last_status = ExitStatus(130);
            }
            Err(ReadlineError::Interrupted | ReadlineError::Eof) => break,
            Err(_) if crate::signal::hung_up() => break,
            Err(e) => {
                emit(format!("readline: {e}"));
                break;
            }
        }
    }
    end_session(shell, &mut rl, history_path.as_deref(), cli, exit_code)
}

/// Saves the history and exits: with `exit_code`, 129 after a hangup (which
/// goes on to the jobs), or the last status.
fn end_session(
    mut shell: Shell,
    rl: &mut LineEditor,
    history_path: Option<&std::path::Path>,
    cli: &Cli,
    exit_code: Option<i32>,
) -> ! {
    let exit_code = if crate::signal::hung_up() {
        hang_up_jobs(&shell);
        Some(128 + rustix::process::Signal::HUP.as_raw())
    } else {
        exit_code
    };
    if let Some(p) = history_path.filter(|_| !cli.private) {
        let saved = if shell.shopt.histappend {
            rl.append_history(p)
        } else {
            rl.save_history(p)
        };
        if let Err(e) = saved {
            emit(format!("history: could not save to {}: {e}", p.display()));
        }
    }
    let code = exit_code.unwrap_or(shell.last_status.0);
    shell.exit(code)
}

/// Reads the config file, applies it, and greets: the settings, and the
/// line editor set up as they say.
fn start(shell: &mut Shell) -> Result<(config::Config, LineEditor)> {
    let (settings, note) = config::load(&shell.env);
    if let Some(note) = note {
        emit(format!("config: {note}"));
    }
    shell.vi = shell
        .vi
        .or_else(|| Some(settings.editor.keys == config::Keys::Vi));
    shell.editor = Some(settings.editor.command.trim().to_owned()).filter(|c| !c.is_empty());
    let rl = line_editor(shell, &settings)?;
    let color = crate::paint::stdout(shell);
    print!("{}", banner::render(settings.startup.banner, color));
    run_startup(shell, &settings.startup.run);
    Ok((settings, rl))
}

/// Runs the config file's `startup.run` commands, each as if typed: one
/// that fails is reported, and the rest still run.
pub(crate) fn run_startup(shell: &mut Shell, commands: &[String]) {
    if shell.noexec {
        return;
    }
    for command in commands {
        if let Err(e) = shell.run_source(command, "config: startup.run: ") {
            match e.downcast_ref() {
                Some(ExitRequest(code)) => shell.exit(*code),
                None if is_interrupted(&e) => shell.last_status = ExitStatus(130),
                None => emit(e),
            }
        }
        end_output_line(shell);
    }
}

/// Flushes output a command left without a newline, and ends its line:
/// the line editor clears the line it draws the prompt on.
fn end_output_line(shell: &mut Shell) {
    if !shell.at_line_start {
        println!();
        shell.at_line_start = true;
    }
    let _ = std::io::stdout().flush();
}

/// The line editor, set up as `settings` say.
fn line_editor(shell: &Shell, settings: &config::Config) -> Result<LineEditor> {
    let histsize: usize = shell
        .env
        .get("HISTSIZE")
        .and_then(|v| v.parse().ok())
        .unwrap_or(settings.history.size)
        .max(1);
    let editor_config = Config::builder()
        .max_history_size(histsize)?
        .history_ignore_space(settings.history.ignore_space)
        .history_ignore_dups(settings.history.ignore_dups)?
        .completion_type(CompletionType::List)
        .completion_show_all_if_ambiguous(true)
        .edit_mode(edit_mode(shell))
        .build();
    let mut rl = on_stderr(|| LineEditor::with_config(editor_config))?;
    let helper = helper::ShellHelper::new(settings);
    rl.bind_sequence(
        KeyEvent(KeyCode::Tab, Modifiers::NONE),
        EventHandler::Conditional(Box::new(helper.tab_key())),
    );
    rl.bind_sequence(
        Event::KeySeq(vec![KeyEvent::ctrl('X'), KeyEvent::ctrl('E')]),
        EventHandler::Conditional(Box::new(helper.edit_key(false))),
    );
    rl.bind_sequence(
        KeyEvent(KeyCode::Char('v'), Modifiers::NONE),
        EventHandler::Conditional(Box::new(helper.edit_key(true))),
    );
    rl.set_helper(Some(helper));
    Ok(rl)
}

/// The key bindings `set -o vi` or `set -o emacs` chose.
fn edit_mode(shell: &Shell) -> EditMode {
    if shell.vi == Some(true) {
        EditMode::Vi
    } else {
        EditMode::Emacs
    }
}

/// Passes a hangup on to every job, waking stopped ones to receive it, as
/// bash does: a background job is not in the terminal's foreground group,
/// which is all the kernel signals.
fn hang_up_jobs(shell: &Shell) {
    use rustix::process::{Signal, kill_process_group};
    let live = shell
        .jobs
        .iter()
        .filter(|j| !matches!(j.state, crate::jobs::JobState::Done(_)));
    for job in live {
        let _ = kill_process_group(job.pgid, Signal::HUP);
        let _ = kill_process_group(job.pgid, Signal::CONT);
    }
}

/// Reports the jobs that stopped or finished, before a prompt.
fn announce_jobs(shell: &mut Shell) {
    shell.reap_exited();
    if shell.monitor {
        for line in shell.jobs.take_stopped() {
            eprintln!("{line}");
        }
        for line in shell.jobs.take_finished() {
            eprintln!("{line}");
        }
    }
}

/// A terminal the line editor cannot drive (`TERM=dumb`, as in an Emacs
/// shell buffer), where it reads a line that `^C` cannot interrupt.
fn plain_terminal() -> bool {
    std::env::var_os("TERM").is_some_and(|t| t == "dumb" || t == "cons25" || t == "emacs")
}

/// A line read without the line editor, after `prompt`: `^C` abandons it,
/// as the editor would.
fn read_plain_line(prompt: &str) -> rustyline::Result<String> {
    eprint!("{prompt}");
    let _ = std::io::stderr().flush();
    let mut line = Vec::new();
    let mut byte = [0u8; 1];
    loop {
        match crate::sys::read_raw(0, &mut byte) {
            Ok(0) if line.is_empty() => return Err(ReadlineError::Eof),
            Ok(0) => break,
            Ok(_) if byte[0] == b'\n' => break,
            Ok(_) => line.push(byte[0]),
            // The handler took no `SA_RESTART`, so `^C` ends the read.
            Err(rustix::io::Errno::INTR) => {
                if take_interrupted() {
                    eprintln!();
                    return Err(ReadlineError::Interrupted);
                }
            }
            Err(e) => return Err(ReadlineError::Io(e.into())),
        }
    }
    Ok(crate::bytes::decode_owned(line))
}

/// A prompt as the line editor takes it: what it measures and what it shows.
///
/// The first leaves out what `\[`...`\]` (`\x01`...`\x02`) enclose, the
/// second only the markers. Unmarked, a title-setting `\e]0;...\a` would
/// count as columns and misplace the cursor.
#[must_use]
pub fn split_prompt(prompt: &str) -> (String, String) {
    let mut measured = String::with_capacity(prompt.len());
    let mut shown = String::with_capacity(prompt.len());
    let mut hidden = false;
    for c in prompt.chars() {
        match c {
            '\x01' => hidden = true,
            '\x02' => hidden = false,
            c => {
                shown.push(c);
                if !hidden {
                    measured.push(c);
                }
            }
        }
    }
    (measured, shown)
}

/// Runs `f` with standard output on standard error. The line editor
/// writes the prompt and what is typed to standard output, which is the
/// commands' (`exec >file` must not catch the prompt); bash uses standard
/// error, as here.
fn on_stderr<T>(f: impl FnOnce() -> T) -> T {
    use std::io::Write as _;
    let _ = std::io::stdout().flush();
    let saved = crate::sys::save_fds(&[1]).ok();
    let _ = crate::sys::dup2_raw(2, 1);
    let result = f();
    if let Some(saved) = saved {
        let _ = crate::sys::restore_fds(saved);
    }
    result
}

/// Shows `prompt` and reads a line, carrying out what a key asked for on
/// the way (see [`helper::Request`]). At the first prompt (`first`), jobs
/// are announced meanwhile under `set -b`.
fn read_line(
    shell: &mut Shell,
    rl: &mut LineEditor,
    prompt: &str,
    first: bool,
) -> rustyline::Result<String> {
    if first && let Some(helper) = rl.helper() {
        helper.refresh(shell);
        helper.set_context("");
    }
    let prompt = split_prompt(prompt);
    if plain_terminal() {
        return read_plain_line(&prompt.1);
    }
    let mut initial: Option<(String, usize)> = None;
    loop {
        let watcher = if first {
            notify::Watcher::start(shell, rl)
        } else {
            None
        };
        let input = on_stderr(|| match &initial {
            Some((line, pos)) => rl.readline_with_initial(&prompt, line.split_at(*pos)),
            None => rl.readline(&prompt),
        });
        if let Some(watcher) = watcher {
            let announced = watcher.finish();
            for id in announced.done {
                shell.jobs.mark_notified(id);
            }
            for id in announced.stopped {
                shell.jobs.mark_stop_announced(id);
            }
        }
        // A byte that is not UTF-8, such as Alt on a terminal sending 8-bit
        // Meta: the editor gives up on the line, which is taken up again.
        if let Err(ReadlineError::Io(e)) = &input
            && e.kind() == std::io::ErrorKind::InvalidData
            && let Some(helper) = rl.helper()
        {
            let (line, pos) = helper.editing();
            let _ = menu::erase(&prompt.1, &line);
            eprint!("\x07");
            initial = Some((line, pos));
            continue;
        }
        let request = rl.helper().and_then(helper::ShellHelper::take_request);
        let (Ok(_), Some(request)) = (&input, request) else {
            return input;
        };
        initial = Some(match request {
            helper::Request::Menu {
                line,
                pos,
                start,
                candidates,
            } => {
                let highlight = |text: &str| {
                    rl.helper().map_or_else(
                        || text.to_owned(),
                        |helper| helper.highlight(text, text.len()).into_owned(),
                    )
                };
                let request = menu::Request {
                    prompt: &prompt.1,
                    line: &line,
                    pos,
                    start,
                    candidates: &candidates,
                    highlight: &highlight,
                };
                match menu::choose(&request) {
                    Ok(menu::Outcome::Edit(line, pos)) => (line, pos),
                    Ok(menu::Outcome::Run(line)) => return Ok(line),
                    Ok(menu::Outcome::Interrupted) => return Err(ReadlineError::Interrupted),
                    // The terminal would not take the menu: the line stays.
                    Err(e) => {
                        emit(format!("completion: {e}"));
                        (line, pos)
                    }
                }
            }
            helper::Request::Edit { line } => {
                let editor = default_editor(shell);
                match edit_in(shell, "edit", &editor, &format!("{line}\n")) {
                    Ok(edited) => {
                        let edited = edited.trim_end();
                        if !edited.is_empty() {
                            println!("{edited}");
                        }
                        return Ok(edited.to_owned());
                    }
                    Err(e) => {
                        emit(e);
                        let pos = line.len();
                        (line, pos)
                    }
                }
            }
        });
    }
}

/// Reads a continuation line, `text` being the lines of the command read
/// so far.
fn read_more(
    shell: &mut Shell,
    rl: &mut LineEditor,
    text: &str,
    ps2: &str,
) -> rustyline::Result<String> {
    if let Some(helper) = rl.helper() {
        helper.set_context(text);
    }
    read_line(shell, rl, ps2, false)
}

/// `line` after history expansion (`set -H`), shown when it changed.
/// `None` when there is nothing to run: an expansion failed, or `:p` only
/// asked to see it.
fn expand_history(
    shell: &mut Shell,
    rl: &mut LineEditor,
    line: String,
    private: bool,
) -> Option<String> {
    if !shell.histexpand {
        return Some(line);
    }
    match histexpand::expand(&line, &shell.history) {
        Ok(None) => Some(line),
        Ok(Some(expanded)) => {
            println!("{}", expanded.line);
            if expanded.print_only {
                if !private && rl.add_history_entry(&expanded.line).unwrap_or(false) {
                    shell.history.push(expanded.line);
                }
                return None;
            }
            Some(expanded.line)
        }
        Err(msg) => {
            emit(msg);
            None
        }
    }
}

/// Sources the profile (login), then `$ENV` and the rc file (interactive).
///
/// A login shell reads the profile with `-c` and scripts too. `$ENV` comes
/// after the profile so the profile can set it, and before the rc file so
/// swagsh-specific settings win.
pub fn source_startup_files(shell: &mut Shell, is_login: bool) {
    let home = shell.env.get("HOME").map(std::path::PathBuf::from);
    if is_login && let Some(home) = &home {
        source_if_exists(shell, &home.join(".swagsh_profile"));
    }
    if !shell.interactive {
        return;
    }
    source_env_file(shell);
    if !is_login && let Some(home) = &home {
        source_if_exists(shell, &home.join(".swagshrc"));
    }
}

/// POSIX: an interactive shell parameter-expands `$ENV` and sources the
/// file it names, unless the real and effective user or group IDs differ.
fn source_env_file(shell: &mut Shell) {
    if getuid() != geteuid() || getgid() != getegid() {
        return;
    }
    let Some(raw) = shell.env.get("ENV").filter(|s| !s.is_empty()) else {
        return;
    };
    match shell.expand_raw_text(&raw) {
        Ok(path) if !path.is_empty() => source_if_exists(shell, &crate::bytes::path(&path)),
        Ok(_) => {}
        Err(e) => emit(format!("ENV: {e}")),
    }
}

fn source_if_exists(shell: &mut Shell, path: &std::path::Path) {
    let src = match std::fs::read_to_string(path) {
        Ok(s) => s,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return,
        Err(e) => {
            emit(format!("{}: {e}", path.display()));
            return;
        }
    };
    if let Err(e) = shell.run_source(&src, &format!("{}: ", path.display())) {
        match e.downcast_ref() {
            Some(ExitRequest(code)) => shell.exit(*code),
            None => emit(e),
        }
    }
}

/// Reads `first_line` and as many more lines (prompting with `$PS2`) as it
/// takes to parse: a line more each time the input ran out inside a
/// construct, a quote or a here-document. A line inside a here-document is
/// taken as it is; others first have their `\` continuations joined.
/// Returns the whole text, for one history entry; `None` when `^C`
/// dropped the command.
fn read_program(
    shell: &mut Shell,
    first_line: &str,
    rl: &mut LineEditor,
    ps2: &str,
) -> Option<(String, Result<Program, ParseError>)> {
    let aliases: Rc<Aliases> = shell.env.aliases();
    let mut buf = join_backslash_continuations(shell, "", first_line, rl, ps2)?;
    buf.push('\n');
    loop {
        match crate::parser::parse_with_aliases(&buf, Rc::clone(&aliases)) {
            Ok(program) => return Some((buf, Ok(program))),
            Err(e) if e.incomplete => {
                let next_line = match read_more(shell, rl, &buf, ps2) {
                    Ok(line) => line,
                    Err(ReadlineError::Interrupted) => return None,
                    Err(_) => return Some((buf, Err(e))),
                };
                if e.in_heredoc {
                    buf.push_str(&next_line);
                } else {
                    let joined = join_backslash_continuations(shell, &buf, &next_line, rl, ps2)?;
                    buf.push_str(&joined);
                }
                buf.push('\n');
            }
            Err(e) => return Some((buf, Err(e))),
        }
    }
}

/// Joins `line` with further lines while it ends in a `\` continuation: an
/// odd number of trailing backslashes escapes the newline, an even number
/// is literal backslashes. `before` is the lines of the command read so far.
/// `None` when `^C` dropped the command.
fn join_backslash_continuations(
    shell: &mut Shell,
    before: &str,
    line: &str,
    rl: &mut LineEditor,
    ps2: &str,
) -> Option<String> {
    let mut line = line.to_owned();
    while line.chars().rev().take_while(|&c| c == '\\').count() % 2 == 1 {
        line.pop();
        match read_more(shell, rl, &format!("{before}{line}"), ps2) {
            Ok(next) => line.push_str(&next),
            Err(ReadlineError::Interrupted) => return None,
            Err(_) => break,
        }
    }
    Some(line)
}
