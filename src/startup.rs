//! The files sourced before a shell does anything else, a script's included:
//! the profile, `$ENV` and `~/.swagshrc`.

use rustix::process::{getegid, geteuid, getgid, getuid};

use crate::builtins::flow::ExitRequest;
use crate::errfmt::emit;
use crate::eval::Shell;

/// Sources the profile (login), then `$ENV` (interactive), then the rc file
/// (interactive, but not login).
///
/// A login shell reads the profile with `-c` and scripts too. `$ENV` comes
/// after the profile so the profile can set it, and before the rc file so
/// swagsh-specific settings win.
pub fn source_files(shell: &mut Shell, is_login: bool) {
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
