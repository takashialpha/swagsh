i=0; while [ $i -lt 30000 ]; do eval "v_$i=$i"; i=$((i+1)); done; i=0; s=0; while [ $i -lt 30000 ]; do eval "s=\$((s+v_$i))"; i=$((i+1)); done; echo $s
