# OpenBarista — ESP-IDF Rust firmware

## Commands
- Build: `cargo build` (default target: `xtensa-esp32-espidf`)
- Flash+monitor: `CFG_OTA_ENABLED=1 cargo run` (runner: `scripts/flash.sh` refuses non-OTA development images, then calls espflash with the two-slot table)
- Wireless dev upload: `bash scripts/upload.sh <device-host>` (always builds with OTA enabled and QEMU disabled)
- Browser-upload image: `bash scripts/upload.sh --build-only firmware.bin`
- Source env before Cargo: `source .esp/export-esp.sh` (needed for LLVM/libclang; rerun `bash scripts/bootstrap.sh` if missing)
- Host lib tests: `cargo test --lib --target $(rustc -vV | awk '/host:/ {print $2}')`
- Headless UI (no hardware): `python3 scripts/headless_ui.py --port 4173`
- OTA image: `CFG_OTA_ENABLED=1 cargo build --release && espflash save-image --chip esp32 target/xtensa-esp32-espidf/release/openbarista firmware.bin`

## Environment
- Toolchain: `esp` (rust-toolchain.toml)
- `.cargo/config.toml`: target `xtensa-esp32-espidf`, linker `ldproxy`, `ESP_IDF_COMPONENT_MANAGER=true`
- `build-std = ["std", "panic_abort"]` in `[unstable]`
- ESP-IDF v5.4.3 + managed mDNS (espressif/mdns via main/idf_component.yml)
- Profiles: dev `opt-level = "z"` (slow compile — debug builds are size-optimized), release `opt-level = "s"`
- Dependency pin: `embedded-svc = "=0.29.0"` to match what esp-idf-svc 0.52 pulls in

## Hardware & Sensors
- **Temperature**: PT100 RTD via MAX31865 (SPI). CS:5, SCLK:18, MOSI:23, MISO:19.
- **Pressure**: Analog transducer on ADC1 (GPIO34) with 12dB attenuation.
- **Conversion**: ESP-IDF line-fitting ADC conversion (factory eFuse calibration, nominal 1100 mV Vref fallback) -> millivolts / 1000 -> `(V - 0.5V) / (4.5V - 0.5V) * 200 PSI` (1 PSI = 0.0689476 bar). Confirmed sensor: 5 V supply, 0.5–4.5 V output, 200 PSI full scale. Current wiring has no divider; ADC calibration is not overvoltage protection.
- **Gotcha**: Wi-Fi credential updates trigger a device reboot.

## UI & Mocking
- **Mock Server**: `python3 scripts/headless_ui.py --port 4173`
- Provides mock `/api/telemetry`, `/api/scale`, `/api/settings`, `/networks`, and `/health` endpoints.
- Useful for testing UI flows without physical hardware.

## OTA Upload (dev only)
`CFG_OTA_ENABLED=1` enables `GET /upload`, `POST /api/firmware-upload` and `POST /api/test-panic`. The firmware is streamed into the *inactive* OTA slot (two-slot table in `partitions_two_ota.csv`, 4 MB flash required), validated by ESP-IDF, then the device reboots into it. NVS (credentials, settings, shots, logs) is preserved. OTA rollback is enabled: if the new image doesn't confirm itself healthy within ~30 s of uptime (`src/health.rs`), the bootloader rolls back to the previous slot.

Steps: `espflash save-image` the new build, make sure the currently flashed firmware was built with `CFG_OTA_ENABLED=1`, then visit http://device-ip/upload. Flash erase takes ~30–60 s — don't power off mid-flash.

NOTE: switching to the two-OTA partition table requires **one** final USB flash (`CFG_OTA_ENABLED=1 cargo run`); you cannot OTA from an old single-app build.

## Crash Logging & Health
- Panic messages, boot count and reset reasons persist to a dedicated `crashlog` NVS partition (`src/crash_log.rs`, separate from the default NVS so log rewrites can't exhaust credentials/shots storage); panic register/task dumps persist to the `coredump` partition (ELF).
- `GET /api/logs` — persisted event ring; `GET /api/coredump` — raw ELF core dump (feed to `espcoredump`/gdb); `POST /api/coredump/erase` — reclaim it.
- Hidden dev panel on the settings page: click the Build ID 5×.
- Hang watchdog (`src/health.rs`): if the main loop stalls >60 s (except during OTA flash), the device logs it and reboots itself — no more unplugging the machine.

## QEMU (e2e + performance, no hardware)
- The real firmware runs in the Espressif QEMU fork: `CFG_QEMU=1` swaps Wi-Fi/BLE/sensors for emulated Ethernet (openeth), a disabled BLE runtime and a synthetic sensor profile — the entire HTTP + OTA + crash-log stack is exercised.
- `bash scripts/qemu.sh build <flash.bin> [app.bin]` builds a bootable 4 MB flash image (unicore: the emulator's dual-core model is imperfect); `bash scripts/qemu.sh run <flash.bin> [port]` boots it (port forwards to device :80; needs libslirp).
- `bash scripts/verify_qemu.sh` (~3–5 min): boots the image and runs endpoint e2e, telemetry-liveness, HTTP latency / telemetry-rate / heap-floor / OTA-upload-throughput performance thresholds, an OTA round trip, a panic round trip, and saved-shot navigation with no scale at 16 KB free heap. QEMU is unreliable around OTA/panic *reboots* (upstream emulator issue) — those phases retry and degrade to a WARN unless `QEMU_OTA_STRICT=1` / `QEMU_PANIC_STRICT=1`. Hardware remains authoritative for OTA (see below).
- QEMU crash-log note: the QEMU build runs the crash log RAM-only (flash writes right after a large OTA write wedge the emulated flash controller); `verify_device.sh` still asserts true NVS persistence on hardware.
- Tearing down QEMU mid-flash-write corrupts the flash file's NVS state — always boot from a fresh copy (the scripts do).

- Saved-shot regression alone: `QEMU_TEST_FREE_HEAP=16384 bash scripts/qemu.sh build /tmp/shot-flash.bin /tmp/shot-app.bin && python3 scripts/verify_shot_history.py --flash /tmp/shot-flash.bin`. Hardware (read-only): `python3 scripts/verify_shot_history.py --base-url http://<device-ip>`. See `docs/shot-history-regression.md` for red/green evidence. The heap limiter is QEMU-only; never deploy a QEMU image to hardware.

## Verification (merge gate)
- **Host gate (no hardware, run before every merge):** `bash scripts/verify.sh` — rustfmt, clippy, host unit tests, partition-table consistency (offsets/overlap/slot size vs `FIRMWARE_MAX`), required sdkconfig flags, xtensa build, `CFG_OTA_ENABLED=1` release build, and OTA image size vs slot (saves `/tmp/opencode/firmware.bin`).
- **On-device gate (hardware-in-the-loop):** `bash scripts/verify_device.sh <device-ip> [--ota] [--panic]`
  - Default: `/health`, `/api/telemetry` sanity + seq advancing (main-loop liveness), `/api/settings` build_id, `/api/logs` structure, `/api/diagnostics` heap floor.
  - `--panic`: POSTs `/api/test-panic`, waits for reboot, asserts boot_count advanced and the PANIC line survived in `/api/logs`.
  - `--ota`: uploads `/tmp/opencode/firmware.bin` (from verify.sh), waits for reboot, asserts build_id changed, "OTA slot confirmed valid" appears in the log (rollback cancelled), boot_count advanced and telemetry is live on the new firmware.
- Merge readiness = `scripts/verify.sh` green **and** `scripts/verify_qemu.sh` green **and**, if hardware is attached, `scripts/verify_device.sh <ip> --ota --panic` green.
