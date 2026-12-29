//! What the prompt shows of the git repository it is in: the branch, read
//! from `.git` without running git, and the state of the work tree, from
//! `git status`.

use std::fmt::Write as _;
use std::io::Read as _;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use rustix::event::{PollFd, PollFlags, Timespec, poll};

use crate::env::Env;

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Info {
    /// The branch, or the first digits of the commit when none is checked
    /// out.
    pub branch: String,
    pub changed: bool,
    pub staged: bool,
    pub untracked: bool,
    pub ahead: u64,
    pub behind: u64,
}

impl Info {
    /// The branch and its state as the prompt shows them: `main *+?`, then
    /// arrows with the commits ahead and behind.
    #[must_use]
    pub fn render(&self) -> String {
        let mut marks = String::new();
        for (on, mark) in [
            (self.changed, '*'),
            (self.staged, '+'),
            (self.untracked, '?'),
        ] {
            if on {
                marks.push(mark);
            }
        }
        if self.ahead > 0 {
            let _ = write!(marks, "↑{}", self.ahead);
        }
        if self.behind > 0 {
            let _ = write!(marks, "↓{}", self.behind);
        }
        if marks.is_empty() {
            self.branch.clone()
        } else {
            format!("{} {marks}", self.branch)
        }
    }
}

/// The repository `dir` is in, if any; with `status`, its state too, when
/// git can be found on the shell's `$PATH`.
#[must_use]
pub fn info(dir: &Path, status: bool, env: &Env) -> Option<Info> {
    let git_dir = git_dir(dir)?;
    let head = read_small(&git_dir.join("HEAD"))?;
    let head = head.trim();
    let branch = head.strip_prefix("ref: ").map_or_else(
        || head.get(..7).unwrap_or(head),
        |r| r.strip_prefix("refs/heads/").unwrap_or(r),
    );
    // The file is anyone's to write: no escape sequence reaches the terminal.
    let branch = branch.chars().filter(|c| !c.is_control()).collect();
    let mut info = Info {
        branch,
        ..Info::default()
    };
    if status && let Some(git) = find_git(env) {
        read_status(&git, dir, env, &mut info);
    }
    Some(info)
}

/// The `.git` directory of the repository `dir` is in. In a linked work
/// tree or a submodule, `.git` is a file naming it. As git does, a `.git`
/// someone else owns is not used: another user could plant one in `/tmp`.
fn git_dir(dir: &Path) -> Option<PathBuf> {
    let uid = rustix::process::getuid().as_raw();
    for d in dir.ancestors() {
        let dot = d.join(".git");
        let Ok(meta) = std::fs::metadata(&dot) else {
            continue;
        };
        if meta.uid() != uid {
            return None;
        }
        if meta.is_dir() {
            return Some(dot);
        }
        return read_small(&dot)?
            .strip_prefix("gitdir:")
            .map(|path| d.join(path.trim()));
    }
    None
}

/// The text of `path` if it is a regular file of at most a few KiB: a
/// FIFO would block the prompt, and a device could be endless.
fn read_small(path: &Path) -> Option<String> {
    // Non-blocking, or opening a FIFO would wait for a writer.
    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(rustix::fs::OFlags::NONBLOCK.bits().cast_signed())
        .open(path)
        .ok()?;
    if !file.metadata().ok()?.is_file() {
        return None;
    }
    let mut text = String::new();
    file.take(4096).read_to_string(&mut text).ok()?;
    Some(text)
}

fn find_git(env: &Env) -> Option<PathBuf> {
    env.get("PATH")?
        .split(':')
        .filter(|dir| !dir.is_empty())
        .map(|dir| Path::new(dir).join("git"))
        .find(|path| {
            std::fs::metadata(path)
                .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
        })
}

/// How long the prompt waits for `git status`; past it, only the branch
/// is shown.
const STATUS_TIMEOUT: Duration = Duration::from_millis(500);

/// Fills in the state of the work tree from `git status`, run with the
/// shell's exported variables. The fsmonitor (a command the repository's
/// config names) and the untracked cache are turned off.
fn read_status(git: &Path, dir: &Path, env: &Env, info: &mut Info) {
    let child = Command::new(git)
        .args([
            "-c",
            "core.fsmonitor=false",
            "-c",
            "core.untrackedCache=false",
            "--no-optional-locks",
            "status",
            "--porcelain=v2",
            "--branch",
        ])
        .current_dir(dir)
        .env_clear()
        .envs(env.exported())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn();
    let Ok(mut child) = child else { return };
    let text = child
        .stdout
        .take()
        .and_then(|out| read_until(out, Instant::now() + STATUS_TIMEOUT));
    if text.is_none() {
        let _ = child.kill();
    }
    let succeeded = child.wait().is_ok_and(|s| s.success());
    if let (true, Some(text)) = (succeeded, text) {
        parse_status(&String::from_utf8_lossy(&text), info);
    }
}

/// All of `out`, if it reaches its end before `deadline`.
fn read_until(mut out: std::process::ChildStdout, deadline: Instant) -> Option<Vec<u8>> {
    let mut text = Vec::new();
    let mut buf = [0u8; 8192];
    loop {
        let left = deadline.checked_duration_since(Instant::now())?;
        let left = Timespec::try_from(left).ok()?;
        let mut fds = [PollFd::new(&out, PollFlags::IN)];
        if poll(&mut fds, Some(&left)).ok()? == 0 {
            return None;
        }
        match out.read(&mut buf) {
            Ok(0) => return Some(text),
            Ok(n) => text.extend_from_slice(&buf[..n]),
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(_) => return None,
        }
    }
}

/// Reads `git status --porcelain=v2 --branch` output into `info`.
pub(crate) fn parse_status(text: &str, info: &mut Info) {
    for line in text.lines() {
        if let Some(counts) = line.strip_prefix("# branch.ab ") {
            for count in counts.split_whitespace() {
                if let Some(n) = count.strip_prefix('+') {
                    info.ahead = n.parse().unwrap_or(0);
                } else if let Some(n) = count.strip_prefix('-') {
                    info.behind = n.parse().unwrap_or(0);
                }
            }
        } else if let Some(entry) = line.strip_prefix("1 ").or_else(|| line.strip_prefix("2 ")) {
            let xy = entry.as_bytes();
            info.staged |= xy.first().is_some_and(|&x| x != b'.');
            info.changed |= xy.get(1).is_some_and(|&y| y != b'.');
        } else if line.starts_with("u ") {
            info.changed = true;
        } else if line.starts_with("? ") {
            info.untracked = true;
        }
    }
}
