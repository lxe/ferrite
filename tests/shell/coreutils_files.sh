# File-manipulating applets: tar/gzip round trips, cp -a, mv, rm -r, ln -s,
# chmod, touch -d, ls -l with fixed times, find, xargs, dd, stat, du, mkdir -p,
# readlink/realpath, install, mktemp, truncate, cpio, df-free.
W=/tmp/cu_files; rm -rf $W; mkdir -p $W; cd $W
export TZ=UTC
umask 022

echo "-- build a tree"
mkdir -p src/a/b/c src/empty
echo "top file" > src/top.txt
seq 1 500 > src/a/nums.txt
printf 'bin\0ary\377data' > src/a/b/blob.bin
echo deep > src/a/b/c/deep.txt
ln -s ../top.txt src/a/link_to_top
ln src/top.txt src/hardlink.txt
chmod 0750 src/a; chmod 0600 src/a/nums.txt; chmod 0755 src/a/b/c/deep.txt
touch -d '2020-01-02 03:04:05' src/top.txt src/a/nums.txt src/a/b/blob.bin src/a/b/c/deep.txt
touch -h -d '2021-06-07 08:09:10' src/a/link_to_top 2>/dev/null
touch -d '2019-12-31 23:59:59' src/a/b/c src/a/b src/empty
touch -d '2019-12-31 23:59:59' src/a src
find src | sort

echo "-- ls -l with fixed times"
ls -l --full-time src | grep -v '^total' | awk '{print $1, $2, $3, $4, ($1 ~ /^d/ ? "-" : $5), $6, $7, $9, $10, $11}'
ls -ln src/a | grep -v '^total' | awk '{print $1, $3, $4, ($1 ~ /^d/ ? "-" : $5), $9, $10, $11}'
ls -la src/a/b | awk 'NR>1 {print $1, $NF}'
ls -1 src | paste -sd' ' -
ls -R src | grep -c .
ls -d src/*/ | paste -sd' ' -
ls -t src/a/b/c/deep.txt src/a/nums.txt 2>/dev/null | paste -sd' ' -

echo "-- stat"
stat -c '%n %a %F %s %h %U %G %Y' src/top.txt src/a/link_to_top src/a/b/blob.bin src/hardlink.txt; stat -c '%n %a %F %h %U %G %Y' src/a
stat -L -c '%n %F' src/a/link_to_top
stat -c '%y' src/top.txt

echo "-- cp"
cp src/top.txt copy.txt; cmp src/top.txt copy.txt && echo "cp content equal"
stat -c '%a %Y' copy.txt | awk '{print $1, ($2 == 1577934245) ? "mtime-copied" : "mtime-new"}'
cp -p src/top.txt copyp.txt; stat -c '%a %Y' copyp.txt
cp -a src dst
(cd src && find . | sort | while read f; do stat -c '%n %a %F %Y' "$f"; done) > src.lst
(cd dst && find . | sort | while read f; do stat -c '%n %a %F %Y' "$f"; done) > dst.lst
diff src.lst dst.lst | awk '/^>/ {print "cp -a differs:", $2}'
readlink dst/a/link_to_top
cp -r src rcopy; [ -L rcopy/a/link_to_top ] && echo "cp -r keeps symlink" || echo "cp -r follows symlink"
cp src/top.txt src/top.txt 2>/dev/null; echo "cp onto self: $?"
cp nonexist x 2>/dev/null; echo "cp missing: $?"
cp src dirnocopy 2>/dev/null; echo "cp dir without -r: $?"
mkdir into; cp src/top.txt src/a/nums.txt into/; ls into | paste -sd' ' -

echo "-- mv"
mv copy.txt moved.txt; ls moved.txt copy.txt 2>&1 | sed 's/.*copy.txt.*/copy.txt gone/'
mv moved.txt into/; ls into | paste -sd' ' -
mv rcopy renamed_dir; [ -d renamed_dir/a/b/c ] && echo "mv dir ok"
mv renamed_dir/a/nums.txt renamed_dir/a/b/c/; ls renamed_dir/a/b/c | paste -sd' ' -
mv nonexist y 2>/dev/null; echo "mv missing: $?"
mkdir -p m1/sub; mv m1 m1/sub/ 2>/dev/null; echo "mv into self: $?"

