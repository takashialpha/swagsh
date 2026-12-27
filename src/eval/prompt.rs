//! Expanding prompt strings: `$PS1`, `$PS2` and `${name@P}`.

use std::borrow::Cow;

use rustix::process::getuid;

use super::Shell;
use crate::env::Env;
use crate::sys::strftime_now;

impl Shell {
    /// Expands prompt string `text` as bash does: its backslash escapes
    /// (`\u`, `\w`, `\t`, ...), then parameter expansion, command
    /// substitution and arithmetic expansion of the result.
    pub fn expand_prompt(&mut self, text: &str) -> String {
        self.expand_prompt_with(text, &[])
    }

    /// [`Shell::expand_prompt`], with more escapes: the letter of each, and
    /// what it stands for.
    pub fn expand_prompt_with(&mut self, text: &str, extras: &[(char, String)]) -> String {
        let expands = text.contains(['$', '`']);
        let escaped = prompt_escapes(text, self, expands, extras);
        if !expands {
            return escaped;
        }
        // A `$(...)` in the prompt must leave `$?` as the last command set it.
        let status = self.last_status;
        let expanded = self.expand_raw_text(&escaped).unwrap_or(escaped);
        self.last_status = status;
        expanded
    }
}

fn prompt_escapes(text: &str, shell: &Shell, quote: bool, extras: &[(char, String)]) -> String {
    let mut out = String::with_capacity(text.len() + 16);
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        let value: Cow<'_, str> = match chars.next() {
            Some('w') => current_dir_display(&shell.env).into(),
            Some('W') => {
                let cwd = current_dir_display(&shell.env);
                let base = cwd.rsplit('/').next().unwrap_or(&cwd);
                (if base.is_empty() { "/" } else { base }).to_owned().into()
            }
            Some('u') => shell.env.get_or_empty("USER").into(),
            Some('h') => short_hostname(&shell.env).into(),
            Some('H') => hostname(&shell.env).into(),
            Some('$') => (if getuid().is_root() { "#" } else { "$" }).into(),
            Some('n') => "\n".into(),
            Some('r') => "\r".into(),
            Some('a') => "\x07".into(),
            Some('e') => "\x1b".into(),
            Some('d') => strftime_now("%a %b %d").into(),
            Some('t') => strftime_now("%H:%M:%S").into(),
            Some('T') => strftime_now("%I:%M:%S").into(),
            Some('@') => strftime_now("%I:%M %p").into(),
            Some('A') => strftime_now("%H:%M").into(),
            Some('D') if chars.peek() == Some(&'{') => {
                chars.next();
                let format: String = chars.by_ref().take_while(|&c| c != '}').collect();
                strftime_now(if format.is_empty() { "%X" } else { &format }).into()
            }
            Some('j') => shell.jobs.iter().count().to_string().into(),
            Some('l') => tty_name().into(),
            Some('s') => "swagsh".into(),
            Some('v') => {
                let version = env!("CARGO_PKG_VERSION");
                let short: Vec<&str> = version.split('.').take(2).collect();
                short.join(".").into()
            }
            Some('V') => env!("CARGO_PKG_VERSION").into(),
            Some('!') => (shell.history.len() + 1).to_string().into(),
            Some('#') => shell.command_number.to_string().into(),
            // \[ and \] mark invisible sequences (ANSI colors) so readline can
            // measure the visible prompt width correctly.
            Some('[') => "\x01".into(),
            Some(']') => "\x02".into(),
            Some(d @ '0'..='7') => {
                let mut value = d.to_digit(8).unwrap_or(0);
                for _ in 0..2 {
                    match chars.peek().and_then(|c| c.to_digit(8)) {
                        Some(n) => {
                            value = value * 8 + n;
                            chars.next();
                        }
                        None => break,
                    }
                }
                char::from_u32(value).map_or_default(String::from).into()
            }
            Some('\\') | None => "\\".into(),
            Some(other) => extras
                .iter()
                .find(|(letter, _)| *letter == other)
                .map_or_else(|| format!("\\{other}").into(), |(_, value)| value.into()),
        };
        // What an escape stands for is text, never expanded itself: a
        // directory named `$(cmd)` must not run cmd.
        if quote {
            for c in value.chars() {
                if matches!(c, '$' | '`' | '\\') {
                    out.push('\\');
                }
                out.push(c);
            }
        } else {
            out.push_str(&value);
        }
    }
    out
}

fn tty_name() -> String {
    rustix::termios::ttyname(std::io::stdin(), Vec::new()).map_or_else(
        |_| "tty".to_owned(),
        |name| {
            let name = name.to_string_lossy().into_owned();
            name.rsplit('/').next().unwrap_or(&name).to_owned()
        },
    )
}

fn hostname(env: &Env) -> String {
    env.get("HOSTNAME")
        .filter(|h| !h.is_empty())
        .unwrap_or_else(|| "localhost".to_owned())
}

fn short_hostname(env: &Env) -> String {
    let host = env
        .get("HOSTNAME")
        .filter(|h| !h.is_empty())
        .unwrap_or_else(|| "localhost".to_owned());
    host.split('.').next().unwrap_or(&host).to_owned()
}

/// `$PWD` as the prompt shows it, with `~` for the home directory.
pub fn current_dir_display(env: &Env) -> String {
    let cwd = env
        .get("PWD")
        .map(std::path::PathBuf::from)
        .or_else(|| std::env::current_dir().ok())
        .unwrap_or_else(|| std::path::PathBuf::from("?"));

    let s = crate::bytes::from_os(cwd.as_os_str()).into_owned();
    let home = env.get_or_empty("HOME");

    if home.is_empty() {
        return s;
    }
    if s == home {
        "~".to_owned()
    } else if s.starts_with(&format!("{home}/")) {
        format!("~/{}", &s[home.len() + 1..])
    } else {
        s
    }
}
