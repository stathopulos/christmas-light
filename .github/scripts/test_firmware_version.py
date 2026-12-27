import hashlib
from pathlib import Path
import struct
import tempfile
import unittest

from firmware_version import compare


def build(directory, version="0.9.0", *, code=0, bootloader=0, offset=0x10000):
    app = bytearray(512)
    app[0] = 0xE9
    app[12] = 5
    app[32:36] = bytes.fromhex("3254cdab")
    app[48:80] = version.encode().ljust(32, b"\0")
    app[80:112] = b"bulb-fw-esp32c3".ljust(32, b"\0")
    app[-1] = code
    app.extend(hashlib.sha256(app).digest())
    merged = bytearray(4 * 1024 * 1024)
    merged[0] = bootloader
    struct.pack_into("<HBBII", merged, 0x8000, 0x50AA, 0, 0x10, offset, 0x1E0000)
    merged[offset:offset + len(app)] = app
    (directory / "app.bin").write_bytes(app)
    (directory / "merged.bin").write_bytes(merged)


class VersionTest(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.base = Path(tmp.name) / "main"
        self.new = Path(tmp.name) / "another-checkout"
        self.base.mkdir()
        self.new.mkdir()
        build(self.base)

    def test_identical(self):
        build(self.new)
        (self.new / "BUILDINFO").write_text("different source")
        self.assertIn("identical", compare(self.base, self.new))

    def test_same_version(self):
        build(self.new, code=1)
        with self.assertRaisesRegex(ValueError, "app.bin.*Raise"):
            compare(self.base, self.new)
        build(self.new, bootloader=1)
        with self.assertRaisesRegex(ValueError, "merged.bin.*Raise"):
            compare(self.base, self.new)

    def test_moved_partition(self):
        build(self.new, offset=0x20000)
        with self.assertRaisesRegex(ValueError, "merged.bin.*Raise"):
            compare(self.base, self.new)
        build(self.new, "0.9.1", offset=0x20000)
        self.assertIn("0.9.0 -> 0.9.1", compare(self.base, self.new))

    def test_mismatched_outputs(self):
        build(self.new, "0.9.1")
        (self.new / "merged.bin").write_bytes((self.base / "merged.bin").read_bytes())
        with self.assertRaisesRegex(ValueError, "containing app.bin"):
            compare(self.base, self.new)

    def test_numeric_order(self):
        build(self.new, "0.10.0")
        self.assertIn("0.9.0 -> 0.10.0", compare(self.base, self.new))
        with self.assertRaisesRegex(ValueError, "Raise"):
            compare(self.new, self.base)

    def test_bad_versions_on_either_side(self):
        for version in ("", "1.2", "1.2.3.4", "01.2.3", "1.2.256", "1.2.3-rc", "1.2.3+x"):
            with self.subTest(version=version):
                build(self.new, version)
                for pair in [(self.base, self.new), (self.new, self.base)]:
                    with self.assertRaises(ValueError):
                        compare(*pair)

    def test_corrupt_digest_even_when_both_files_match(self):
        build(self.new)
        for name in ("app.bin", "merged.bin"):
            path = self.new / name
            data = bytearray(path.read_bytes())
            data[511 if name == "app.bin" else 0x10000 + 511] ^= 1
            path.write_bytes(data)
        with self.assertRaisesRegex(ValueError, "invalid bulb app.bin"):
            compare(self.new, self.new)

    def test_missing_or_damaged_images(self):
        with self.assertRaises(FileNotFoundError):
            compare(self.base, self.new)
        build(self.new)
        (self.new / "app.bin").write_bytes(b"")
        with self.assertRaises(ValueError):
            compare(self.new, self.new)
        build(self.new)
        (self.new / "merged.bin").write_bytes(b"")
        with self.assertRaises(ValueError):
            compare(self.base, self.new)
