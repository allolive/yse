// SPDX-License-Identifier: GPL-2.0-or-later
//! A/V on the renderer route when the lead grows mid-stream (the box, 11-30,
//! the listen image: the audio heard 23 ms early). The told delay of every
//! player sample against when its next frame was heard through the stand-in
//! renderer, before and after a holder tick 9 ms late while it plays (the lead
//! grows by it), the renderer paced as on the box (384 frames, 512 a block).
mod common;
use common::*;

const CORE: &[&str] = &["--pcm", "hdmi=yfake_a", "--fifo-frames", "hdmi=128"];
const PCM: &[&str] = &["--device", "yse", "--mode", "pcm", "--format", "s32", "--channels", "2", "--rate", "48000"];

#[test]
fn a_lead_grown_while_the_renderer_plays_keeps_the_told_delay_exact() {
    let shim = build_dir().join("late_shim.so").display().to_string();
    // SAFETY: the only test in this binary; set before any process starts
    unsafe {
        std::env::set_var("LD_PRELOAD", &shim);
        std::env::set_var("YSE_LATE_HOLDER_TICK_US", "9000");
        // one late tick, some 4 s after the holder starts: the client plays from about 1.5 s
        std::env::set_var("YSE_LATE_HOLDER_TICK_EVERY", "5000");
        std::env::set_var("YSE_LATE_HOLDER_TICK_UNTIL", "5000");
    }
    let fakes = vec![Fake { name: "yfake_a", ppm: 30.0, fifo: 128 }];
    let Some(mut rig) = Rig::new("lead_sync", &fakes, CORE).rt() else { return };
    let mut stub = rig.stub_spawn("r", &["--lead-ms", "20", "--declared-ms", "100", "--codecs", "0x1bc", "--paced", "384", "--block", "512"]);
    let t0 = std::time::Instant::now();
    while !rig.read("core.log").contains("renderer attached") {
        assert!(t0.elapsed().as_secs() < 5);
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    let (out, log) = rig.client("c", &[PCM, &["--seconds", "8"]].concat());
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let _ = stub.kill();
    let _ = stub.wait();
    let (core, holder) = (rig.read("core.log"), rig.read("holder.log"));
    rig.stop();
    // the late tick may run the renderer's output dry (its fill at that instant against 9 ms):
    // the told delay is exact after that too (`RenderOut::output_gap`)
    eprintln!("dry: {:?}", holder.lines().filter(|l| l.contains("ran dry")).collect::<Vec<_>>());
    let grown: Vec<&str> = core.lines().filter(|l| l.contains("now allows for it")).collect();
    let played = Played::new(&rig.output());
    let t_first = log.samples.first().map_or(0, |s| s.t1) as f64;
    // the told delay's error over each second of the run
    for k in 0..8u64 {
        let part = ClientLog { samples: log.samples.iter().copied().filter(|s| (s.t1 as f64) >= t_first + k as f64 * 1e9 && (s.t1 as f64) < t_first + (k + 1) as f64 * 1e9).collect(), opens: log.opens.clone(), ..Default::default() };
        let e = delay_errors(&played, &part, clamp_of(&log));
        eprintln!("second {k}: {} samples, told - heard mean {:+.2} frames, |max| {:.2}", e.n, e.mean, e.max_abs);
    }
    eprintln!("lead grown: {grown:?}");
    let after = ClientLog { samples: log.samples.iter().copied().filter(|s| (s.t1 as f64) > t_first + 5e9).collect(), opens: log.opens.clone(), ..Default::default() };
    let e = delay_errors(&played, &after, clamp_of(&log));
    assert!(grown.iter().any(|l| l.contains("the holder ticked")), "no lead grown: {core}");
    assert!(e.n > 20 && e.max_abs < 1.5, "after the lead grew: {} samples, mean {:+.2}, |max| {:.2}", e.n, e.mean, e.max_abs);
}

/// The same with a pause hold after the lead grew (the box: releases at 22:41:01 and 22:41:05
/// placed their first held frame 911.6 frames past the driver point, the grown lead): after
/// the restart every frame is heard when told.
#[test]
fn a_pause_after_the_lead_grew_resumes_where_told() {
    let shim = build_dir().join("late_shim.so").display().to_string();
    // SAFETY: set before this test's processes start; the other test sets the same
    unsafe {
        std::env::set_var("LD_PRELOAD", &shim);
        std::env::set_var("YSE_LATE_HOLDER_TICK_US", "9000");
        std::env::set_var("YSE_LATE_HOLDER_TICK_EVERY", "5000");
        std::env::set_var("YSE_LATE_HOLDER_TICK_UNTIL", "5000");
    }
    let mut rig = Rig::new("lead_sync_pause", &[Fake { name: "yfake_a", ppm: 30.0, fifo: 128 }], CORE).rt().expect("a real-time rig");
    let page = rig.page.display().to_string();
    let start = rig.start_file().display().to_string();
    let mut stub = rig.stub_spawn("r", &["--lead-ms", "20", "--declared-ms", "100", "--codecs", "0x1bc", "--paced", "384", "--block", "512"]);
    let t0 = std::time::Instant::now();
    while !rig.read("core.log").contains("renderer attached") {
        assert!(t0.elapsed().as_secs() < 5);
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    let (out, log) = rig.client("c", &[PCM, &["--seconds", "10", "--page", &page, "--settle-after", "0.3", "--script", "7.0:stop:600", "--start-file", &start, "--late-ms", "140"]].concat());
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let text = rig.read("c.client");
    let _ = stub.kill();
    let _ = stub.wait();
    let (core, holder) = (rig.read("core.log"), rig.read("holder.log"));
    rig.stop();
    let grown: Vec<&str> = core.lines().filter(|l| l.contains("now allows for it")).collect();
    let released: Vec<&str> = holder.lines().filter(|l| l.contains("released at the clock's restart")).collect();
    let played = Played::new(&rig.output());
    let clock = common::hold::Clock::from_log(&text);
    let (_, t_restart) = clock.stops[0];
    let (n, p99, worst) = common::hold::time_errors(&played, &log, |t| t as f64 > t_restart + 50e6);
    let before = common::hold::time_errors(&played, &log, |t| (t as f64) < t_restart - 1.5e9 && (t as f64) > t_restart - 3.5e9);
    eprintln!("dry: {:?}", holder.lines().filter(|l| l.contains("ran dry")).collect::<Vec<_>>());
    eprintln!("lead grown: {grown:?}\nreleased: {released:?}\nbefore the pause {} samples p99 {:.2} max {:.2}; after the restart {n} samples p99 {p99:.2} max {worst:.2} frames", before.0, before.1, before.2);
    assert!(grown.iter().any(|l| l.contains("the holder ticked")), "no lead grown: {core}");
    assert!(n > 20 && worst < 1.5, "after the restart: {n} samples, worst {worst:.2} frames");
}
