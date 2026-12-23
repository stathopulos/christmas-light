//! Tactile switch `SW1` (`IO9`, active-LOW) debouncer and multi-gesture recognizer.
//!
//! Hardware: `SW1` pulls `IO9` to `GND` with ESP32-C3 internal pull-up enabled (no external
//! pull-up resistor on Rev A).
//!
//! Gestures:
//! - **Short press** (`30 ms .. 1200 ms`, fired on release): Wake from sleep or toggle power
//! - **Medium hold** (`>= 1200 ms`, fired on release `< 3000 ms`): Cycle to next occupied preset
//! - **Long hold** (`>= 3000 ms`, fired immediately at threshold): Trigger Identify flash / BLE wake
//! - **Factory reset hold** (`>= 8000 ms`, fired immediately at threshold): Restore factory defaults

/// Mechanical switch debounce window in milliseconds.
pub const BUTTON_DEBOUNCE_MS: u64 = 30;
/// Minimum hold duration for preset cycle on release.
pub const MEDIUM_HOLD_MS: u64 = 1_200;
/// Hold duration for immediate identify / BLE visibility pulse.
pub const LONG_HOLD_MS: u64 = 3_000;
/// Hold duration for factory reset.
pub const FACTORY_RESET_HOLD_MS: u64 = 8_000;

/// High-level user action recognized from `SW1`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ButtonEvent {
    ShortPress,
    CyclePreset,
    LongHoldIdentify,
    FactoryReset,
}

/// Pure `no_std` debouncer + gesture state machine for `SW1`.
#[derive(Debug, Clone)]
pub struct ButtonStateMachine {
    raw_state: bool,
    raw_changed_at_ms: u64,
    debounced_pressed: bool,
    press_started_at_ms: Option<u64>,
    long_hold_fired: bool,
    factory_reset_fired: bool,
    suppress_until_release: bool,
    press_count: u32,
}

impl Default for ButtonStateMachine {
    fn default() -> Self {
        Self::new()
    }
}

impl ButtonStateMachine {
    pub const fn new() -> Self {
        Self {
            raw_state: false,
            raw_changed_at_ms: 0,
            debounced_pressed: false,
            press_started_at_ms: None,
            long_hold_fired: false,
            factory_reset_fired: false,
            suppress_until_release: false,
            press_count: 0,
        }
    }

    pub const fn is_pressed(&self) -> bool {
        self.debounced_pressed
    }

    pub const fn press_count(&self) -> u32 {
        self.press_count
    }

    /// Consume the physical press that woke the device from GPIO sleep so releasing `SW1`
    /// does not emit a second short-press toggle.
    pub fn consume_wake_press(&mut self, raw_pressed: bool, now_ms: u64) {
        self.raw_state = raw_pressed;
        self.raw_changed_at_ms = now_ms;
        self.press_started_at_ms = None;
        self.long_hold_fired = false;
        self.factory_reset_fired = false;
        if raw_pressed || self.debounced_pressed {
            self.debounced_pressed = true;
            self.suppress_until_release = true;
        } else {
            self.suppress_until_release = false;
        }
    }

    /// Feed the current raw button reading (`true` = `SW1` pressed / `IO9` LOW) at `now_ms`.
    pub fn update(&mut self, raw_pressed: bool, now_ms: u64) -> Option<ButtonEvent> {
        if raw_pressed != self.raw_state {
            self.raw_state = raw_pressed;
            self.raw_changed_at_ms = now_ms;
        }

        // Commit state transition once stable for BUTTON_DEBOUNCE_MS
        if self.raw_state != self.debounced_pressed
            && now_ms.saturating_sub(self.raw_changed_at_ms) >= BUTTON_DEBOUNCE_MS
        {
            self.debounced_pressed = self.raw_state;
            if self.debounced_pressed {
                self.press_started_at_ms = Some(now_ms);
                self.long_hold_fired = false;
                self.factory_reset_fired = false;
                self.press_count = self.press_count.saturating_add(1);
                return None;
            } else {
                // Released: suppress if this press was already consumed by a GPIO wake
                let held_ms = self
                    .press_started_at_ms
                    .take()
                    .map(|start| now_ms.saturating_sub(start))
                    .unwrap_or(0);
                if self.suppress_until_release {
                    self.suppress_until_release = false;
                    return None;
                }
                if self.factory_reset_fired || self.long_hold_fired {
                    return None;
                }
                if held_ms >= MEDIUM_HOLD_MS {
                    return Some(ButtonEvent::CyclePreset);
                }
                return Some(ButtonEvent::ShortPress);
            }
        }

        // While held down, check live hold thresholds
        if self.debounced_pressed {
            if let Some(start) = self.press_started_at_ms {
                let held_ms = now_ms.saturating_sub(start);
                if !self.factory_reset_fired && held_ms >= FACTORY_RESET_HOLD_MS {
                    self.factory_reset_fired = true;
                    return Some(ButtonEvent::FactoryReset);
                }
                if !self.long_hold_fired && held_ms >= LONG_HOLD_MS {
                    self.long_hold_fired = true;
                    return Some(ButtonEvent::LongHoldIdentify);
                }
            }
        }

        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filters_contact_bounce_and_recognizes_gestures() {
        let mut btn = ButtonStateMachine::new();
        // 20 ms of noisy contact chatter should not register
        for t in (0..20).step_by(3) {
            assert_eq!(btn.update((t / 3) % 2 == 0, t), None);
        }
        assert!(!btn.is_pressed());

        // Stable press at t=100, debounced at t=130, release at t=250 -> debounced release at t=280
        assert_eq!(btn.update(true, 100), None);
        assert_eq!(btn.update(true, 130), None);
        assert!(btn.is_pressed());
        assert_eq!(btn.update(false, 250), None);
        assert_eq!(btn.update(false, 280), Some(ButtonEvent::ShortPress));
        assert_eq!(btn.press_count(), 1);

        // Medium hold (1.5s) -> CyclePreset on release
        assert_eq!(btn.update(true, 1000), None);
        assert_eq!(btn.update(true, 1030), None);
        assert_eq!(btn.update(false, 2530), None);
        assert_eq!(btn.update(false, 2560), Some(ButtonEvent::CyclePreset));

        // Very long hold -> LongHoldIdentify at 3s, FactoryReset at 8s, nothing on release
        assert_eq!(btn.update(true, 5000), None);
        assert_eq!(btn.update(true, 5030), None);
        assert_eq!(btn.update(true, 8030), Some(ButtonEvent::LongHoldIdentify));
        assert_eq!(btn.update(true, 13030), Some(ButtonEvent::FactoryReset));
        assert_eq!(btn.update(false, 13200), None);
        assert_eq!(btn.update(false, 13230), None);
    }
}
