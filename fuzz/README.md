# Fuzzing swagsh

`cargo fuzz` targets for the pure parts of the interpreter: parsing, and
the string helpers behind expansions. For any input they must never panic
and never hang; a syntax error is an `Err` or a fallback value. Code that
forks, execs or handles signals is not fuzzed.

## Prerequisites

```sh
rustup toolchain install nightly   # cargo-fuzz needs nightly (sanitizer support)
cargo install cargo-fuzz
```

## Running

From the repo root (CI calls the same recipes):

```sh
just fuzz-list            # the targets
just fuzz parse           # one target, 60s
just fuzz parse 120       # one target, 120s
just fuzz-all             # every target, 60s each
just fuzz-build           # compile them only (what CI checks)
```

CI builds the targets on every push. The fuzz workflow runs each one for
10 minutes on a pull request, 30 minutes weekly, or as long as asked when
started by hand, and keeps the corpus between runs.

## Targets

| Target | Exercises | Why it's a good target |
|---|---|---|
| `parse` | Parsing a script (lexing and grammar together) | Highest-value target: the whole grammar, in one call |
| `eval_arith` | Arithmetic expansion, `$(( ))` | No fallback value, so any panic is unambiguously a bug |
| `unescape` | Escape-sequence expansion (`echo -e`/`printf`) | Hand-walks bounded digit runs, the kind of manual indexing that panics on an off-by-one |
| `param_expand` | Glob/pattern matching and `${var...}` operators | Bundled into one target since none is individually large enough for its own corpus |
| `unparse` | Printing a function back (`declare -f`), then parsing that | Checks a property, not just "no panic": what is printed must parse, and print the same again |
| `glob_ops` | `${x#pat}`, `${x%pat}`, `${x/pat/rep}` against a brute-force reference | Checks results, not just "no panic": the one-pass matcher must agree with `glob_match` on every substring |
| `brace` | Brace expansion (`{a,b}`, `{1..9..2}`) | Splits ranges and nested lists by hand, and has size limits that must hold |
| `histexpand` | History expansion at the prompt (`!!`, `!$`, `:s/a/b/`) | Hand-written parser indexing into the words of a fuzzed history |
| `interactive` | What the prompt runs on each key and on Tab (highlighting, suggestions, completion), the man page and `--help` readers, and the menu's layout | A release build aborts on a panic, which here ends the user's shell; man pages and `--help` stay off so no program runs |

## On a crash or a slow-unit report

```sh
cargo +nightly fuzz tmin <target> fuzz/artifacts/<target>/<file>   # minimize
cargo +nightly fuzz run <target> fuzz/artifacts/<target>/minimized-...   # reproduce
```

A slow unit is a bug like a crash: an input that makes a matcher go
exponential is a real hang.

## Not a workspace member

`fuzz/` depends on the shell through `path = ".."`, as `cargo fuzz init`
sets it up, so the main crate is never built with nightly and sanitizers.
So `cargo clean` at the root leaves `fuzz/target`, and nothing of cargo's
removes `corpus/`, `artifacts/` or `coverage/`; `just clean` removes all
four.

It also does not inherit the main crate's `[lints]`: `fuzz/Cargo.toml`
keeps its own copy, by hand, which also forbids `unsafe_code`,
`print_stdout`/`print_stderr` and `exit`, as a fuzz target needs none of
them.
