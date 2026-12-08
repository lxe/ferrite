#!/bin/sh
# Compile every user/tests/*.c statically with musl. The -Wno-* flags silence
# warnings about the deliberately bad pointers the error-path tests pass.
set -e
mkdir -p build/tests

# Debian/Ubuntu musl-dev omits UAPI linux/asm/asm-generic headers from its
# sysroot; expose only those UAPI directories via -idirafter when needed.
UAPI_FLAG=""
if ! printf '#include <linux/futex.h>\n' | musl-gcc -E - >/dev/null 2>&1; then
  mkdir -p build/musl-uapi
  for d in linux asm-generic; do
    [ -d "/usr/include/$d" ] && ln -sfn "/usr/include/$d" "build/musl-uapi/$d"
  done
  if [ -d /usr/include/x86_64-linux-gnu/asm ]; then
    ln -sfn /usr/include/x86_64-linux-gnu/asm build/musl-uapi/asm
  elif [ -d /usr/include/asm ]; then
    ln -sfn /usr/include/asm build/musl-uapi/asm
  fi
  UAPI_FLAG="-idirafter build/musl-uapi"
fi

for f in user/tests/*.c; do
  n=$(basename "$f" .c)
  musl-gcc -static -O2 -Wall -Wno-stringop-overflow -Wno-stringop-overread -Wno-array-bounds -Wno-format-truncation -Wno-nonnull $UAPI_FLAG -o build/tests/$n "$f" -lpthread
done
# glibc, dynamically linked (the ABI libcuda needs)
for f in user/glibc/*.c; do
  n=$(basename "$f" .c)
  gcc -O2 -Wall -pthread -o build/tests/glibc_$n "$f" -ldl -lm
done
