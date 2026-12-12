# busybox sh language features: variables, quoting, expansion, pipelines,
# redirections, subshells, here-docs, functions, loops, case, arithmetic,
# command substitution, exit statuses.
W=/tmp/sh_basics; rm -rf $W; mkdir -p $W; cd $W

echo "-- variables and quoting"
a="two  spaces"; echo "quoted: [$a]"; echo unquoted: [$a]
b='single $a'; echo "single-quoted: $b"
echo "escape: \$a \"q\" \\"
unset a; echo "unset default: ${a:-dflt} ${a-dash}"
a=""; echo "empty with :- ${a:-alt} with - [${a-alt}]"
c=hello; echo "length ${#c} prefix ${c#he} suffix ${c%lo} longest ${c##*l} sub ${c%%l*}"
echo "assign default ${d:=assigned} then $d"
p=/usr/local/bin/tool.tar.gz; echo "basename ${p##*/} dir ${p%/*} ext ${p#*.}"
set -- one "two three" four
echo "positional count $# first $1 second $2"
for x in "$@"; do echo "  at: [$x]"; done
for x in $*; do echo "  star: [$x]"; done
shift; echo "after shift: $1"
echo "IFS split:"; IFS=: ; for f in a:b::c; do echo "  [$f]"; done; unset IFS

echo "-- arithmetic"
echo "add $((3 + 4)) mul $((6 * 7)) div $((17 / 5)) mod $((17 % 5)) neg $((-3 + 1))"
i=5; i=$((i * 2 + 1)); echo "i=$i"
echo "cmp $((3 > 2)) $((3 == 4)) logic $((1 && 0)) bits $((0xf0 | 0x0f)) shift $((1 << 10))"
echo "hex $((0x1F)) octal $((010))"

echo "-- exit statuses"
true; echo "true $?"; false; echo "false $?"
(exit 42); echo "subshell exit $?"
! false; echo "negated $?"
true && echo "and-ran"; false && echo "not shown"; false || echo "or-ran"
sh -c 'exit 7'; echo "sh -c exit $?"
nonexistent_cmd_xyz 2>/dev/null; echo "missing command $?"
echo hi | false; echo "pipeline status is last: $?"

echo "-- pipelines"
printf 'c\nb\na\nb\n' | sort | uniq | tr 'abc' 'ABC' | paste -sd, -
seq 1 100 | grep 7 | wc -l
echo "multi-stage: $(seq 1 1000 | awk '{s+=$1} END {print s}')"
yes | head -n 3
seq 1 5 | while read n; do echo "  line $n"; done

echo "-- redirections"
echo first > out.txt; echo second >> out.txt; cat out.txt
wc -l < out.txt
echo to-stderr >&2 2>/dev/null
( echo out; echo err >&2 ) > both.txt 2>&1; sort both.txt
( echo out; echo err >&2 ) 2>&1 >/dev/null | sed 's/^/  piped-stderr: /'
exec 3> fd3.txt; echo "via fd3" >&3; exec 3>&-; cat fd3.txt
exec 4< out.txt; read l1 <&4; read l2 <&4; exec 4<&-; echo "read via fd4: $l1 $l2"
echo noclobber > nc.txt; set -C; (echo x > nc.txt) 2>/dev/null; echo "noclobber status $?"; set +C
: > truncated.txt; wc -c < truncated.txt
cat < /dev/null; echo "empty input ok"
echo "<> rw:" ; echo data > rw.txt; exec 5<>rw.txt; read v <&5; echo "  $v"; exec 5>&-

echo "-- here-docs"
cat <<EOF
  expanded: $((1+1)) $c
EOF
cat <<'EOF'
  literal: $c $((1+1))
EOF
cat <<-EOF
	tab-stripped
	EOF
n=0; while read line; do n=$((n+1)); done <<EOF
a
b
c
EOF
echo "heredoc lines $n"

echo "-- subshells and grouping"
x=outer; (x=inner; echo "in subshell $x"); echo "after subshell $x"
{ x=grouped; }; echo "after group $x"
(cd /; pwd); pwd
echo "nested $(echo "inner $(echo deepest)")"
echo "backticks `echo old-style`"
v=$(printf 'trailing\n\n\n'); echo "cmdsubst strips newlines: [$v]"
echo "subshell pid differs: $( [ "$(sh -c 'echo $PPID')" = "$$" ] && echo yes || echo no)"

echo "-- functions"
f() { echo "f got $# args: $*"; return 3; }
f a b c; echo "f returned $?"
g() { local lv=local; gv=global; }
lv=orig; g; echo "local kept $lv global $gv"
fact() { if [ $1 -le 1 ]; then echo 1; else echo $(( $1 * $(fact $(($1 - 1))) )); fi; }
echo "fact 10 = $(fact 10)"

echo "-- control flow"
for i in 1 2 3; do for j in a b; do [ $j = b ] && continue; echo "  $i$j"; done; [ $i = 2 ] && break; done
i=0; while [ $i -lt 3 ]; do i=$((i+1)); done; echo "while ended i=$i"
i=0; until [ $i -ge 4 ]; do i=$((i+1)); done; echo "until ended i=$i"
for w in apple banana cherry 42 ""; do
  case "$w" in
    a*) echo "  $w: starts with a";;
    *an*) echo "  $w: contains an";;
    [0-9]*) echo "  $w: number";;
    "") echo "  empty";;
    *) echo "  $w: other";;
  esac
done
if [ -d /tmp ] && [ ! -f /tmp ]; then echo "if/and"; elif false; then echo no; else echo no; fi

echo "-- globbing"
touch g1.c g2.c g3.h .hidden
echo *.c; echo g?.h; echo [g]1*; echo nomatch*; echo .h*
set -f; echo *.c; set +f

echo "-- eval, set, read"
cmd='echo evaluated $((2*21))'; eval "$cmd"
echo "a b c" | { read x y z; echo "read: $z $y $x"; }
echo "a b c d" | { read x rest; echo "rest: $rest"; }
printf 'k1=v1\nk2=v2\n' > kv; while IFS== read k v; do echo "  $k -> $v"; done < kv
set -e; (false; echo "not reached") || echo "set -e subshell failed"; set +e
type echo | head -1
command -v sh
echo "PWD $PWD HOME $HOME"
export EXPORTED=yes; sh -c 'echo "child sees $EXPORTED"'
NOTEXP=no; sh -c 'echo "child sees [${NOTEXP}]"'
ONESHOT=temp sh -c 'echo "prefix assign $ONESHOT"'; echo "after prefix [${ONESHOT}]"
cd /; rm -rf $W
