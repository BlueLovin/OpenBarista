#!/usr/bin/env bash
# Local development OTA upload. Always rebuild with OTA retained, regardless of
# inherited CFG_OTA_ENABLED/CFG_QEMU values. Never accepts an arbitrary image.
# Usage: bash scripts/upload.sh <device-host>
#        bash scripts/upload.sh --build-only <output.bin>
set -euo pipefail
cd "$(dirname "$0")/.."

if [ "$#" != 1 ] && { [ "$#" != 2 ] || [ "$1" != "--build-only" ]; }; then
  echo "usage: $0 <device-host> | --build-only <output.bin>" >&2
  exit 2
fi
if [ -f .esp/export-esp.sh ]; then
  # shellcheck disable=SC1091
  source .esp/export-esp.sh
fi

# Explicitly reset emulator mode as well: never OTA a QEMU image to hardware.
CFG_OTA_ENABLED=1 CFG_QEMU=0 cargo build --release
ELF="${CARGO_TARGET_DIR:-target}/xtensa-esp32-espidf/release/openbarista"
# Defense in depth against a stale/wrong artifact. This route is linked only
# when the OTA handler is compiled in. Production builds remain opt-in.
if ! grep -aFq '/api/firmware-upload' "$ELF"; then
  echo "Refusing upload: built firmware does not contain the OTA endpoint." >&2
  exit 1
fi
WORK="$(mktemp -d)"
trap 'rm -rf "$WORK"' EXIT
IMAGE="$WORK/firmware.bin"
espflash save-image --chip esp32 "$ELF" "$IMAGE"
SIZE="$(wc -c < "$IMAGE")"
if [ "$SIZE" -gt $((0x1D0000)) ]; then
  echo "Firmware ($SIZE bytes) exceeds OTA slot (1900544 bytes)." >&2
  exit 1
fi
if [ "$1" = "--build-only" ]; then
  cp "$IMAGE" "$2"
  echo "OTA-enabled development image: $2 ($SIZE bytes)"
  exit 0
fi
BASE="http://$1"
curl -fsS --max-time 15 "$BASE/upload" >/dev/null \
  || { echo "Device does not expose OTA at $BASE/upload; cannot upload." >&2; exit 1; }
echo "Uploading $SIZE bytes to $BASE (do not power off during flash)..."
curl -fsS --max-time 300 -X POST -H 'Content-Type: application/octet-stream' \
  --data-binary "@$IMAGE" "$BASE/api/firmware-upload"
echo
# Do not claim the new image is running merely because the old one still
# answers immediately after the upload response. Verification is separate.
echo "Upload accepted. After reboot verify: bash scripts/verify_device.sh $1"
echo "The new image retains /upload and /api/firmware-upload for future updates."
