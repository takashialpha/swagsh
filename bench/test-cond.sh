i=0; n=0; while [ $i -lt 50000 ]; do if [[ $i == *7* && -n $i ]] || [ "$i" -eq 3 ]; then n=$((n+1)); fi; i=$((i+1)); done; echo $n
