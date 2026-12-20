//! The interactive configuration file, `~/.config/swagsh/config.toml`
//! (`$XDG_CONFIG_HOME/swagsh/config.toml` when that is set).
//!
//! It is read only by an interactive shell, and every setting in it has a
//! default, so the file and each of its sections can be left out.

use serde::Deserialize;

use crate::env::Env;

#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    pub startup: Startup,
    pub prompt: Prompt,
    pub editor: Editor,
    pub completion: Completion,
    pub suggestions: Suggestions,
    pub highlight: Highlight,
    pub history: History,
}

/// What an interactive shell does before its first prompt, after the
/// startup files.
#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Startup {
    pub banner: Banner,
    /// Commands run after the banner, as if typed.
    pub run: Vec<String>,
}

/// The greeting: swagsh's logo and version, with a tip or without.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Banner {
    #[default]
    Tip,
    Logo,
    None,
}

/// The key bindings of the prompt.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Keys {
    #[default]
    Emacs,
    Vi,
}

/// The prompt.
#[derive(Debug, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Prompt {
    /// The prompt, written as `$PS1` is, with `\g` for git and `\c` for
    /// how long the last command took; empty for swagsh's own. `$PS1`
    /// comes first when it is set.
    pub format: String,
    /// Whether swagsh's own prompt puts its symbol on a line of its own,
    /// under the directory and the rest.
    pub newline: bool,
    /// What swagsh's own prompt ends in.
    pub symbol: String,
    pub directory_color: String,
    /// The symbol's color after a command that worked.
    pub success_color: String,
    /// The symbol's color after a command that failed.
    pub failure_color: String,
    pub git: Git,
    pub duration: Duration,
}

impl Default for Prompt {
    fn default() -> Self {
        Self {
            format: String::new(),
            newline: true,
            symbol: "❯".to_owned(),
            directory_color: "bold cyan".to_owned(),
            success_color: "bold green".to_owned(),
            failure_color: "bold red".to_owned(),
            git: Git::default(),
            duration: Duration::default(),
        }
    }
}

/// How the line typed at the prompt is edited.
#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Editor {
    /// `set -o vi` and `set -o emacs` change it from the shell.
    pub keys: Keys,
    /// The program Ctrl-X Ctrl-E (`v` with vi keys) and `fc` open, with
    /// arguments if it needs them; empty for `$VISUAL`, then `$EDITOR`,
    /// then `vi`.
    pub command: String,
}

/// Whether completion tells capitals from small letters.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Case {
    /// Not unless the word typed has a capital.
    #[default]
    Smart,
    Sensitive,
    Insensitive,
}

/// How long the last command took, shown when it took long.
#[derive(Debug, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Duration {
    pub enabled: bool,
    /// The fewest seconds worth showing.
    pub min: f64,
    pub color: String,
}

impl Default for Duration {
    fn default() -> Self {
        Self {
            enabled: true,
            min: 2.0,
            color: "yellow".to_owned(),
        }
    }
}

/// Tab completion.
#[derive(Debug, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Completion {
    pub case: Case,
    /// Complete the options of other programs, read from their man pages.
    pub man: bool,
    /// For a program with no man page, from its `--help` (a compiled one,
    /// asked once, on Tab).
    pub help: bool,
    /// Programs never to ask for their `--help`.
    pub never_ask: Vec<String>,
}

impl Default for Completion {
    fn default() -> Self {
        Self {
            case: Case::Smart,
            man: true,
            help: true,
            never_ask: Vec::new(),
        }
    }
}

/// The rest of the line, suggested in grey as it is typed.
#[derive(Debug, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Suggestions {
    /// From the commands typed before, leaving out those naming a command
    /// or file that is no longer there.
    pub history: bool,
    /// Else the rest of a word that has one completion.
    pub completions: bool,
    pub color: String,
}

impl Default for Suggestions {
    fn default() -> Self {
        Self {
            history: true,
            completions: true,
            color: "dim".to_owned(),
        }
    }
}

/// What the prompt shows of the git repository it is in.
#[derive(Debug, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Git {
    pub show: GitShow,
    pub color: String,
}