echo "-- rm"
rm -r renamed_dir; [ -e renamed_dir ] || echo "rm -r ok"
rm into/top.txt; ls into | paste -sd' ' -
rm nonexist 2>/dev/null; echo "rm missing: $?"
rm -f nonexist; echo "rm -f missing: $?"
rm into 2>/dev/null; echo "rm dir without -r: $?"
rmdir into 2>/dev/null; echo "rmdir nonempty: $?"
rm -rf into m1; ls | paste -sd' ' -

echo "-- ln"
ln -s src/top.txt sl; cat sl; readlink sl
ln -sf src/a/nums.txt sl; readlink sl
ln src/top.txt hl; stat -c '%h' src/top.txt
ln src/top.txt hl 2>/dev/null; echo "ln existing: $?"
ln -s /nonexistent dangling; [ -L dangling ] && [ ! -e dangling ] && echo "dangling link"
realpath src/a/link_to_top; readlink -f sl
ln -s . selfloop; cat selfloop/selfloop/selfloop/hl
ln -s loopb loopa; ln -s loopa loopb; cat loopa 2>/dev/null; echo "symlink loop cat: $?"

echo "-- chmod / chown / touch"
touch f; chmod 644 f; stat -c %a f
chmod u+x,g+w f; stat -c %a f
chmod a-r f; stat -c %a f
chmod =rw f; stat -c %a f
chmod 4755 f; stat -c '%a %A' f
chmod -R go-rwx dst; stat -c '%a' dst/a dst/top.txt | paste -sd' ' -
chmod 999 f 2>/dev/null; echo "chmod bad mode: $?"
chown 123:456 f; stat -c '%u %g' f
chown -h 7:7 sl; stat -c '%u %g' sl; stat -L -c '%u %g' sl
touch -d '2001-02-03 04:05:06' f; stat -c '%Y' f
touch -r src/top.txt f; stat -c '%Y' f
touch -m -d '1999-01-01 00:00:00' f; stat -c '%Y %X' f | awk '{print $1}'
touch -c nonexist_c; [ -e nonexist_c ] || echo "touch -c no create"

echo "-- find"
find src -type f | sort
find src -type d | sort | paste -sd' ' -
find src -type l
find src -name '*.txt' | sort | paste -sd' ' -
find src -name 'top*' -o -name 'deep*' | sort | paste -sd' ' -
find src -maxdepth 1 | sort | paste -sd' ' -
find src -mindepth 3 -type f | sort
find src -perm 0600
find src -size +1k
find src -newer src/a/b/blob.bin -type f | sort | paste -sd' ' -
find src -empty | sort
find src -type f -exec wc -c {} \; | sort -k2 | awk '{print $1}' | paste -sd' ' -
find src -type f -exec echo {} + | wc -w
find src -name '*.txt' -print0 | xargs -0 cat | wc -l
find src -path '*b/c*' | sort | paste -sd' ' -
find src -mtime +1000 -type f | wc -l
find /nonexistent 2>/dev/null; echo "find missing: $?"

echo "-- xargs"
echo "a b c d e" | xargs -n 2 echo | paste -sd'|' -
printf 'x\ny\n' | xargs -I{} echo "item {}" | paste -sd'|' -
echo | xargs echo "empty input:"
printf '' | xargs -r echo "should not run"; echo "xargs -r: $?"
seq 1 3 | xargs sh -c 'exit 3' 2>/dev/null; echo "xargs child fail: $?"

