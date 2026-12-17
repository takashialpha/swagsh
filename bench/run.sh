#!/bin/sh
# Times swagsh against bash and dash (those installed) on each workload in
# bench/, or on the ones named: `sh bench/run.sh recursion case-match`.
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
[ -d "$BENCH_DATA/tree" ] || for d in $(seq 50); do
    mkdir -p "$BENCH_DATA/tree/d$d"
    for f in $(seq 40); do : > "$BENCH_DATA/tree/d$d/f$f.txt"; : > "$BENCH_DATA/tree/d$d/f$f.log"; done
done

others=
for sh in bash dash; do
    command -v "$sh" >/dev/null && others="$others $sh"
done
if [ $# -eq 0 ]; then
    set -- $(ls bench/*.sh | sed -e 's|bench/||' -e 's|\.sh$||' | grep -vx -e run -e scaling)
fi
if [ -t 1 ] && [ -z "${NO_COLOR-}" ]; then color=1; else color=0; fi

results="$BENCH_DATA/results"
: > "$results"
total=$#
n=0
for name in "$@"; do
    n=$((n + 1))
    [ -f "bench/$name.sh" ] || { echo "bench: no workload $name" >&2; exit 1; }
    printf '\r\033[K[%d/%d] %s' "$n" "$total" "$name" >&2
    csv="$BENCH_DATA/$name.csv"
    set -- "$swagsh bench/$name.sh"
    for sh in $others; do
        # dash lacks the bash extensions these use.
        case "$sh:$name" in dash:mapfile | dash:param-expansion | dash:arrays | dash:test-cond | dash:printf) continue ;; esac
        set -- "$@" "$sh bench/$name.sh"
    done
    hyperfine --shell=none --warmup 1 --runs "$runs" --style none --export-csv "$csv" "$@" >/dev/null
    # One line per workload: name, then shell, median seconds, peak bytes for each.
    awk -F, -v name="$name" 'NR > 1 {
        split($1, cmd, " "); sh = cmd[1]; sub(".*/", "", sh)
        line = line " " sh " " $5 " " $11
    } END { print name line }' "$csv" >> "$results"
done
printf '\r\033[K' >&2

awk -v color="$color" -v runs="$runs" -v others="$others" '
function t(s) {
    if (s >= 1) return sprintf("%.2f s", s)
    if (s >= 0.001) return sprintf("%.1f ms", s * 1000)
    return sprintf("%.0f us", s * 1e6)
}
function m(b) { return sprintf("%.0f MiB", b / 1048576) }
# How swagsh compares with a shell that took `other` to its `mine`.
function vs(mine, other,    r, text) {
    if (other == "") return sprintf("%-16s", "-")
    r = other / mine
    if (r >= 0.95 && r <= 1.05) return sprintf("%-16s", "even")
    text = r > 1 ? sprintf("%.1fx faster", r) : sprintf("%.1fx slower", 1 / r)
    text = sprintf("%-16s", text)
    if (color) text = (r > 1 ? "\033[32m" : "\033[31m") text "\033[0m"
    return text
}
BEGIN {
    n = split(others, sh, " ")
    printf "median of %d runs; \"faster\"/\"slower\" is swagsh compared with that shell\n\n", runs
    printf "%-17s %-10s", "workload", "swagsh"
    for (i = 1; i <= n; i++) printf " %-10s %-16s", sh[i], "vs " sh[i]
    printf " %s\n", "memory (swagsh)"
}
{
    delete time; delete mem
    for (i = 2; i < NF; i += 3) { time[$i] = $(i + 1); mem[$i] = $(i + 2) }
    printf "%-17s %-10s", $1, t(time["swagsh"])
    for (i = 1; i <= n; i++) {
        other = time[sh[i]]
        printf " %-10s %s", other == "" ? "-" : t(other), vs(time["swagsh"], other)
    }
    worst = ""
    for (k in mem) if (k != "swagsh" && (worst == "" || mem[k] > worst)) worst = mem[k]
    note = ""
    if (worst != "" && mem["swagsh"] > 1.5 * worst) note = sprintf("  (%.1fx the most of the others)", mem["swagsh"] / worst)
    printf " %s%s\n", m(mem["swagsh"]), note
}' "$results"