impl Default for Git {
    fn default() -> Self {
        Self {
            show: GitShow::Branch,
            color: "magenta".to_owned(),
        }
    }
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum GitShow {
    /// The branch, read from `.git` without running git.
    #[default]
    Branch,
    /// The branch and its state, from `git status`, which runs at each
    /// prompt. Not the default: a repository's own config can make
    /// `git status` run commands (`core.fsmonitor`, clean filters).
    Status,
    None,
}

/// Syntax highlighting of the line being typed, and its colors.
///
/// Each color is a style as `ls`-like tools take them: names (`red`,
/// `bright-blue`), attributes (`bold`, `dim`, `italic`, `underline`), a
/// 256-color number, or `#rrggbb`, separated by spaces (`"bold #ff8800"`).
#[derive(Debug, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Highlight {
    pub enabled: bool,
    /// A command that exists: a builtin, function, alias or program.
    pub command: String,
    /// A command that does not exist.
    pub unknown: String,
    /// A reserved word: `if`, `for`, `done`, ...
    pub keyword: String,
    pub string: String,
    pub variable: String,
    /// `|`, `&&`, `;`, redirections.
    pub operator: String,
    /// An argument starting with `-`.
    pub option: String,
    pub comment: String,
    /// An argument naming a file or directory that exists.
    pub path: String,
    /// A quote that is never closed, and the like.
    pub error: String,
    /// The bracket matching the one at the cursor.
    pub bracket: String,
}

impl Default for Highlight {
    fn default() -> Self {
        let style = |s: &str| s.to_owned();
        Self {
            enabled: true,
            command: style("green"),
            unknown: style("red"),
            keyword: style("magenta"),
            string: style("yellow"),
            variable: style("cyan"),
            operator: style("bold"),
            option: style("blue"),
            comment: style("dim"),
            path: style("underline"),
            error: style("bold red"),
            bracket: style("bold reverse"),
        }
    }
}

/// The history of commands typed.
#[derive(Debug, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct History {
    /// How many commands to keep; `$HISTSIZE` overrides it.
    pub size: usize,
    /// Don't record a command that repeats the one before.
    pub ignore_dups: bool,
    /// Don't record a command that starts with a space.
    pub ignore_space: bool,
}

impl Default for History {
    fn default() -> Self {
        Self {
            size: 1000,
            ignore_dups: true,
            ignore_space: true,
        }
    }
}

/// The file written where there is none: every setting at its default,
/// with what it does.
pub const TEMPLATE: &str = r#"# swagsh's settings for interactive use. Scripts never read this file.
# Every value here is the default: change one, or delete it to go back.
#
# A color is any mix of names (red, bright-blue), attributes (bold, dim,
# italic, underline, reverse), a 256-color number and #rrggbb, separated by
# spaces: "bold #ff8800".

[startup]
banner = "tip"       # the greeting: "tip" (the logo, the version and a tip),
                     # "logo" (no tip) or "none"
run = []             # commands run next, before the first prompt, as if
                     # typed, such as ["fastfetch"]

[prompt]
format = ""          # the prompt, written as $PS1 is, with \g for git and \c
                     # for how long the last command took; empty for
                     # swagsh's own. $PS1 comes first when it is set
newline = true       # swagsh's own prompt: the symbol on a line of its own
symbol = "❯"         # what swagsh's own prompt ends in
directory_color = "bold cyan"
success_color = "bold green"  # the symbol after a command that worked
failure_color = "bold red"    # and after one that failed

[prompt.git]
show = "branch"      # inside a repository: "branch", "status" (the branch
                     # and its state: * changed, + staged, ? untracked,
                     # ↑ ahead, ↓ behind) or "none". "status" runs
                     # `git status` at each prompt, which can run commands a
                     # repository's own config names: use it only if you
                     # trust the repos you enter
color = "magenta"

[prompt.duration]
enabled = true       # how long the last command took
min = 2.0            # if it took at least this many seconds
color = "yellow"

[editor]
keys = "emacs"       # how the line is edited: "emacs" or "vi"; `set -o vi`
                     # and `set -o emacs` switch too
command = ""         # the program Ctrl-X Ctrl-E (`v` with vi keys) and fc
                     # open, such as "nvim" or "code --wait"; empty for
                     # $VISUAL, then $EDITOR, then vi

[completion]
case = "smart"       # ignore case unless the word has a capital; or
                     # "sensitive", or "insensitive"
man = true           # complete other programs' options from their man pages
help = true          # or, with none, from their --help (compiled programs only)
never_ask = []       # programs not to run for that, such as ["mytool"]

[suggestions]        # the rest of the line, suggested as you type; Right takes it
history = true       # from commands typed before, if what they name still exists
completions = true   # else the rest of a word with only one completion
color = "dim"

[highlight]
enabled = true
command = "green"    # a command that exists
unknown = "red"      # one that does not
keyword = "magenta"  # if, for, done, ...
string = "yellow"
variable = "cyan"
operator = "bold"    # |, &&, ;, redirections
option = "blue"      # -x, --flag
comment = "dim"
path = "underline"   # an argument naming a file that exists
error = "bold red"   # an unclosed quote, and the like
bracket = "bold reverse"  # the bracket matching the one at the cursor

