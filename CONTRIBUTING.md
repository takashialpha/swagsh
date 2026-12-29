# Contributing to swagsh

Issues and pull requests are welcome. Please open an issue before starting work
on a large change.

## Before you push

```sh
just check
```

This runs formatting, lints and tests on both supported targets, the module
boundaries, the unused dependency check and a build of the fuzz targets: the
same recipes CI calls, so a green local run is a green CI run. Install
[just](https://github.com/casey/just) with your package manager or
`cargo install just`; `just deps` also needs `cargo install cargo-shear`.

Run `just` on its own to list every recipe. The ones you are likely to want:

```sh
just test                          # one step, on this machine's target
just test i686-unknown-linux-musl  # the same step on the 32-bit target
just bench          # time swagsh against bash and dash (needs hyperfine)
just bench-scaling  # fail if a common idiom grows faster than linearly
just fuzz parse     # fuzz one target (needs nightly and cargo-fuzz)
just clean          # target/, and the corpus/artifacts cargo does not own
```

Every command CI runs lives in the `justfile`. If a check changes, change the
recipe rather than spelling flags out in a workflow, so the two cannot drift.

swagsh tracks the latest stable Rust, so new language features can be used the
day they stabilise. `rust-toolchain.toml` pins the channel to `stable` and
lists the 32-bit target; keep yours current with `rustup update stable` before
blaming a build failure on the code. `rust-version` in `Cargo.toml` is the
stable of the day, not a support floor: raise it when the channel moves, as
part of cutting a release.

The lint set lives in `Cargo.toml` rather than in CI flags, so a plain
`cargo build` denies the same compiler warnings the pipeline does. It is strict
on purpose: clippy with `pedantic`, `nursery` and a selection of `restriction`.
Fix the code rather than silence a lint. An `#[allow]` that cannot be avoided
needs a comment saying why, and changing the lint set belongs in its own pull
request.

## Text

Documentation is ASCII, and so are the comments in `src/`, with two exceptions.
What swagsh itself draws or writes is shown as it is: the logo, the prompt and
its git marks, and the config file. `LICENSE` reproduces the GPL text verbatim
and must not be retyped. In code, other characters belong only in strings: that
same output, and test input.

Nowhere in the repository uses an en or em dash. Reach for a colon, a
semicolon, a comma or parentheses instead.

Comments are few, and explain *why*, not *what*: a POSIX or bash quirk, an
invariant, a trap for the next reader. Leave out the history of a bug, section
banners, and anything that restates the code. Every `unsafe` block has a
`// SAFETY:` comment. The `///` lines on a builtin's options are its help text,
so write them for users.

## Behaviour

**POSIX first, then bash.** Where POSIX says what happens, do that. For
anything beyond it, do what bash does. Before settling a question, run the case
through `dash` and `bash` (and `bash --posix`) and compare output, errors and
exit status.

**A difference on purpose is documented.** If swagsh should not do what bash
does, README.md says so in "Where it differs from bash, on purpose". One that
is not listed there is a bug.

**`set -o posix` means POSIX.** Where bash's default breaks the standard, the
default may follow bash, but that mode follows the standard.

## Rust

**Nothing panics.** `unwrap`, `expect`, `panic!`, `unreachable!`, `todo!` and
`unimplemented!` are denied: a release aborts on a panic, and here that ends
somebody's login session. Return an error, or restructure so that the
impossible case cannot be written.

**A slow input is a bug.** Scripts loop over what they are given, so an idiom
that is quadratic, or a pattern that backtracks exponentially, hangs a real
shell. `just bench-scaling` catches the common ones.

**Bytes are not always text.** Filenames, variables and command output may hold
invalid UTF-8. Whatever enters or leaves the shell goes through `src/bytes.rs`,
which carries such bytes through a `String` and back.

**Source bytes can look like quote markers.** The lexer marks quoted text with
the bytes 0x01 to 0x03, so code that pushes source text into a word must escape
those bytes first.

**The scanner follows the lexer.** `src/lexer/scan.rs` finds where `$(...)` and
`${...}` end without parsing what is inside. A new lexer rule about quotes,
comments or here-documents needs its twin there.

**Input read ahead is given back.** `read` and `mapfile` buffer their input. New
code that forks, execs or changes file descriptors must return what was not
used, or the next command misses it.

## Layout

A module with children is `foo.rs` alongside a `foo/` directory; there are no
`mod.rs` files, and clippy enforces it.

**Interactive features stay interactive.** Highlighting, completion, the banner
and the configuration file must never change how a script runs, or how fast.
They live in `src/repl.rs` and `src/repl/`, which use the interpreter and which
only `main` starts. The interpreter never uses them, nor `src/startup.rs`,
which sources the startup files: `just boundaries` fails if it does. What both
need sits lower: `src/eval/prompt.rs` expands prompt escapes (for `${x@P}` and
`$PS4` too), and `src/paint.rs` decides on color.

**Captured output stays plain.** swagsh's own output (errors, job states,
`set -o` and `shopt` listings, help pages) is colored only through
`src/paint.rs` and the help page styles, and only when it goes to a terminal
with `$NO_COLOR` unset.

**One module owns the unsafe.** Rust has no lint for this, so `just boundaries`
checks it: `src/sys.rs` is the only place that names `libc::`, converts a raw
file descriptor, defines an `unsafe fn` or calls an unchecked std function. It
holds what rustix does not expose publicly (`fork`, `execve`, `sigaction`,
`sigprocmask`, and a few C library services) and the safe descriptor wrappers
everything else uses. Elsewhere, `unsafe` appears only around calls to its own
unsafe functions (`fork`, `execve`, and those that set signal handling), whose
contracts the caller must keep. Everything else goes through rustix's stable
public API.

## Targets

`x86_64-unknown-linux-gnu` and `i686-unknown-linux-musl` are both supported and
both tested. The second is what the browser demo runs, so a change must not
assume 64-bit integers from the C library, or glibc.

## Tests

Tests live in one module, `src/tests.rs`: no scripts with expected output, and
no second place to look. A bug fix comes with a test that fails without it.
Most run a snippet and check the variables it leaves behind.

They share one process and run in parallel, so a test must not change what
belongs to the whole process: the current directory, traps, jobs, or file
descriptors by number. Put such a snippet inside `$( )`, which forks.

The parser and other pure parts of the interpreter are fuzz-tested as well; see
[fuzz/README.md](fuzz/README.md). A new hand-written parser deserves a target
there.

## Commits and pull requests

Keep commits focused: a formatting sweep, a lint change and a behaviour change
are three commits, not one. Say what a user would notice, and for a change in
behaviour, what `bash` and `dash` do with the same input. If it touches the
prompt or completion, name the terminal you tested in.
