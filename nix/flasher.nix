# The browser installer, its pinned libraries and the firmware it writes.
{
  runCommand,
  fetchurl,
  firmware,
}:
let
  npm =
    name: version: hash:
    fetchurl {
      url = "https://registry.npmjs.org/${name}/-/${name}-${version}.tgz";
      inherit hash;
    };
  esptool =
    npm "esptool-js" "0.7.1"
      "sha512-vw1isT5ROHgpRmMG3y6B81dceeZ7O1WhF1x05qFbAlH8N0N/pOQqODzJLA+36lCbOXCw06iA4CWctyrQQ7VeSA==";
  md5 =
    npm "js-md5" "0.11.0"
      "sha512-/H/cS7fFxJvOy/oIlkEdfWBOxggi8MQ24rZWUFCOfNYV0Y5E3hepUacQ0kbpdmsItul7l9gfiHa04hZnZR+osA==";
  # Bundled into esptool-js, which leaves out its licenses.
  pako =
    npm "pako" "2.1.0"
      "sha512-w+eufiZ1WuJYgPXbV/PO3NCMEc3xqylkKHzp8bxp1uW4qaSNQUkwmLLEc3kKsfz8lpV1F8Ht3U1Cm+9Srog2ug==";
in
runCommand "bulb-flasher" { } ''
  mkdir -p "$out" esptool md5 pako
  tar -xzf ${esptool} -C esptool --strip-components=1
  tar -xzf ${md5} -C md5 --strip-components=1
  tar -xzf ${pako} -C pako --strip-components=1
  cp ${../apps/flasher}/* "$out/"
  cp ${../crates/bulb-web/icon.svg} "$out/icon.svg"
  cp esptool/bundle.js "$out/esptool.js"
  cp md5/build/md5.min.mjs "$out/md5.js"
  tail -n +1 esptool/LICENSE pako/LICENSE pako/lib/zlib/README md5/LICENSE.txt > "$out/LICENSES.txt"
  # merged.bin is padded to the size of the flash. Keep the verified bytes up to the end of the app.
  head -c $((0x10000 + $(stat -c %s ${firmware}/app.bin))) ${firmware}/merged.bin > "$out/firmware.bin"
''
