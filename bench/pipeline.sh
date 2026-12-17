i=0; while [ $i -lt 1000 ]; do echo $i | cat >/dev/null; i=$((i+1)); done
