#!/usr/bin/env bash
# Cargo's local USB runner: refuse a development flash that would remove OTA.
# Production/non-OTA flashing remains possible via an explicit espflash call.
set -euo pipefail
if [ "$#" -lt 1 ] || ! [ -f "$1" ]; then
  echo "usage: $0 <firmware-elf> [espflash arguments...]" >&2
  exit 2
fi
if ! grep -aFq '/api/firmware-upload' "$1"; then
  echo "Refusing local flash: firmware would remove OTA access." >&2
  echo "Rebuild with: CFG_OTA_ENABLED=1 cargo run" >&2
  echo "For deliberate production/non-OTA flashing, invoke espflash directly." >&2
  exit 1
fi
exec espflash flash --monitor --partition-table partitions_two_ota.csv --erase-parts otadata "$@"
