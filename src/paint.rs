//! Color in swagsh's own output (errors, job states, listings), only where
//! it goes to a terminal, `$NO_COLOR` is unset and `$TERM` is not `dumb`.

use std::borrow::Cow;
use std::sync::atomic::{AtomicBool, Ordering};

use crate::eval::Shell;

pub const ERROR: &str = "1;31";
pub const GOOD: &str = "32";
pub const WARN: &str = "33";
pub const DIM: &str = "2";

/// [`refused`] as the interactive shell last saw its variables, for
/// output that has no shell at hand. Scripts go by the environment they
/// were started with.
static NO_COLOR: AtomicBool = AtomicBool::new(false);

/// Records whether `shell`'s variables refuse color.
pub fn note(shell: &Shell) {
    NO_COLOR.store(refused(shell), Ordering::Relaxed);
}

/// Whether `$NO_COLOR` or `TERM=dumb` in `shell` rule color out.
#[must_use]
pub fn refused(shell: &Shell) -> bool {
    shell.env.get("NO_COLOR").is_some() || shell.env.get("TERM").is_some_and(|t| t == "dumb")
}

/// Whether color is ruled out, as the shell last noted or the process
/// environment says.
#[must_use]
pub fn no_color() -> bool {
    NO_COLOR.load(Ordering::Relaxed)
        || std::env::var_os("NO_COLOR").is_some()
        || std::env::var_os("TERM").is_some_and(|t| t == "dumb")
}

/// Whether standard error should be in color.
#[must_use]
pub fn stderr() -> bool {
    !no_color() && rustix::termios::isatty(std::io::stderr())
}

/// Whether standard output should be in color, as `shell` sees it.
#[must_use]
pub fn stdout(shell: &Shell) -> bool {
    !refused(shell) && rustix::termios::isatty(std::io::stdout())
}

/// `text` in SGR style `sgr` when `on`.
#[must_use]
pub fn paint<'a>(text: &'a str, sgr: &str, on: bool) -> Cow<'a, str> {
    if on {
        Cow::Owned(format!("\x1b[{sgr}m{text}\x1b[0m"))
    } else {
        Cow::Borrowed(text)
    }
}
