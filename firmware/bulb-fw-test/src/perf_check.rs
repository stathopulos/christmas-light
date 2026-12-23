//! Checks the `hw perf` response of a running board or emulator.

use std::collections::BTreeMap;

use serde_json::json;

use crate::report::TestCaseResult;

const MAX_HEAP_PERCENT: u64 = 90;
const MAX_STACK_PERCENT: u64 = 75;

fn parse(response: &str) -> BTreeMap<&str, u64> {
    response
        .lines()
        .filter_map(|line| line.trim().strip_prefix("OK "))
        .flat_map(str::split_whitespace)
        .filter_map(|field| field.split_once('='))
        .filter_map(|(name, value)| Some((name, value.parse().ok()?)))
        .collect()
}

fn check(response: &str, max_frame_us: Option<u64>) -> Result<String, String> {
    let values = parse(response);
    let get = |name| {
        values
            .get(name)
            .copied()
            .ok_or_else(|| format!("no {name} in {response:?}"))
    };
    if get("frames")? == 0 {
        return Err("no LED frames were sent".into());
    }
    let frame_max_us = get("frame_max_us")?;
    let frame_avg_us = get("frame_avg_us")?;
    if max_frame_us.is_some_and(|max| frame_max_us > max) {
        return Err(format!("an LED frame took {frame_max_us} us"));
    }
    // The wait for the next frame starts after this one, so slow frames lower the frame rate.
    if max_frame_us.is_some_and(|max| frame_avg_us * 4 > max) {
        return Err(format!("LED frames took {frame_avg_us} us on average"));
    }
    let (heap, heap_size) = (get("heap_peak")?, get("heap_size")?);
    if heap * 100 > heap_size * MAX_HEAP_PERCENT {
        return Err(format!("heap peaked at {heap} of {heap_size} bytes"));
    }
    let (stack, stack_size) = (get("stack_peak")?, get("stack_size")?);
    if stack * 100 > stack_size * MAX_STACK_PERCENT {
        return Err(format!("stack peaked at {stack} of {stack_size} bytes"));
    }
    let mut detail = format!("heap peak {heap}/{heap_size} B, stack peak {stack}/{stack_size} B");
    if max_frame_us.is_some() {
        detail = format!("frame {frame_avg_us} us average, {frame_max_us} us max, {detail}");
    }
    Ok(detail)
}

/// Check memory headroom, and frame times against `max_frame_us` where timing is real.
pub fn case(
    id: &str,
    response: Result<String, String>,
    max_frame_us: Option<u64>,
    duration_ms: u64,
) -> TestCaseResult {
    let metrics = response.as_deref().map(parse).unwrap_or_default();
    let metrics = json!(metrics);
    let result = response.and_then(|response| check(&response, max_frame_us));
    TestCaseResult {
        id: id.into(),
        name: "Runtime memory and frame time".into(),
        passed: result.is_ok(),
        duration_ms,
        detail: result.unwrap_or_else(|err| err),
        metrics: Some(metrics),
    }
}

#[test]
fn slow_frames_and_full_memory_fail() {
    let response = |frame_us: u64, heap: u64, stack: u64| {
        format!(
            "OK frames=9 frame_avg_us=800 frame_max_us={frame_us} heap_used=0 heap_peak={heap} \
             heap_size=1000 stack_peak={stack} stack_size=1000\r\n"
        )
    };
    let limit = Some(16_000);
    assert!(check(&response(16_000, 900, 750), limit).is_ok());
    assert!(check(&response(16_001, 0, 0), limit).is_err());
    assert!(check(&response(16_001, 0, 0), None).is_ok());
    assert!(check(&response(0, 901, 0), limit).is_err());
    assert!(check(&response(0, 0, 751), limit).is_err());
    let slow_average = response(16_000, 0, 0).replace("=800", "=4001");
    assert!(check(&slow_average, limit).is_err());
    assert!(check("OK frames=0 frame_max_us=0", limit).is_err());
    assert!(check("ERR unknown hw subcommand 'perf'", limit).is_err());
}