[history]
size = 1000          # commands kept; $HISTSIZE overrides it
ignore_dups = true   # don't keep a command repeating the one before
ignore_space = true  # don't keep a command starting with a space
"#;

/// Where the configuration file is, if there is a home to put it in.
#[must_use]
pub fn path(env: &Env) -> Option<std::path::PathBuf> {
    let base = env
        .get("XDG_CONFIG_HOME")
        .filter(|d| !d.is_empty())
        .map(std::path::PathBuf::from)
        .or_else(|| {
            env.get("HOME")
                .filter(|h| !h.is_empty())
                .map(|h| std::path::Path::new(&h).join(".config"))
        })?;
    Some(base.join("swagsh").join("config.toml"))
}

/// The configuration, and a note on the file if there is one to make.
///
/// The note says what was wrong with the file, or that it was just
/// written. A setting that cannot be used keeps its default and the
/// others still apply; a file that is not TOML at all leaves every
/// setting at its default. A missing file is written from [`TEMPLATE`].
#[must_use]
pub fn load(env: &Env) -> (Config, Option<String>) {
    let Some(path) = path(env) else {
        return (Config::default(), None);
    };
    let text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            let written = path
                .parent()
                .map_or(Ok(()), std::fs::create_dir_all)
                .and_then(|()| std::fs::write(&path, TEMPLATE));
            let note = written.map_or_else(
                |e| format!("{}: could not write it: {e}", path.display()),
                |()| format!("wrote the default settings to {}", path.display()),
            );
            return (Config::default(), Some(note));
        }
        Err(e) => return (Config::default(), Some(format!("{}: {e}", path.display()))),
    };
    let (mut config, mut problems) = parse(&text);
    problems.extend(config.repair_colors());
    let note =
        (!problems.is_empty()).then(|| format!("{}: {}", path.display(), problems.join("; ")));
    (config, note)
}

/// `text` as settings, and what was wrong with it. A setting that does not
/// fit is left out, so the rest still apply.
fn parse(text: &str) -> (Config, Vec<String>) {
    let mut problems = Vec::new();
    // A line that is not TOML is left out, and the rest read again.
    let mut text = text.to_owned();
    let mut table = loop {
        match text.parse::<toml::Table>() {
            Ok(table) => break table,
            Err(e) => {
                let message = e.message().trim_end().to_owned();
                let Some(start) = e.span().map(|span| span.start.min(text.len())) else {
                    problems.push(message);
                    return (Config::default(), problems);
                };
                let line = text[..start].matches('\n').count();
                problems.push(format!("{message} (line {})", line + 1));
                let from = text[..start].rfind('\n').map_or(0, |i| i + 1);
                let to = text[start..].find('\n').map_or(text.len(), |i| start + i);
                if from == to || problems.len() > 20 {
                    return (Config::default(), problems);
                }
                text.replace_range(from..to, "");
            }
        }
    };
    drop_unfit(&mut table, &mut Vec::new(), &mut problems);
    match Config::deserialize(toml::Value::Table(table)) {
        Ok(config) => (config, problems),
        Err(e) => {
            problems.push(e.message().trim_end().to_owned());
            (Config::default(), problems)
        }
    }
}

/// Removes from `table`, found at `path` in the file, each setting that
/// would not fit on its own, saying why.
fn drop_unfit(table: &mut toml::Table, path: &mut Vec<String>, problems: &mut Vec<String>) {
    let keys: Vec<String> = table.keys().cloned().collect();
    for key in keys {
        path.push(key.clone());
        let value = &table[&key];
        // A table is tried empty first: an unknown one goes whole.
        let alone = if value.is_table() {
            toml::Value::Table(toml::Table::new())
        } else {
            value.clone()
        };
        match fits(path, alone) {
            Err(e) => {
                problems.push(format!("{}: {}", path.join("."), e.message().trim_end()));
                match table.remove(&key) {
                    // A list keeps what fits of it.
                    Some(toml::Value::Array(items)) => {
                        let kept: Vec<toml::Value> = items
                            .into_iter()
                            .filter(|item| {
                                fits(path, toml::Value::Array(vec![item.clone()])).is_ok()
                            })
                            .collect();
                        if !kept.is_empty() {
                            table.insert(key.clone(), toml::Value::Array(kept));
                        }
                    }
                    // Whether Tab may run programs: off when unclear.
                    Some(_) if *path == ["completion", "help"] => {
                        table.insert(key.clone(), toml::Value::Boolean(false));
                    }
                    _ => {}
                }
            }
            Ok(()) => {
                if let Some(toml::Value::Table(inner)) = table.get_mut(&key) {
                    drop_unfit(inner, path, problems);
                }
            }
        }
        path.pop();
    }
}

