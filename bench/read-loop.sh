n=0; while read -r l; do n=$((n+l)); done < "$BENCH_DATA/nums"; echo $n
