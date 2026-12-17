a=(); i=0; while [ $i -lt 30000 ]; do a+=("$i"); n=${#a[@]}; i=$((i+1)); done; s=0; for v in "${a[@]}"; do s=$((s+v)); done; echo $s
