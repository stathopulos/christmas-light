#ifndef BULB_FFI_H
#define BULB_FFI_H

#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

/* Hardware and wire protocol constants matching bulb-core. */
#define BULB_LED_COUNT 9
#define BULB_FRAME_BYTES 36
#define BULB_MAX_PACKET_LEN 128

/* Negative error codes returned by int32_t FFI functions. */
#define BULB_ERR_NULL_OR_UTF8 (-1)
#define BULB_ERR_INVALID_JSON (-2)
#define BULB_ERR_PROTOCOL (-3)
#define BULB_ERR_NOT_A_COMMAND (-4)
#define BULB_ERR_PANIC (-99)

/* =========================================================================
 * Protocol UUIDs (static NUL-terminated C strings — do NOT free)
 * ========================================================================= */

const char *bulb_service_uuid(void);
const char *bulb_char_command_uuid(void);
const char *bulb_char_state_uuid(void);
const char *bulb_char_telemetry_uuid(void);
const char *bulb_char_frame_uuid(void);
const char *bulb_char_diagnostics_uuid(void);

/* =========================================================================
 * Memory Management
 * ========================================================================= */

/* Free any heap-allocated `char *` returned by a `bulb_*` function.
 * Safe to call with NULL. */
void bulb_string_free(char *ptr);

/* =========================================================================
 * Binary BLE GATT Codec
 * ========================================================================= */

/* Encode a JSON-serialized `Command` into raw BLE GATT command bytes.
 * Returns encoded byte length (>= 0), or:
 *   -1: NULL pointer or invalid UTF-8
 *   -2: invalid Command JSON
 *   -3: protocol validation or output buffer too small */
int32_t bulb_encode_command_json(const char *cmd_json, uint8_t *out_buf, size_t out_cap);

/* Decode raw BLE State characteristic bytes into a newly allocated JSON string
 * of `BulbState` (free with `bulb_string_free`), or NULL on error. */
char *bulb_decode_state_json(const uint8_t *data, size_t len);

/* Decode raw BLE Telemetry characteristic bytes into a newly allocated JSON
 * string of `DeviceTelemetry` (free with `bulb_string_free`), or NULL on error. */
char *bulb_decode_telemetry_json(const uint8_t *data, size_t len);

/* Decode Diagnostics into JSON with recovery, token and redacted record.
 * Free with bulb_string_free. Returns NULL on error. */
char *bulb_decode_diagnostics_json(const uint8_t *data, size_t len);

/* Parse a `bulb_core::text_cmd` command line into raw BLE GATT command bytes.
 * `state_json` provides current BulbState context (may be NULL for default state).
 * Returns encoded byte length (>= 0), or negative error code:
 *   -1: NULL `line`/`out_buf` or invalid UTF-8
 *   -2: invalid `state_json`
 *   -3: protocol encode error or `out_cap` too small
 *   -4: parse error or action is not a BLE GATT write command */
int32_t bulb_parse_text_cmd_to_gatt(
    const char *line,
    const char *state_json,
    uint8_t *out_buf,
    size_t out_cap
);

/* =========================================================================
 * 60fps Pattern Renderer & Color Utilities
 * ========================================================================= */

/* Render a 9-LED frame from `BulbState` JSON at `time_ms`.
 * Writes 9 x 4 `[r, g, b, w]` bytes in daisy-chain wire order (0..9 = LED9..LED1).
 * Returns 36 on success, or negative error code (-1 null/utf8, -2 bad json). */
int32_t bulb_render_frame_json(
    const char *state_json,
    uint64_t time_ms,
    bool identify,
    uint8_t fade_scale,
    uint8_t out_rgbw_36[36]
);

/* Blend an RGBW pixel into an sRGB preview triplet `[r, g, b]` in `out_rgb_3`. */
void bulb_rgbw_to_srgb_preview(
    uint8_t r,
    uint8_t g,
    uint8_t b,
    uint8_t w,
    uint8_t out_rgb_3[3]
);

/* Picker conversions. RGB is 0x00RRGGBB, HSV is 0xHHHHSSVV (degrees, bytes). */
uint32_t bulb_hsv_to_rgb(uint16_t h, uint8_t s, uint8_t v);
uint32_t bulb_rgb_to_hsv(uint8_t r, uint8_t g, uint8_t b);
uint32_t bulb_picker_preview(uint8_t r, uint8_t g, uint8_t b, uint8_t w);

/* Convert a color temperature in Kelvin (1800..6500 K) into `[r, g, b, w]`. */
void bulb_kelvin_to_rgbw(uint16_t kelvin, uint8_t out_rgbw_4[4]);

/* Return a newly allocated JSON array of the curated `PALETTE_SWATCHES`
 * `Rgbw` structs (free with `bulb_string_free`), or NULL on error. */
char *bulb_palette_swatches_json(void);

/* Return a newly allocated JSON object of `BuiltinPattern::default_params()`
 * for `pattern_id` (0..8), or NULL if `pattern_id` is invalid.
 * Free with `bulb_string_free`. */
