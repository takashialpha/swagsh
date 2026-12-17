cd "$BENCH_DATA/tree"; i=0; while [ $i -lt 200 ]; do set -- */*.txt; i=$((i+1)); done; echo $#
