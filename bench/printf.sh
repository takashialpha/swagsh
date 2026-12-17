i=0; while [ $i -lt 30000 ]; do printf -v s "%05d:%s:%x" "$i" "x$i" "$i"; i=$((i+1)); done; echo "$s"
