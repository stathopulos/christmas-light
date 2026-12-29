# The browser installer, its pinned libraries and the firmware it writes.
{
  lib,
  runCommand,
  fetchurl,
  firmware,
}:
let
  # The versions and hashes are in npm's own lockfile so that vulnerability scanners can read them.
  inherit (lib.importJSON ./flasher/package-lock.json) packages;
  npm =
    name:
    let
      package = packages."node_modules/${name}";
    in
    fetchurl {
      url = package.resolved;
      hash = package.integrity;
    };
  esptool = npm "esptool-js";
  md5 = npm "js-md5";
  # Bundled into esptool-js, which leaves out its licenses. Updating pako alone only updates
  # LICENSES.txt; upgrade esptool-js so its bundle ships the same version.
  pako = npm "pako";
  pakoVersion = packages."node_modules/pako".version;
in
runCommand "bulb-flasher" { } ''
  mkdir -p "$out" esptool md5 pako
  tar -xzf ${esptool} -C esptool --strip-components=1
  tar -xzf ${md5} -C md5 --strip-components=1
  tar -xzf ${pako} -C pako --strip-components=1
  grep -Fq "/*! pako ${pakoVersion} " esptool/bundle.js || {
    echo "esptool/bundle.js does not bundle pako ${pakoVersion}; update esptool-js alongside pako" >&2
    exit 1
  }
  cp ${../apps/flasher}/* "$out/"
  cp ${../crates/bulb-web/icon.svg} "$out/icon.svg"
  cp esptool/bundle.js "$out/esptool.js"
  cp md5/build/md5.min.mjs "$out/md5.js"
  tail -n +1 esptool/LICENSE pako/LICENSE pako/lib/zlib/README md5/LICENSE.txt > "$out/LICENSES.txt"
  # The owner signs only the application for Bluetooth. Both downloads come from one build.
  cp ${firmware}/app.bin "$out/app.bin"
  # merged.bin is padded to the size of the flash. Keep the verified bytes up to the end of the app.
  head -c $((0x10000 + $(stat -c %s ${firmware}/app.bin))) ${firmware}/merged.bin > "$out/firmware.bin"
  # Cover the bootloader and partition table too, before the browser trusts any erase range.
  substituteInPlace "$out/flasher.js" --replace-fail '@firmwareSha256@' "$(sha256sum "$out/firmware.bin" | cut -d' ' -f1)"
''
