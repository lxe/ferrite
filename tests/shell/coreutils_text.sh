# Text-processing applets: sort, uniq, wc, head, tail, cut, tr, sed, awk,
# grep, seq, expr, printf, test, paste, comm, join-free, fold, nl, rev, od,
# md5sum/sha256sum, base64, diff, cmp, split.
W=/tmp/cu_text; rm -rf $W; mkdir -p $W; cd $W
cat > data.txt <<'EOF'
banana 3 yellow
apple 10 red
cherry 7 red
apple 2 green
date 15 brown
elderberry 1 purple
banana 3 yellow
EOF

echo "-- sort"
sort data.txt
echo "-k2n:"; sort -k2,2n data.txt
echo "-k2nr -k1:"; sort -k2,2nr -k1,1 data.txt | head -3
echo "-u:"; sort -u data.txt | wc -l
echo "-t: -k3:"; printf 'x:3\ny:1\nz:2\n' | sort -t: -k2
printf '10\n9\n100\n1e2\n' | sort -n | paste -sd' ' -
printf 'b\nA\na\nB\n' | sort -f | paste -sd' ' -
printf '3\n1\n2\n' | sort -r | paste -sd' ' -
sort -c data.txt 2>/dev/null; echo "sort -c unsorted: $?"

echo "-- uniq"
sort data.txt | uniq | wc -l
sort data.txt | uniq -c | awk '{print $1, $2}'
sort data.txt | uniq -d
cut -d' ' -f1 data.txt | sort | uniq -u | paste -sd, -

echo "-- wc head tail"
wc < data.txt
wc -l -w -c data.txt
head -n 2 data.txt; head -c 10 data.txt; echo
tail -n 2 data.txt; tail -n +6 data.txt; tail -c 7 data.txt
seq 1 100000 | tail -n 1
seq 1 10 | head -n -7 2>/dev/null | paste -sd' ' -

echo "-- cut tr paste"
cut -d' ' -f1,3 data.txt | head -2
cut -c1-3 data.txt | head -2
echo "a:b:c:d" | cut -d: -f2-
echo "Hello World" | tr 'a-z' 'A-Z'
echo "hello   world" | tr -s ' '
echo "hello world" | tr -d 'lo'
echo "abc123def" | tr -cd '0-9'; echo
printf 'a\nb\nc\n' | paste -sd+ -
seq 1 6 | paste - - -
printf '1\n2\n' > p1; printf 'x\ny\n' > p2; paste p1 p2

echo "-- sed"
sed 's/apple/APPLE/' data.txt | head -2
sed -n '2,3p' data.txt
sed '/red/d' data.txt | wc -l
sed -e 's/ .*//' -e 'y/abc/ABC/' data.txt | head -3
sed -n '/cherry/,/date/p' data.txt
echo "aaa" | sed 's/a/b/2'
echo "aaa" | sed 's/a/b/g'
echo "path/to/file" | sed 's|/|\\|g'
echo "one two" | sed -E 's/(\w+) (\w+)/\2 \1/'
printf 'l1\nl2\nl3\n' | sed '2i\
inserted'
printf 'l1\nl2\n' | sed '$a\
appended'
printf 'x\ny\n' | sed '=' | paste -sd' ' -
cp data.txt inplace.txt; sed -i 's/yellow/YELLOW/g' inplace.txt; grep -c YELLOW inplace.txt
printf 'a\nb\nc\nd\n' | sed -n '1~2p' | paste -sd' ' -
printf 'join\nme\n' | sed 'N;s/\n/ /'

echo "-- awk"
awk '{print $1}' data.txt | head -2
awk '$2 > 5 {print $1, $2}' data.txt
awk '{s += $2} END {print "sum", s, "avg", s/NR}' data.txt
awk -F' ' '{c[$3]++} END {for (k in c) print k, c[k]}' data.txt | sort
awk 'BEGIN {printf "%5.2f|%-5s|%05d|%x|%c\n", 3.14159, "ab", 42, 255, 65}'
awk 'BEGIN {print length("hello"), substr("hello", 2, 3), index("hello", "ll"), toupper("x")}'
awk 'BEGIN {n = split("a,b,c", arr, ","); print n, arr[3]}'
awk 'BEGIN {s = "foo bar foo"; gsub(/foo/, "baz", s); print s}'
awk 'NR == 3' data.txt
awk 'END {print NR}' data.txt
echo "3 4" | awk '{print $1 ** 2 + $2 ** 2, sqrt(16), int(7.9), 7 % 3}'
awk 'BEGIN {while (i < 3) {i++; printf "%d ", i}; print ""}'
awk -v x=5 'BEGIN {print "var", x}'
awk '/^a/ {n++} END {print "a-lines", n}' data.txt
awk 'BEGIN { "echo from-cmd" | getline v; print v }'
printf '1 2\n3 4\n' | awk '{ $3 = $1 + $2; print }'
awk 'BEGIN { OFS="-"; $0 = "a b c"; $1 = $1; print }'

