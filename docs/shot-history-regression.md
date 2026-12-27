---
layout: default
title: Saved-shot low-memory regression
nav_order: 8
---

# Saved-shot navigation without a connected scale

## Reproduction and cause

Tested against `origin/main` at `eaec1b2` (shot wall-clock fix included).
An ordinary populated shot with zero weight/flow renders correctly in Chromium.
The failure is in the firmware, not uPlot or division by zero: the detail
handler calls `serde_json::to_string` on the **entire** `ShotRecord`.

Wi-Fi/BLE hardware with a saved but disconnected scale was measured at about
16 KB free heap. Retrieving a saved shot timed out; the device went offline,
then returned with its boot count incremented (206 → 207) and reset reason
`panic`. That initial device ran an older `408b91c-dev` build, so it was not
used as proof of the current-main regression.

QEMU normally has about 149 KB free because Wi-Fi/BLE are disabled. To test
current main faithfully, the **only firmware change before the red test** was
an opt-in, QEMU-only heap reservation (`QEMU_TEST_FREE_HEAP=16384`). No shot,
HTTP, or serialization code was changed for the red image. The fixture seeds
real NVS blobs in a fresh copy of the flash image: 120- and 200-point saved
shots, each with zero weight and flow. Both use the existing binary storage
format; no API data is mocked.

The new `verify_shot_history.py` test against that main image exited **1**:

```text
Before: heap=16136 bytes, boots=0, shots=2
memory allocation of 16384 bytes failed
abort() was called at PC 0x4010c1d2 on core 0
Backtrace: ...
TimeoutError: timed out
```

At 24 KB free the old endpoint could instead send a partial response and
starve Ethernet receive allocations. A generous emulator heap hides both
failure modes.

## Fix and green test

`ShotRecord::write_json` streams the unchanged JSON schema through a 1 KB
`ChunkWriter`, serializing only one point at a time. It retains neither a
whole-shot JSON string nor a second copy of the points. Disconnected clients
stop the stream without attempting a second HTTP error response. NVS layout,
shot IDs, summaries and UI behavior are unchanged.

The **same test and NVS fixtures**, using the fixed firmware at the same heap
limit, exited **0**:

```text
Before: heap=16120 bytes, boots=0, shots=2
  PASS navigation 1: shot 2, 200 points
  PASS navigation 1: shot 1, 120 points
  PASS navigation 2: shot 2, 200 points
  PASS navigation 2: shot 1, 120 points
  PASS navigation 3: shot 2, 200 points
  PASS navigation 3: shot 1, 120 points
PASS saved shots without a scale: complete JSON, no reboot, telemetry live
```

The test fetches the real `/history?id=N` page and `/api/shot?id=N` endpoint,
checks every point, repeats navigation, and verifies telemetry advances,
uptime increases and the boot count does not change. Host tests additionally
compare the streamed bytes to serde's original serialization (empty/single/
120/200 points, with/without scale, nonfinite temperature) and check bounded
chunks and client-disconnect handling.

## Run it

```sh
source .esp/export-esp.sh
QEMU_TEST_FREE_HEAP=16384 bash scripts/qemu.sh build /tmp/shot-flash.bin /tmp/shot-app.bin
python3 scripts/verify_shot_history.py --flash /tmp/shot-flash.bin
```

Requires the usual QEMU networking dependencies. The script uses the IDF
Python selected by the firmware build for Espressif's NVS generator; it needs
no additional Python packages. It always seeds a temporary **copy**, leaving
the input image untouched. `scripts/verify_qemu.sh` includes this regression.
The heap setting has no effect on hardware builds.

For read-only verification against real saved shots (scale disconnected):

```sh
python3 scripts/verify_shot_history.py --base-url http://openbarista.local
```

To deploy a test image without losing future OTA access:

```sh
bash scripts/upload.sh openbarista.local
```

This always builds with OTA enabled and emulator mode disabled. OTA is
unauthenticated and intended only for development on trusted networks.
