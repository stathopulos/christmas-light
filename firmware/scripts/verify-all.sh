#!/usr/bin/env bash
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
ESP_DIR="$ROOT_DIR/bulb-fw-esp32c3"
ELF_PATH="$ESP_DIR/target/riscv32imc-unknown-none-elf/release/bulb-fw-esp32c3"
REPORT_DIR="$ROOT_DIR/dvt-reports"

mkdir -p "$REPORT_DIR"

echo "==> [1/8] Checking Rust formatting (host firmware workspace + ESP32-C3 crate)"
(cd "$ROOT_DIR" && cargo fmt --all -- --check)
(cd "$ESP_DIR" && cargo fmt --all -- --check)

echo "==> [2/8] Checking bulb-fw-core no_std feature matrix (host + riscv32imc)"
(cd "$ROOT_DIR" && cargo check -p bulb-fw-core --no-default-features)
(cd "$ROOT_DIR" && cargo check -p bulb-fw-core --no-default-features --features alloc)
(cd "$ROOT_DIR" && cargo check -p bulb-fw-core --no-default-features --target riscv32imc-unknown-none-elf)
(cd "$ROOT_DIR" && cargo check -p bulb-fw-core --no-default-features --features alloc --target riscv32imc-unknown-none-elf)

echo "==> [3/8] Running Clippy (-D warnings) on host firmware workspace & ESP32-C3 crate"
(cd "$ROOT_DIR" && cargo clippy --workspace --all-targets --all-features -- -D warnings)
(cd "$ESP_DIR" && cargo clippy --release -- -D warnings)

echo "==> [4/8] Running unit, physics, NOR crash-recovery, GATT & 24h soak tests"
(cd "$ROOT_DIR" && cargo test --workspace --all-features)

echo "==> [5/8] Building ESP32-C3-MINI-1-N4 release ELF (riscv32imc-unknown-none-elf)"
(cd "$ESP_DIR" && cargo build --release)

echo "==> [6/8] Packaging flashable ESP-IDF images (espflash save-image)"
if command -v espflash >/dev/null 2>&1; then
  (cd "$ESP_DIR" && espflash save-image --chip esp32c3 --partition-table partitions.csv --merge \
    "$ELF_PATH" "$ESP_DIR/target/riscv32imc-unknown-none-elf/release/bulb-fw-esp32c3-merged.bin")
  (cd "$ESP_DIR" && espflash save-image --chip esp32c3 --partition-table partitions.csv \
    "$ELF_PATH" "$ESP_DIR/target/riscv32imc-unknown-none-elf/release/bulb-fw-esp32c3-app.bin")
else
  echo "note: espflash not installed; skipping .bin image generation"
fi

echo "==> [7/8] Running 12-case Pre-Silicon Virtual PCB DVT + ESP32-C3 ELF Memory Audit"
(cd "$ROOT_DIR" && cargo run --quiet --bin bulb-dvt -- virtual \
  --json-report "$REPORT_DIR/virtual-dvt.json" \
  --md-report "$REPORT_DIR/virtual-dvt.md")
(cd "$ROOT_DIR" && cargo run --quiet --bin bulb-dvt -- elf-audit "$ELF_PATH" \
  --json-report "$REPORT_DIR/elf-audit.json" \
  --md-report "$REPORT_DIR/elf-audit.md")

echo "==> [8/8] Running live BLE/GATT DVT runner dry-run over virtual firmware WebSocket bridge"
SIM_PORT=19754
(cd "$ROOT_DIR" && cargo run --quiet --bin bulb-dvt -- sim-server --host 127.0.0.1 --port "$SIM_PORT") \
  >/tmp/bulb-fw-sim-smoke.log 2>&1 &
SIM_PID=$!
trap 'kill "$SIM_PID" 2>/dev/null || true' EXIT

for _ in $(seq 1 30); do
  if curl -sf "http://127.0.0.1:$SIM_PORT/api/devices" >/dev/null 2>&1; then
    break
  fi
  sleep 0.2
done

(cd "$ROOT_DIR" && cargo run --quiet --bin bulb-dvt -- ble \
  --ws-url "ws://127.0.0.1:$SIM_PORT/ws" \
  --json-report "$REPORT_DIR/gatt-ws-dvt.json" \
  --md-report "$REPORT_DIR/gatt-ws-dvt.md")

echo ""
echo "All pre-silicon firmware verification checks PASSED."
echo "Reports written to: $REPORT_DIR"
