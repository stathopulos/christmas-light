#!/usr/bin/env bash
set -euo pipefail

# One-command bench bringup script for physical Rev A ESP32-C3 boards:
#   ./firmware/scripts/flash-and-bringup.sh [--port /dev/cu.usbmodem...] [--interactive] [--ble]

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
ESP_DIR="$ROOT_DIR/bulb-fw-esp32c3"
REPORT_DIR="$ROOT_DIR/dvt-reports"

PORT=""
INTERACTIVE=""
RUN_BLE=0

while [[ $# -gt 0 ]]; do
  case "$1" in
    --port) PORT="$2"; shift 2 ;;
    --interactive) INTERACTIVE="--interactive"; shift ;;
    --ble) RUN_BLE=1; shift ;;
    *) echo "unknown arg: $1"; exit 2 ;;
  esac
done

mkdir -p "$REPORT_DIR"
STAMP="$(date -u +%Y%m%dT%H%M%SZ)"

echo "==> Building ESP32-C3-MINI-1-N4 release firmware..."
(cd "$ESP_DIR" && cargo build --release)

echo "==> Auditing ELF footprint before flashing..."
(cd "$ROOT_DIR" && cargo run --quiet --bin bulb-dvt -- elf-audit \
  "$ESP_DIR/target/riscv32imc-unknown-none-elf/release/bulb-fw-esp32c3")

echo "==> Flashing ESP32-C3 via USB-C (hold SW1 + tap SW2 if chip doesn't auto-enter bootloader)..."
FLASH_ARGS=(flash --chip esp32c3 --partition-table "$ESP_DIR/partitions.csv")
if [[ -n "$PORT" ]]; then
  FLASH_ARGS+=(--port "$PORT")
fi
(cd "$ESP_DIR" && espflash "${FLASH_ARGS[@]}" \
  "$ESP_DIR/target/riscv32imc-unknown-none-elf/release/bulb-fw-esp32c3")

sleep 2

if [[ -z "$PORT" ]]; then
  echo "==> Detecting USB Serial/JTAG port..."
  PORT="$(ls /dev/cu.usbmodem* /dev/ttyACM* 2>/dev/null | head -n 1 || true)"
fi

if [[ -n "$PORT" ]]; then
  echo "==> Running USB Serial/JTAG bringup DVT on $PORT..."
  (cd "$ROOT_DIR" && cargo run --quiet --bin bulb-dvt -- usb \
    --port "$PORT" $INTERACTIVE \
    --json-report "$REPORT_DIR/usb-dvt-$STAMP.json" \
    --md-report "$REPORT_DIR/usb-dvt-$STAMP.md")
else
  echo "warn: no USB serial port auto-detected; run 'bulb-dvt ports' and 'bulb-dvt usb --port <PORT>'"
fi

if [[ "$RUN_BLE" -eq 1 ]]; then
  echo "==> Running live BLE GATT conformance DVT..."
  (cd "$ROOT_DIR" && cargo run --quiet --bin bulb-dvt -- ble \
    --json-report "$REPORT_DIR/ble-dvt-$STAMP.json" \
    --md-report "$REPORT_DIR/ble-dvt-$STAMP.md")
fi
