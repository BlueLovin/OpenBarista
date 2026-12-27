#!/usr/bin/env python3
"""No hardware/network needed: enforce OTA retention in local upload paths."""
import os
from pathlib import Path
import shutil
import subprocess
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[1]


class DevUploadTests(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        self.root = Path(self.tmp.name)
        (self.root / "scripts").mkdir()
        for name in ("upload.sh", "flash.sh"):
            shutil.copyfile(ROOT / "scripts" / name, self.root / "scripts" / name)
        self.bin = self.root / "bin"
        self.bin.mkdir()
        self.env = dict(os.environ, PATH=f"{self.bin}:{os.environ['PATH']}",
                        CFG_OTA_ENABLED="0", CFG_QEMU="1", CARGO_TARGET_DIR="target")
        self.elf = self.root / "target/xtensa-esp32-espidf/release/openbarista"
        self.elf.parent.mkdir(parents=True)

    def mock(self, name, body):
        path = self.bin / name
        path.write_text("#!/usr/bin/env bash\nset -euo pipefail\n" + body)
        path.chmod(0o755)

    def run_script(self, name, *args):
        return subprocess.run(["bash", str(self.root / "scripts" / name), *args],
                              env=self.env, cwd=self.root, capture_output=True, text=True)

    def test_upload_forces_ota_and_hardware_even_if_environment_disables_them(self):
        self.mock("cargo", 'test "$CFG_OTA_ENABLED" = 1\ntest "$CFG_QEMU" = 0\n'
                  'test "$*" = "build --release"\n'
                  'printf "/api/firmware-upload" > target/xtensa-esp32-espidf/release/openbarista\n')
        self.mock("espflash", 'test "$1" = save-image\nprintf firmware > "${@: -1}"\n')
        self.mock("curl", 'echo "unexpected network access" >&2; exit 99\n')
        output = self.root / "test.bin"
        result = self.run_script("upload.sh", "--build-only", str(output))
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(output.read_bytes(), b"firmware")

    def test_upload_refuses_artifact_without_ota(self):
        self.mock("cargo", "exit 0\n")
        self.elf.write_bytes(b"non-OTA firmware")
        self.mock("espflash", "touch should-not-flash; exit 99\n")
        result = self.run_script("upload.sh", "--build-only", str(self.root / "bad.bin"))
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("does not contain the OTA endpoint", result.stderr)
        self.assertFalse((self.root / "should-not-flash").exists())

    def test_usb_runner_refuses_non_ota_without_flashing(self):
        self.elf.write_bytes(b"non-OTA firmware")
        self.mock("espflash", "touch should-not-flash\n")
        result = self.run_script("flash.sh", str(self.elf))
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("would remove OTA access", result.stderr)
        self.assertFalse((self.root / "should-not-flash").exists())

    def test_usb_runner_passes_ota_image_and_arguments_to_espflash(self):
        self.elf.write_bytes(b"ELF\0/api/firmware-upload\0")
        self.mock("espflash", 'printf "%s\\n" "$@" > flash-arguments\n')
        result = self.run_script("flash.sh", str(self.elf), "--port", "/dev/test")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual((self.root / "flash-arguments").read_text().splitlines(), [
            "flash", "--monitor", "--partition-table", "partitions_two_ota.csv",
            "--erase-parts", "otadata", str(self.elf), "--port", "/dev/test"])


if __name__ == "__main__":
    unittest.main()
