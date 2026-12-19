#!/usr/bin/env bash
# Hardware-in-the-loop verification for OpenBarista. Requires a running device.
#
# Usage:
#   bash scripts/verify_device.sh <device-ip>              # core service checks
#   bash scripts/verify_device.sh <device-ip> --panic      # + crash-log round trip
#   bash scripts/verify_device.sh <device-ip> --ota        # + full OTA update round trip
#
# --ota expects /tmp/opencode/firmware.bin (built by scripts/verify.sh).
# --panic reboots the device on purpose; the device must come back on its own.
# Exits non-zero on the first failed check so an agent can rely on exit codes.

set -euo pipefail

HOST="${1:-}"
shift || true
DO_OTA=0; DO_PANIC=0
for arg in "$@"; do
  case "$arg" in
    --ota) DO_OTA=1 ;;
    --panic) DO_PANIC=1 ;;
    *) echo "unknown option: $arg"; exit 2 ;;
  esac
done
if [ -z "$HOST" ]; then
  echo "usage: $0 <device-ip> [--ota] [--panic]"; exit 2
fi
BASE="http://$HOST"

pass() { printf '  \033[32mPASS\033[0m %s\n' "$1"; }
fail() { printf '  \033[31mFAIL\033[0m %s\n' "$1"; exit 1; }
stage() { printf '\n== %s\n' "$1"; }
jqf() { python3 -c "import json,sys; d=json.load(sys.stdin); print($1)"; }

curl_json() { curl -fsS --max-time 15 "$BASE$1"; }
curl_code() { curl -sS -o /dev/null -w '%{http_code}' --max-time 15 "$@"; }
wait_up() {
  local deadline=$(( $(date +%s) + $1 ))
  while [ "$(date +%s)" -lt "$deadline" ]; do
    [ "$(curl_code --max-time 3 "$BASE/health")" = "200" ] && return 0
    sleep 3
  done
  return 1
}

# 0. Reachability
stage "reachability"
wait_up 30 || fail "device not answering on $BASE/health"
[ "$(curl_code "$BASE/health")" = "200" ] && pass "/health 200" || fail "/health"

# 1. Core endpoints well-formed
stage "core endpoints"
curl_json /api/telemetry | python3 -c "
import json, sys
d = json.load(sys.stdin)
assert d['seq'] > 0, 'telemetry seq must be > 0'
assert -50 < d['temperature_c'] < 400, 'temperature out of plausible range'
" && pass "/api/telemetry valid, seq>0" || fail "/api/telemetry content"

BUILD_ID="$(curl_json /api/settings | jqf "d['build_id']")" || fail "/api/settings"
[ -n "$BUILD_ID" ] && [ "$BUILD_ID" != "None" ] && pass "/api/settings build_id=$BUILD_ID" || fail "no build_id"

curl_json /api/logs | python3 -c "
import json, sys
d = json.load(sys.stdin)
assert 'boot_count' in d and 'reset_reason' in d and isinstance(d['entries'], list)
assert len(d['entries']) > 0, 'boot record must exist'
seqs = [e['seq'] for e in d['entries']]
assert seqs == sorted(seqs), 'entries must be oldest-first'
" && pass "/api/logs valid ($(curl_json /api/logs | jqf "d['boot_count']") boots)" || fail "/api/logs content"

curl_json /api/diagnostics | python3 -c "
import json, sys
d = json.load(sys.stdin)
assert d['free_heap'] > 20000, 'free heap suspiciously low'
assert d['uptime_us'] > 0
" && pass "/api/diagnostics (heap $(curl_json /api/diagnostics | jqf "d['free_heap']") bytes)" || fail "/api/diagnostics"

# 2. Telemetry is live: seq must advance (main loop is running, not stalled)
stage "main-loop liveness"
S1="$(curl_json /api/telemetry | jqf "d['seq']")"
sleep 3
S2="$(curl_json /api/telemetry | jqf "d['seq']")"
[ "$S2" -gt "$S1" ] && pass "telemetry seq advanced ($S1 -> $S2)" \
  || fail "telemetry seq stuck ($S1 == $S2) — main loop stalled?"

