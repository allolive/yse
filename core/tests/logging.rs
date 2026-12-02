// SPDX-License-Identifier: GPL-2.0-or-later
//! A log that stalls never stalls the output. stderr is the journal on the
//! box (a socket that blocks while journald is slow) and a file off it (page
//! cache writeback): the 50-run gate's first failure was the core's pump
//! blocked 12 ms in a log write, the output running into carrier pads the
//! holder could no longer cut, the told delay 195 frames short.

mod common;
use common::*;
use std::time::Duration;

fn fakes() -> Vec<Fake> {
    vec![Fake { name: "yfake_a", ppm: 0.0, fifo: 32 }, Fake { name: "yfake_b", ppm: 0.0, fifo: 16 }]
}
/// route changes every 40-120 ms: the core logs several lines in each stall
const CORE: &[&str] = &["--pcm", "hdmi=yfake_a", "--pcm", "surround71=yfake_b", "--fifo-frames", "hdmi=32", "--fifo-frames", "surround71=16", "--switch-every-ms", "40:120", "--seed", "3"];

fn tick_max_ms(log: &str, what: &str) -> f64 {
    log.lines()
        .filter_map(|l| l.split(what).nth(1))
        .filter_map(|r| r.split_whitespace().next()?.parse::<f64>().ok())
        .fold(0.0, f64::max)
}

/// a 6-channel stream across route changes, the given log stalling; then the
/// rig stopped and what played checked
fn check(rig: &mut Rig, st: StallingStderr, who: &str) -> u32 {
    let (out, log) = rig.client("c", &["--device", "yse", "--mode", "pcm", "--format", "s32", "--channels", "6", "--seconds", "4"]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let stalls = st.stalls.load(std::sync::atomic::Ordering::Relaxed);
    rig.stop();
    st.end();
    let played = Played::new(&rig.output());
    let e = delay_errors(&played, &log, clamp_of(&log));
    let (lost, dup) = content_holes(&played);
    eprintln!("{who}'s log stalling: {} samples, |error| max {:.3} frames, {} at or over one; content lost {lost} twice {dup}; silence inside {}", e.n, e.max_abs, e.over_one_frame, played.inner_underrun);
    assert!(e.n > 50);
    assert_eq!(e.over_one_frame, 0, "{:?}", e.worst);
    assert_eq!((lost, dup), (0, 0));
    assert_eq!(played.inner_underrun, 0);
    stalls
}

#[test]
fn a_core_whose_log_stalls_keeps_the_output_exact() {
    let Some(mut rig) = Rig::new("log_core", &fakes(), CORE).rt() else { return };
    rig.reap_core();
    let (st, err) = StallingStderr::new(&rig.dir.join("core.log"), Duration::from_millis(100), Duration::from_millis(30));
    rig.start_core_with(&[], err);
    let stalls = check(&mut rig, st, "the core");
    let core = rig.read("core.log");
    let late = tick_max_ms(&core, "tick lateness: max ");
    eprintln!("the core: {stalls} stalls of 30 ms; its longest late tick {late:.3} ms");
    assert!(stalls > 20, "{stalls}");
    assert!(core.contains("route change"), "the lines still reach the log");
    assert!(late < 4.0, "{late}");
}

#[test]
fn a_holder_whose_log_stalls_keeps_the_output_exact() {
    let Some(mut rig) = Rig::new("log_holder", &fakes(), CORE).rt() else { return };
    rig.reap_core();
    rig.kill_holder();
    let (st, err) = StallingStderr::new(&rig.dir.join("holder.log"), Duration::from_millis(100), Duration::from_millis(30));
    rig.start_holder_with(&[], err);
    rig.start_core();
    let stalls = check(&mut rig, st, "the holder");
    let holder = rig.read("holder.log");
    let ran = tick_max_ms(&holder, "a tick ran at most ");
    eprintln!("the holder: {stalls} stalls of 30 ms; its longest tick {ran:.3} ms");
    assert!(stalls > 20, "{stalls}");
    assert!(holder.contains("exit"), "the lines still reach the log, the last at exit");
    assert!(ran < 1.0, "{ran}");
}
