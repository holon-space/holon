#!/bin/zsh
# show.sh <config prefix>: the short trace of each red run
cd ${0:A:h}; for o in ../../../target/1987/tlx/$1*.out; do grep -q '^State 2' $o && { n=${${o:t}%.out}; print "== $n"; python3 trace.py $n | sed -E 's/ \|-> /:/g; s/ :> /=/g; s/ @@ / /g; s/, copy:FALSE/-/g; s/, copy:TRUE/ COPY/g; s/, (st|to|r|o|c):\([^)]*\)//g; s/val://g; s/home://g; s/(dstore|cut|clip|next|nf|nh|nc|twin)=(\([^)]*\)|[0-9]+) ?//g' | cut -c1-520; }; done; true
