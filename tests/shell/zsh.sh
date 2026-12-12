#!/bin/sh
# zsh: scripting features, job control in a non-interactive shell, modules
command -v zsh >/dev/null || { echo "no zsh"; exit 0; }
zsh -f <<'Z'
typeset -A h; h=(a 1 b 2); print -l ${(ko)h}
arr=(${(s/:/)PATH}); print ${#arr}
for i in {1..3}; do print -n "$i "; done; print
print ${(U)$(echo hi)} $(( 6 * 7 )) ${#${:-hello}}
zmodload zsh/datetime && print module-ok
zmodload zsh/zpty && print zpty-ok
f() { return 3 }; f; print "rc=$?"
sleep 0.05 & wait $!; print "bg rc=$?"
print -r -- *(N.) >/dev/null && print glob-ok
x=$(print a | tr a b); print $x
autoload -U is-at-least 2>/dev/null; print done
Z
echo "exit $?"
