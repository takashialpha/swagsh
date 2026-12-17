f() { local a=$1; echo "$a" >/dev/null; }; i=0; while [ $i -lt 50000 ]; do f $i; i=$((i+1)); done
