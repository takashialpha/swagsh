# Every command CI runs lives here, and CI calls these recipes, so a local
# run and the pipeline check the same thing. `fuzz/` is a separate crate (see
# fuzz/README.md), hence its own recipes.

# the supported target that is not the usual host: 32-bit, statically linked
i686 := "i686-unknown-linux-musl"

# list what there is to run
default:
    @just --list --unsorted

# build the shell; TARGET is optional (e.g. x86_64-unknown-linux-gnu)
build target="":
    cargo build --release {{ if target == "" { "" } else { "--target " + target } }}

# everything CI runs
check: fmt lint (lint i686) test (test i686) boundaries deps fuzz-build

# time swagsh against bash and dash; NAMES picks workloads from bench/
bench *names: build
    sh bench/run.sh {{ names }}

# check that common idioms scale linearly (catches accidental quadratics)
bench-scaling: build
    sh bench/scaling.sh

# check formatting
fmt:
    cargo fmt --all -- --check

# lint with the crate's own strict lint set; TARGET is optional
lint target="":
    cargo clippy --all-targets {{ if target == "" { "" } else { "--target " + target } }} -- -D warnings

# run the test suite; TARGET is optional, and must be one this machine can run
test target="":
    cargo test --verbose {{ if target == "" { "" } else { "--target " + target } }}

# check for unused dependencies
deps:
    cargo shear

# keep unsafe code inside src/sys.rs, and interactive features out of scripts' way
boundaries:
    #!/bin/sh
    set -eu
    # Outside it, `unsafe` may only call its unsafe functions. Comment lines
    # are skipped.
    stray=$(grep -rnE 'libc::|borrow_raw|from_raw_fd|unsafe fn|_unchecked|env::(set|remove)_var' \
        src --include='*.rs' | grep -v ': *//' | grep -v '^src/sys\.rs:' || true)
    if [ -n "$stray" ]; then
        echo "error: unsafe code outside src/sys.rs:" >&2
        echo "$stray" | sed 's/^/  /' >&2
        exit 1
    fi
    # The interpreter must not reach the interactive layer or the startup
    # files, nor what colors its output reach the interpreter.
    stray=$( {
        grep -rnE '\b(repl|startup)::' src --include='*.rs' \
            | grep -vE '^src/(repl/.*|repl|startup|main|tests)\.rs:'
        grep -nE '\b(eval|builtins|repl)::' src/paint.rs src/env.rs
    } | grep -v ': *//' || true)
    if [ -n "$stray" ]; then
        echo "error: a lower layer uses a higher one:" >&2
        echo "$stray" | sed 's/^/  /' >&2
        exit 1
    fi
    echo "boundaries ok"

# check every fuzz target still compiles against the current interpreter
fuzz-build:
    cargo build --manifest-path fuzz/Cargo.toml

# the fuzz targets cargo-fuzz can see
fuzz-list:
    @cargo fuzz list --fuzz-dir fuzz

# fuzz one target for SECONDS (cargo-fuzz needs nightly)
fuzz target seconds="60":
    #!/bin/sh
    set -eu
    # cargo-fuzz targets the triple it was built for, and prebuilt ones are
    # musl, which ASan rejects: pin the host's. Brace expansion can reach its
    # 64 MiB cap, near libFuzzer's 2 GiB default under ASan: allow 4 GiB.
    host=$(rustc +nightly -vV | sed -n 's/^host: //p')
    cargo +nightly fuzz run --target "$host" {{ target }} -- -max_total_time={{ seconds }} -rss_limit_mb=4096 -timeout=60

# fuzz every target for SECONDS each
fuzz-all seconds="60":
    #!/bin/sh
    set -eu
    # Triple and memory limit as in `fuzz`.
    host=$(rustc +nightly -vV | sed -n 's/^host: //p')
    for t in $(cargo fuzz list --fuzz-dir fuzz); do
        echo "== $t =="
        cargo +nightly fuzz run --target "$host" "$t" -- -max_total_time={{ seconds }} -rss_limit_mb=4096 -timeout=60
    done

# throw away everything built, including what cargo does not own
clean:
    #!/bin/sh
    set -eu
    cargo clean
    # fuzz/ is a separate crate, and its corpus/artifacts/coverage are not
    # cargo's (see fuzz/README.md).
    cargo clean --manifest-path fuzz/Cargo.toml
    rm -rf fuzz/corpus fuzz/artifacts fuzz/coverage
    echo "removed target/, fuzz/target, fuzz/{corpus,artifacts,coverage}"
