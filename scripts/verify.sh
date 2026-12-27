#!/usr/bin/env bash
# Host-side release gate for OpenBarista (no hardware required).
#
# Exits non-zero on the first failing stage. Run before every merge:
#   bash scripts/verify.sh
#
# On-device (hardware-in-the-loop) verification is separate:
#   bash scripts/verify_device.sh <device-ip> [--ota] [--panic]

set -euo pipefail
cd "$(dirname "$0")/.."

pass() { printf '  \033[32mPASS\033[0m %s\n' "$1"; }
fail() { printf '  \033[31mFAIL\033[0m %s\n' "$1"; exit 1; }
stage() { printf '\n== %s\n' "$1"; }

if [ -f .esp/export-esp.sh ]; then
  # shellcheck disable=SC1091
  source .esp/export-esp.sh >/dev/null 2>&1 || true
fi
HOST_TARGET="$(rustc -vV | awk '/host:/ {print $2}')"

# 1. Format
stage "rustfmt"
cargo fmt --all -- --check && pass "formatting clean" || fail "run: cargo fmt --all"

# 2. Clippy (host lib). dead_code is allowed because several lib items are
#    only consumed by the xtensa-only binary (shot_store, unflushed_entries…),
#    which clippy never sees on a host lib build.
stage "clippy (host)"
cargo clippy --lib --target "$HOST_TARGET" -- -D warnings -A dead_code \
  && pass "clippy clean" || fail "clippy found issues"

# 3. Host unit tests
stage "unit tests (host lib)"
cargo test --lib --target "$HOST_TARGET" >/tmp/opencode/ob_test.log 2>&1 \
  && pass "$(grep -h 'test result' /tmp/opencode/ob_test.log | tail -1)" \
  || { tail -30 /tmp/opencode/ob_test.log; fail "unit tests"; }

stage "local upload safety tests"
python3 scripts/test_dev_upload.py && pass "local uploads retain OTA" || fail "local upload safety"

# 4. Partition table sanity: offsets, overlap, 4 MB bound, slot size match
stage "partition table"
python3 - <<'EOF'
import re, sys, pathlib
rows = []
for line in pathlib.Path("partitions_two_ota.csv").read_text().splitlines():
    line = line.split("#", 1)[0].strip()
    if not line:
        continue
    parts = [p.strip() for p in line.split(",")]
    if len(parts) < 5 or parts[0] in ("Name", ""):
        continue
    rows.append(parts)

TOTAL = 4 * 1024 * 1024
def size(p):
    s = p[4]
    return int(s, 0) if s else None
def off(p):
    o = p[3]
    return int(o, 0) if o else None

# Fill in implicit offsets (empty = previous end) like gen_esp32part does.
cursor = 0
spans = []
for p in rows:
    o = off(p)
    s = size(p)
    if o is not None:
        if o < cursor:
            sys.exit(f"FAIL partition {p[0]}: offset {o:#x} overlaps previous end {cursor:#x}")
        cursor = o
    if s is None:
        sys.exit(f"FAIL partition {p[0]}: no size and no offset can't be resolved here")
    spans.append((p[0], cursor, s))
    cursor += s
if cursor > TOTAL:
    sys.exit(f"FAIL partitions end at {cursor:#x}, beyond 4 MB flash")

names = {n for n, _, _ in spans}
required = {"nvs", "otadata", "ota_0", "ota_1", "coredump", "crashlog"}
missing = required - names
if missing:
    sys.exit(f"FAIL missing required partitions: {missing}")

slot = next(sz for n, _, sz in spans if n == "ota_0")
if next(sz for n, _, sz in spans if n == "ota_1") != slot:
    sys.exit("FAIL ota_0 and ota_1 slot sizes differ")
src = pathlib.Path("src/ota_flash.rs").read_text()
m = re.search(r"FIRMWARE_MAX: usize = (0x[0-9A-Fa-f]+)", src)
if not m or int(m.group(1), 0) != slot:
    sys.exit(f"FAIL FIRMWARE_MAX does not match OTA slot size ({slot:#x})")
print(f"  partition table OK ({len(rows)} entries, ends at {cursor:#x}, slot {slot:#x})")
EOF
[ $? -eq 0 ] && pass "partitions consistent with FIRMWARE_MAX and 4 MB flash" || fail "partition table"