char *bulb_default_pattern_params_json(uint8_t pattern_id);

/* =========================================================================
 * Command Preview
 * ========================================================================= */

/* Apply raw BLE GATT command bytes to a JSON `BulbSnapshot`, to show their
 * effect before the bulb reports it. The snapshot holds the bulb's last
 * `state`, `telemetry` and `presets`, and `fade_until_ms`, `fade_total_ms` and
 * `identify_until_ms` on the caller's own clock (0 when not running).
 * Returns a newly allocated JSON `BulbSnapshot` (free with `bulb_string_free`),
 * or NULL on invalid input. */
char *bulb_snapshot_apply_json(
    const char *snapshot_json,
    uint64_t now_ms,
    const uint8_t *data,
    size_t len
);

/* =========================================================================
 * Opaque Virtual Bulb Simulator (`BulbSim`)
 * ========================================================================= */

typedef struct BulbSim BulbSim;

/* Create a new virtual bulb simulator (NULL or empty `name` uses default).
 * Free with `bulb_sim_free`. */
BulbSim *bulb_sim_new(const char *name);

/* Destroy a `BulbSim` instance. Safe to call with NULL. */
void bulb_sim_free(BulbSim *sim);

/* Handle a raw BLE GATT Command characteristic write on the simulator.
 * Returns 0 on success, or negative error code (-1 null ptr, -3 protocol error). */
int32_t bulb_sim_write_gatt(BulbSim *sim, const uint8_t *data, size_t len);

/* Read raw BLE GATT State characteristic bytes from the simulator.
 * Returns encoded byte length (>= 0), or negative error code. */
int32_t bulb_sim_read_state_gatt(const BulbSim *sim, uint8_t *out_buf, size_t out_cap);

/* Read raw BLE GATT Telemetry characteristic bytes from the simulator.
 * Returns encoded byte length (>= 0), or negative error code. */
int32_t bulb_sim_read_telemetry_gatt(const BulbSim *sim, uint8_t *out_buf, size_t out_cap);

/* Zero-allocation 60fps frame render directly from simulator state at `time_ms`.
 * Writes 9 x 4 `[r, g, b, w]` bytes in wire order (0..9). Returns 36 on ok. */
int32_t bulb_sim_render_frame(
    const BulbSim *sim,
    uint64_t time_ms,
    uint8_t out_rgbw_36[36]
);

/* Advance simulator clock, sleep timer, fade-out, schedule, and battery model. */
void bulb_sim_tick(BulbSim *sim, uint64_t delta_ms);

/* Override simulated battery voltage in millivolts (clamped to 2400..4250 mV). */
void bulb_sim_set_battery_mv(BulbSim *sim, uint16_t mv);

/* Set simulated USB-C BQ25302 charging state. */
void bulb_sim_set_charging(BulbSim *sim, bool charging);

/* Simulate pressing physical button SW1 (IO9). */
void bulb_sim_press_button(BulbSim *sim);

/* Return a newly allocated JSON string of the simulator's `BulbState`
 * (free with `bulb_string_free`), or NULL if `sim` is NULL. */
char *bulb_sim_state_json(const BulbSim *sim);

/* Return a newly allocated JSON string of the simulator's `DeviceTelemetry`
 * (free with `bulb_string_free`), or NULL if `sim` is NULL. */
char *bulb_sim_telemetry_json(const BulbSim *sim);

/* Return a newly allocated JSON array string of the simulator's 8 `PresetSlot`s
 * (free with `bulb_string_free`), or NULL if `sim` is NULL. */
char *bulb_sim_presets_json(const BulbSim *sim);

/* Return a newly allocated JSON `BulbSnapshot` of the simulator, with times
 * relative to `now_ms` (free with `bulb_string_free`), or NULL if `sim` is NULL. */
char *bulb_sim_snapshot_json(const BulbSim *sim, uint64_t now_ms);

/* Execute a shared `bulb_core::text_cmd` line against the simulator.
 * Returns a newly allocated JSON string of `TextResult` (with `ok: false` and
 * error `message` on parse error), or NULL if `sim` is NULL.
 * Free with `bulb_string_free`. */
char *bulb_sim_exec_text_cmd(BulbSim *sim, const char *line);

/* Exclusive, sequential use. Inputs borrowed only during the call. Start on a worker.
 * Step once with success and no bytes, then once per completed action (reads supply
 * status bytes; reconnect may pass a 4-byte little-endian write limit). Free JSON
 * with bulb_string_free. Drop on cancellation or completion. */
typedef struct BulbUpdate BulbUpdate;
BulbUpdate *bulb_update_start(const uint8_t *image, size_t image_len,
    const uint8_t *key, size_t key_len, const uint8_t *password, size_t password_len,
    size_t write_limit);
char *bulb_update_step(BulbUpdate *session, bool success, const uint8_t *data, size_t len);
void bulb_update_free(BulbUpdate *session);

#ifdef __cplusplus
}
#endif

#endif /* BULB_FFI_H */
