#!/bin/sh
# Sound proof: boot a kernel with a QEMU sound device whose output goes to a
# WAV file, play a 440 Hz tone with stock alsa-utils, then check the WAV on
# the host (scripts/wavcheck.py: frequency, level, gaps).
# Usage: sound-smoke.sh [ferrite|linux] [virtio|hda] [tone|tests]
#   tone (default): aplay -D hw:0,0 /tone.wav, then plughw resampling; the WAV
#                   must hold exactly the 2 s tone
#   tests:          the tests/sound C tests (non-blocking + poll, underrun
#                   recovery, mmap), aplay on the default device and
#                   speaker-test; each prints its own PASS/FAIL line and the
#                   WAV check only reports the frequency
#   STRACE=1   run aplay under strace (ioctl trace into the log)
#   CMDS="..." replace the commands the guest runs
# Run it pinned, e.g. WRAP="taskset -c 0-7" scripts/sound-smoke.sh
set -e
cd "$(dirname "$0")/.."
K=${1:-ferrite}; DEV=${2:-virtio}; MODE=${3:-tone}
S=build/sound-smoke; mkdir -p $S/bin
for t in tests/sound/*.c; do gcc -O2 -Wall -Wextra -o $S/bin/$(basename $t .c) $t -lasound -lm; done
python3 scripts/wavcheck.py --make $S/tone.wav 440 2.0
cat > $S/init <<'EOI'
#!/bin/sh
export PATH=/bin:/sbin:/usr/bin:/usr/sbin HOME=/root
mount -t proc proc /proc; mount -t sysfs sysfs /sys; mount -t tmpfs tmpfs /tmp
mount -t devtmpfs devtmpfs /dev 2>/dev/null
if [ -d /lib/modules/snd ]; then
  for m in soundcore snd snd-timer snd-pcm snd-hwdep virtio_snd snd-intel-sdw-acpi snd-intel-dspcfg snd-hda-core snd-hda-codec snd-hda-codec-generic snd-hda-intel; do
    [ -f /lib/modules/snd/$m.ko ] && insmod /lib/modules/snd/$m.ko 2>/dev/null; done
  sleep 1
fi
echo "@@BEGIN"
. /etc/sound-cmds
echo "@@END"
poweroff -f
EOI
if [ -n "${CMDS:-}" ]; then printf '%s\n' "$CMDS" > $S/cmds
elif [ "$MODE" = tests ]; then cat > $S/cmds <<'EOC'
for t in pcm_nonblock pcm_xrun pcm_mmap pcm_abi pcm_hwparams_race pcm_drain_drop pcm_pause_wait pcm_mmap_life pcm_epoll pcm_stress pcm_latency; do $t; echo "$t rc=$?"; done
aplay /tone.wav; echo "aplay default rc=$?"
aplay -D plughw:0,0 -r 44100 -f S16_LE -c 1 -d 1 /dev/zero; echo "plughw rc=$?"
speaker-test -D hw:0,0 -c 2 -t sine -f 440 -l 1; echo "speaker-test rc=$?"
EOC
else cat > $S/cmds <<'EOC'
cat /proc/asound/cards; cat /proc/asound/pcm; ls -l /dev/snd
aplay -l
if [ -n "$STRACE" ]; then strace -f -e trace=ioctl,mmap,poll,ppoll,openat,read,write -o /tmp/st aplay -D hw:0,0 /tone.wav; cat /tmp/st; else aplay -D hw:0,0 /tone.wav; fi
echo "aplay rc=$?"
aplay -D plughw:0,0 -r 44100 -f S16_LE -c 1 -d 1 /dev/zero; echo "plughw rc=$?"
EOC
fi
[ -n "${STRACE:-}" ] && sed -i '1i STRACE=1' $S/cmds
BINS="aplay speaker-test amixer strace" ./scripts/mkinitramfs.sh $S/base.cpio $S/init
T=$(mktemp -d); trap 'rm -rf "$T"' EXIT
mkdir -p $T/usr/share $T/etc $T/lib/modules/snd
# dmix (the default device on cards without their own config) needs an audio group
printf "root:x:0:\naudio:x:29:root\n" > $T/etc/group
cp $S/tone.wav $T/; cp $S/cmds $T/etc/sound-cmds
mkdir -p $T/usr/bin; cp $S/bin/* $T/usr/bin/
rsync -a --exclude ucm2 --exclude topology /usr/share/alsa $T/usr/share/
if [ $K = linux ]; then
  KV=$(file -b /boot/vmlinuz-linux | sed -n 's/.*version \([^ ]*\).*/\1/p')
  for m in soundcore snd snd-timer snd-pcm snd-hwdep virtio_snd snd-intel-sdw-acpi snd-intel-dspcfg snd-hda-core snd-hda-codec snd-hda-codec-generic snd-hda-intel; do
    f=$(modinfo -k $KV -n $m); zstd -qdc $f > $T/lib/modules/snd/$m.ko; done
  KERNEL=/boot/vmlinuz-linux; APPEND="console=ttyS0 quiet panic=-1"
else
  KERNEL=${FERRITE:-target/x86_64-unknown-none/debug/ferrite}; APPEND="${KARGS:-}"
fi
(cd $T && find . | sort | cpio -o -H newc -R 0:0 --quiet) > $S/extra.cpio
cat $S/base.cpio $S/extra.cpio > $S/sound.cpio
OUT=$S/out-$K-$DEV-$MODE.wav; rm -f $OUT
AD="-audiodev wav,id=a0,path=$OUT,out.frequency=48000,out.channels=2,out.format=s16"
case $DEV in
  virtio) SD="-device virtio-sound-pci,audiodev=a0" ;;
  hda) SD="-device ich9-intel-hda -device hda-output,audiodev=a0" ;;
esac
${WRAP:-} timeout -s KILL ${TIMEOUT:-60} qemu-system-x86_64 -machine q35 -enable-kvm -cpu host,+invtsc -smp ${SMP:-1} -m ${MEM:-1G} \
  -display none -monitor none -serial stdio -no-reboot -device isa-debug-exit,iobase=0xf4,iosize=4 \
  $AD $SD -kernel "$KERNEL" -initrd $S/sound.cpio -append "$APPEND" </dev/null 2>&1 | tr -d '\r' | grep -v '^$' | tail -${LINES:-60} || true
if [ "$MODE" = tests ]; then echo "tests mode: the WAV holds several programs with gaps between them; only its frequency is meaningful"; python3 scripts/wavcheck.py $OUT 440 || true
else python3 scripts/wavcheck.py $OUT 440 --seconds 2; fi
