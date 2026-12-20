#!/usr/bin/env bash
# QEMU harness for OpenBarista: builds the firmware for the Espressif QEMU
# fork (Ethernet emulation instead of Wi-Fi, synthetic sensors) and produces a
# bootable 4 MB flash image.
#
# Usage:
#   bash scripts/qemu.sh build <out-flash-image> [out-app-image]
#   bash scripts/qemu.sh run <flash-image> [host-port]   # foreground
#
# Requires CFG_QEMU-enabled source (this repo); the Espressif QEMU fork is
# downloaded automatically into .esp/qemu on first use. Networking needs
# libslirp on the host.

set -euo pipefail
cd "$(dirname "$0")/.."

if [ -f .esp/export-esp.sh ]; then
  # shellcheck disable=SC1091
  source .esp/export-esp.sh >/dev/null 2>&1 || true
fi

QEMU_DIR=".esp/qemu"
QEMU_BIN="$QEMU_DIR/qemu/bin/qemu-system-xtensa"
QEMU_VERSION="esp-develop-9.2.2-20261109"
# NOTE: release assets use underscores in the version (esp_develop_9.2.2_...);
# a dashed URL 404s and "curl | tar" then quietly extracts nothing.
QEMU_ASSET="qemu-xtensa-softmmu-esp_develop_9.2.2_20261109-x86_64-linux-gnu.tar.xz"
QEMU_URL="https://github.com/espressif/qemu/releases/download/$QEMU_VERSION/$QEMU_ASSET"
# Vendored libslirp (qemu's host-networking dependency) for machines without
# the system package — extracted from the Fedora rpm into .esp/vendor/lib.
ROOT="$(pwd)"
export LD_LIBRARY_PATH="${LD_LIBRARY_PATH:-}:/usr/local/lib:$ROOT/.esp/vendor/lib"

ensure_qemu() {
  if [ ! -x "$QEMU_BIN" ]; then
    echo "Downloading Espressif QEMU ($QEMU_VERSION)..."
    mkdir -p "$QEMU_DIR"
    # -f so HTTP errors (404 etc.) fail loudly instead of piping an error
    # page into tar; download to a file so a partial body can't half-extract.
    curl -fSL --retry 3 -o "$QEMU_DIR/qemu.tar.xz" "$QEMU_URL" \
      || { echo "ERROR: QEMU download failed ($QEMU_URL)" >&2; exit 1; }
    tar xJf "$QEMU_DIR/qemu.tar.xz" -C "$QEMU_DIR" \
      || { echo "ERROR: QEMU archive extraction failed" >&2; exit 1; }
    rm -f "$QEMU_DIR/qemu.tar.xz"
  fi
  if ! "$QEMU_BIN" --version >/dev/null 2>&1; then
    echo "ERROR: $QEMU_BIN does not run (missing shared libs? try: apt install libslirp0)" >&2
    exit 1
  fi
}

cmd="${1:-}"; shift || true
case "$cmd" in
  build)
    OUT_FLASH="$1"; OUT_APP="${2:-}"
    echo "Building QEMU firmware (CFG_QEMU=1 CFG_OTA_ENABLED=1, release, unicore)..."
    # Unicore: QEMU's dual-core interrupt/scheduling emulation is imperfect
    # (IDLE-task starvation, flash-op races with the emulated Ethernet MAC).
    # Hardware builds are unaffected.
    CFG_QEMU=1 CFG_OTA_ENABLED=1 ESP_IDF_SDKCONFIG_EXTRA_OPTS="CONFIG_FREERTOS_UNICORE=y" \
      cargo build --release
    ESP_SYS_OUT="$(ls -d target/xtensa-esp32-espidf/release/build/esp-idf-sys-*/out | head -1)"
    espflash save-image --chip esp32 --merge --flash-size 4mb \
      --partition-table partitions_two_ota.csv \
      target/xtensa-esp32-espidf/release/openbarista "$OUT_FLASH"
    if [ -n "$OUT_APP" ]; then
      espflash save-image --chip esp32 \
        --partition-table partitions_two_ota.csv \
        target/xtensa-esp32-espidf/release/openbarista "$OUT_APP"
    fi
    echo "flash image: $OUT_FLASH ($(stat -c%s "$OUT_FLASH") bytes)"
    [ -n "$OUT_APP" ] && echo "app image: $OUT_APP ($(stat -c%s "$OUT_APP") bytes)"
    ;;
  run)
    FLASH="$1"; PORT="${2:-8080}"
    ensure_qemu
    exec "$QEMU_BIN" -M esp32 -m 4M \
      -nic "user,model=open_eth,hostfwd=tcp::$PORT-:80" \
      -drive "file=$FLASH,if=mtd,format=raw" \
      -nographic -serial mon:stdio
    ;;
  *)
    echo "usage: $0 build <out-flash-image> [out-app-image] | run <flash-image> [host-port]" >&2
    exit 2
    ;;
esac
