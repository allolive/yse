// SPDX-License-Identifier: GPL-2.0-or-later
//! The lead is sized from what happens while a stream plays. On the box (11-30)
//! the holder's one slow tick of the boot (12.98 ms late, its run 13.91 ms),
//! before anything played, grew the lead from 10 to 18.98 ms for the core's
//! life: latency for every direct stream after it. A tick that late with
//! nothing playing is counted (the histogram) and said, never a lead; one
//! while a stream plays grows it, for that player session only. Its own
//! binary: the lateness goes in through the processes' environment
//! (test/late_shim.c).
mod common;
use common::*;

const CORE: &[&str] = &["--pcm", "hdmi=yfake_a", "--fifo-frames", "hdmi=128"];

#[test]
fn a_slow_holder_tick_before_anything_plays_grows_no_lead() {
    let shim = build_dir().join("late_shim.so").display().to_string();
    // SAFETY: the only test in this binary; set before any process starts
    unsafe {
        std::env::set_var("LD_PRELOAD", &shim);
        std::env::set_var("YSE_LATE_HOLDER_TICK_US", "13000");
        std::env::set_var("YSE_LATE_HOLDER_TICK_EVERY", "300");
        // the first 600 polls: some 0.3 s of ticks (a loop's wait and a reap's poll each), all
        // before the client below opens
        std::env::set_var("YSE_LATE_HOLDER_TICK_UNTIL", "600");
    }
    let fakes = vec![Fake { name: "yfake_a", ppm: 30.0, fifo: 128 }];
    let Some(mut rig) = Rig::new("lead_idle_tick", &fakes, CORE).rt() else { return };
    std::thread::sleep(std::time::Duration::from_millis(1500));
    let (out, _) = rig.client("c", &["--device", "yse", "--mode", "pcm", "--seconds", "12"]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let (core, holder) = (rig.read("core.log"), rig.read("holder.log"));
    rig.stop();
    let grown: Vec<&str> = core.lines().filter(|l| l.contains("now allows for it")).collect();
    let said: Vec<&str> = holder.lines().filter(|l| l.contains("a tick ran")).collect();
    let report: Vec<&str> = core.lines().filter(|l| l.contains("holder lateness:")).collect();
    eprintln!("grown {grown:?}\nlong ticks {said:?}\nreports {report:?}");
    assert!(grown.iter().all(|l| !l.contains("the holder ticked")), "a tick with nothing playing grew the lead: {grown:?}");
    // counted all the same: the histogram has it
    assert!(report.iter().any(|l| l.contains("<=15000 us")), "the slow tick not in the histogram: {report:?}");
}
