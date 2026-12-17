# Every command CI runs lives here, and CI calls these recipes, so a local
# run and the pipeline check the same thing. `fuzz/` is a separate crate (see
# fuzz/README.md), hence its own recipes.

# list what there is to run
default:
    @just --list --unsorted

# build the shell; TARGET is optional (e.g. x86_64-unknown-linux-gnu)
build target="":
    #!/bin/sh
    set -eu
    # The release workflow passes a target triple; a local build does not.
    if [ -n "{{ target }}" ]; then
        cargo build --release --target "{{ target }}"
    else
        cargo build --release
    fi

# everything CI runs
check: fmt lint test boundaries deps fuzz-build

# time swagsh against bash and dash; NAMES picks workloads from bench/
bench *names: build
    sh bench/run.sh {{ names }}

# check formatting
fmt:
    cargo fmt --all -- --check

# lint with the crate's own strict lint set
lint:
    cargo clippy --all-targets -- -D warnings

# run the test suite (doctests only today)
test:
    cargo test --verbose

# check for unused dependencies
deps:
    cargo shear

# enforce the module boundaries the code relies on
boundaries:
    #!/bin/sh
    set -eu
    # `libc` is allowed in src/sys.rs only (see its module doc). Comment
    # lines are skipped.
    stray=$(grep -rn 'libc::' src --include='*.rs' | grep -v ': *//' \
        | grep -v '^src/sys\.rs:' || true)
    if [ -n "$stray" ]; then
        echo "error: libc:: outside src/sys.rs:" >&2
        echo "$stray" | sed 's/^/  /' >&2
        exit 1
    fi
    # Raw fd conversions belong in src/fd.rs; everything else uses its
    # wrappers.
    stray=$(grep -rn 'borrow_raw\|from_raw_fd' src --include='*.rs' | grep -v ': *//' \
        | grep -vE '^src/(fd|sys)\.rs:' || true)
    if [ -n "$stray" ]; then
        echo "error: raw fd conversion outside src/fd.rs:" >&2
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
    cargo +nightly fuzz run --target "$host" {{ target }} -- -max_total_time={{ seconds }} -rss_limit_mb=4096

# fuzz every target for SECONDS each
fuzz-all seconds="60":
    #!/bin/sh
    set -eu
    # Triple and memory limit as in `fuzz`.
    host=$(rustc +nightly -vV | sed -n 's/^host: //p')
    for t in $(cargo fuzz list --fuzz-dir fuzz); do
        echo "== $t =="
        cargo +nightly fuzz run --target "$host" "$t" -- -max_total_time={{ seconds }} -rss_limit_mb=4096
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
