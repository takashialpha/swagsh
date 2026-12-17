i=0; n=0; while [ $i -lt 100000 ]; do case "file$i.txt" in *.c|*.h) ;; file*[05].txt) n=$((n+1));; *) ;; esac; i=$((i+1)); done; echo $n
