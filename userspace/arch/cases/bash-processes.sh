# SPDX-License-Identifier: MIT OR Apache-2.0
# How bash runs programs: pipes, redirections, jobs, signals, process substitution, coprocesses.

echo one | cat | tr a-z A-Z
echo "${PIPESTATUS[@]}"; false | true | (exit 3); echo "${PIPESTATUS[@]}"
cat <<END
here-document $((6 * 7)) $(echo command)
END
cat <<'END'
quoted $((6 * 7))
END
cat <<< "here-string"
{ echo out; echo err >&2; } 2> errors > output; cat output errors
{ echo both; echo here >&2; } &> together; cat together
exec 5> five; echo "through 5" >&5; exec 5>&-; cat five
exec 6<> five; read -r -u 6 line; echo "$line"; exec 6<&-
echo again >> five; wc -l < five
set -o noclobber; (echo no > five); echo yes >| five; set +o noclobber; cat five
comm -3 <(seq 3) <(seq 4)
# `$!` is not the one that reads here: bash starts that in the child that becomes `paste`.
mkfifo done; paste <(seq 3) <(seq 4 6) > >(tac > reversed; echo > done); read -r < done; cat reversed
: <(exit 4); wait $!; echo "substitution $?"
coproc { while read -r line; do echo "got $line"; done; }
echo hello >&"${COPROC[1]}"; read -r answer <&"${COPROC[0]}"; echo "$answer"
eval "exec ${COPROC[1]}>&-"; wait
sleep 0.05 & wait $!; echo "waited $?"
# In a bash of its own: this one may tell of the coprocess instead, if it was slow to end.
bash -c '(exit 7) & (exit 7) & wait -n; echo "wait -n $?"; wait'
sleep 100 & kill $!; wait $! 2> /dev/null; echo "killed $?"
sleep 100 & kill -KILL $!; wait $! 2> /dev/null; echo "killed $?"
trap 'echo "caught USR1"' USR1; kill -USR1 $$; echo after
bash -c 'trap "echo caught TERM; exit 5" TERM; kill $$; sleep 5'; echo "$?"
{ bash -c 'kill -SEGV $$'; echo "SEGV $?"; } 2> /dev/null
yes | head -n 2; echo "${PIPESTATUS[@]}"
no-such-program; echo "$?"
/tmp; echo "a directory: $?"
read -t 0.05 -r line < <(sleep 1); echo "time limit: $(($? > 128))"
(ulimit -n 20; ulimit -n); (ulimit -c 0; ulimit -c)
bash -c 'echo "$0 $1 $#"' name a b
set -m; sleep 0.05 & jobs; fg > /dev/null; set +m; echo "job control $?"
umask 027; touch masked; stat -c %a masked; umask 022
cd /usr/lib; cd ../share; echo "$PWD $OLDPWD"; cd - ; pushd /tmp > /dev/null; popd
type -t echo cat if factorial; command -v ls; hash -r
time -p true 2> /dev/null; TIMEFORMAT=done; time sleep 0.01
exec echo "replaced by echo"
