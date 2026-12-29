//! The files sourced before a shell does anything else, a script's included:
//! the profiles, `$ENV` and `~/.swagshrc`.

use std::path::{Path, PathBuf};

use rustix::process::{getegid, geteuid, getgid, getuid};

use crate::builtins::flow::ExitRequest;
use crate::errfmt::{emit, strerror};
use crate::eval::Shell;

/// The system's profile, which sets up `$PATH` and the like for every login
/// shell.
const SYSTEM_PROFILE: &str = "/etc/profile";

/// Sources the profiles (login), then `$ENV` (interactive), then the rc file
/// (interactive, but not login).
///
/// A login shell reads the profiles with `-c` and scripts too, the system's
/// first so that the user's can change what it set. `$ENV` comes after them
/// so they can set it, and before the rc file so swagsh-specific settings
/// win.
pub fn source_files(shell: &mut Shell, is_login: bool) {
    if is_login {
        source_if_exists(shell, Path::new(SYSTEM_PROFILE));
    }
    let home = shell.env.get("HOME").map(PathBuf::from);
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

pub(crate) fn source_if_exists(shell: &mut Shell, path: &Path) {
    let src = match std::fs::read(path) {
        Ok(bytes) => crate::bytes::decode_owned(bytes),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return,
        Err(e) => {
            emit(format!("{}: {}", path.display(), strerror(e)));
            return;
        }
    };
    // As `source` does, so that the file can `return`.
    shell
        .sources
        .push(crate::bytes::from_os(path.as_os_str()).into());
    shell.sourcing += 1;
    let result = shell.run_source(&src, &format!("{}: ", path.display()));
    shell.sourcing -= 1;
    shell.sources.pop();
    if let Err(e) = crate::eval::catch_return(result) {
        match e.downcast_ref() {
            Some(ExitRequest(code)) => shell.exit(*code),
            None => emit(e),
        }
    }
}