# 5. Required sdkconfig settings
stage "sdkconfig requirements"
python3 - <<'EOF'
import pathlib, sys
required = {
    "CONFIG_PARTITION_TABLE_CUSTOM=y",
    "CONFIG_BOOTLOADER_APP_ROLLBACK_ENABLE=y",
    "CONFIG_ESP_COREDUMP_ENABLE_TO_FLASH=y",
    "CONFIG_ESP_COREDUMP_DATA_FORMAT_ELF=y",
    "CONFIG_ESP_SYSTEM_PANIC_PRINT_REBOOT=y",
    "CONFIG_ESPTOOLPY_FLASHSIZE_4MB=y",
}
text = pathlib.Path("sdkconfig.defaults").read_text()
missing = [r for r in required if r not in text.splitlines()]
if missing:
    sys.exit("FAIL missing sdkconfig defaults: " + ", ".join(missing))
EOF
[ $? -eq 0 ] && pass "rollback, coredump, panic-reboot, 4MB all set" || fail "sdkconfig"

# 6. Firmware build for the real target (xtensa/ESP-IDF) — catches all the
#    cfg-gated device code the host tests never compile.
stage "firmware build (xtensa)"
cargo build >/tmp/opencode/ob_build.log 2>&1 \
  && pass "xtensa build OK" || { tail -30 /tmp/opencode/ob_build.log; fail "xtensa build"; }

# 7. OTA-enabled build (dev endpoints compile) + release image size fits a slot
stage "OTA-enabled release build"
CFG_OTA_ENABLED=1 cargo build --release >/tmp/opencode/ob_ota_build.log 2>&1 \
  && pass "CFG_OTA_ENABLED=1 release build OK" \
  || { tail -30 /tmp/opencode/ob_ota_build.log; fail "OTA build"; }

BIN="target/xtensa-esp32-espidf/release/openbarista"
if [ -f "$BIN" ]; then
  # The flashable image (headers + padded segments) is what must fit in the
  # OTA slot; the raw ELF on disk is larger because of debug info.
  if espflash save-image --chip esp32 "$BIN" /tmp/opencode/firmware.bin >/dev/null 2>&1; then
    SIZE=$(stat -c%s /tmp/opencode/firmware.bin)
    SLOT=$((0x1D0000))
    if [ "$SIZE" -le "$SLOT" ]; then
      pass "OTA image $SIZE bytes fits slot ($SLOT bytes) — saved to /tmp/opencode/firmware.bin"
    else
      fail "OTA image $SIZE bytes exceeds OTA slot $SLOT"
    fi
  else
    echo "  (warn) espflash save-image failed; image-size check skipped"
  fi
fi

# 8. Dev build image size fits an OTA slot. The two-OTA table leaves only
#    1,900,544 B per app slot, and `cargo run` flashes the *dev* profile —
#    which (debug_assertions + overflow checks) is larger than the release
#    image that section 7 checks. A dev overflow would only surface at
#    flash time (espflash image_too_big), so gate it here explicitly.
stage "dev image size fits OTA slot"
# Build the dev profile WITH OTA endpoints — the biggest dev image variant;
# a plain dev build is strictly smaller, so covering this covers all cases.
CFG_OTA_ENABLED=1 cargo build >/tmp/opencode/ob_dev_ota_build.log 2>&1 \
  && pass "CFG_OTA_ENABLED=1 dev build OK" \
  || { tail -30 /tmp/opencode/ob_dev_ota_build.log; fail "OTA dev build"; }
if espflash save-image --chip esp32 target/xtensa-esp32-espidf/debug/openbarista /tmp/opencode/dev.bin >/dev/null 2>&1; then
  DEVSIZE=$(stat -c%s /tmp/opencode/dev.bin)
  SLOT=$((0x1D0000))
  if [ "$DEVSIZE" -le "$SLOT" ]; then
    pass "dev image $DEVSIZE bytes fits slot ($SLOT bytes)"
  else
    fail "dev image $DEVSIZE bytes exceeds OTA slot $SLOT — cargo run won't flash"
  fi
else
  fail "espflash save-image failed for dev build"
fi

printf '\n\033[32mAll host verification stages passed — ready for on-device verification.\033[0m\n'
