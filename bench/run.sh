#!/bin/sh
# Times swagsh against bash and dash (whichever are installed) on each
# workload here, or on the ones named: `sh bench/run.sh recursion case-match`.
# Inputs are generated into target/bench, not kept in the repo.
set -eu
command -v hyperfine >/dev/null || { echo "bench: needs hyperfine" >&2; exit 1; }
cd "$(dirname "$0")/.."
swagsh=${SWAGSH:-target/release/swagsh}
runs=${RUNS:-10}
export BENCH_DATA="$PWD/target/bench"
mkdir -p "$BENCH_DATA"
[ -f "$BENCH_DATA/nums" ] || seq 50000 > "$BENCH_DATA/nums"
[ -f "$BENCH_DATA/big.sh" ] || awk 'BEGIN {
    for (i = 0; i < 40000; i++)
        printf "f%d() { if [ \"$1\" = x ]; then echo \"a ${v:-b} $((1+2))\"; else case $1 in a|b) :;; esac; fi; }\n", i
}' > "$BENCH_DATA/big.sh"

shells=$swagsh
for sh in bash dash; do
    command -v "$sh" >/dev/null && shells="$shells $sh"
done
if [ $# -eq 0 ]; then
    set -- $(ls bench/*.sh | sed -e 's|bench/||' -e 's|\.sh$||' | grep -vx run)
fi
for name in "$@"; do
    set --
    for sh in $shells; do
        # dash has no mapfile or ${x/a/b}.
        case "$sh:$name" in dash:mapfile | dash:param-expansion) continue ;; esac
        set -- "$@" "$sh bench/$name.sh"
    done
    echo "== $name"
    hyperfine --shell=none --warmup 1 --runs "$runs" --style basic "$@"
done
