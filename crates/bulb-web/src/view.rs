//! One-time markup for the controller.
use crate::icons;
use crate::model::{pattern_label, rgbw_to_css, ActiveTab, ANIMATED_PATTERNS};
use bulb_core::{
    index_to_designator, xy_to_index, PaintMotion, TransitionMode, MAX_CUSTOM_STOPS,
    PALETTE_SWATCHES, PRESET_COUNT,
};

pub const TABS: [(ActiveTab, &str); 4] = [
    (ActiveTab::White, "white"),
    (ActiveTab::Color, "color"),
    (ActiveTab::Patterns, "patterns"),
    (ActiveTab::Custom, "custom"),
];
pub const WHITES: [(u16, &str, &str); 5] = [
    (2200, "Amber", "#ffb456"),
    (2800, "Warm", "#ffda9f"),
    (3200, "Soft", "#fff1d9"),
    (4500, "Natural", "#f2f6ff"),
    (6500, "Cool", "#bfddff"),
];
pub const COLORS: [&str; 12] = [
    "Candlelight",
    "Warm white",
    "Frost",
    "Red",
    "Amber",
    "Gold",
    "Green",
    "Mint",
    "Ice blue",
    "Indigo",
    "Magenta",
    "Pink",
];
pub const TIMERS: [(u16, &str); 6] = [
    (0, "Off"),
    (15, "15m"),
    (30, "30m"),
    (60, "1h"),
    (120, "2h"),
    (240, "4h"),
];
pub const TRANSITIONS: [(TransitionMode, &str); 4] = [
    (TransitionMode::Snap, "Snap"),
    (TransitionMode::Fade, "Fade"),
    (TransitionMode::Ripple, "Ripple"),
    (TransitionMode::Sparkle, "Sparkle"),
];
pub const MOTIONS: [(PaintMotion, &str); 4] = [
    (PaintMotion::Static, "Still"),
    (PaintMotion::Breathe, "Breathe"),
    (PaintMotion::Shimmer, "Shimmer"),
    (PaintMotion::Rotate, "Rotate"),
];

fn range(id: &str, label: &str, min: u16, max: u16, step: u16) -> String {
    let icon = if id == "bri" { icons::SUN } else { "" };
    format!(
        r#"<label class="range" id="row-{id}">
        <span class="readout">{icon}{label}<span id="val-{id}" aria-hidden="true"></span></span>
        <input id="sl-{id}" aria-label="{label}" type="range" min="{min}" max="{max}" step="{step}">
    </label>"#
    )
}

fn palette(group: &str, prefix: &str) -> String {
    PALETTE_SWATCHES.iter().enumerate().map(|(i,color)| {
        let css = rgbw_to_css(*color);
        let name = COLORS[i];
        format!(r#"<button id="{group}-{i}" aria-label="{prefix}{name}" title="{name}"><span class="swatch" style="--color:{css}"></span></button>"#)
    }).collect()
}

pub fn shell() -> String {
    let whites: String = WHITES.iter().map(|(k,name,css)| {
        format!(r#"<button id="kelvin-{k}" title="{k} K"><span class="swatch" style="--color:{css}"></span>{name}</button>"#)
    }).collect();
    let icons = [
        (icons::PAT_FIRE, "#ff9066"),
        (icons::PAT_CANDLE, "#ffd190"),
        (icons::PAT_BREATHE, "#b2acf8"),
        (icons::PAT_TWINKLE, "#ffdf93"),
        (icons::PAT_RAINBOW, "#fc9bc3"),
        (icons::PAT_AURORA, "#7fe4d1"),
        (icons::PAT_CHRISTMAS, "#97dc92"),
        (icons::PAT_SNOWFALL, "#aad5ff"),
    ];
    let patterns: String = ANIMATED_PATTERNS
        .into_iter()
        .zip(icons)
        .map(|(pat, (icon, css))| {
            format!(
                r#"<button id="pat-{}" style="--color:{css}">{icon}{}</button>"#,
                pat.slug(),
                pattern_label(pat)
            )
        })
        .collect();
    let stops: String = (0..MAX_CUSTOM_STOPS).map(|i| {
        format!(r#"<button id="step-{i}" aria-label="Step {}"><span class="swatch"></span></button>"#,i+1)
    }).collect();
    let cells: String = (0..3)
        .flat_map(|y| (0..3).map(move |x| xy_to_index(x, y).unwrap()))
        .map(|idx| {
            let name = index_to_designator(idx).unwrap();
            format!(
                r#"<button id="led-{idx}" aria-label="{name}">{}</button>"#,
                name.trim_start_matches("LED")
            )
        })
        .collect();
    let transitions: String = TRANSITIONS
        .iter()
        .map(|(t, name)| format!(r#"<button id="tr-{}">{name}</button>"#, t.slug()))
        .collect();
    let motions: String = MOTIONS
        .iter()
        .map(|(m, name)| format!(r#"<button id="motion-{}">{name}</button>"#, m.slug()))
        .collect();
    let timers: String = TIMERS
        .iter()
        .map(|(mins, label)| format!(r#"<button id="timer-{mins}">{label}</button>"#))
        .collect();
    let slots: String = (0..PRESET_COUNT).map(|i| format!(r#"<button id="slot-{i}"><span class="swatch" id="slot-dot-{i}"></span>{}</button>"#,i+1)).collect();
    let close = format!(
        r#"<button class="circle" data-close aria-label="Close">{}</button>"#,
        icons::CLOSE_X
    );
    format!(
        include_str!("controls.html"),
        chevron = icons::CHEVRON_DOWN,
        right = icons::RIGHT,
        settings = icons::SETTINGS,
        power = icons::POWER,
        grid = icons::GRID_3X3,
        star = icons::STAR,
        moon = icons::MOON,
        plus = icons::PLUS,
        bluetooth = icons::BLUETOOTH,
        flash = icons::BULB_FLASH,
        terminal = icons::TERMINAL,
        brightness = range("bri", "Brightness", 0, 255, 1),
        temperature = range("kelvin", "Temperature", 1800, 6500, 50),
        white_level = range("kelvin-white", "White LED", 0, 255, 1),
        colors = palette("swatch", ""),
        step_palette = palette("stop-color", "Step color, "),
        brushes = palette("brush", "Brush, "),
        hue = range("hue", "Hue", 0, 359, 1),
        saturation = range("sat", "Saturation", 0, 255, 1),
        mix = range("white", "White LED", 0, 255, 1),
        pattern_speed = range("pat-speed", "Speed", 0, 255, 1),
        intensity = range("pat-intensity", "Intensity", 0, 255, 1),
        duration = range("seq-dur", "Step duration", 1, 100, 1),
        sequence_speed = range("seq-speed", "Sequence speed", 0, 255, 1),
        paint_speed = range("paint-speed", "Motion speed", 0, 255, 1),
        fade = range("fade", "Fade out", 0, 600, 5),
        power_limit = range("power-cap", "Current limit", 50, 720, 10),
        whites = whites,
        patterns = patterns,
        stops = stops,
        cells = cells,
        transitions = transitions,
        motions = motions,
        timers = timers,
        slots = slots,
        close = close,
    )
}
