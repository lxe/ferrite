#!/usr/bin/env bash
# Build Ferrite OS's patched wlroots (0.20.2) + labwc (0.20.3) compositor stack
# with quartic squircle (u^4 + v^4 = 1) window corners, continuous 1px corner
# rims on SSD and border-only windows, and squircle-aware drop shadows.
#
# Usage:
#   ./scripts/build-patched-labwc.sh [--destdir /mnt/ferrite-p5] [--work /tmp/ferrite-wm-build]
set -euo pipefail

REPO_ROOT="$(cd "$(dirname "$0")/.." && pwd)"
WLROOTS_TAG="0.20.2"
LABWC_TAG="0.20.3"
DESTDIR="/"
WORK_DIR=""

while [[ $# -gt 0 ]]; do
    case "$1" in
        --destdir) DESTDIR="$2"; shift 2 ;;
        --work)    WORK_DIR="$2"; shift 2 ;;
        -h|--help)
            sed -n '2,8p' "$0"
            exit 0
            ;;
        *) echo "Unknown arg: $1" >&2; exit 2 ;;
    esac
done

CLEAN_WORK=0
if [[ -z "$WORK_DIR" ]]; then
    WORK_DIR="$(mktemp -d /tmp/ferrite-labwc-build.XXXXXX)"
    CLEAN_WORK=1
fi
trap 'if [[ "$CLEAN_WORK" == 1 ]]; then rm -rf "$WORK_DIR"; fi' EXIT

WLR_SRC="$WORK_DIR/wlroots"
WLR_BUILD="$WORK_DIR/wlroots-build"
WLR_STAGE="$WORK_DIR/wlroots-stage"
LAB_SRC="$WORK_DIR/labwc"
LAB_BUILD="$WORK_DIR/labwc-build"

echo "==> Cloning wlroots ${WLROOTS_TAG}"
git clone --depth 1 --branch "$WLROOTS_TAG" \
    https://gitlab.freedesktop.org/wlroots/wlroots.git "$WLR_SRC"

for p in "$REPO_ROOT"/user/patches/wlroots/*.patch; do
    echo "  Applying $(basename "$p")"
    git -C "$WLR_SRC" apply "$p"
done

echo "==> Building wlroots ${WLROOTS_TAG}"
meson setup "$WLR_BUILD" "$WLR_SRC" \
    --prefix=/usr/local \
    -Dbuildtype=release \
    -Dexamples=false \
    -Dxwayland=enabled
ninja -C "$WLR_BUILD" -j"$(nproc)"
DESTDIR="$WLR_STAGE" ninja -C "$WLR_BUILD" install

# Point staged pkg-config at WLR_STAGE so labwc links against our patched wlroots
sed -i "s|^prefix=/usr/local|prefix=${WLR_STAGE}/usr/local|" \
    "$WLR_STAGE/usr/local/lib/pkgconfig/wlroots-0.20.pc"

echo "==> Cloning labwc ${LABWC_TAG}"
git clone --depth 1 --branch "$LABWC_TAG" \
    https://github.com/labwc/labwc.git "$LAB_SRC"

for p in "$REPO_ROOT"/user/patches/labwc/*.patch; do
    echo "  Applying $(basename "$p")"
    git -C "$LAB_SRC" apply "$p"
done

echo "==> Building labwc ${LABWC_TAG}"
PKG_CONFIG_PATH="$WLR_STAGE/usr/local/lib/pkgconfig" \
meson setup "$LAB_BUILD" "$LAB_SRC" \
    --prefix=/usr/local \
    -Dbuildtype=release \
    -Dman-pages=disabled \
    -Dxwayland=enabled \
    -Dsvg=enabled \
    -Dicon=enabled \
    -Dc_link_args="-Wl,-rpath,/usr/local/lib"
ninja -C "$LAB_BUILD" -j"$(nproc)"

echo "==> Installing patched libwlroots-0.20.so + labwc into ${DESTDIR}/usr/local"
install -d "${DESTDIR}/usr/local/lib" "${DESTDIR}/usr/local/bin"
install -m 755 "$WLR_STAGE/usr/local/lib/libwlroots-0.20.so" \
    "${DESTDIR}/usr/local/lib/libwlroots-0.20.so"
DESTDIR="$DESTDIR" ninja -C "$LAB_BUILD" install

echo "==> Done: ${DESTDIR}/usr/local/bin/labwc -> ${DESTDIR}/usr/local/lib/libwlroots-0.20.so"
