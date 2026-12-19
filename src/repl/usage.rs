//! The options and subcommands a program lists in its `--help`, for one
//! with no man page.
//!
//! Only compiled programs are asked: a script may ignore
//! its arguments and do whatever it does. One that does so anyway runs in
//! an empty directory of its own, out of the way of the user's files.

use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;

use super::manpage::{self, ManOption, Page};

/// What completion takes from a program's `--help`.
#[derive(Debug, Default)]
pub struct Help {
    pub page: Arc<Page>,
    /// Each subcommand, with what it does.
    pub subcommands: Vec<(String, String)>,
}

/// The `--help` of `program`, the file of command `name`, or of its
/// subcommand `sub`; `None` if it is not a compiled program or lists
/// nothing.
#[must_use]
pub fn ask(program: &Path, name: &str, sub: Option<&str>) -> Option<Help> {
    if !is_compiled(program) {
        return None;
    }
    let scratch = Scratch::new()?;
    let mut command = Command::new(program);
    command
        .args(sub)
        .arg("--help")
        .env("NO_COLOR", "1")
        .current_dir(scratch.path());
    let out = manpage::output_of(&mut command)?;
    let name = sub.map_or_else(|| name.to_owned(), |sub| format!("{name}-{sub}"));
    let help = parse(&String::from_utf8_lossy(&out), &name);
    (!help.page.options.is_empty() || !help.subcommands.is_empty()).then_some(help)
}

/// A new empty directory, private to the user, removed with whatever was
/// left in it when this is dropped.
pub struct Scratch(PathBuf);

impl Scratch {
    #[must_use]
    pub fn new() -> Option<Self> {
        use std::os::unix::fs::DirBuilderExt as _;
        use std::sync::atomic::{AtomicUsize, Ordering};
        static MADE: AtomicUsize = AtomicUsize::new(0);
        let path = std::env::temp_dir().join(format!(
            "swagsh-help-{}-{}",
            std::process::id(),
            MADE.fetch_add(1, Ordering::Relaxed)
        ));
        // Fails on a path already there, such as one planted by another user.
        std::fs::DirBuilder::new().mode(0o700).create(&path).ok()?;
        Some(Self(path))
    }

    #[must_use]
    pub fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Whether `program` is an ELF file rather than a script.
fn is_compiled(program: &Path) -> bool {
    let mut magic = [0u8; 4];
    std::fs::File::open(program)
        .and_then(|mut f| f.read_exact(&mut magic))
        .is_ok()
        && magic == *b"\x7fELF"
}

/// An entry read, to give it the description some programs put on the
/// next line.
#[derive(Clone, Copy)]
enum Entry {
    Option(usize),
    Subcommand(usize),
}

/// The options and subcommands in `text`, the `--help` of command `name`
/// (`cargo-build` for `cargo build`).
///
/// An option is an indented line
/// starting with `-`; a subcommand, an indented line under a heading that
/// names commands (`Commands:`, `Available Commands:`). Either is followed
/// by what it does, after two spaces or on the next, deeper line.
#[must_use]
pub fn parse(text: &str, name: &str) -> Help {
    let mut options: Vec<ManOption> = Vec::new();
    let mut subcommands: Vec<(String, String)> = Vec::new();
    let mut usage = String::new();
    let mut in_usage = false;
    let mut in_commands = false;
    // The entry last read, its indentation, and whether it has a description.
    let mut last: Option<(Entry, usize, bool)> = None;
    for line in text.lines() {
        let line = line.trim_end();
        let body = line.trim_start();
        let indent = line.len() - body.len();
        if body.is_empty() {
            in_usage = false;
            continue;
        }
        if indent == 0 {
            last = None;
            if body
                .get(..6)
                .is_some_and(|w| w.eq_ignore_ascii_case("usage:"))
            {
                usage.push_str(&body[6..]);
                in_usage = true;
            } else if body.ends_with(':') {
                in_usage = false;
                in_commands = body.to_ascii_lowercase().contains("command");
            }
            continue;
        }
        if in_usage {
            usage.push(' ');
            usage.push_str(body);
            continue;
        }
        // A deeper line goes on with the entry before; one starting with
        // `-` is an option of its own (`--list` under `-V, --version`).
        if let Some((entry, at, described)) = last
            && indent > at
            && !body.starts_with('-')
        {
            if !described {
                let what = first_sentence(body);
                match entry {
                    Entry::Option(i) => options[i].what = what,
                    Entry::Subcommand(i) => subcommands[i].1 = what,
                }
                last = Some((entry, at, true));
            }
            continue;
        }
        let (tag, what) = body
            .split_once("  ")
            .or_else(|| body.split_once('\t'))
            .map_or((body, ""), |(tag, what)| (tag.trim(), what.trim()));
        if tag.starts_with('-') {
            let words = manpage::option_words(tag);
            if !words.is_empty() {
                last = Some((Entry::Option(options.len()), indent, !what.is_empty()));
                options.push(ManOption {
                    words,
                    tag: tag.to_owned(),
                    what: first_sentence(what),
                });
            }
        } else if in_commands
            && let Some(sub) = tag.split(',').next().map(str::trim)
            && is_name(sub)
        {
            last = Some((
                Entry::Subcommand(subcommands.len()),
                indent,
                !what.is_empty(),
            ));
            subcommands.push((sub.to_owned(), first_sentence(what)));
        }
    }
    subcommands.sort();
    subcommands.dedup_by(|a, b| a.0 == b.0);
    Help {
        page: Arc::new(Page {
            options,
            operands: usage.trim().is_empty() || manpage::takes_operands(&usage, name),
        }),
        subcommands,
    }
}

/// Whether `word` can be a subcommand's name.
fn is_name(word: &str) -> bool {
    word.chars()
        .next()
        .is_some_and(|c| c.is_ascii_alphanumeric())
        && word
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "-_.:".contains(c))
}

/// The first sentence of `text`: what a long description starts with.
fn first_sentence(text: &str) -> String {
    let end = text.find(". ").map_or(text.len(), |i| i + 1);
    text[..end].trim_end_matches('.').to_owned()
}
