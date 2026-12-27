#!/usr/bin/env python3
"""Saved-shot regression on real firmware, without browser/test dependencies.

QEMU (fresh NVS fixture; never touches hardware):
  QEMU_TEST_FREE_HEAP=16384 bash scripts/qemu.sh build /tmp/shot-flash.bin /tmp/shot-app.bin
  python3 scripts/verify_shot_history.py --flash /tmp/shot-flash.bin
Hardware (read-only; exercises existing saved shots):
  python3 scripts/verify_shot_history.py --base-url http://openbarista.local

The QEMU-only heap reservation models the ~16 KB free on Wi-Fi/BLE hardware
with no connected scale. Without it QEMU's ~149 KB hides the allocation abort.
"""

from __future__ import annotations

import argparse
import json
from pathlib import Path
import struct
import subprocess
import tempfile
import time
import urllib.request

ROOT = Path(__file__).resolve().parents[1]


def get(base: str, path: str, *, as_json: bool = True):
    with urllib.request.urlopen(base + path, timeout=10) as response:
        body = response.read()
        return json.loads(body) if as_json else body


def idf_python() -> str:
    """Use the Python selected by the firmware build (has the IDF NVS tool)."""
    for cache in (ROOT / "target/xtensa-esp32-espidf/release/build").glob(
        "esp-idf-sys-*/out/build/CMakeCache.txt"
    ):
        for line in cache.read_text().splitlines():
            if line.startswith("PYTHON:"):
                return line.split("=", 1)[1]
    raise RuntimeError("IDF Python not found; build the QEMU firmware first")


def seed_flash(source: Path, work: Path) -> Path:
    # Same packed little-endian layout as shot_store::encode_shot. Both a
    # typical 30 s shot and a maximum-length shot have NO scale measurements.
    rows = ["key,type,encoding,value", "shots,namespace,,",
            "head,data,hex2bin,02", "count,data,hex2bin,02",
            "next_id,data,hex2bin,03000000"]
    for slot, count in enumerate((120, 200)):
        blob = struct.pack("<IQH6x", slot + 1, 1_700_000_000, count)
        blob += b"".join(
            struct.pack("<HHHhH", i * 250, min(i * 90, 900), 930, 0, 0)
            for i in range(count)
        )
        path = work / f"shot{slot}.bin"
        path.write_bytes(blob)
        rows.append(f"s{slot},file,binary,{path}")
    csv = work / "nvs.csv"
    csv.write_text("\n".join(rows) + "\n")
    nvs = work / "nvs.bin"
    subprocess.run([idf_python(), "-m", "esp_idf_nvs_partition_gen", "generate",
                    str(csv), str(nvs), "0x6000"], check=True, capture_output=True)
    image = bytearray(source.read_bytes())
    assert len(image) == 4 * 1024 * 1024, "expected a merged 4 MB flash image"
    # Assert the offset/size against the project's partition table rather than
    # silently seeding the wrong region after a partition layout change.
    entries = [line.split("#", 1)[0].strip().split(",")
               for line in (ROOT / "partitions_two_ota.csv").read_text().splitlines()]
    entry = next(row for row in entries if row[0].strip() == "nvs")
    assert int(entry[3], 0) == 0x9000 and int(entry[4], 0) == 0x6000
    image[0x9000:0xF000] = nvs.read_bytes()
    target = work / "run.bin"
    target.write_bytes(image)
    return target


def verify(base: str, *, qemu: bool) -> None:
    telemetry_before = get(base, "/api/telemetry")
    assert telemetry_before["scale_connected"] is False, "test requires no connected scale"
    logs_before = get(base, "/api/logs")
    diagnostics = get(base, "/api/diagnostics")
    if qemu:
        assert 12_000 <= diagnostics["free_heap"] < 20_000, (
            "not a low-memory test: build with QEMU_TEST_FREE_HEAP=16384", diagnostics
        )
    shots = get(base, "/api/shots")
    assert shots, "at least one saved shot is required"
    if qemu:
        assert len(shots) == 2
    print(f"Before: heap={diagnostics['free_heap']} bytes, "
          f"boots={logs_before['boot_count']}, shots={len(shots)}", flush=True)
    for repeat in range(3):
        for summary in shots:
            shot_id = summary["id"]
            # These are the exact two requests made by navigation to a saved
            # shot; real firmware serves both, not a mocked serialization.
            html = get(base, f"/history?id={shot_id}", as_json=False)
            assert b'id="detailView"' in html
            detail = get(base, f"/api/shot?id={shot_id}")
            assert detail["id"] == shot_id
            assert detail["unix_timestamp"] == summary["unix_timestamp"]
            points = detail["points"]
            assert points and points[-1]["time_ms"] == summary["duration_ms"]
            assert all(a["time_ms"] <= b["time_ms"] for a, b in zip(points, points[1:]))
            if qemu:
                assert len(points) == (120 if shot_id == 1 else 200)
                assert all(p["weight_g"] == p["flow_gps"] == 0 for p in points)
                assert summary["yield_g"] == summary["avg_flow_gps"] == 0
            print(f"  PASS navigation {repeat + 1}: shot {shot_id}, {len(points)} points", flush=True)
    time.sleep(1)
    assert get(base, "/health", as_json=False) == b"ok"
    assert get(base, "/api/telemetry")["seq"] > telemetry_before["seq"], "main loop stalled"
    logs_after = get(base, "/api/logs")
    assert logs_after["boot_count"] == logs_before["boot_count"], "device rebooted"
    assert get(base, "/api/diagnostics")["uptime_us"] > diagnostics["uptime_us"]
    print("PASS saved shots without a scale: complete JSON, no reboot, telemetry live", flush=True)


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    mode = parser.add_mutually_exclusive_group(required=True)
    mode.add_argument("--flash", type=Path)
    mode.add_argument("--base-url")
    parser.add_argument("--port", type=int, default=8081)
    args = parser.parse_args()
    if args.base_url:
        verify(args.base_url.rstrip("/"), qemu=False)
        return
    with tempfile.TemporaryDirectory(prefix="openbarista-shots-") as directory:
        work = Path(directory)
        flash = seed_flash(args.flash.resolve(), work)
        base = f"http://127.0.0.1:{args.port}"
        # Refuse a busy port: otherwise a different device could make the
        # regression appear to pass while our QEMU never actually started.
        import socket
        with socket.socket() as sock:
            sock.bind(("127.0.0.1", args.port))
        with (work / "qemu.log").open("w+") as log:
            process = subprocess.Popen(["bash", "scripts/qemu.sh", "run", str(flash), str(args.port)],
                                       cwd=ROOT, stdout=log, stderr=subprocess.STDOUT)
            try:
                deadline = time.monotonic() + 60
                while True:
                    if process.poll() is not None:
                        raise RuntimeError(f"QEMU exited with {process.returncode}")
                    try:
                        get(base, "/health", as_json=False)
                        break
                    except (OSError, ValueError):
                        if time.monotonic() >= deadline:
                            raise TimeoutError("QEMU did not boot")
                        time.sleep(1)
                verify(base, qemu=True)
            except BaseException:
                log.flush()
                log.seek(0)
                text = log.read()
                # Print the allocation/backtrace evidence, not thousands of
                # emulator Ethernet errors if a large response starves LWIP.
                print("\nQEMU failure log:\n" + text[-16_000:], flush=True)
                raise
            finally:
                process.terminate()
                try:
                    process.wait(timeout=5)
                except subprocess.TimeoutExpired:
                    process.kill()
                    process.wait()


if __name__ == "__main__":
    main()
