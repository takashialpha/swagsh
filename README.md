<div align="center">

<pre>
                         ▗▖   
                         ▐▌   
▗▟██▖█   █ ▟██▖ ▟█▟▌▗▟██▖▐▙██▖
▐▙▄▖▘▜ █ ▛ ▘▄▟▌▐▛ ▜▌▐▙▄▖▘▐▛ ▐▌
 ▀▀█▖▐▙█▟▌▗█▀▜▌▐▌ ▐▌ ▀▀█▖▐▌ ▐▌
▐▄▄▟▌▝█ █▘▐▙▄█▌▝█▄█▌▐▄▄▟▌▐▌ ▐▌
 ▀▀▀  ▀ ▀  ▀▀▝▘ ▞▀▐▌ ▀▀▀ ▝▘ ▝▘
                ▜█▛▘          
</pre>

**A fast, minimal, modern Linux shell. Named after swag, slang for stylish flair.**

**[▶ Try it in your browser](https://takashialpha.com/swagsh)**, nothing to install

[![crates.io](https://img.shields.io/crates/v/swagsh?style=flat-square&color=64b4ff&labelColor=161616)](https://crates.io/crates/swagsh)
[![License](https://img.shields.io/crates/l/swagsh?style=flat-square&color=2E8B57&label=license&labelColor=161616&v=2)](LICENSE)

</div>

---

## Try it in your browser

**[takashialpha.com/swagsh](https://takashialpha.com/swagsh)** runs swagsh without installing anything. It is the real shell, not an imitation: a small Linux starts in the page, about 4 MB, and swagsh runs on that. What you do there stays in your browser.

To have it on your own machine, see [Installation](#installation).

---

## Features

<table>
<tr>
<td width="50%">

🔧 **Shell language**

POSIX sh, plus bash's arrays, `[[ ]]`, `(( ))` and most of its other extensions; so all you expect.

</td>
<td width="50%">

🔤 **Expansions**

Parameter, brace, glob, arithmetic, and command and process substitution.

</td>
</tr>
<tr>
<td>

⚙️ **Job control**

Background jobs, `fg`/`bg`, signals and completion notices.

</td>
<td>

💬 **Interactive**

Syntax highlighting, Tab completion in a menu you move through (other programs' options and subcommands too, from their man pages or `--help`), suggestions from history and completions, vi or emacs keys, Ctrl-X Ctrl-E to edit the line in your editor, a prompt with git and timing (or your own `$PS1`), and persistent history; all set in one [config file](#configuration).

</td>
</tr>
<tr>
<td colspan="2">

📖 **Built-in help**

`help` lists every builtin; `help NAME` (or `NAME --help`) shows its options, with examples, in color on a terminal.

</td>
</tr>
</table>

---

## Performance

Measured with `hyperfine --shell=none` on Linux x86-64. Each workload is a
small script in [`bench/`](bench) looping over the one thing named; `just
bench` runs them all against bash and dash, and `just bench recursion
read-loop` just those.

| Workload | vs bash | vs dash |
|:---|:---:|:---:|
| Building a string (`s="$s$i,"`) | **~24x faster** | **~1.3x faster** |
| `while read` over a file | **~5.3x faster** | ~1.4x slower |
| Recursive function calls | **~4.2x faster** | ~1.1x slower |
| Parameter expansion (`${x##*/}`, `${x/a/b}`, ...) | **~2.9x faster** | (dash lacks `${x/a/b}`) |
| `[[ ]]` and `[ ]` conditions | **~2.9x faster** | (dash lacks `[[ ]]`) |
| `case` pattern matching | **~2.6x faster** | **~1.3x faster** |
| Arrays (`a+=(x)`, `${#a[@]}`, iterating) | **~2.5x faster** | (dash lacks arrays) |
| `eval` and many distinct variables | **~2.4x faster** | **~3.4x faster** |
| Arithmetic and `[ ]` loops | **~2.4x faster** | **~1.3x faster** |
| `printf -v` formatting | **~1.7x faster** | (dash lacks `-v`) |
| Function calls with a redirect | **~1.7x faster** | about even |
| Command substitution (`$(...)`) | **~1.3x faster** | ~1.3x slower |
| Startup (`exit 0`) | **~1.1x faster** | ~1.2x slower |
| Pipelines | about even | about even |
| Running external commands | about even | ~1.1x slower |
| `mapfile` of 50,000 lines | ~1.2x slower | (dash lacks `mapfile`) |
| Parsing a 40,000-function script | ~1.1x slower | **~1.5x faster** |
| Pathname expansion (`*/*.txt`, 2,000 files) | ~1.1x slower | ~1.4x slower |

Where dash stays ahead, the cost is mostly `fork` (a larger process to
copy) and, for globs, sorting in the locale's collation. `just
bench-scaling` checks that common idioms stay linear as they grow.

---

## Installation

**Cargo**

```sh
cargo install swagsh
```

**From source**

```sh
git clone https://github.com/takashialpha/swagsh.git
cd swagsh
just build   # binary at target/release/swagsh
```

`just build` is a thin wrapper over `cargo build --release`, the same recipe the release workflow uses; plain cargo works too if you do not have [just](https://github.com/casey/just). Run `just` to list the other recipes.

Build with the latest stable Rust: swagsh tracks the stable channel rather than supporting a minimum version, and uses new language features as they land. If cargo reports your toolchain is too old, run `rustup update stable`.

### Supported targets

| Target | Release archive | |
|:---|:---|:---|
| `x86_64-unknown-linux-gnu` | `x86_64-linux` | |
| `i686-unknown-linux-musl` | `i686-linux-musl` | 32-bit, one static binary that needs nothing else installed: for small or emulated machines |

CI tests and lints both, and every release from 1.0.2 on has an archive of
each. The second
needs no C toolchain, only `rustup target add i686-unknown-linux-musl`; in a
checkout, `just build i686-unknown-linux-musl` does the rest. `cargo install`
does not read the checkout's settings, so tell it which linker to use:

```sh
CARGO_TARGET_I686_UNKNOWN_LINUX_MUSL_LINKER=rust-lld \
    cargo install swagsh --target i686-unknown-linux-musl
```

---

## Compatibility notes

swagsh runs POSIX sh scripts, and most bash scripts.

### Beyond POSIX

Most of the bash extensions (`[[ ]]`, arrays, `$'...'`, `<(...)`, `local`)
use syntax that POSIX leaves unspecified or rejects, so they cannot change
what a POSIX script does. These few can:

- Brace expansion: `{a,b}` and `{1..3}` expand, as in bash, where POSIX
  keeps them as they are. Quote a brace to keep it.
- `cmd &>file` sends output and errors to `file`, and `a |& b` pipes both;
  in POSIX, `&>` is `&` followed by `>`. Write `cmd & >file` for that.
- A pattern can be an extended one (`@(a|b)`, `!(a)`) even when it comes
  from a variable, where POSIX matches the characters as they are.
  `shopt -u extglob` or `set -o posix` turns that off, except in `[[ ]]`;
  bash scripts turn it on themselves.
- An unquoted redirection target is split and expanded like any word, and
  must give one word, as in bash: write `>"$file"`.
- `$RANDOM` and `$SECONDS` change on their own, even once assigned, as do
  `$EPOCHSECONDS`, `$EPOCHREALTIME` and `$_`.
- Double quotes in arithmetic are dropped, as in bash: `$(( "$x" + 1 ))`.
- History expansion (`!!`, `!$`) happens at an interactive prompt, inside
  double quotes too, as in bash; `set +H` turns it off. Never in scripts.
- At an interactive prompt, `fc` without `-e` or `$FCEDIT` opens the
  config file's `editor.command`, else `$VISUAL`, `$EDITOR` or `vi`, much
  as bash does. POSIX says `ed`, which scripts still get.

### `set -o posix`

By default, as in bash, special builtins (`export`, `set`, `eval`, `.`,
`exec`, ...) act like any other, and a function can take the place of one.
`set -o posix`, or `swagsh -o posix`, follows POSIX instead:

- An error in one, a failed redirection included, ends a script.
- Assignments before one (`x=1 :`) stay.
- No function can have the name of one.
- `x=1 cmd` where `x` is readonly drops the command, rather than running it
  without the assignment.
- `. file` looks only on `$PATH`, not in the current directory after it.
- Redirection targets are neither split nor taken as patterns.
- `trap` prints signal names without `SIG`.
- A trapped signal ends a `read`; its trap otherwise runs after it, except
  for `^C` at the prompt.
- Extended patterns are off. `shopt -s extglob` after it brings them back, and
  so does `set +o posix`, if they were on before.

It leaves the rest of these notes as they are.

### Where POSIX leaves the choice

- `echo` is bash's: it takes `-n`, `-e` and `-E`, and expands backslash
  escapes only with `-e`. Use `printf` for portable output.
- Every command of a pipeline runs in a subshell, the last one too, unless
  `shopt -s lastpipe`.
- Arithmetic is on 64-bit signed integers, which wrap around on overflow.
  Division by zero is an error.
- `local`, and `declare` in a function, scope variables dynamically, as in
  bash: a function sees the variables of the functions that called it.
- `~user` for an unknown user stays as written.
- In a pattern, `[^...]` is `[!...]`.
- An expansion error (`${x?}`, an unset variable under `set -u`) ends a
  non-interactive shell; under `set -u`, with status 127, or 1 with `set -e`,
  as bash does.
- A script that does not exist exits with 127; one that cannot be read,
  with 126.
- A here-document that runs into the end of input ends there, with a
  warning.
- A `'` inside a double-quoted `${...}`, as in `"${x:-it's}"`, is an
  ordinary character, as in dash; in a `#` or `%` pattern it quotes.
- `^D` in the middle of a command ends an interactive shell, as at a fresh
  prompt; with stopped jobs, only the second time, and under
  `set -o ignoreeof`, only after more than ten in a row.
- A parenthesis inside `$(( ))` counts even when quoted, as in
  `$(( $(echo ")") ))`: put such a substitution in a variable first.
- A function name can have characters beyond a POSIX name (`a-b`, `a.b`),
  as in bash, but no quoting or expansions.
- Aliases expand in scripts too, as POSIX says. bash expands them only in
  its POSIX mode or with `shopt -s expand_aliases`.
- Commands read from a pipe on standard input are read a byte at a time,
  so that the commands they run can read the rest of it.
- `set`, `export -p`, `readonly -p`, `alias` and `trap` print text that
  reads back as the same settings. `set -o`, `shopt` and `kill -l` print
  bash's layout.

### Where it differs from bash, on purpose

- `.*` never matches `.` or `..` (as in bash 5.2 and later).
- Associative arrays list their keys in sorted order.
- A command substitution keeps `set -e`, as POSIX says and bash's POSIX mode
  does. `shopt -u inherit_errexit` gives bash's default.
- The `DEBUG` trap runs before simple commands only, not before `for`,
  `case`, `[[ ]]` and the like.
- A `for` or `select` variable that is not a plain name (`for 1x in ...`) is
  a syntax error, where bash reports it only when the loop runs.
- The status of `! cmd &` is the negated one, as POSIX says; bash's is not.
- `swagsh -h` is `--help`: use `-o hashall` for bash's `-h`.
- `BASH_VERSION` is unset; scripts can check `SWAGSH_VERSION` instead.
- `shopt` takes the options `shopt` lists, and rejects the rest by name.
- `$-` lists only the options swagsh has.
- `printf '%a'` prints the same number in a different hexadecimal form:
  `0x1p+0` for 1, as C's `printf` does, where bash prints `0x8p-3`.
- `declare -f` and `type` print functions in swagsh's own style (`${name}`
  for `$name`, single quotes where nothing expands). It reads back as the
  same function.

---

## Configuration

An interactive shell reads `~/.config/swagsh/config.toml`
(`$XDG_CONFIG_HOME/swagsh/config.toml` if that is set). The first one to
start writes it, with every setting at its default and a comment on what
each does. Any section or key can be deleted to go back to its default. A
mistake in the file is reported at startup, and only the settings it
touches keep their defaults; a value that would let Tab run programs is
turned off instead. Scripts never read it.

```toml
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
```

A color is any mix of names (`red`, `bright-blue`), attributes (`bold`,
`dim`, `italic`, `underline`, `reverse`), a 256-color number, and
`#rrggbb`, separated by spaces.

The prompt is the first of these that is set:

1. `$PS1`. swagsh never sets it, so it is only set when you set it, in
   `~/.swagshrc` for example, or when it comes from the environment.
   `unset PS1` goes back to the next one.
2. `prompt.format` in this file.
3. swagsh's own: the directory, the git branch and its state, and how long
   the last command took when that was long; then, on the line under them,
   `❯` in green, or in red after a command that failed. The `[prompt]`
   keys and sections style it.

   ```
   ~/code/swagsh on main *?↑2 took 1m27s
   ❯
   ```

`$PS1` and `prompt.format` take the same escapes as bash's `$PS1` (`\w`,
`\u`, `\h`, `\$`, ...), plus two of swagsh's own. Each of the two has a
space before it, and is empty when there is nothing to show:

- `\g`: the git branch and its state, as `[prompt.git]` says.
- `\c`: how long the last command took, as `[prompt.duration]` says.

So `format = "\\w\\g\\c \\$ "` gives `~/code/swagsh main * 3.2s $` (TOML
doubles the backslashes). The branch is read from `.git` directly, so
`show = "branch"` keeps the prompt instant in a very large repository.

Startup files are separate, and are shell scripts:

- `/etc/profile`, then `~/.swagsh_profile`: a login shell (`-l`, with `-c` or a
  script too). If your system's `/etc/profile` sets `$PS1`, `unset PS1` in
  `~/.swagsh_profile` brings back swagsh's own prompt.
- The file `$ENV` names: an interactive shell (`-i` included), login or not.
- `~/.swagshrc`: an interactive shell that is not a login shell. To have it in
  both, source it from `~/.swagsh_profile`, as is done with bash's.

They are read in that order, and `--no-rc` skips them all. `startup.run` comes
after them, so it can use what they define, and only at a prompt: a greeting
such as `fastfetch` belongs there rather than in `~/.swagshrc`, which
`swagsh -ic` reads too.

---

## Contributing

Issues and pull requests are welcome. Open an issue before starting work on a large change.

Every command CI runs is a [`just`](https://github.com/casey/just) recipe, and
the workflows call those recipes rather than repeating the flags, so a green
local run and a green pipeline cannot mean two different things. `just` on its
own lists what there is; `just check` is the whole gate:

```sh
just check          # fmt, lint and test on both targets, boundaries, deps, fuzz-build
just test i686-unknown-linux-musl  # one step, on one target
just bench          # time swagsh against bash and dash (needs hyperfine)
just bench-scaling  # fail if a common idiom grows faster than linearly
just fuzz parse     # fuzz one target (needs nightly and cargo-fuzz)
just clean          # target/, and the corpus/artifacts cargo does not own
```

### Interactive features stay interactive

Highlighting, completion, the banner and the configuration file must never
change how a script runs, or how fast. They live in `src/repl.rs` and
`src/repl/`, which use the interpreter and which only `main` starts. The
interpreter never uses them, nor `src/startup.rs`, which sources the startup
files: `just boundaries` fails if it does. What both need sits lower:
`src/eval/prompt.rs` expands prompt escapes (for `${x@P}` and `$PS4` too),
and `src/paint.rs` decides on color. swagsh's own output (errors, job
states, `set -o` and `shopt` listings, help pages) is colored only through
that and the help page styles, and only when it goes to a terminal with
`$NO_COLOR` unset, so what a script pipes or captures stays plain text.

### One module owns the unsafe

The syscall surface is deliberately confined, and `just boundaries` enforces it
because Rust has no way to express it as a lint: **all unsafe code lives in
`src/sys.rs`.** It is the only place that names `libc::`, converts a raw file
descriptor, defines an `unsafe fn` or calls an unchecked std function. It
holds what rustix does not expose publicly (`fork`, `execve`, `sigaction`,
`sigprocmask`, and a few C library services) and the safe descriptor
wrappers everything else uses. Elsewhere, `unsafe` appears only around calls
to its own unsafe functions (`fork`, `execve`, and those that set signal
handling), whose contracts the caller must keep.

Everything else goes through rustix's stable public API.

The parser and other pure interpreter internals are fuzz-tested; see
[`fuzz/README.md`](fuzz/README.md) for targets and how to run them.
