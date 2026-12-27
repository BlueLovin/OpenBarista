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

## Re-run the red test on main

Use a separate worktree so the fix stays untouched. Apply only the QEMU heap
reservation, not the streaming implementation; run the current test against
the resulting main image. This is expected to exit nonzero with an allocation
abort:

```sh
source .esp/export-esp.sh
git worktree add --detach /tmp/openbarista-shot-main eaec1b2
git diff eaec1b2 ca530f2 -- src/main.rs | git -C /tmp/openbarista-shot-main apply
(cd /tmp/openbarista-shot-main && QEMU_TEST_FREE_HEAP=16384 bash scripts/qemu.sh build /tmp/shot-main.bin /tmp/shot-main-app.bin)
python3 scripts/verify_shot_history.py --flash /tmp/shot-main.bin
```

## Run the green test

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

## Real-device verification

The source fix (`4784a64`, including the local-upload safeguards) was uploaded
over the network and tested on the original device, with its saved scale still
disconnected:

- All 10 existing shot summaries survived byte-for-byte, including after two
  OTA updates and the intentional panic tests. Temperature calibration was
  preserved.
- 30 saved-shot loads passed on `4784a64-dev`, and another 30 passed on the final
  `4784a64-3` image. Boot count stayed unchanged during each regression run;
  telemetry and uptime advanced.
- Headless Chromium navigated from the actual history list to shots 362, 355
  and 353, rendered charts and metrics, and started replay without JavaScript
  errors. Requests used compact headers to stay below the existing ESP-IDF
  header-size limit; responses came directly from the device, not mocks.
- `bash scripts/verify_device.sh <device-ip> --ota --panic` passed: persisted
  panic message, panic reset reason, boot count 209 → 210 → 211, new build ID,
  OTA slot confirmation, and live telemetry on the new firmware.
- `/upload` still returns HTTP 200 on the final image. The initial upload helper
  was deliberately invoked with `CFG_OTA_ENABLED=0 CFG_QEMU=1` in its parent
  environment; its forced flags correctly produced OTA-enabled hardware
  firmware, and the second wireless update verified continued OTA access.
- `scripts/verify.sh` passed (85 Rust tests, 4 upload-safety tests, format,
  clippy, target builds and image sizes). `scripts/verify_qemu.sh` passed,
  including the low-memory regression. Its existing OTA/panic reboot phases
  emitted emulator-flakiness warnings; the hardware round trips passed.

The first general hardware-gate run on a warm device tripped its **existing**
20 KB free-heap floor (~18 KB was available), before reaching the OTA/panic
phases. The full gate passed from a fresh boot (21,804 bytes at its heap check).
No threshold was lowered or test skipped. Warm no-scale hardware can operate
below that generic floor, which is why the regression explicitly exercises
complete shot responses at 16 KB instead of relying on the general heap check.
