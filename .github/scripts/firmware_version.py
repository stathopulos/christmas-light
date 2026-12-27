"""Compare the production files from two locked Nix firmware builds."""

import argparse
import hashlib
from pathlib import Path
import struct


def contains_app(merged, app):
    # Read the first app partition just as the Pages installer does. Its offset
    # can change when comparing releases with different partition tables.
    if len(merged) != 4 * 1024 * 1024:
        return False
    for entry in range(0x8000, 0x9000, 32):
        magic, kind, _, offset, size = struct.unpack_from("<HBBII", merged, entry)
        if magic != 0x50AA:
            break
        if kind == 0:
            return len(app) <= size and merged.startswith(app, offset)
    return False


def read_build(directory):
    app = (directory / "app.bin").read_bytes()
    merged = (directory / "merged.bin").read_bytes()
    if not contains_app(merged, app):
        raise ValueError(f"{directory}: expected a complete merged.bin containing app.bin")
    # Same ESP32-C3 header and esp_app_desc_t fields as bulb_update::FirmwareImage.
    if (
        len(app) < 112 + 32
        or app[0] != 0xE9
        or app[12:14] != b"\x05\x00"
        or app[32:36] != b"\x32\x54\xcd\xab"
        or app[80:112].rstrip(b"\0") != b"bulb-fw-esp32c3"
        or hashlib.sha256(app[:-32]).digest() != app[-32:]
    ):
        raise ValueError(f"{directory}: invalid bulb app.bin")

    raw = app[48:80].rstrip(b"\0")
    parts = raw.split(b".")
    if len(parts) != 3 or any(not p.isdigit() or p.startswith(b"0") and len(p) > 1 for p in parts):
        raise ValueError(f"{directory}: expected a release version X.Y.Z")
    version = tuple(map(int, parts))
    if max(version) > 255:
        raise ValueError(f"{directory}: firmware version components must fit in one byte")
    return version, app, merged


def compare(base, candidate):
    old, old_app, old_merged = read_build(base)
    new, app, merged = read_build(candidate)
    changed = []
    if old_app != app:
        changed.append("app.bin")
    if old_merged != merged:
        changed.append("merged.bin")
    if not changed:
        return "Production firmware is identical."
    versions = f"{'.'.join(map(str, old))} -> {'.'.join(map(str, new))}"
    summary = f"{', '.join(changed)} changed ({versions})"
    if new <= old:
        raise ValueError(
            f"{summary}. Raise the firmware version in both firmware Cargo.toml "
            "files and refresh both lockfiles. See software/docs/firmware.md."
        )
    return summary


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("base", type=Path)
    parser.add_argument("candidate", type=Path)
    args = parser.parse_args()
    try:
        print(compare(args.base, args.candidate))
    except (OSError, ValueError) as error:
        parser.exit(1, f"{error}\n")
