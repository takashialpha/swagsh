x=/usr/local/lib/libfoo.so.1.2.3; i=0; while [ $i -lt 50000 ]; do a=${x##*/}; b=${x%.*}; c=${x/lib/LIB}; d=${#x}; i=$((i+1)); done
