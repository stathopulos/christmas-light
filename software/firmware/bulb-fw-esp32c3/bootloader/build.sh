#!/usr/bin/env bash
# Build the bootloader from ESP-IDF's source and compare it with bootloader.bin.
# Pass --update to replace the file. Needs git, cmake, ninja, Python 3 and 2 GB of disk space.
set -euo pipefail

version=v5.5.7
here=$(cd "$(dirname "$0")" && pwd)
if [[ -n "${BOOTLOADER_WORK:-}" ]]; then
  work="$BOOTLOADER_WORK"
else
  work=$(mktemp -d)
  trap 'rm -rf "$work"' EXIT
fi
export IDF_PATH="$work/esp-idf" IDF_TOOLS_PATH="$work/tools"
export IDF_SKIP_CHECK_SUBMODULES=1 IDF_COMPONENT_MANAGER=0

if [[ ! -d "$IDF_PATH" ]]; then
  git clone --quiet --depth 1 --branch "$version" https://github.com/espressif/esp-idf.git "$IDF_PATH"
  # The build looks at these even though the bootloader doesn't use them. The large radio libraries
  # can stay out.
  git -C "$IDF_PATH" submodule --quiet update --init --depth 1 \
    components/bootloader/subproject/components/micro-ecc/micro-ecc components/heap/tlsf \
    components/json/cJSON components/lwip/lwip components/mbedtls/mbedtls components/mqtt/esp-mqtt \
    components/protobuf-c/protobuf-c components/spiffs/spiffs components/unity/unity
  # ESP-IDF pins the compiler by its SHA-256.
  python3 "$IDF_PATH/tools/idf_tools.py" --non-interactive install riscv32-esp-elf
  python3 "$IDF_PATH/tools/idf_tools.py" --non-interactive install-python-env --features core
fi
shopt -s nullglob
python_envs=("$IDF_TOOLS_PATH"/python_env/*)
toolchains=("$IDF_TOOLS_PATH"/tools/riscv32-esp-elf/*/riscv32-esp-elf/bin)
shopt -u nullglob
IDF_PYTHON_ENV_PATH="${python_envs[0]}"
export IDF_PYTHON_ENV_PATH
PATH="$IDF_PYTHON_ENV_PATH/bin:${toolchains[0]}:$PATH"

rm -rf "$work/project"
mkdir "$work/project"
cp -R "$here/CMakeLists.txt" "$here/main" "$here/sdkconfig.defaults" "$work/project/"
(cd "$work/project" && python "$IDF_PATH/tools/idf.py" bootloader)
built="$work/project/build/bootloader/bootloader.bin"

if [[ "${1:-}" == --update ]]; then
  cp "$built" "$here/bootloader.bin"
fi
cmp "$built" "$here/bootloader.bin"
echo "bootloader.bin matches ESP-IDF $version built with sdkconfig.defaults"