/// Whether a file holding only `value` at `path` gives a [`Config`].
fn fits(path: &[String], value: toml::Value) -> Result<(), toml::de::Error> {
    let file = path.iter().rev().fold(value, |inner, key| {
        toml::Value::Table(std::iter::once((key.clone(), inner)).collect())
    });
    Config::deserialize(file).map(drop)
}

impl Config {
    /// Puts back the default of every color that is not a style, saying
    /// which.
    fn repair_colors(&mut self) -> Vec<String> {
        let defaults = Self::default();
        let (p, d) = (&mut self.prompt, &defaults.prompt);
        let mut colors = vec![
            (
                "prompt.directory_color",
                &mut p.directory_color,
                &d.directory_color,
            ),
            (
                "prompt.success_color",
                &mut p.success_color,
                &d.success_color,
            ),
            (
                "prompt.failure_color",
                &mut p.failure_color,
                &d.failure_color,
            ),
            ("prompt.git.color", &mut p.git.color, &d.git.color),
            (
                "prompt.duration.color",
                &mut p.duration.color,
                &d.duration.color,
            ),
        ];
        colors.push((
            "suggestions.color",
            &mut self.suggestions.color,
            &defaults.suggestions.color,
        ));
        colors.extend(self.highlight.colors_mut(&defaults.highlight));
        colors
            .into_iter()
            .filter_map(|(key, value, default)| {
                let e = ansi(value).err()?;
                value.clone_from(default);
                Some(format!("{key}: {e}"))
            })
            .collect()
    }
}

impl Highlight {
    /// Every color, by its key, with its default from `defaults`.
    const fn colors_mut<'a>(
        &'a mut self,
        defaults: &'a Self,
    ) -> [(&'static str, &'a mut String, &'a String); 11] {
        let d = defaults;
        [
            ("highlight.command", &mut self.command, &d.command),
            ("highlight.unknown", &mut self.unknown, &d.unknown),
            ("highlight.keyword", &mut self.keyword, &d.keyword),
            ("highlight.string", &mut self.string, &d.string),
            ("highlight.variable", &mut self.variable, &d.variable),
            ("highlight.operator", &mut self.operator, &d.operator),
            ("highlight.option", &mut self.option, &d.option),
            ("highlight.comment", &mut self.comment, &d.comment),
            ("highlight.path", &mut self.path, &d.path),
            ("highlight.error", &mut self.error, &d.error),
            ("highlight.bracket", &mut self.bracket, &d.bracket),
        ]
    }
}

/// The ANSI escape sequence that turns style `spec` on (`"bold red"`),
/// empty for an empty spec.
///
/// # Errors
///
/// Returns a message naming a word that is not a color or attribute.
pub fn ansi(spec: &str) -> Result<String, String> {
    let mut codes = Vec::new();
    for word in spec.split_whitespace() {
        codes.push(sgr(word).ok_or_else(|| format!("`{word}` is not a color or attribute"))?);
    }
    Ok(if codes.is_empty() {
        String::new()
    } else {
        format!("\x1b[{}m", codes.join(";"))
    })
}

/// The SGR parameters for one word of a style.
fn sgr(word: &str) -> Option<String> {
    const COLORS: [&str; 8] = [
        "black", "red", "green", "yellow", "blue", "magenta", "cyan", "white",
    ];
    let attribute = match word {
        "bold" => Some(1),
        "dim" => Some(2),
        "italic" => Some(3),
        "underline" => Some(4),
        "reverse" => Some(7),
        _ => None,
    };
    if let Some(code) = attribute {
        return Some(code.to_string());
    }
    if let Some(i) = COLORS.iter().position(|&c| c == word) {
        return Some((30 + i).to_string());
    }
    if let Some(i) = word
        .strip_prefix("bright-")
        .and_then(|c| COLORS.iter().position(|&n| n == c))
    {
        return Some((90 + i).to_string());
    }
    if let Ok(n) = word.parse::<u8>() {
        return Some(format!("38;5;{n}"));
    }
    let hex = word.strip_prefix('#').filter(|h| h.len() == 6)?;
    let channel = |i: usize| u8::from_str_radix(hex.get(i..i + 2)?, 16).ok();
    Some(format!(
        "38;2;{};{};{}",
        channel(0)?,
        channel(2)?,
        channel(4)?
    ))
}
