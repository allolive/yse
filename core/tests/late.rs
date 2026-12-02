// SPDX-License-Identifier: GPL-2.0-or-later
//! A late core tick (on the box: up to 14.9 ms on a SCHED_FIFO thread) ran
//! the DMA dry: the holder's carrier played ahead of frames already told,
//! and they were heard that much later than told (5.5 ms, the continuity
//! test's failures). The pipeline target allows for the lateness measured:
//! after the first late tick, the next ones find frames in, and every delay
//! told from then on is when that frame is heard. Its own binary: the
//! lateness is injected into the rig's processes through their environment
//! (test/late_shim.c).
mod common;
use common::*;

#[test]
fn a_late_core_tick_raises_the_target_and_the_delay_stays_exact() {
    let shim = build_dir().join("late_shim.so").display().to_string();
    // SAFETY: the only test in this binary; set before any process starts
    unsafe {
        std::env::set_var("LD_PRELOAD", &shim);
        std::env::set_var("YSE_LATE_TICK_US", "6000");
        std::env::set_var("YSE_LATE_TICK_EVERY", "300");
    }
    let fakes = vec![Fake { name: "yfake_a", ppm: 30.0, fifo: 32 }];
    let Some(mut rig) = Rig::new("late_tick", &fakes, &["--pcm", "hdmi=yfake_a", "--fifo-frames", "hdmi=32"]).rt() else { return };
    let (out, log) = rig.client("c", &["--device", "yse", "--mode", "pcm", "--seconds", "5"]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let core = rig.read("core.log");
    rig.stop();
    let raised: Vec<&str> = core.lines().filter(|l| l.contains("the pipeline target now allows for it")).collect();
    eprintln!("late ticks: {raised:?}");
    assert!(!raised.is_empty(), "no late tick injected: {core}");
    let played = Played::new(&rig.output());
    // the first late tick may find the target at its configured 4 ms: what was
    // told before it, and heard after it, is late by it. From 200 ms after it
    // (a client buffer) every sample is exact
    // pads inside the stream past its start (the floor's pads at the start are the start's)
    let last = played.runs.iter().map(|r| r.2 + r.3).max().unwrap_or(0);
    let starves: Vec<(u64, u64)> = played.pad_runs.iter().copied().filter(|r| r.0 > 4800 && r.0 < last).collect();
    let first = starves.first().and_then(|r| played.time_of(r.0)).unwrap_or(0.0);
    let later = ClientLog { samples: log.samples.iter().copied().filter(|s| s.t1 as f64 > first + 200e6).collect(), opens: log.opens.clone(), ..Default::default() };
    let e = delay_errors(&played, &later, clamp_of(&log));
    let all = delay_errors(&played, &log, clamp_of(&log));
    eprintln!("late core ticks: after the first starve {} samples, |error| max {:.3}; all samples max {:.3}, {} over a frame; starve pads {starves:?}", e.n, e.max_abs, all.max_abs, all.over_one_frame);
    assert!(e.n > 30, "{}", e.n);
    let _ = all;
    assert_eq!(e.over_one_frame, 0, "{:?}", e.worst);
    // at most the one starve the first late tick made
    assert!(starves.len() <= 1, "{starves:?}");
}
