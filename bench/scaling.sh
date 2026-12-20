#!/bin/sh
# Catches accidental quadratic behaviour: runs each idiom below at N and 4N
# iterations and fails if the time grows much more than 4x.
set -eu
command -v hyperfine >/dev/null || { echo "scaling: needs hyperfine" >&2; exit 1; }
cd "$(dirname "$0")/.."
swagsh=${SWAGSH:-target/release/swagsh}
work=target/bench/scaling
mkdir -p "$work"
small=${SMALL:-4000}
limit=${LIMIT:-7}

idioms='
array-append|a=(); i=0; while [ $i -lt N ]; do a+=($i); i=$((i+1)); done
array-index|a=(); i=0; while [ $i -lt N ]; do a[i]=$i; x=${a[i]}; i=$((i+1)); done
array-length|a=(); i=0; while [ $i -lt N ]; do a[i]=$i; n=${#a[@]}; i=$((i+1)); done
array-unset|a=(); i=0; while [ $i -lt N ]; do a[i]=$i; i=$((i+1)); done; i=0; while [ $i -lt N ]; do unset "a[i]"; i=$((i+1)); done
assoc|declare -A h; i=0; while [ $i -lt N ]; do h[k$i]=$i; x=${h[k$i]}; i=$((i+1)); done
string-append|s=; i=0; while [ $i -lt N ]; do s+=x; i=$((i+1)); done
string-concat|s=; i=0; while [ $i -lt N ]; do s="${s}x"; i=$((i+1)); done
replace-long|s=; i=0; while [ $i -lt N ]; do s+=ab; i=$((i+1)); done; s=${s//a/xy}; s=${s##*b}
positional|set --; i=0; while [ $i -lt N ]; do set -- "$@" $i; shift; i=$((i+1)); done
many-vars|i=0; while [ $i -lt N ]; do eval "v$i=$i"; i=$((i+1)); done
many-funcs|i=0; while [ $i -lt N ]; do eval "f$i() { :; }"; i=$((i+1)); done
locals|f() { local a=$1 b=$2; }; i=0; while [ $i -lt N ]; do f $i $i; i=$((i+1)); done
read-lines|seq N > SEQ; n=0; while read -r l; do n=$((n+1)); done < SEQ
mapfile|seq N > SEQ; mapfile -t a < SEQ; for v in "${a[@]}"; do :; done
long-script|seq -f 'x=%g' N0 > SEQ; . SEQ
'

seconds() {
    hyperfine --shell=none --runs 3 --export-csv "$work/t.csv" "$swagsh $1" >/dev/null 2>&1
    awk -F, 'NR == 2 { print $5 }' "$work/t.csv"
}

rm -f "$work/failed"
printf '%-14s %10s %10s %7s\n' idiom N 4N growth
echo "$idioms" | while IFS='|' read -r name code; do
    [ -n "$name" ] || continue
    for n in "$small" $((small * 4)); do
        printf '%s\n' "$code" | sed -e "s/N/$n/g" -e "s|SEQ|$work/seq|g" > "$work/$name.$n.sh"
    done
    a=$(seconds "$work/$name.$small.sh")
    b=$(seconds "$work/$name.$((small * 4)).sh")
    awk -v n="$name" -v a="$a" -v b="$b" -v limit="$limit" 'BEGIN {
        r = b / a
        printf "%-14s %8.1fms %8.1fms %6.1fx%s\n", n, a * 1000, b * 1000, r, (r > limit ? "  <- superlinear" : "")
        exit (r > limit)
    }' || echo "$name" >> "$work/failed"
done
if [ -s "$work/failed" ]; then
    rm "$work/failed"
    exit 1
fi
