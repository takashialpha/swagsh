//! What the prompt shows: `$PS1`, the config file's format, or swagsh's own,
//! with the git branch and how long the last command took.

use rustix::process::getuid;

use super::config::{self, GitShow, ansi};
use super::git;
use crate::eval::{Shell, current_dir_display};

/// Style `spec` (see [`ansi`]) wrapped in `\x01`/`\x02`, so the line
/// editor knows it takes no room.
fn style(spec: &str) -> String {
    if crate::paint::no_color() {
        return String::new();
    }
    match ansi(spec) {
        Ok(code) if !code.is_empty() => format!("\x01{code}\x02"),
        _ => String::new(),
    }
}

const RESET: &str = "\x01\x1b[0m\x02";

/// The primary prompt: `$PS1` when it is set, else `prompt.format`, else
/// swagsh's own: the directory, the git branch, how long the last command
/// took, and a symbol colored by whether it worked. `took` is how long the
/// last command ran, if one did.
pub fn build_prompt(
    shell: &mut Shell,
    settings: &config::Prompt,
    took: Option<std::time::Duration>,
) -> String {
    crate::paint::note(&shell.env);
    let ps1 = shell.env.get("PS1").unwrap_or_default();
    let text = if ps1.is_empty() {
        settings.format.clone()
    } else {
        ps1
    };
    if !text.is_empty() {
        // Asked for only when shown: reading the git state takes time.
        let mut extras = Vec::new();
        if text.contains("\\g") {
            extras.push(('g', git_part(shell, &settings.git, "")));
        }
        if text.contains("\\c") {
            extras.push(('c', took_part(took, &settings.duration, "")));
        }
        return shell.expand_prompt_with(&text, &extras);
    }
    let cwd = current_dir_display(&shell.env);
    let git = git_part(shell, &settings.git, "on ");
    let took = took_part(took, &settings.duration, "took ");
    let between = if settings.newline { "\n" } else { " " };
    if getuid().is_root() {
        let red = style(&settings.failure_color);
        format!("{red}{cwd}{RESET}{git}{took}{between}{red}#{RESET} ")
    } else {
        let symbol = style(if shell.last_status.is_success() {
            &settings.success_color
        } else {
            &settings.failure_color
        });
        let directory = style(&settings.directory_color);
        format!(
            "{directory}{cwd}{RESET}{git}{took}{between}{symbol}{}{RESET} ",
            settings.symbol
        )
    }
}

/// `text` in style `spec`, with a space and `label` before it.
fn part(label: &str, text: &str, spec: &str) -> String {
    let color = style(spec);
    let reset = if color.is_empty() { "" } else { RESET };
    format!(" {label}{color}{text}{reset}")
}

/// The git branch and its state, after `label`; empty outside a
/// repository.
fn git_part(shell: &Shell, settings: &config::Git, label: &str) -> String {
    if settings.show == GitShow::None {
        return String::new();
    }
    let Ok(dir) = std::env::current_dir() else {
        return String::new();
    };
    git::info(&dir, settings.show == GitShow::Status, &shell.env).map_or_else(String::new, |info| {
        part(label, &info.render(), &settings.color)
    })
}

/// How long the last command took, after `label`, if that was long
/// enough to show.
fn took_part(
    took: Option<std::time::Duration>,
    settings: &config::Duration,
    label: &str,
) -> String {
    match took {
        Some(took) if settings.enabled && took.as_secs_f64() >= settings.min => {
            part(label, &format_duration(took), &settings.color)
        }
        _ => String::new(),
    }
}

/// `took` as the prompt shows it: `850ms`, `2.3s`, `42s`, `1m5s`, `2h3m`.
fn format_duration(took: std::time::Duration) -> String {
    let secs = took.as_secs();
    match secs {
        0 => format!("{}ms", took.as_millis()),
        1..10 => format!("{:.1}s", took.as_secs_f64()),
        10..60 => format!("{secs}s"),
        60..3600 => format!("{}m{}s", secs / 60, secs % 60),
        _ => format!("{}h{}m", secs / 3600, secs % 3600 / 60),
    }
}

/// The continuation prompt: `$PS2` expanded, `> ` by default.
pub fn continuation_prompt(shell: &mut Shell) -> String {
    let ps2 = shell.env.get("PS2").unwrap_or_else(|| "> ".to_owned());
    shell.expand_prompt(&ps2)
}
