#!/usr/bin/env bash
# Fetch or locate Ferrite OS's standalone userland repo (github.com/lxe/ferrite-userland).
# If a sibling ../ferrite-userland checkout exists, prints its path without cloning.
# Otherwise clones github.com/lxe/ferrite-userland at the pinned commit into build/ferrite-userland.
#
# Usage:
#   USERLAND=$(./scripts/fetch-userland.sh)
#   make -C "$USERLAND" packages
set -euo pipefail

REPO_ROOT="$(cd "$(dirname "$0")/.." && pwd)"
USERLAND_URL="${FERRITE_USERLAND_URL:-https://github.com/lxe/ferrite-userland.git}"
USERLAND_REF="${FERRITE_USERLAND_REF:-f895ba26fd20e46d09b8e3bebb4b51f61ce73ed7}"

SIBLING="$(cd "$REPO_ROOT/.." && pwd)/ferrite-userland"
if [[ -d "$SIBLING/.git" && -z "${FERRITE_USERLAND_FORCE_CLONE:-}" ]]; then
  printf '%s\n' "$SIBLING"
  exit 0
fi

DEST="${1:-$REPO_ROOT/build/ferrite-userland}"
if [[ ! -d "$DEST/.git" ]]; then
  mkdir -p "$(dirname "$DEST")"
  git clone --no-checkout "$USERLAND_URL" "$DEST" >&2
fi
git -C "$DEST" fetch --depth 1 origin "$USERLAND_REF" >&2
git -C "$DEST" checkout --quiet "$USERLAND_REF" >&2
printf '%s\n' "$DEST"