echo "-- tar / gzip round trips"
tar -cf t.tar src; tar -tf t.tar | sort | head -5
mkdir x1; tar -xf t.tar -C x1; diff -r src x1/src && echo "tar round trip identical"
(cd x1/src && find . | sort | while read f; do stat -c '%n %a %Y' "$f"; done) > x1.lst
(cd src && find . | sort | while read f; do stat -c '%n %a %Y' "$f"; done) > s.lst
diff s.lst x1.lst | awk '/^>/ {print "tar extract differs:", $2}'
tar -czf t.tgz src; gzip -t t.tgz && echo "gzip -t ok"
mkdir x2; tar -xzf t.tgz -C x2; diff -r src x2/src && echo "tgz round trip identical"
cp src/a/nums.txt n.txt; gzip n.txt; [ -f n.txt.gz ] && [ ! -f n.txt ] && echo "gzip replaced file"
gunzip n.txt.gz; cmp n.txt src/a/nums.txt && echo "gunzip identical"
gzip -c n.txt | gzip -dc | cmp - n.txt && echo "gzip pipe round trip"
gzip -9 -c n.txt > n9.gz; zcat n9.gz | md5sum | cut -d' ' -f1
seq 1 100000 | gzip | gunzip | tail -1
bzip2 -c n.txt | bunzip2 -c | cmp - n.txt && echo "bzip2 round trip"
xz -c n.txt 2>/dev/null | unxz -c 2>/dev/null | cmp - n.txt 2>/dev/null && echo "xz round trip" || echo "xz unavailable"
tar -cf - src | (mkdir x3 && cd x3 && tar -xf -); diff -r src x3/src && echo "tar pipe round trip"
find src | cpio -o -H newc 2>/dev/null > c.cpio; mkdir x4; (cd x4 && cpio -id < ../c.cpio 2>/dev/null); diff -r src x4/src && echo "cpio round trip"
gzip -dc /nonexistent.gz 2>/dev/null; echo "gunzip missing: $?"
echo "not gzip" > bad.gz; gzip -t bad.gz 2>/dev/null; echo "gzip -t bad: $?"

echo "-- dd"
dd if=/dev/zero of=z.bin bs=1k count=64 2>/dev/null; stat -c %s z.bin
dd if=src/a/nums.txt bs=1 skip=10 count=5 2>/dev/null; echo
dd if=src/a/nums.txt of=part.bin bs=100 count=3 2>/dev/null; stat -c %s part.bin
printf 'abcdef' | dd bs=2 seek=2 of=seek.bin 2>/dev/null; od -c seek.bin | head -1
dd if=/dev/zero of=sparse.bin bs=1 count=1 seek=1048575 2>/dev/null; stat -c %s sparse.bin
echo hello | dd conv=ucase 2>/dev/null
dd if=src/top.txt of=notrunc.txt 2>/dev/null; printf 'XX' | dd of=notrunc.txt conv=notrunc 2>/dev/null; cat notrunc.txt
dd if=/dev/urandom bs=512 count=4 2>/dev/null | wc -c
dd if=/nonexistent 2>/dev/null; echo "dd missing: $?"

echo "-- misc"
mkdir -p p/q/r; mkdir p 2>/dev/null; echo "mkdir existing: $?"; mkdir -p p; echo "mkdir -p existing: $?"
mkdir -m 0700 pm; stat -c %a pm
truncate -s 1000 tr.bin; stat -c %s tr.bin; truncate -s -400 tr.bin; stat -c %s tr.bin
install -m 0640 src/top.txt inst.txt; stat -c %a inst.txt
t=$(mktemp); [ -f "$t" ] && echo "mktemp file"; rm -f "$t"
d=$(mktemp -d); [ -d "$d" ] && echo "mktemp dir"; rmdir "$d"
du -s src >/dev/null && echo "du ok"
basename /a/b/c.txt .txt; dirname /a/b/c.txt
echo "pwd -P through symlink:"; ln -s src srclink; (cd srclink && pwd && pwd -P)
sync && echo "sync ok"
cat src/top.txt src/top.txt | wc -l
cat -n src/top.txt
cat nonexist 2>/dev/null; echo "cat missing: $?"
head -c 1000000 /dev/zero | wc -c
yes abc | head -c 12; echo
ls -l /dev/null | cut -c1
ls -ld /tmp | cut -c1-10
cd /; rm -rf $W