# 3. Panic round trip: crash on purpose, verify the crash log survives reboot
if [ "$DO_PANIC" = 1 ]; then
  stage "panic logging round trip"
  BOOT_BEFORE="$(curl_json /api/logs | jqf "d['boot_count']")"
  CODE="$(curl_code -X POST --max-time 10 "$BASE/api/test-panic")"
  if [ "$CODE" = "404" ]; then
    echo "  (warn) /api/test-panic not compiled in (device build needs CFG_OTA_ENABLED=1); skipped"
  elif [ "$CODE" = "200" ]; then
    pass "panic requested; waiting for reboot..."
    sleep 5
    wait_up 120 || fail "device did not come back after test panic"
    curl_json /api/logs > /tmp/opencode/dev_logs.json
    BOOT_AFTER="$(jqf "d['boot_count']" < /tmp/opencode/dev_logs.json)"
    [ "$BOOT_AFTER" -gt "$BOOT_BEFORE" ] && pass "boot_count advanced ($BOOT_BEFORE -> $BOOT_AFTER)" \
      || fail "boot_count did not advance ($BOOT_BEFORE -> $BOOT_AFTER)"
    python3 -c "
import json, sys
d = json.load(open('/tmp/opencode/dev_logs.json'))
lines = [e['line'] for e in d['entries']]
assert any('PANIC' in l and 'test-panic' in l for l in lines), f'panic line missing; tail: {lines[-6:]}'
" && pass "panic message persisted across reboot" || fail "panic line not found in /api/logs"
    RESET="$(jqf "d['reset_reason']" < /tmp/opencode/dev_logs.json)"
    [ "$RESET" = "panic" ] && pass "reset reason = panic" || echo "  (warn) reset_reason=$RESET (expected 'panic')"
  else
    fail "/api/test-panic unexpected HTTP $CODE"
  fi
fi

# 4. Full OTA round trip: flash the verified image, watch it boot and confirm
if [ "$DO_OTA" = 1 ]; then
  stage "OTA round trip"
  IMG="/tmp/opencode/firmware.bin"
  [ -f "$IMG" ] || fail "OTA image missing — run scripts/verify.sh first (builds /tmp/opencode/firmware.bin)"
  BOOT_BEFORE="$(curl_json /api/logs | jqf "d['boot_count']")"
  echo "  uploading $(stat -c%s "$IMG") bytes (takes 30-60 s; do not power off)..."
  UP="$(curl -fsS --max-time 300 -X POST --data-binary "@$IMG" \
        -H 'Content-Type: application/octet-stream' "$BASE/api/firmware-upload")" \
    && pass "upload accepted: $UP" || fail "firmware upload failed"
  sleep 5
  wait_up 180 || fail "device did not come back after OTA reboot"
  NEW_ID="$(curl_json /api/settings | jqf "d['build_id']")"
  [ "$NEW_ID" != "$BUILD_ID" ] && pass "running image changed ($BUILD_ID -> $NEW_ID)" \
    || fail "build_id unchanged after OTA ($NEW_ID) — new image did not boot?"
  # Give the firmware ~30 s of uptime so health.rs can confirm the slot.
  sleep 35
  curl_json /api/logs > /tmp/opencode/dev_logs.json
  python3 -c "
import json, sys
d = json.load(open('/tmp/opencode/dev_logs.json'))
lines = [e['line'] for e in d['entries']]
assert any('OTA slot confirmed valid' in l for l in lines), f'slot confirmation missing; tail: {lines[-8:]}'
" && pass "new slot self-confirmed (rollback cancelled)" \
    || fail "no 'OTA slot confirmed valid' entry — next reboot would roll back"
  BOOT_AFTER="$(jqf "d['boot_count']" < /tmp/opencode/dev_logs.json)"
  [ "$BOOT_AFTER" -gt "$BOOT_BEFORE" ] && pass "boot_count advanced ($BOOT_BEFORE -> $BOOT_AFTER)" \
    || fail "boot_count did not advance after OTA"
  S1="$(curl_json /api/telemetry | jqf "d['seq']")"
  sleep 3
  S2="$(curl_json /api/telemetry | jqf "d['seq']")"
  [ "$S2" -gt "$S1" ] && pass "telemetry live on new firmware" || fail "telemetry stuck after OTA"
fi

printf '\n\033[32mDevice verification passed — merge-ready.\033[0m\n'