echo "-- grep"
grep apple data.txt
grep -c red data.txt
grep -v red data.txt | wc -l
grep -n cherry data.txt
grep -i APPLE data.txt | wc -l
grep -E '^(apple|date)' data.txt | wc -l
grep -o '[0-9][0-9]*' data.txt | paste -sd' ' -
grep -w 'date' data.txt
grep -l apple data.txt inplace.txt
grep -q nothing data.txt; echo "grep -q miss: $?"
grep -q apple data.txt; echo "grep -q hit: $?"
grep nothing /nonexistent 2>/dev/null; echo "grep missing file: $?"
printf 'a\nb\nc\nd\ne\n' | grep -A1 -B1 c | paste -sd' ' -
grep -F 'a.p' data.txt; echo "fixed-string no match: $?"
grep -r yellow . | sort | head -2
grep -x 'apple 10 red' data.txt

echo "-- seq expr printf test"
seq 3; seq 2 5 | paste -sd' ' -; seq 10 -3 1 | paste -sd' ' -; seq -w 8 11 | paste -sd' ' -
seq -s, 1 5; seq 1 0.5 3 | paste -sd' ' -
expr 3 + 4; expr 10 / 3; expr 10 % 3; expr 2 \* 21
expr length "hello"; expr substr "hello" 2 3; expr index "hello" l; expr "abc" : 'a\(.\)'
expr 5 \> 3; expr 3 = 4; expr 0; echo "expr 0 status $?"
printf '%s-%d-%05.1f-%x-%o-%c-%%\n' str 42 3.14159 255 8 Z
printf '%-6s|%6s|\n' ab cd
printf '%s\n' a b c | paste -sd' ' -
printf 'esc: \t tab \\ backslash \101\n'
printf '%b\n' 'a\nb' | paste -sd' ' -
test 5 -gt 3 && echo "5>3"; test "abc" = "abc" && echo "str eq"; test -z "" && echo "empty -z"
test -n "x" && echo "flag n"; [ -e /tmp ] && echo "flag e"; [ -d /tmp ] && echo "flag d"; [ -f data.txt ] && echo "flag f"
[ -r data.txt -a -w data.txt ] && echo "-r -a -w"; [ ! -x data.txt ] && echo "not -x"
[ -s data.txt ] && echo "-s"; [ -L /bin/sh ] && echo "-L"; [ data.txt -nt /nonexistent ] && echo "-nt"
[ 1 -eq 1 -o 1 -eq 2 ] && echo "-o"; [ "a" \< "b" ] && echo "str <"
[ 3 -le 2 ]; echo "false test: $?"; [ ]; echo "empty test: $?"

echo "-- misc text applets"
echo "hello" | rev
printf 'abcdefghij\n' | fold -w 3
nl -ba data.txt | head -2 | awk '{print $1, $2}'
printf 'ab\n' | od -c | head -1
printf '\x00\x01\xff' | od -An -tx1
printf 'hello\n' | hexdump -C | head -1
printf 'a\nb\nc\n' > c1; printf 'b\nc\nd\n' > c2; comm c1 c2 | tr '\t' '_'
echo "md5 $(printf 'hello\n' | md5sum | cut -d' ' -f1)"
echo "sha1 $(printf 'hello\n' | sha1sum | cut -d' ' -f1)"
echo "sha256 $(printf 'hello\n' | sha256sum | cut -d' ' -f1)"
md5sum data.txt > sums; md5sum -c sums
echo "base64 $(printf 'ferrite!' | base64) decoded $(printf 'ZmVycml0ZSE=' | base64 -d)"
cksum data.txt
printf 'a\nb\nc\n' > d1; printf 'a\nB\nc\n' > d2; diff d1 d2; echo "diff status $?"
diff -u d1 d2 | tail -n +3
cmp d1 d2; echo "cmp status $?"
seq 1 10 > s; split -l 4 s part_; ls part_* | paste -sd' ' -; cat part_ac | paste -sd' ' -
printf 'b 2\na 1\n' > j1; printf 'a x\nb y\n' > j2; sort j1 > j1s; sort j2 > j2s
printf '%s\n' 'x y z' | xargs -n1 | paste -sd' ' -
echo "  lead and trail  " | sed 's/^ *//;s/ *$//' | od -c | head -1 | awk '{$1=""; print}'
tac s | head -2 | paste -sd' ' -
shuf -i 1-5 | sort -n | paste -sd' ' -
echo "strings:"; printf 'ab\0hello world\0x\n' | strings
dos2unix -u < /dev/null; printf 'a\r\nb\r\n' | dos2unix | od -c | head -1
echo "expand:"; printf 'a\tb\n' | expand -t 4
cd /; rm -rf $W
