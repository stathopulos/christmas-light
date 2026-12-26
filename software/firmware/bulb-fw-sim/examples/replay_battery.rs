//! Show what the fuel gauge makes of a recording from a real board, as CSV.
//!
//! `cargo run --example replay_battery [every_s] [capacity_mah] [recording]`

use bulb_core::estimate_led_current_ma;
use bulb_fw_core::BatteryMonitor;
use bulb_fw_sim::recording::{samples, BATTERY_RUN};

fn main() {
    let mut args = std::env::args().skip(1);
    let every: usize = args.next().map_or(60, |v| v.parse().expect("seconds"));
    let capacity: u16 = args.next().map_or(5000, |v| v.parse().expect("mAh"));
    let file = args.next().map(|path| std::fs::read(path).expect("a file"));

    let mut monitor = BatteryMonitor::default();
    monitor.reset_gauge(capacity);
    println!("s,led_ma,pct,runtime_min,full_min,on_usb,charge_ma,pack_mohm,capacity_mah,mv");
    for (second, sample) in samples(file.as_deref().unwrap_or(BATTERY_RUN)).enumerate() {
        let led_ma = estimate_led_current_ma(&sample.frame);
        monitor.record_load(led_ma, 1000);
        monitor.set_mode_led_ma(led_ma);
        let now_ms = second as u64 * 1000;
        let r = monitor.push_sample(sample.adc_mv, now_ms, 3200, sample.usb_host);
        if second % every == 0 {
            let g = monitor.gauge();
            println!(
                "{second},{led_ma},{},{},{},{},{},{},{},{}",
                r.battery_pct,
                r.runtime_mins,
                monitor.full_in_mins().map_or(-1, i32::from),
                u8::from(r.charging_detected),
                g.reported_charge_ma().map_or(-1, i32::from),
                g.resistance_mohm(),
                g.learned_capacity_mah(),
                r.battery_mv
            );
        }
    }
}
