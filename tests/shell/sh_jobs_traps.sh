# busybox sh process features: background jobs + wait, $!, exit codes of
# waited jobs, traps (EXIT, signals, ignored), kill, signal exit statuses,
# subshell/pipeline concurrency, exec, timeout, nohup-free.
W=/tmp/sh_jobs; rm -rf $W; mkdir -p $W; cd $W

echo "-- background jobs"
sleep 0.05 & p1=$!
(exit 3) & p2=$!
sh -c 'exit 5' & p3=$!
[ "$p1" -gt 0 ] && echo "\$! set"
wait $p1; echo "wait sleep: $?"
wait $p2; echo "wait subshell: $?"
wait $p3; echo "wait sh -c: $?"
for i in 1 2 3 4 5; do (echo "job $i" > job$i.out) & done
wait; echo "wait all: $?"; cat job*.out | sort
wait 99999 2>/dev/null; echo "wait unknown pid: $?"

echo "-- concurrent writers into one pipe"
( for i in 1 2 3; do (seq $i $i 30 | sed "s/^/w$i:/") & done; wait ) | sort -t: -k2 -n | awk -F: '{c[$1]++} END {for (k in c) print k, c[k]}' | sort

echo "-- kill and signal statuses"
sleep 5 & p=$!
kill $p; wait $p; echo "killed sleep status $?"
sleep 5 & p=$!
kill -9 $p; wait $p; echo "kill -9 status $?"
sleep 5 & p=$!
kill -USR1 $p; wait $p; echo "kill -USR1 status $?"
sh -c 'kill -TERM $$'; echo "self-TERM status $?"
kill -0 $$ && echo "kill -0 self ok"
kill -l 9; kill -l 15
kill 99999 2>/dev/null; echo "kill missing: $?"

echo "-- traps"
sh -c 'trap "echo exit-trap ran" EXIT; echo body; exit 4'; echo "status $?"
sh -c 'trap "echo got USR1" USR1; kill -USR1 $$; echo after-usr1'
sh -c 'trap "echo got TERM; exit 9" TERM; kill $$; echo not-here'; echo "trap exit status $?"
sh -c 'trap "" INT; kill -INT $$; echo ignored INT survived'
sh -c 'trap "echo in-func-trap" USR2; f() { kill -USR2 $$; echo f-done; }; f'
sh -c 'trap - TERM; trap "echo reset trap" TERM; trap - TERM; kill $$; echo no' ; echo "default restored status $?"
sh -c 'trap "echo trap-in-sub" EXIT; (echo subshell runs)'
sh -c 'trap' ; echo "list traps empty ok"
sh -c 'trap "echo ERR-like" USR1; sleep 5 & kill -USR1 $$; kill $! ; wait' 2>/dev/null; echo "trap during wait done"

echo "-- exec and timeout"
sh -c 'exec echo exec-replaced; echo not-here'
sh -c 'exec 2>/dev/null; ls /nonexistent; echo "stderr closed status $?"'
timeout 1 sh -c 'echo quick'; echo "timeout quick $?"
time_out=$(timeout 0.1 sh -c 'while :; do :; done'; echo $?); echo "busy loop killed: $time_out"

echo "-- process info"
sh -c 'echo "ppid matches: $([ $PPID = '$$' ] && echo yes || echo no)"'
[ "$$" -gt 0 ] && echo "\$\$ positive"
sh -c 'echo $$' > pid1; sh -c 'echo $$' > pid2; cmp -s pid1 pid2 && echo "same pid?!" || echo "distinct child pids"
echo "subshell \$\$ same as parent: $( [ "$(echo $$)" = "$$" ] && echo yes)"

echo "-- many short processes"
n=0; for i in $(seq 1 100); do /bin/true && n=$((n+1)); done; echo "ran $n"
seq 1 200 | xargs -n 10 echo | wc -l
seq 1 50 | xargs -P 4 -n 5 sh -c 'echo $#' | sort | uniq -c | awk '{print $1, $2}'

echo "-- read -t and stdin from /dev/null"
read -t 1 x < /dev/null; echo "read from /dev/null status $?"
echo "fd 0 is /dev/null: $(readlink /proc/self/fd/0)"
cd /; rm -rf $W
